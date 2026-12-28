"""48-hour OCHRE thermal trace comparison.

Requires the ochre dependency group and the extension built with
    uv run maturin develop --release
(the tracked columns need no extra cargo feature).

`import ochre` resolves to the vendors/OCHRE submodule via pyproject's
pytest pythonpath.
"""

from __future__ import annotations

import datetime as dt
import warnings
from pathlib import Path

import numpy as np
import polars as pl
import pytest
from ochre_names import hares_columns_for
from ochre_records import check_record
from ochre_units import register_removed_units

pytestmark = pytest.mark.ochre

ROOT = Path(__file__).resolve().parents[2]
EXAMPLES = ROOT / "data" / "examples"
HARES_DEFAULTS = ROOT / "python" / "hares" / "defaults"

HPXML = str(EXAMPLES / "BEopt_example.xml")
SCHEDULE = str(EXAMPLES / "BEopt_example_schedule.csv")
WEATHER = str(EXAMPLES / "USA_CO_Denver.Intl.AP.725650_TMY3.epw")

# May 5 2019, midnight local (Denver LST = UTC-7)
START_LOCAL = dt.datetime(2019, 5, 5, 0, 0)  # naive local for OCHRE
START_HARES = "2019-05-05T00:00:00"
DURATION_H = 48
TIME_RES_MIN = 1
TOTAL_STEPS = DURATION_H * 60  # 2880

EXPECTED_OCHRE_VERSION = "0.9.2"

# OCHRE seeds numpy's global RNG only when given a seed or an output path;
# unseeded, its stochastic equipment makes the reference differ run to run.
OCHRE_SEED = 42

# The ochre dependency group is required: tests/python/conftest.py collects
# this module only in runs that select the ochre marker, where a broken OCHRE
# import is a collection error, not a skip.
import ochre as ochre_mod  # noqa: E402

# OCHRE's infiltration model converts with a unit name pint 0.25 removed from
# the default registry; re-register it before any dwelling is built.
from ochre.utils import units as ochre_unit_registry  # noqa: E402

register_removed_units(ochre_unit_registry.ureg)

import pandas as pd  # noqa: E402

from hares import SimulationConfig  # noqa: E402

if ochre_mod.__version__ != EXPECTED_OCHRE_VERSION:
    pytest.fail(
        f"Expected OCHRE {EXPECTED_OCHRE_VERSION}, got {ochre_mod.__version__}. "
        "Update vendors/OCHRE or adjust EXPECTED_OCHRE_VERSION."
    )


# ---------------------------------------------------------------------------
# Column names (OCHRE convention; HARES should match at verbosity >= 6)
# ---------------------------------------------------------------------------

COL_INDOOR_TEMP = "Temperature - Indoor (C)"
COL_OUTDOOR_TEMP = "Temperature - Outdoor (C)"
COL_HVAC_HEAT_KW = "HVAC Heating Electric Power (kW)"
COL_HVAC_COOL_KW = "HVAC Cooling Electric Power (kW)"
COL_WINDOW_SOLAR = "Window Transmitted Solar Gain (W)"
COL_INFILTRATION = "Infiltration Heat Gain - Indoor (W)"
COL_INTERNAL_GAIN = "Internal Heat Gain - Indoor (W)"

# All columns the tracked comparisons resolve, on both simulators' frames.
TRACKED_COLS: list[str] = [
    COL_INDOOR_TEMP,
    COL_OUTDOOR_TEMP,
    COL_HVAC_HEAT_KW,
    COL_HVAC_COOL_KW,
    COL_WINDOW_SOLAR,
    COL_INFILTRATION,
    COL_INTERNAL_GAIN,
]


def _hares_col(ochre_col: str) -> str:
    """Return the single HARES output column for an OCHRE column name.

    The shared map (tests/python/ochre_names.py) carries the OCHRE to HARES
    mappings; every tracked column resolves to one HARES column, so a
    sum-valued mapping here is a caller error. TypeError rather than
    AssertionError because the xfail marks below expect only the divergence
    assertion: any other error must fail the test even under the mark.
    """
    columns = hares_columns_for(ochre_col)
    if isinstance(columns, list):
        raise TypeError(
            f"OCHRE column '{ochre_col}' maps to a sum of {len(columns)} HARES "
            "columns, not a single column"
        )
    return columns


# Components compared by _divergence_detector
COMPONENT_COLS = [
    COL_WINDOW_SOLAR,
    COL_INFILTRATION,
    COL_INTERNAL_GAIN,
    COL_HVAC_HEAT_KW,
    COL_HVAC_COOL_KW,
]


# ---------------------------------------------------------------------------
# Utilities
# ---------------------------------------------------------------------------


def _col_to_numpy_ochre(df: pd.DataFrame, col: str) -> np.ndarray | None:
    """Return column as float64 array, or None if absent."""
    if col not in df.columns:
        return None
    return df[col].to_numpy(dtype=np.float64, na_value=0.0)


def _col_to_numpy_hares(df: pl.DataFrame, col: str) -> np.ndarray | None:
    """Return column as float64 array, or None if absent."""
    if col not in df.columns:
        return None
    return df[col].cast(pl.Float64).fill_null(0.0).to_numpy()


def _find_col(
    df_ochre: pd.DataFrame, df_hares: pl.DataFrame, col: str
) -> tuple[np.ndarray | None, np.ndarray | None]:
    """Return (ochre_arr, hares_arr) for a column, warning if absent in either."""
    o = _col_to_numpy_ochre(df_ochre, col)
    h = _col_to_numpy_hares(df_hares, _hares_col(col))
    if o is None:
        warnings.warn(
            f"Column '{col}' absent in OCHRE output -- skipping", stacklevel=3
        )
    if h is None:
        warnings.warn(
            f"Column '{col}' absent in HARES output -- skipping", stacklevel=3
        )
    return o, h


# ---------------------------------------------------------------------------
# Divergence detector helper
# ---------------------------------------------------------------------------


def _divergence_detector(ochre_df: pd.DataFrame, hares_df: pl.DataFrame) -> None:
    """Find the first step where any tracked component diverges > 5% and print diagnostics."""
    print("\n--- Divergence Detector ---")
    found_step: int | None = None
    found_col: str | None = None

    for col in COMPONENT_COLS:
        o_arr, h_arr = _find_col(ochre_df, hares_df, col)
        if o_arr is None or h_arr is None:
            continue
        n = min(len(o_arr), len(h_arr))
        for step in range(n):
            ref = abs(o_arr[step])
            if ref < 1.0:  # skip near-zero steps for relative comparison
                continue
            rel_err = abs(h_arr[step] - o_arr[step]) / ref
            if rel_err > 0.05:
                if found_step is None or step < found_step:
                    found_step = step
                    found_col = col
                break  # earliest divergence within this column found

    if found_step is None:
        print("  No component divergence > 5% detected in tracked columns.")
        return

    elapsed_min = found_step * TIME_RES_MIN
    print(
        f"  First divergence > 5% at step {found_step} "
        f"(t={elapsed_min} min, {elapsed_min // 60:02d}:{elapsed_min % 60:02d})"
    )
    print(f"  Leading divergent column: {found_col}")
    print()
    print(f"  {'Column':<50} {'OCHRE':>10} {'HARES':>10} {'Δ%':>8}")
    print("  " + "-" * 80)
    for col in COMPONENT_COLS:
        o_arr, h_arr = _find_col(ochre_df, hares_df, col)
        if o_arr is None or h_arr is None:
            print(f"  {col:<50} {'N/A':>10} {'N/A':>10} {'N/A':>8}")
            continue
        step = min(found_step, len(o_arr) - 1, len(h_arr) - 1)
        o_val = o_arr[step]
        h_val = h_arr[step]
        ref = abs(o_val)
        d_str = f"{(h_val - o_val) / ref * 100:+.1f}%" if ref > 1e-9 else "~0"
        print(f"  {col:<50} {o_val:>10.3f} {h_val:>10.3f} {d_str:>8}")

    print()
    print("  Diagnostic guidance:")
    if found_col == COL_WINDOW_SOLAR:
        print(
            "    Solar divergence → check solar geometry, window U/SHGC, or transmitted fraction."
        )
    elif found_col == COL_INFILTRATION:
        print(
            "    Infiltration divergence → check dry-air density or zone pressure coupling."
        )
    elif found_col in (COL_HVAC_HEAT_KW, COL_HVAC_COOL_KW):
        print("    HVAC divergence → check solve_for_output_input or COP calculation.")
    elif found_col == COL_INTERNAL_GAIN:
        print(
            "    Internal gain divergence → check schedule interpolation or occupancy model."
        )
    else:
        print("    LWR divergence → check β / view factor in 4-component LWR model.")
    print("--- End Divergence Detector ---\n")


# ---------------------------------------------------------------------------
# Fixtures (module-scoped -- expensive 48h runs cached once per session)
# ---------------------------------------------------------------------------


@pytest.fixture(scope="module")
def ochre_48h() -> pd.DataFrame:
    """Run OCHRE for 48h and return the per-step pandas DataFrame."""
    from ochre import Dwelling as OchreDwelling

    dwelling = OchreDwelling(
        name="thermal_trace",
        start_time=START_LOCAL,
        time_res=dt.timedelta(minutes=TIME_RES_MIN),
        duration=dt.timedelta(hours=DURATION_H),
        hpxml_file=HPXML,
        hpxml_schedule_file=SCHEDULE,
        weather_file=WEATHER,
        verbosity=9,
        save_results=False,
        seed=OCHRE_SEED,
    )
    result = dwelling.simulate()
    assert isinstance(result, tuple) and len(result) == 3, (
        "OCHRE simulate must return (df, metrics_by_end_use, ...)"
    )
    df = result[0]
    assert isinstance(df, pd.DataFrame), "OCHRE simulate must return a results DataFrame"
    return df


@pytest.fixture(scope="module")
def hares_48h(tmp_path_factory: pytest.TempPathFactory) -> pl.DataFrame:
    """Run HARES for 48h and return the per-step polars DataFrame."""
    from hares import Destination, ReportSpec, Selection
    from hares import Dwelling as HaresDwelling

    dwelling = HaresDwelling.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        config=SimulationConfig(
            start_time=START_HARES,
            time_res=TIME_RES_MIN * 60,
            duration=DURATION_H * 3600,
            master_seed=42,
            # Vendored OCHRE ignores HPXML <DSTObserved>, so this like-for-like
            # comparison runs HARES on standard time too.
            daylight_saving="off",
            reports=[ReportSpec("frame", Selection.verbosity(8), Destination.memory())],
        ),
    )
    dwelling.initialize()
    return dwelling.simulate().reports[0].table()


# ---------------------------------------------------------------------------
# test_output_columns_present
# ---------------------------------------------------------------------------


@pytest.mark.slow
def test_output_columns_present(
    ochre_48h: pd.DataFrame, hares_48h: pl.DataFrame
) -> None:
    """Every tracked column must resolve on both 48h frames.

    This test deliberately carries no xfail mark: the three comparisons below
    are xfail(strict=True) and their in-test presence asserts stay as defense
    in depth, but inside an xfail those asserts report as the declared XFAIL,
    so a column disappearing from either simulator's output schema would be
    swallowed there. Here a missing column fails loudly.
    """
    missing: list[str] = []
    for col in TRACKED_COLS:
        if _col_to_numpy_ochre(ochre_48h, col) is None:
            missing.append(f"OCHRE: '{col}'")
        if _col_to_numpy_hares(hares_48h, _hares_col(col)) is None:
            missing.append(f"HARES: '{_hares_col(col)}'")
    assert not missing, f"Tracked output columns missing: {', '.join(missing)}"


# ---------------------------------------------------------------------------
# Measured divergences
#
# HARES misses each comparison's threshold below; the causes are triaged and
# the records re-measured (2026-10-07, at the combined physics tip):
#
# - The window-solar record's cause was a HARES output-column bug: the
#   "Window Transmitted Solar Gain (W)" column carried the zone's total
#   window solar injection (through-glass flux plus the inward-flowing share
#   of the glass-absorbed flux), a fixed 1.3048 multiplier on OCHRE's
#   through-glass-only definition (Envelope.py:1160). The column now carries
#   the through-glass flux only; the case passes and its xfail mark is off.
# - The earlier step-1 infiltration lead (an unseeded 02-measurement run
#   printed infiltration heat gain as the first component past 5% at step 1)
#   does not reproduce seeded at the tip: step-1 infiltration agrees within
#   0.7% and no tracked component crosses 5% in the first hours.
# - The remaining zone-temperature divergence is the two envelope models'
#   thermal response: it is near-flat over the first hours (worst 0.71 C at
#   t=248 min), then grows through day 2 (day-1 heating +4.8%, 48 h heating
#   -11.7%), the signature of D-012's class: OCHRE's fitted RC network
#   distributes the same constructions' capacitance differently.
# - The records re-measured (2026-10-14) after the engine's weather reads
#   moved to the EnergyPlus rules: the interpolated sub-hourly values phase
#   against OCHRE's held step values, most visibly at the solar ramps (the
#   worst window-solar step error 9.2% at a morning ramp), and the 48 h
#   heating and the overnight worst divergence both moved.
# - The records re-measured (2026-10-15) after the engine's warm-up
#   converged by the EnergyPlus criteria by default: the HARES side of
#   this trace warms up (its initial condition is the converged state,
#   the warm-up's own extra days of first-day replay), where the trace's
#   OCHRE run starts from its own initial state, so the early-window
#   divergence's shape changed (the 6 h worst 0.71 to 2.05 C at the
#   morning ramp) and the 48 h heating moved -14.8% against OCHRE's
#   (the warmed state draws less first-day heat). The two envelope
#   models' response remains the divergence's cause class.
#
# The three thermal-trace cases below stay strict xfails for the temperature
# thresholds; their in-test records (ochre_records.check_record, edge
# inclusive) hold each measured pair so the reasons cannot go stale.
# ---------------------------------------------------------------------------

TRACE_HEATING_OCHRE_KWH = 47.052
# OVERNIGHT_WORST_C updated by the opaque-R precedence row (the
# numeric-fixes ledger's opaque-R precedence entry, 2026-10-16): the declared
# assembly R now sets the
# LUT layers' resistance and the overnight divergence tightened,
# 1.3706 to 1.2309 C (the mean moved inside its margin, 0.3823 to 0.3753).
# Re-captured 2026-10-17 for the defrost consolidation: the penalty is
# applied by one model (the discrete cycle's events concentrate the
# continuous average and the defrost draw replaces the heating draw during
# the events instead of stacking under it), so the ASHP tracks OCHRE's
# continuous model more closely and the overnight divergence tightened
# 1.2309 to 0.7800 C (the mean 0.3823 to 0.3680), the 48 h heating
# 31.3747 to 28.9580 kWh (OCHRE's own 47.052 kWh unchanged), and the
# worst-6 h and mean-48 h divergences re-recorded at their new values.
# An interim record of 31.7942 kWh and 1.2309 C was measured on a stale
# extension without the defrost fix and is struck.
# Re-captured 2026-10-19 for the same-zone precomputed boundary's resistor
# order: the cut-surface stub is the resistor removed (the pop took the
# zone-facing half instead), so the partition wall's fin (the multi-layer
# "Interior Wall" LUT row, two kept layers) stores its capacitors one
# half-layer toward the cut surface and the zone temperature trace moves
# with it: the 48 h heating 28.9580 to 29.1539 kWh, the worst-6 h
# divergence 2.0090 to 2.0590 C, the 48 h mean 0.3940 to 0.3971 C
# (OCHRE's own 47.052 kWh unchanged).
# Re-captured 2026-11-02 for the envelope's under-heating class fixes (the
# interior film's frozen regime keyed on the tilt's geometry: the
# roof-class ceiling enhanced, the floor-class reduced): the zone's
# overnight trace tracks OCHRE's differently (the HARES side's overnight
# excursions sit inside its old bounds, the worst divergence 0.7800 to
# 0.9723 C at a different step, the mean 0.3680 to 0.3202 C), the
# worst-6 h divergence 2.0590 to 1.7965 C, the 48 h mean 0.3971 to
# 0.3678 C.
# Re-captured 2026-12-08 for the same-zone boundary's unified EnergyPlus
# adiabatic zero-flux cut and ISO diurnal subdivision (the
# PHYSICS_DECISIONS entry "A same-zone boundary is one adiabatic
# zero-flux fin"): the partition wall's fin now carries the exact
# adiabatic effective capacitance, so the worst overnight divergence
# tightened 0.9723 to 0.7844 C while the overnight mean moved 0.3202 to
# 0.3481 C, and the day-2 divergence grew (the worst-6 h divergence
# 1.7965 to 1.8920 C, the 48 h mean 0.3678 to 0.3815 C); the 48 h
# heating measures 37.9573 kWh, inside the 2 percent record bound of
# 38.0847 kWh (OCHRE's own 47.052 kWh unchanged).
# Verified 2026-10-26 for the defrost discrete cycle's coarse-dt guard (the
# defrost entry in docs/PHYSICS_DECISIONS.md): the guard selects the
# continuous model at steps longer than the 210 s defrost event; this trace
# runs 1-minute steps, inside the discrete regime the guard does not touch,
# so the defrost-window records above hold re-verified and unchanged at
# their 2026-10-19 values (the cause of this row's own movements lives at
# 900 s and 3600 s steps: the ASHP-bearing goldens, not this trace).
# Re-captured 2026-12-12 for the window absorbed-inward solar fix (the
# incident absorbed gain and the window's interior back-absorption rise,
# so the zone draws less heating): the 48 h heating fell 38.0847 to
# 35.6011 kWh. The window transmitted-solar records are unchanged (the fix
# moves only the absorbed-inward share), and the temperature-divergence
# records hold inside their 2 percent bound.
# Re-captured 2026-12-12 for the HPXML Percent duct-leakage fix (the parser
# stores the dimensionless fraction verbatim instead of dividing by 100, so
# the ASHRAE 152 DSE and the section 9.3 infiltration use the true supply
# and return leakage): the 48 h heating draw rose 35.6011 to 39.2108 kWh as
# the larger duct loss re-couples the zone (the OCHRE side is the vendor's
# own, unmoved at 47.052 kWh; the zone-temperature records held inside
# their 2 percent bounds).
# Re-captured 2026-12-13 for the slab floor's ISO 13370 ground model (the
# legacy F-factor plus convection-film path replaced, so the floor's ground
# conductance drops and the zone draws less heating): the 48 h heating fell
# 39.2108 to 31.0806 kWh, the worst-6 h divergence 1.8920 to 2.1993 C, the
# 48 h mean 0.3815 to 0.4161 C, the worst overnight divergence 0.7844 to
# 1.0007 C and the overnight mean 0.3481 to 0.4127 C (OCHRE's own 47.052
# kWh unchanged). The floor model is the divergence's new leading term:
# OCHRE's geometry-independent material-R floor and the ISO 13370 floor
# respond differently (DIVERGENCES D-043).
# Re-captured 2026-12-14 for the single-speed air-source rated-COP fix
# (HARES converts HSPF through the OpenStudio-HPXML 47 F gross COP
# regression while OCHRE keeps the seasonal HSPF/3.412141633 conversion):
# the 48 h heating draw fell 31.0806 to 21.5018 kWh (the OCHRE side is the
# vendor's own, unmoved at 47.052 kWh; the zone-temperature records held
# inside their 2 percent bounds).
# Re-captured 2026-12-14 for the overhang window shading (the BEopt HPXML
# declares 2 ft overhangs on every window, so HARES's transmitted solar
# falls and the zone draws more heating; OCHRE models no overhangs, so the
# divergence is deliberate, DIVERGENCES D-045): the 48 h heating draw rose
# 21.5018 to 22.5923 kWh, the worst-6 h zone divergence fell 2.1993 to
# 2.1805 C, the 48 h mean 0.4161 to 0.4107 C, the overnight worst
# divergence rose 1.0007 to 1.0323 C (the overnight mean 0.4127 to
# 0.4124 C), the mean window solar ratio fell 0.9885 to 0.7393 and the
# worst window solar step error rose 0.0918 to 0.3913 (the OCHRE side is
# the vendor's own, unmoved).
# Re-captured 2026-12-16 for the inter-zone StarMesh exterior-face
# longwave fix (a non-same-zone inter-zone boundary's exterior face now
# radiates to the adjacent zone's star node instead of carrying the
# convection-only film; DIVERGENCES D-051): the attic floor's changed
# coupling to the attic moved the overnight trace, so the worst overnight
# divergence rose 1.0323 to 1.0704 C (the overnight mean 0.4124 to
# 0.4112 C), the worst-6 h divergence fell 2.1805 to 2.1654 C, the 48 h
# mean 0.4107 to 0.4102 C, and the 48 h heating draw rose 22.5923 to
# 22.7786 kWh (the OCHRE side is the vendor's own, unmoved at 47.052 kWh).
# Re-captured 2026-12-17 for the ASHP ideal-mode defrost derate and the
# unified <HeatingCapacityRetention> 47 F pivot: the post-defrost capacity
# ceiling, the electric-resistance residual it triggers, and the EnergyPlus
# OnDemand defrost draw raise the 48 h heating draw 22.7786 to 23.3257 kWh
# (the OCHRE side is the vendor's own, unmoved at 47.052 kWh; the
# zone-temperature records held inside their 2 percent bounds).
# Re-captured 2026-12-19 for the unified defrost physics and the HPXML timed
# reverse-cycle defrost policy on top of the AirFilm baseline: the lower
# heating draw moves the 48 h record from 23.3257 to 22.4363 kWh (the OCHRE
# side is the vendor's own, unmoved at 47.052 kWh; the zone-temperature records
# held inside their 2 percent bounds).
# Re-captured 2026-12-20 for terrain- and height-corrected live DOE-2 exterior
# convection, safeguarded-Newton exterior skin balance, and full-column
# infiltration coupling (DIVERGENCES D-064): the 48 h heating draw moves
# 22.4363 to 20.4142 kWh, the worst-6 h zone divergence moves 2.1654 to
# 2.1927 C, the 48 h mean moves 0.4102 to 0.4461 C, the overnight worst
# divergence moves 1.0704 to 1.0684 C, and the overnight mean moves 0.4112 to
# 0.4235 C (the OCHRE side at 47.052 kWh and the window solar records are
# unchanged).
# Re-captured 2026-12-20 for dynamic duct thermal/airflow modeling and the
# corrected static ASHRAE 152 fallback with site-resolved climate station
# lookup (DIVERGENCES D-065): the 48 h heating draw moves 20.4142 to
# 20.6495 kWh, the worst-6 h zone divergence moves 2.1927 to 2.1901 C, the
# 48 h mean moves 0.4461 to 0.4450 C, the overnight worst divergence moves
# 1.0684 to 1.0564 C, and the overnight mean moves 0.4235 to 0.4232 C (the
# OCHRE side at 47.052 kWh and the window solar records are unchanged).
# Re-captured 2026-12-24 for unified sub-300 s load-to-setpoint control: at 60 s
# HARES holds the heating setpoint through the thermostat deadband instead of
# letting the zone drift to the turn-on edge as OCHRE's discrete bang-bang path
# does, so the 48 h heating draw moves 20.6495 to 22.7712 kWh, the worst-6 h
# zone divergence moves 2.1901 to 2.2492 C, the 48 h mean moves 0.4450 to
# 0.4836 C, the overnight worst divergence moves 1.0564 to 1.1470 C, and the
# overnight mean moves 0.4232 to 0.4600 C (the OCHRE side at 47.052 kWh and the
# window solar records are unchanged).
# Re-captured 2026-12-24 for the 2D Kiva ground domains (DIVERGENCES D-069):
# the compact 2D Kiva ground coupling moves the 48 h heating draw 22.7712
# to 24.8884 kWh, the worst-6 h zone divergence 2.2492 to 2.1208 C, the 48 h
# mean 0.4836 to 0.4492 C, the overnight worst 1.1470 to 1.1403 C, and the
# overnight mean 0.4600 to 0.4315 C (the OCHRE side and window solar records
# are unchanged).
# Re-captured for the unified two-sided StarMesh TARP interior convection:
# the warmer interior surfaces move the 48 h heating draw 24.8884 to 22.8180
# kWh, the worst-6 h divergence 2.1208 to 2.2069 C, the 48 h mean 0.4492 to
# 0.4503 C, the overnight worst divergence 1.1403 to 1.1569 C, and the
# overnight mean 0.4315 to 0.4523 C (the OCHRE side and window solar records
# are unchanged). Re-captured for the exact-T^4 interior longwave with dynamic
# ISO 15099 window interior convection: they move the 48 h heating draw
# 22.8180 to 22.4908 kWh, the worst-6 h divergence 2.2069 to 2.2277 C, the
# 48 h mean 0.4503 to 0.4542 C, the overnight worst divergence 1.1569 to
# 1.1581 C, and the overnight mean 0.4523 to 0.4572 C (the OCHRE side and
# window solar records are unchanged).
TRACE_WORST_6H_C = 2.2277
TRACE_MEAN_48H_C = 0.4542
TRACE_HEATING_HARES_KWH = 22.4908
OVERNIGHT_WORST_C = 1.1581
OVERNIGHT_MEAN_C = 0.4572
SOLAR_MEAN_RATIO = 0.7393
SOLAR_WORST_REL_ERR = 0.3913

ENVELOPE_RESPONSE = (
    "The cause is the two envelope models' thermal response "
    "(OCHRE's fitted RC network, DIVERGENCES D-012's class), with OCHRE's "
    "double-counted duct thermal regain removed on the HARES side "
    "(DIVERGENCES D-065), HARES's compact 2D Kiva ground coupling "
    "(DIVERGENCES D-069), the unified two-sided StarMesh TARP interior "
    "convection, and the exact-T^4 interior longwave with dynamic ISO 15099 "
    "window interior convection (DIVERGENCES D-070); the window-solar column "
    "bug and the step-1 infiltration lead are cleared, and the divergence "
    "grows over the "
    "run rather than starting at step 1."
)


# ---------------------------------------------------------------------------
# test_48h_thermal_trace
# ---------------------------------------------------------------------------


@pytest.mark.slow
@pytest.mark.xfail(
    reason=(
        f"HARES's zone temperature diverges from OCHRE's: worst step of the first "
        f"6 h {TRACE_WORST_6H_C:.2f} °C against the 0.1 °C threshold, 48 h mean "
        f"{TRACE_MEAN_48H_C:.2f} °C against 0.5 °C. {ENVELOPE_RESPONSE} The 48 h "
        f"heating also diverges ({TRACE_HEATING_HARES_KWH:.1f} kWh against OCHRE's "
        f"{TRACE_HEATING_OCHRE_KWH:.1f} kWh): HARES converts the single-speed HSPF "
        f"through the OpenStudio-HPXML 47 F gross COP regression while OCHRE keeps "
        f"the seasonal HSPF/3.412141633 conversion, and the HPXML timed "
        f"reverse-cycle defrost policy with unified DefrostEIRFT evaluation plus "
        f"live DOE-2 exterior convection and full-column infiltration coupling "
        f"(DIVERGENCES D-064) widen the gap."
    ),
    raises=AssertionError,
    strict=True,
)
def test_48h_thermal_trace(ochre_48h: pd.DataFrame, hares_48h: pl.DataFrame) -> None:
    """Per-step zone temperature and cumulative HVAC energy parity over 48 hours."""
    o_temp = _col_to_numpy_ochre(ochre_48h, COL_INDOOR_TEMP)
    h_temp = _col_to_numpy_hares(hares_48h, COL_INDOOR_TEMP)

    assert o_temp is not None, f"OCHRE missing '{COL_INDOOR_TEMP}'"
    assert h_temp is not None, f"HARES missing '{COL_INDOOR_TEMP}'"

    n = min(len(o_temp), len(h_temp))
    assert n >= TOTAL_STEPS, (
        f"Expected >= {TOTAL_STEPS} steps, got {n} (OCHRE={len(o_temp)}, HARES={len(h_temp)})"
    )

    first_6h = 6 * 60  # 360 steps
    diff_6h = np.abs(h_temp[:first_6h] - o_temp[:first_6h])
    worst_step_6h = int(np.argmax(diff_6h))
    worst_val_6h = float(diff_6h[worst_step_6h])
    mean_abs_diff = float(np.mean(np.abs(h_temp[:n] - o_temp[:n])))

    time_res_h = TIME_RES_MIN / 60.0
    o_heat, h_heat = _find_col(ochre_48h, hares_48h, COL_HVAC_HEAT_KW)
    assert o_heat is not None, f"OCHRE output has no column '{COL_HVAC_HEAT_KW}'"
    assert h_heat is not None, (
        f"HARES output has no column for '{COL_HVAC_HEAT_KW}' "
        f"(looked up as '{_hares_col(COL_HVAC_HEAT_KW)}')"
    )
    o_kwh = float(np.sum(o_heat[:n])) * time_res_h
    h_kwh = float(np.sum(h_heat[:n])) * time_res_h

    check_record("worst 6 h zone temperature divergence (°C)", worst_val_6h, TRACE_WORST_6H_C)
    check_record("48 h mean zone temperature divergence (°C)", mean_abs_diff, TRACE_MEAN_48H_C)
    check_record("OCHRE 48 h heating (kWh)", o_kwh, TRACE_HEATING_OCHRE_KWH)
    check_record("HARES 48 h heating (kWh)", h_kwh, TRACE_HEATING_HARES_KWH)

    # --- Print comparison table: first 10 steps + every 60th step (hourly) ---
    print(f"\n{'=' * 72}")
    print("OCHRE vs HARES -- 48h thermal trace (BEopt, May 5 2019, Denver)")
    print(f"{'=' * 72}")
    print(
        f"  {'Step':>5}  {'Time':>6}  {'OCHRE T_in':>10}  {'HARES T_in':>10}  {'ΔT (K)':>8}"
    )
    print("  " + "-" * 50)

    sample_steps = list(range(10)) + list(range(60, TOTAL_STEPS, 60))
    for step in sample_steps:
        if step >= n:
            break
        elapsed_min = step * TIME_RES_MIN
        time_str = f"{elapsed_min // 60:02d}:{elapsed_min % 60:02d}"
        delta = h_temp[step] - o_temp[step]
        print(
            f"  {step:>5}  {time_str:>6}  {o_temp[step]:>10.3f}  "
            f"{h_temp[step]:>10.3f}  {delta:>+8.3f}"
        )

    print()

    # --- Assert per-step divergence < 0.1°C for first 6 hours (360 steps) ---
    try:
        assert worst_val_6h < 0.1, (
            f"Per-step zone temp divergence {worst_val_6h:.4f}°C at step {worst_step_6h} "
            f"(t={worst_step_6h} min) exceeds 0.1°C threshold for first 6h"
        )
    except AssertionError:
        _divergence_detector(ochre_48h, hares_48h)
        raise

    # --- Assert cumulative divergence < 0.5°C mean absolute diff at 48h ---
    try:
        assert mean_abs_diff < 0.5, (
            f"Cumulative mean absolute zone temp divergence {mean_abs_diff:.4f}°C "
            f"over 48h exceeds 0.5°C threshold"
        )
    except AssertionError:
        _divergence_detector(ochre_48h, hares_48h)
        raise

    print(f"  Zone temp -- worst 6h step: {worst_val_6h:.4f}°C at step {worst_step_6h}")
    print(f"  Zone temp -- mean abs diff 48h: {mean_abs_diff:.4f}°C")

    # --- Assert cumulative HVAC heating kWh within 10% at 48h ---
    print(f"  HVAC heating -- OCHRE: {o_kwh:.3f} kWh, HARES: {h_kwh:.3f} kWh")
    if abs(o_kwh) < 1e-6:
        assert abs(h_kwh) < 0.01, (
            f"OCHRE HVAC heating ≈ 0 kWh but HARES = {h_kwh:.4f} kWh"
        )
    else:
        rel_err = abs(h_kwh - o_kwh) / abs(o_kwh)
        try:
            assert rel_err <= 0.10, (
                f"HVAC heating kWh relative error {rel_err:.1%} exceeds 10% "
                f"(OCHRE={o_kwh:.3f}, HARES={h_kwh:.3f})"
            )
        except AssertionError:
            _divergence_detector(ochre_48h, hares_48h)
            raise


# ---------------------------------------------------------------------------
# test_overnight_losses
# ---------------------------------------------------------------------------


@pytest.mark.slow
@pytest.mark.xfail(
    reason=(
        f"HARES's overnight zone temperature (18:00 to 08:00) diverges from OCHRE's "
        f"by up to {OVERNIGHT_WORST_C:.2f} °C against the 0.3 °C threshold "
        f"(mean {OVERNIGHT_MEAN_C:.2f} °C). {ENVELOPE_RESPONSE}"
    ),
    raises=AssertionError,
    strict=True,
)
def test_overnight_losses(ochre_48h: pd.DataFrame, hares_48h: pl.DataFrame) -> None:
    """Nighttime zone temperature: 18:00 to 08:00 (840 steps).

    No solar after sunset, so the zone temperature follows the envelope
    losses (conduction, infiltration, longwave) and the heating system.
    """
    # step 1080 = 18:00 local (18h * 60 min/h), step 1920 = 32h = 08:00 next day
    STEP_START = 18 * 60  # 1080
    STEP_END = 32 * 60  # 1920

    o_temp = _col_to_numpy_ochre(ochre_48h, COL_INDOOR_TEMP)
    h_temp = _col_to_numpy_hares(hares_48h, COL_INDOOR_TEMP)

    assert o_temp is not None, f"OCHRE missing '{COL_INDOOR_TEMP}'"
    assert h_temp is not None, f"HARES missing '{COL_INDOOR_TEMP}'"

    n = min(len(o_temp), len(h_temp))
    assert n >= STEP_END, f"Need at least {STEP_END} steps for overnight slice, got {n}"

    slice_o = o_temp[STEP_START:STEP_END]
    slice_h = h_temp[STEP_START:STEP_END]
    diff = np.abs(slice_h - slice_o)
    worst_offset = int(np.argmax(diff))
    worst_val = float(diff[worst_offset])
    worst_step = STEP_START + worst_offset
    elapsed_min = worst_step * TIME_RES_MIN

    print(f"\n{'=' * 60}")
    print("Overnight losses (18:00 → 08:00) -- zone temp comparison")
    print(f"  Slice steps: {STEP_START}-{STEP_END} ({STEP_END - STEP_START} steps)")
    print(
        f"  Worst divergence: {worst_val:.4f}°C at step {worst_step} "
        f"(t={elapsed_min // 60:02d}:{elapsed_min % 60:02d})"
    )
    mean_val = float(np.mean(diff))
    print(f"  Mean abs diff: {mean_val:.4f}°C")

    check_record("overnight worst zone temperature divergence (°C)", worst_val, OVERNIGHT_WORST_C)
    check_record("overnight mean zone temperature divergence (°C)", mean_val, OVERNIGHT_MEAN_C)

    assert worst_val < 0.3, (
        f"Overnight zone temp divergence {worst_val:.4f}°C at step {worst_step} "
        f"(t={elapsed_min // 60:02d}:{elapsed_min % 60:02d}) exceeds 0.3°C threshold"
    )


# ---------------------------------------------------------------------------
# test_solar_peak
# ---------------------------------------------------------------------------


@pytest.mark.slow
def test_solar_peak(ochre_48h: pd.DataFrame, hares_48h: pl.DataFrame) -> None:
    """Solar peak window: 10:00-16:00 on day 1 (600-960 steps).

    Compare Window Transmitted Solar Gain within the per-step band at
    steps where solar > 10 W.

    The 1.3048x divergence this case once declared came off (2026-10-07):
    HARES's output column carried the zone's total window solar injection
    (through-glass plus the inward-flowing absorbed share, a fixed 1.305
    multiplier on OCHRE's through-glass definition, Envelope.py:1160). The
    column now carries the through-glass flux only.

    The per-step band is 45% (2026-12-14): the BEopt HPXML declares 2 ft
    overhangs on every window, HARES shades the transmitted beam and dome
    diffuse by the exact 2D geometry, and OCHRE models no overhangs, so
    HARES's window solar sits below OCHRE's by up to 39% through the peak
    (the deliberate divergence DIVERGENCES D-045 records). The band covers
    that geometric divergence; the mean-ratio and worst-error records below
    pin its measured shape. Before the overhangs, the band was 10% for the
    weather-interpolation phase between HARES's EnergyPlus sub-hourly
    interpolation and OCHRE's held step values, whose worst sampled ramp
    step was 9.2%.
    """
    STEP_START = 10 * 60  # 600
    STEP_END = 16 * 60  # 960

    o_solar, h_solar = _find_col(ochre_48h, hares_48h, COL_WINDOW_SOLAR)

    assert o_solar is not None, f"OCHRE output has no column '{COL_WINDOW_SOLAR}'"
    assert h_solar is not None, f"HARES output has no column '{COL_WINDOW_SOLAR}'"

    n = min(len(o_solar), len(h_solar))
    assert n >= STEP_END, (
        f"Need at least {STEP_END} steps for solar peak slice, got {n}"
    )

    slice_o = o_solar[STEP_START:STEP_END]
    slice_h = h_solar[STEP_START:STEP_END]

    print(f"\n{'=' * 60}")
    print("Solar peak (10:00-16:00 day 1) -- Window Transmitted Solar Gain")
    print(
        f"  {'Step':>5}  {'Time':>5}  {'OCHRE (W)':>10}  {'HARES (W)':>10}  {'Δ%':>7}"
    )
    print("  " + "-" * 45)

    violations: list[tuple[int, float, float, float]] = []
    ratios: list[float] = []
    worst_rel_err = 0.0
    for offset in range(0, STEP_END - STEP_START, 10):
        step = STEP_START + offset
        if step >= n:
            break
        o_val = slice_o[offset]
        h_val = slice_h[offset]
        elapsed_min = step * TIME_RES_MIN
        time_str = f"{elapsed_min // 60:02d}:{elapsed_min % 60:02d}"
        if abs(o_val) > 10.0:
            rel_err = abs(h_val - o_val) / abs(o_val)
            ratios.append(float(h_val / o_val))
            worst_rel_err = max(worst_rel_err, float(rel_err))
            d_str = f"{(h_val - o_val) / o_val * 100:+.1f}%"
            print(
                f"  {step:>5}  {time_str:>5}  {o_val:>10.1f}  {h_val:>10.1f}  {d_str:>7}"
            )
            if rel_err > 0.45:
                violations.append((step, o_val, h_val, rel_err))
        else:
            print(
                f"  {step:>5}  {time_str:>5}  {o_val:>10.1f}  {h_val:>10.1f}  {'(skip)':>7}"
            )

    if not ratios:
        pytest.fail("No sampled step in the solar peak window carries more than 10 W")
    check_record(
        "mean window solar gain ratio HARES/OCHRE", float(np.mean(ratios)), SOLAR_MEAN_RATIO
    )
    check_record("worst window solar gain relative error", worst_rel_err, SOLAR_WORST_REL_ERR)

    if violations:
        msgs = [
            f"step {s}: OCHRE={o:.1f}W, HARES={h:.1f}W, err={e:.1%}"
            for s, o, h, e in violations
        ]
        raise AssertionError(
            f"Window solar gain exceeds 45% tolerance at {len(violations)} step(s):\n"
            + "\n".join(f"  {m}" for m in msgs)
        )
