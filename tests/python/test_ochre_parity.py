"""OCHRE parity test -- runs both OCHRE and HARES on identical inputs and compares.

Requires:
    uv sync --all-groups (the ochre group supplies OCHRE's dependencies)
    uv run maturin develop -m crates/hares-python/Cargo.toml

`import ochre` resolves to the vendors/OCHRE submodule via pyproject's
pytest pythonpath.
"""

from __future__ import annotations

import datetime as dt
from pathlib import Path

import pytest
from ochre_names import resolve_hares_kwh
from ochre_records import check_record
from ochre_units import register_removed_units

ROOT = Path(__file__).resolve().parents[2]
EXAMPLES = ROOT / "data" / "examples"
HARES_DEFAULTS = ROOT / "python" / "hares" / "defaults"

HPXML = str(EXAMPLES / "BEopt_example.xml")
SCHEDULE = str(EXAMPLES / "BEopt_example_schedule.csv")
WEATHER = str(EXAMPLES / "USA_CO_Denver.Intl.AP.725650_TMY3.epw")

# Denver LST = UTC-7.  13:00 local = 20:00 UTC.
# Both OCHRE and HARES take local standard time as the start time.
START_LOCAL = dt.datetime(2019, 5, 5, 13, 0)  # naive local for OCHRE
# HARES takes an ISO string; EPW timezone offset (-7h) is applied internally.
START_HARES = "2019-05-05T13:00:00"
DURATION_H = 1
TIME_RES_MIN = 1

# The 24 h window the one-hour window hides gaps from (midnight local).
START_LOCAL_24H = dt.datetime(2019, 5, 5, 0, 0)
START_HARES_24H = "2019-05-05T00:00:00"
DURATION_H_24 = 24

# OCHRE seeds numpy's global RNG only when given a seed or an output path;
# unseeded, its stochastic equipment makes the reference differ run to run.
OCHRE_SEED = 42

# OCHRE zero-order holds every weather field onto the run's grid (pandas
# resample().ffill()). The engine has no per-field resampling overrides: the
# HARES side reads the weather this package's adapter has already held
# (hares.adapters.ochre.hold_weather), so the engine's own resampling
# methods never enter the comparison.
def _held_weather(output_dir: Path, time_res_s: int) -> str:
    from hares.adapters.ochre import hold_weather

    held = output_dir / f"weather_ochre_hold_{time_res_s}s.epw"
    held.write_text(hold_weather(WEATHER, time_res_s), encoding="utf-8")
    return str(held)


# ---------------------------------------------------------------------------
# OCHRE runner
# ---------------------------------------------------------------------------


def _run_ochre() -> dict[str, float]:
    """Run OCHRE and return {column_name: kWh} for 1-hour window."""
    from ochre import Dwelling as OchreDwelling

    dwelling = OchreDwelling(
        name="parity_test",
        start_time=START_LOCAL,
        time_res=dt.timedelta(minutes=TIME_RES_MIN),
        duration=dt.timedelta(hours=DURATION_H),
        hpxml_file=HPXML,
        hpxml_schedule_file=SCHEDULE,
        weather_file=WEATHER,
        verbosity=6,
        save_results=False,
        seed=OCHRE_SEED,
    )
    result = dwelling.simulate()
    assert isinstance(result, tuple) and len(result) == 3, (
        "OCHRE simulate must return (df, metrics_by_end_use, ...)"
    )
    df = result[0]
    assert isinstance(df, pd.DataFrame), "OCHRE simulate must return a results DataFrame"

    time_res_h = TIME_RES_MIN / 60.0
    totals: dict[str, float] = {}
    for col in df.columns:
        if col.endswith(("(kW)", "(therms/hour)")):
            totals[col] = float((df[col] * time_res_h).sum())
    return totals


def _run_ochre_24h() -> dict[str, float]:
    """Run OCHRE and return {column_name: kWh} for the 24-hour window."""
    from ochre import Dwelling as OchreDwelling

    dwelling = OchreDwelling(
        name="parity_24h",
        start_time=START_LOCAL_24H,
        time_res=dt.timedelta(minutes=TIME_RES_MIN),
        duration=dt.timedelta(hours=DURATION_H_24),
        hpxml_file=HPXML,
        hpxml_schedule_file=SCHEDULE,
        weather_file=WEATHER,
        verbosity=6,
        save_results=False,
        seed=OCHRE_SEED,
    )
    result = dwelling.simulate()
    assert isinstance(result, tuple) and len(result) == 3, (
        "OCHRE simulate must return (df, metrics_by_end_use, ...)"
    )
    df = result[0]
    assert isinstance(df, pd.DataFrame), "OCHRE simulate must return a results DataFrame"

    time_res_h = TIME_RES_MIN / 60.0
    totals: dict[str, float] = {}
    for col in df.columns:
        if col.endswith(("(kW)", "(therms/hour)")):
            totals[col] = float((df[col] * time_res_h).sum())
    return totals


# ---------------------------------------------------------------------------
# HARES runner
# ---------------------------------------------------------------------------


def _frame_reports(verbosity: int) -> list:
    """One verbosity memory report: the frame simulate() returns."""
    from hares import Destination, ReportSpec, Selection

    return [ReportSpec("frame", Selection.verbosity(verbosity), Destination.memory())]


def _run_hares_simulate(output_dir: Path) -> dict[str, float]:
    """Run HARES via simulate() and parse the DataFrame for column kWh.

    The comparison holds both sides cold: OCHRE runs no initialization
    here (`initialization_time` is None, so its Dwelling simulates from
    its own initial state) and the HARES side holds its warm-up disabled
    for the same premise (the warm-up defaults on everywhere else). The
    warm-up's effect on the initial condition is the goldens' own
    movement, measured in the ledger's measurement log; comparing a
    warmed HARES state against a cold OCHRE state would measure the two
    initializations against each other, not the physics."""
    from hares import Dwelling as HaresDwelling

    config = SimulationConfig.from_toml(
        "start_time = \"2023-05-05T13:00:00-07:00\"\n"
        "duration = 3600\n"
        "time_res = 60\n"
        "master_seed = 42\n"
        "warmup = \"disabled\"\n"
        # Vendored OCHRE ignores HPXML <DSTObserved>, so this like-for-like
        # comparison runs HARES on standard time too.
        "daylight_saving = \"off\"\n"
        "[[reports]]\n"
        "name = \"frame\"\n"
        "selection = { verbosity = 6 }\n"
        "destination = \"memory\"\n"
    )
    dwelling = HaresDwelling.from_hpxml(
        HPXML,
        SCHEDULE,
        _held_weather(output_dir, TIME_RES_MIN * 60),
        defaults=str(HARES_DEFAULTS),
        config=config,
    )
    dwelling.initialize()
    df = dwelling.simulate().reports[0].table()

    time_res_h = TIME_RES_MIN / 60.0
    result: dict[str, float] = {}
    for col in df.columns:
        if col.endswith(("(kW)", "(therms/hour)")):
            result[col] = float(df[col].sum()) * time_res_h
    return result


def _run_hares_simulate_24h(output_dir: Path) -> dict[str, float]:
    """Run HARES via simulate() and parse the DataFrame for the 24-hour
    window, under the same cold-both-sides premise as the one-hour
    comparison (see `_run_hares_simulate`)."""
    from hares import Dwelling as HaresDwelling

    config = SimulationConfig.from_toml(
        "start_time = \"2023-05-05T00:00:00-07:00\"\n"
        "duration = 86400\n"
        "time_res = 60\n"
        "master_seed = 42\n"
        "warmup = \"disabled\"\n"
        # Vendored OCHRE ignores HPXML <DSTObserved>, so this like-for-like
        # comparison runs HARES on standard time too.
        "daylight_saving = \"off\"\n"
        "[[reports]]\n"
        "name = \"frame\"\n"
        "selection = { verbosity = 6 }\n"
        "destination = \"memory\"\n"
    )
    dwelling = HaresDwelling.from_hpxml(
        HPXML,
        SCHEDULE,
        _held_weather(output_dir, TIME_RES_MIN * 60),
        defaults=str(HARES_DEFAULTS),
        config=config,
    )
    dwelling.initialize()
    df = dwelling.simulate().reports[0].table()

    time_res_h = TIME_RES_MIN / 60.0
    result: dict[str, float] = {}
    for col in df.columns:
        if col.endswith(("(kW)", "(therms/hour)")):
            result[col] = float(df[col].sum()) * time_res_h
    return result


# ---------------------------------------------------------------------------
# Tests
# ---------------------------------------------------------------------------

# Requires the ochre dependency group: tests/python/conftest.py collects this
# module only in runs that select the ochre marker (CI's OCHRE comparison
# job), where a broken OCHRE import is a collection error, not a skip.
pytestmark = pytest.mark.ochre

# OCHRE's infiltration model converts with a unit name pint 0.25 removed from
# the default registry; re-register it before any dwelling is built.
from ochre.utils import units as ochre_unit_registry  # noqa: E402

register_removed_units(ochre_unit_registry.ureg)

import pandas as pd  # noqa: E402

from hares import SimulationConfig  # noqa: E402


@pytest.fixture(scope="module")
def ochre_results() -> dict[str, float]:
    return _run_ochre()


@pytest.fixture(scope="module")
def hares_results(tmp_path_factory: pytest.TempPathFactory) -> dict[str, float]:
    return _run_hares_simulate(tmp_path_factory.mktemp("hares_parity"))


@pytest.fixture(scope="module")
def ochre_results_24h() -> dict[str, float]:
    return _run_ochre_24h()


@pytest.fixture(scope="module")
def hares_results_24h(tmp_path_factory: pytest.TempPathFactory) -> dict[str, float]:
    return _run_hares_simulate_24h(tmp_path_factory.mktemp("hares_parity_24h"))


PARITY_COLUMNS: list[str] = [
    "Total Electric Power (kW)",
    "HVAC Cooling Electric Power (kW)",
    "HVAC Heating Electric Power (kW)",
    "Ventilation Fan Electric Power (kW)",
    "MELs Electric Power (kW)",
    "TV Electric Power (kW)",
    "Refrigerator Electric Power (kW)",
    "Indoor Lighting Electric Power (kW)",
    "Exterior Lighting Electric Power (kW)",
    "Water Heating Electric Power (kW)",
    "Lighting Electric Power (kW)",
    "Other Electric Power (kW)",
]

# Over the parity hour both simulators run the same schedules on the same
# resampled weather, and every case that agrees does so to floating-point
# rounding (largest measured relative error 1.8e-15, Exterior Lighting). The
# tolerance holds that agreement with room for summation-order differences
# across platforms, so any change to a compared quantity fails the case.
AGREEMENT_REL_TOL = 1e-9
# HVAC Heating and Water Heating draw nothing in this hour on either side
# (both measured exactly 0.0 kWh); a nonzero HARES value is a change.
ZERO_ABS_TOL_KWH = 1e-12

# Declared divergences: a case whose measured relative error exceeds the
# tolerance stays as a strict xfail citing the measured pair, so a future fix
# that closes the gap turns the XPASS into a visible test failure and the
# mark gets removed. Only the comparison assertion is expected: a missing
# column raises LookupError, which fails the case even under the mark, and
# test_parity_columns_present pins every column without a mark.
# The Lighting mark came off (2026-10-07): columns.rs's LIGHTING arm tags
# "Exterior Lighting", the aggregate holds indoor plus exterior, and the case
# passes within the tolerance.
# Re-captured 2026-12-18 for the air-source heat pump crankcase threshold and
# end-use ownership: at the 12.2 to 13.9 C parity hour OCHRE's 12.78 C cooler
# crankcase threshold draws its heater into the cooling end-use while HARES
# follows EnergyPlus/OpenStudio-HPXML, activates crankcase heating only below
# 10.0 C, and bills it to the paired heater end-use (DIVERGENCES D-055).
PARITY_XFAILS: dict[str, str] = {
    "HVAC Cooling Electric Power (kW)": (
        "OCHRE 0.025 kWh against HARES 0.0 kWh: OCHRE bills the air-source heat "
        "pump's crankcase heater to the cooling end-use below its 12.78 C "
        "threshold while HARES follows EnergyPlus/OpenStudio-HPXML, activates "
        "crankcase heating only below 10.0 C, and bills it to the paired heater "
        "end-use (DIVERGENCES D-055)"
    ),
    "Total Electric Power (kW)": (
        "OCHRE 0.402 kWh against HARES 0.377 kWh: the sole difference is OCHRE's "
        "0.025 kWh cooling end-use crankcase draw above (DIVERGENCES D-055)"
    ),
}

PARITY_COOLING_OCHRE_KWH = 0.0250
PARITY_COOLING_HARES_KWH = 0.0000
PARITY_TOTAL_OCHRE_KWH = 0.4020
PARITY_TOTAL_HARES_KWH = 0.3770


def _parity_cases() -> list[object]:
    """Build the parametrize cases, carrying the declared divergences' marks."""
    cases: list[object] = []
    for col in PARITY_COLUMNS:
        reason = PARITY_XFAILS.get(col)
        if reason is None:
            cases.append(pytest.param(col, id=col))
        else:
            cases.append(
                pytest.param(
                    col,
                    id=col,
                    marks=pytest.mark.xfail(
                        reason=reason, raises=AssertionError, strict=True
                    ),
                )
            )
    return cases


def _lookup(
    col: str, ochre_results: dict[str, float], hares_results: dict[str, float]
) -> tuple[float, float]:
    o_val = ochre_results.get(col)
    if o_val is None:
        raise LookupError(f"OCHRE output has no column '{col}'")
    h_val = resolve_hares_kwh(col, hares_results)
    if h_val is None:
        raise LookupError(f"HARES output has no column matching '{col}'")
    return o_val, h_val


def test_parity_columns_present(
    ochre_results: dict[str, float], hares_results: dict[str, float]
) -> None:
    """Every compared column resolves on both simulators' results."""
    missing: list[str] = []
    for col in PARITY_COLUMNS:
        if col not in ochre_results:
            missing.append(f"OCHRE: '{col}'")
        if resolve_hares_kwh(col, hares_results) is None:
            missing.append(f"HARES: '{col}'")
    assert not missing, f"Parity columns missing: {', '.join(missing)}"


@pytest.mark.parametrize("col", _parity_cases())
def test_parity(
    col: str,
    ochre_results: dict[str, float],
    hares_results: dict[str, float],
) -> None:
    o_val, h_val = _lookup(col, ochre_results, hares_results)

    if o_val == 0.0:
        assert abs(h_val) <= ZERO_ABS_TOL_KWH, f"{col}: OCHRE 0 kWh but HARES {h_val!r} kWh"
        return

    rel_err = abs(h_val - o_val) / abs(o_val)
    assert rel_err <= AGREEMENT_REL_TOL, (
        f"{col}: relative error {rel_err:.3e} exceeds {AGREEMENT_REL_TOL:.0e} "
        f"(OCHRE={o_val!r} kWh, HARES={h_val!r} kWh)"
    )


def test_parity_records(
    ochre_results: dict[str, float], hares_results: dict[str, float]
) -> None:
    """The one-hour xfail reasons' measured pairs cannot go stale."""
    for col, o_record, h_record in [
        (
            "HVAC Cooling Electric Power (kW)",
            PARITY_COOLING_OCHRE_KWH,
            PARITY_COOLING_HARES_KWH,
        ),
        (
            "Total Electric Power (kW)",
            PARITY_TOTAL_OCHRE_KWH,
            PARITY_TOTAL_HARES_KWH,
        ),
    ]:
        o_val, h_val = _lookup(col, ochre_results, hares_results)
        check_record(f"{col} OCHRE", o_val, o_record)
        check_record(f"{col} HARES", h_val, h_record)


# ---------------------------------------------------------------------------
# 24 h window (seeded both sides)
#
# One hour cannot see gaps that build up over a day. Measured over the 24 h
# from 2019-05-05 00:00, the schedule-driven end uses agree to floating-point
# rounding (worst measured relative error
# 1.9e-14, the Other aggregate), and the end uses below differ because OCHRE
# deviates from the reference:
#
# - Water Heating: OCHRE 1.008 kWh against HARES 11.367 kWh (11.3x). OCHRE's
#   tank never receives its fixtures' hot-water draw: its schedule builder
#   emits the fixtures column as "Water Fixtures (L/min)"
#   (ochre/utils/schedule.py:47, convert_water_column at :350-368) while its
#   tank reads "Water Heating (L/min)" (ochre/Models/Water.py:179, :287), so
#   the draw silently vanishes; only the dishwasher and clothes washer
#   columns reach the tank (0.0 for the washer this day). HARES keeps the
#   reference draw (DIVERGENCES D-017): the fixtures' 256 L/day at the
#   40.6 C delivery temperature is 8.1 kWh of delivered enthalpy, plus the
#   tank's standby and the appliances' draws (whose daily volumes follow
#   OpenStudio-HPXML's cycles rule, not OCHRE's older equations).
# - HVAC Heating: HARES 22.171 kWh against OCHRE's 30.997 kWh (-28.5%).
#   HARES resolves the single-speed HSPF to its 47 F gross rated compressor
#   COP through the OpenStudio-HPXML regression, while OCHRE 0.9.2 keeps the
#   seasonal HSPF/3.412141633 conversion, so HARES's compressor COP is
#   higher and its heating draw lower. The HPXML air-source heat pump
#   resolves the timed reverse-cycle defrost policy with the unified
#   reverse-cycle DefrostEIRFT evaluation, the defrost penalty is applied by
#   one model (the discrete cycle resolves the continuous average into events,
#   and the defrost draw replaces the heating draw during the events instead
#   of stacking under it), the two envelope models put the same
#   constructions' capacitance in different places (DIVERGENCES D-012's
#   class), OCHRE's double-counted duct thermal regain (DIVERGENCES D-065)
#   re-couples the zone differently, the slab floor's ISO 13370 ground model
#   (DIVERGENCES D-043) replaces the legacy F-factor path, and live DOE-2
#   exterior convection plus full-column infiltration coupling (DIVERGENCES
#   D-064) change the exterior heat balance, so the thermostat's duty
#   integrates differently over a day. Heating-side crankcase ownership and
#   threshold plus cubic part-load blower scaling also reduce the current
#   record.
# - Other Electric: HARES 7.356 kWh against OCHRE's 7.409 kWh (-0.7%). The
#   wet appliances' annual energy and hot water follow OpenStudio-HPXML's
#   cycles rule (operational in residents, Addendum 81 asset otherwise)
#   where OCHRE runs its own older cycle equations over the occupancy-
#   adjusted bedroom count; the columns' shapes are the same schedule.
# ---------------------------------------------------------------------------

# Measured 2026-10-08, both sides seeded 42 (kWh); the HVAC and Total
# HARES records re-captured 2026-10-17 for the defrost consolidation (the
# penalty applied by one model: the discrete cycle's events concentrate the
# continuous average and the defrost draw replaces the heating draw during
# the events), so the heating draw fell 32.5037 to 28.0696 kWh and the
# total 55.0445 to 50.6104 kWh. An interim record of 32.7613/55.3021 was
# measured on a stale extension without the defrost fix and is struck.
# Verified 2026-10-26 for the defrost discrete cycle's coarse-dt guard (the
# defrost entry in docs/PHYSICS_DECISIONS.md): the guard selects the
# continuous model at steps longer than the 210 s defrost event; this
# parity run is 1-minute steps, inside the discrete regime the guard does
# not touch, so the HARES records below hold re-verified and unchanged.
# Re-captured 2026-11-02 for the envelope's under-heating class fixes (the
# ideal controller's band-edge hold, the ceiling film's corrected winter
# regime): the 24 h heating draw rose 28.0696 to 32.4336 kWh (the zone now
# holds its declared setpoint through the record's cold snap, where the
# pre-fix zone cycled 20-to-13 C and drew less; the OCHRE side is the
# vendor's own, unmoved) and the total rose 50.6104 to 54.9743 kWh with it.
# Re-verified 2026-12-08 for the same-zone boundary's unified EnergyPlus
# adiabatic zero-flux cut and ISO diurnal subdivision: the 24 h heating
# draw measures 32.7454 kWh and the total 55.2862 kWh, inside the 2 percent
# record bound, so the records stay unchanged and the reasons quote them.
# Re-captured 2026-12-12 for the window absorbed-inward solar fix (the
# incident absorbed gain and the window's interior back-absorption rise,
# so the zone draws less heating): the 24 h heating draw fell 32.4336 to
# 31.5040 kWh and the total 54.9743 to 54.0448 kWh; the water heating
# record is unchanged.
# Re-captured 2026-12-12 for the HPXML Percent duct-leakage fix (the
# parser stores the dimensionless fraction verbatim instead of dividing by
# 100, so the ASHRAE 152 DSE and the section 9.3 infiltration use the true
# supply and return leakage): the 24 h heating draw rose 31.5040 to
# 34.6766 kWh and the total 54.0448 to 57.2174 kWh as the larger duct loss
# re-couples the zone (the OCHRE side is the vendor's own, unmoved).
# Re-captured 2026-12-13 for the slab floor's ISO 13370 ground model (the
# legacy F-factor plus convection-film path replaced, so the floor's
# ground conductance drops and the zone draws less winter heating): the
# 24 h heating draw fell 34.6766 to 33.4769 kWh and the total 57.2174 to
# 56.0176 kWh; the OCHRE side and the water heating record are unchanged.
# Re-captured 2026-12-14 for the single-speed air-source rated-COP fix (HARES
# converts HSPF through the OpenStudio-HPXML 47 F gross COP regression while
# OCHRE 0.9.2 keeps the seasonal HSPF/3.412141633 conversion, and the
# ideal-mode backup element now fills the exact thermal residual): the 24 h
# heating draw fell 33.4769 to 23.5162 kWh and the total 56.0176 to 46.0570
# kWh (the OCHRE side and the water heating record are unchanged).
# Re-captured 2026-12-16 for the inter-zone StarMesh exterior-face
# longwave fix (a non-same-zone inter-zone boundary's exterior face now
# radiates to the adjacent zone's star node instead of carrying the
# convection-only film; DIVERGENCES D-051): the BEopt attic floor's
# changed coupling to the attic moved the 24 h run slightly, so the
# heating draw rose 23.5162 to 23.7491 kWh, the total 46.0570 to
# 46.1065 kWh, and the water heating record fell 11.5501 to 11.3668 kWh
# (the OCHRE side is the vendor's own, unmoved).
# Re-captured 2026-12-17 for the ASHP ideal-mode defrost derate and the
# unified <HeatingCapacityRetention> 47 F pivot: the post-defrost capacity
# ceiling, the electric-resistance residual it triggers, and the EnergyPlus
# OnDemand defrost draw raise the 24 h heating draw 23.7491 to 24.4770 kWh
# and the total 46.1065 to 46.8344 kWh (the OCHRE side and the water heating
# record are unchanged).
# Re-captured 2026-12-18 for the air-source heat pump crankcase ownership and
# threshold plus the cubic blower affinity law: HARES moves the overnight
# crankcase heater from the cooler's end-use to the paired heater (10.0 C
# threshold against OCHRE's 12.78 C) and applies cubic part-load blower
# power, so the heating draw falls 24.4770 to 24.3841 kWh, the cooling
# end-use draw falls 0.9500 to 0.0000 kWh, and the total falls 46.8344 to
# 45.7915 kWh (the OCHRE side and the water heating record are unchanged).
# Re-captured 2026-12-19 for the unified defrost physics and the HPXML timed
# reverse-cycle defrost policy on top of the AirFilm baseline: the OnDemand
# pre-defrost power basis, the 0.1528 reverse-cycle DefrostEIRFT fallback, and
# the de-averaged discrete defrost power lower the heating draw 24.3788 to
# 22.8496 kWh and the total 45.7862 to 44.2570 kWh (the OCHRE side and the
# water heating record are unchanged).
# Re-captured 2026-12-20 for terrain- and height-corrected live DOE-2 exterior
# convection, safeguarded-Newton exterior skin balance, and full-column
# infiltration coupling (DIVERGENCES D-064): the heating draw moves 22.8496 to
# 21.8109 kWh and the total 44.2570 to 43.2183 kWh (the OCHRE side and the
# water heating record are unchanged).
# Re-captured 2026-12-20 for dynamic duct thermal/airflow modeling and the
# corrected static ASHRAE 152 fallback with site-resolved climate station
# lookup (DIVERGENCES D-065): the heating draw moves 21.8109 to 22.0459 kWh
# and the total 43.2183 to 43.4534 kWh (the OCHRE side and the water heating
# record are unchanged).
# Re-captured 2026-12-24 for unified sub-300 s load-to-setpoint control: at 60 s
# HARES holds the heating setpoint through the thermostat deadband instead of
# letting the zone drift to the turn-on edge as OCHRE's discrete bang-bang path
# does, so over the 24 h cold-start window the heating draw moves 22.0459 to
# 24.4701 kWh and the total 43.4534 to 45.8775 kWh (the OCHRE side is the
# vendor's own, unmoved; water heating, cooling, and the other end uses are
# unchanged). Re-captured for the 2D Kiva ground domains with the annual-mean
# deep baseline and seasonal lead-in: the heating draw moves
# 24.4701 to 24.0117 kWh and the total 45.8775 to 45.4191 kWh (the OCHRE side
# and the water heating record are unchanged). Re-captured for the unified
# two-sided StarMesh TARP interior convection: the warmer interior surfaces
# lower the 24 h heating draw 24.0117 to 22.3728 kWh and the total 45.4191 to
# 43.7803 kWh (the OCHRE side and the water heating, cooling, and other end
# uses are unchanged). Re-captured for the exact-T^4 interior longwave with
# dynamic ISO 15099 window interior convection: they lower the 24 h heating
# draw 22.3728 to 22.1711 kWh and the total 43.7803 to 43.5786 kWh (the OCHRE
# side and the water heating, cooling, and other end uses are unchanged).
PARITY_24H_HEATING_OCHRE_KWH = 30.9974
PARITY_24H_HEATING_HARES_KWH = 22.1711
PARITY_24H_COOLING_OCHRE_KWH = 0.9500
PARITY_24H_COOLING_HARES_KWH = 0.0000
PARITY_24H_WATER_HEATING_OCHRE_KWH = 1.0083
PARITY_24H_WATER_HEATING_HARES_KWH = 11.3668
PARITY_24H_TOTAL_OCHRE_KWH = 43.0500
PARITY_24H_TOTAL_HARES_KWH = 43.5786

PARITY_24H_XFAILS: dict[str, str] = {
    "HVAC Heating Electric Power (kW)": (
        "OCHRE 30.997 kWh against HARES 22.171 kWh over 24 h (-28.5%): HARES "
        "runs load-to-setpoint control holding the heating setpoint at 60 s "
        "while OCHRE's discrete bang-bang lets the zone drift to the turn-on "
        "edge; HARES converts the single-speed HSPF to its 47 F gross rated compressor COP "
        "through the OpenStudio-HPXML regression while OCHRE 0.9.2 keeps the "
        "seasonal HSPF/3.412141633 conversion, so HARES's compressor COP is "
        "higher and its heating draw lower; the HPXML timed reverse-cycle "
        "defrost policy and unified DefrostEIRFT evaluation, the defrost "
        "consolidation, the two envelope models' capacitance placement "
        "(DIVERGENCES D-012's class), the unified two-sided StarMesh TARP "
        "interior convection, the exact-T^4 interior longwave with dynamic "
        "ISO 15099 window interior convection (DIVERGENCES D-070), "
        "OCHRE's double-counted duct thermal "
        "regain (DIVERGENCES D-065), the slab floor's compact 2D Kiva ground "
        "domain (DIVERGENCES D-069), live DOE-2 exterior convection and "
        "full-column infiltration coupling (DIVERGENCES D-064), and the cubic "
        "blower affinity law (DIVERGENCES D-056) widen the gap"
    ),
    "HVAC Cooling Electric Power (kW)": (
        "OCHRE 0.950 kWh against HARES 0.0 kWh over 24 h: OCHRE bills the "
        "air-source heat pump's overnight crankcase heater to the cooling "
        "end-use while HARES follows EnergyPlus/OpenStudio-HPXML and bills it "
        "to the paired heater's heating end-use; the compressor never cools in "
        "this window (DIVERGENCES D-055)"
    ),
    "Water Heating Electric Power (kW)": (
        "OCHRE 1.008 kWh against HARES 11.367 kWh over 24 h (11.3x): OCHRE's tank "
        "never receives the fixtures draw (schedule.py:47 names the column Water "
        "Fixtures (L/min); Water.py:287 reads Water Heating (L/min)); HARES keeps "
        "the reference draw (DIVERGENCES D-017)"
    ),
    "Other Electric Power (kW)": (
        "OCHRE 7.409 kWh against HARES 7.356 kWh over 24 h (-0.7%): the wet "
        "appliances' energy and hot water follow OpenStudio-HPXML's cycles rule "
        "where OCHRE runs its own older cycle equations over the occupancy-"
        "adjusted bedroom count"
    ),
    "Total Electric Power (kW)": (
        "OCHRE 43.050 kWh against HARES 43.578 kWh over 24 h: the sum of the "
        "four declared end-use divergences above"
    ),
}


def _parity_24h_cases() -> list[object]:
    """Build the 24 h parametrize cases with the declared divergences' marks."""
    cases: list[object] = []
    for col in PARITY_COLUMNS:
        reason = PARITY_24H_XFAILS.get(col)
        if reason is None:
            cases.append(pytest.param(col, id=col))
        else:
            cases.append(
                pytest.param(
                    col,
                    id=col,
                    marks=pytest.mark.xfail(
                        reason=reason, raises=AssertionError, strict=True
                    ),
                )
            )
    return cases


@pytest.mark.parametrize("col", _parity_24h_cases())
def test_parity_24h(
    col: str,
    ochre_results_24h: dict[str, float],
    hares_results_24h: dict[str, float],
) -> None:
    o_val, h_val = _lookup(col, ochre_results_24h, hares_results_24h)

    if o_val == 0.0:
        assert abs(h_val) <= ZERO_ABS_TOL_KWH, f"{col}: OCHRE 0 kWh but HARES {h_val!r} kWh"
        return

    rel_err = abs(h_val - o_val) / abs(o_val)
    assert rel_err <= AGREEMENT_REL_TOL, (
        f"{col}: relative error {rel_err:.3e} exceeds {AGREEMENT_REL_TOL:.0e} "
        f"(OCHRE={o_val!r} kWh, HARES={h_val!r} kWh)"
    )


def test_parity_24h_records(
    ochre_results_24h: dict[str, float], hares_results_24h: dict[str, float]
) -> None:
    """The 24 h xfail reasons' measured pairs cannot go stale.

    These records bind the strict xfails' quoted values: a moved pair more
    than 2% off its record fails here, outside the marks.
    """
    for col, o_record, h_record in [
        (
            "HVAC Heating Electric Power (kW)",
            PARITY_24H_HEATING_OCHRE_KWH,
            PARITY_24H_HEATING_HARES_KWH,
        ),
        (
            "HVAC Cooling Electric Power (kW)",
            PARITY_24H_COOLING_OCHRE_KWH,
            PARITY_24H_COOLING_HARES_KWH,
        ),
        (
            "Water Heating Electric Power (kW)",
            PARITY_24H_WATER_HEATING_OCHRE_KWH,
            PARITY_24H_WATER_HEATING_HARES_KWH,
        ),
        (
            "Total Electric Power (kW)",
            PARITY_24H_TOTAL_OCHRE_KWH,
            PARITY_24H_TOTAL_HARES_KWH,
        ),
    ]:
        o_val, h_val = _lookup(col, ochre_results_24h, hares_results_24h)
        check_record(f"{col} OCHRE", o_val, o_record)
        check_record(f"{col} HARES", h_val, h_record)
