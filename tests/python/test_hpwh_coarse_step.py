"""The full-year multi-resolution heat pump water heater reproducer.

An assembled dwelling built from the committed CZ4A parity fixture runs its
own 2023-01-01 start for a full year at 300 s, 900 s, and 3600 s. A 3600 s
step partitions internally into 300 s substeps, so the 3600 s run must
deliver the same heat pump energy as the 300 s reference without latching the
resistance backup element outside the Jan 28 event the 300 s reference itself
enters. Backup dispatch and peak power are checked hour for hour against the
300 s reference through the production FFI entry point across both the 30-day
window and the full year, and the heat pump totals exclude the Jan 28 backup
hours to isolate the sub-stepping contract.
"""

from __future__ import annotations

from pathlib import Path

import polars as pl
import pytest
from conftest import as_float

ROOT = Path(__file__).resolve().parents[2]
FIXTURE = ROOT / "tests/fixtures/parity/cz4a_ashp_hpwh"
WEATHER = str(ROOT / "data/examples/USA_CO_Denver.epw")
DEFAULTS = str(ROOT / "python" / "hares" / "defaults")

HPWH_POWER_KW = "Heat Pump Water Heater Electric Power (kW)"
HPWH_MODE = "Heat Pump Water Heater Mode (-)"

# The operating-mode labels that mean the resistance backup element delivered
# heat this step. The codes are read from the run's catalogue, so they follow
# the declared mode table rather than a hardcoded ordinal.
BACKUP_MODE_LABELS = ("HeatingER", "HeatingHPAndER", "BackupElement")
HEAT_PUMP_MODE_LABELS = ("HeatingHPAndER", "HeatPumpWH")

# The fixture's own start (tests/fixtures/parity/cz4a_ashp_hpwh/config.toml).
START_TIME = "2023-01-01T00:00:00-07:00"
YEAR_DAYS = 365
YEAR_HOURS = YEAR_DAYS * 24
WINDOW_DAYS = 30
WINDOW_HOURS = WINDOW_DAYS * 24
DURATION_S = YEAR_DAYS * 86400

TIME_RES_S = (300, 900, 3600)

# The coarse runs must reproduce the fine total within this band.
AGREEMENT_TOLERANCE = 0.02
# The hourly heat pump power a full-hour 4.5 kW backup latch would show.
BACKUP_LATCH_KW = 1.5
# A run may cross the backup-enable threshold once, on the Jan 28
# envelope-phase boundary where the coupled indoor air differs across timestep
# resolutions. Bound the residual to that single crossing across the year.
MAX_ANNUAL_BACKUP_H = 2.0


def _run_hourly(time_res_s: int) -> pl.DataFrame:
    """Run the fixture for the full year at ``time_res_s`` and aggregate the
    heat pump water heater to hourly electric energy, backup hours, compressor
    hours, and peak power."""
    from hares import Destination, Dwelling, ReportSpec, Selection, SimulationConfig

    dwelling = Dwelling.from_hpxml(
        str(FIXTURE / "building.xml"),
        str(FIXTURE / "schedule.csv"),
        WEATHER,
        defaults=DEFAULTS,
        bldg_id=1,
        config=SimulationConfig(
            start_time=START_TIME,
            duration=DURATION_S,
            time_res=time_res_s,
            master_seed=0,
            reports=[ReportSpec("frame", Selection.verbosity(3), Destination.memory())],
        ),
    )
    dwelling.initialize()
    result = dwelling.simulate()

    mode_labels = result.catalogue[HPWH_MODE].labels
    assert mode_labels is not None, f"{HPWH_MODE} declares its mode labels"
    backup_codes = [float(mode_labels.index(label)) for label in BACKUP_MODE_LABELS]
    heat_pump_codes = [float(mode_labels.index(label)) for label in HEAT_PUMP_MODE_LABELS]

    step_hours = time_res_s / 3600.0
    return (
        result.reports[0]
        .table()
        .with_columns(
            (pl.col(HPWH_POWER_KW) * step_hours).alias("electric_kwh"),
            pl.col(HPWH_MODE)
            .is_in(backup_codes)
            .cast(pl.Float64)
            .mul(step_hours)
            .alias("backup_h"),
            (
                pl.col(HPWH_POWER_KW)
                * pl.col(HPWH_MODE).is_in(backup_codes).cast(pl.Float64)
                * step_hours
            ).alias("backup_kwh"),
            pl.col(HPWH_MODE)
            .is_in(heat_pump_codes)
            .cast(pl.Float64)
            .mul(step_hours)
            .alias("heat_pump_h"),
            pl.col("Time").dt.truncate("1h").alias("hour"),
        )
        .group_by("hour")
        .agg(
            pl.col("electric_kwh").sum().alias("electric_kwh"),
            pl.col("backup_h").sum().alias("backup_h"),
            pl.col("backup_kwh").sum().alias("backup_kwh"),
            pl.col("heat_pump_h").sum().alias("heat_pump_h"),
            pl.col(HPWH_POWER_KW).max().alias("peak_kw"),
        )
        .sort("hour")
    )


@pytest.fixture(scope="module")
def annual_hourly() -> dict[int, pl.DataFrame]:
    """The full-year hourly heat pump water heater series per resolution.

    One read-only module-scoped simulation per resolution; the 30-day window
    is sliced from the same frame, so the coarse comparisons cost no extra
    simulation."""
    return {time_res_s: _run_hourly(time_res_s) for time_res_s in TIME_RES_S}


def _without_backup_hours(
    reference: pl.DataFrame, candidate: pl.DataFrame
) -> tuple[pl.DataFrame, pl.DataFrame]:
    """Both frames with every hour either resolution dispatched backup removed.

    The coupled-envelope Jan 28 crossing can land on one resolution and not
    another; comparing heat-pump energy across hours where only one side used
    the resistance element attributes that backup heating to a sub-stepping
    difference. Removing the union of backup hours keeps the comparison on the
    heat-pump-only contract.
    """
    backup_hours = (
        reference.select("hour", pl.col("backup_h").alias("reference_h"))
        .join(
            candidate.select("hour", pl.col("backup_h").alias("candidate_h")),
            on="hour",
            how="inner",
        )
        .filter((pl.col("reference_h") > 0.0) | (pl.col("candidate_h") > 0.0))["hour"]
        .to_list()
    )
    return (
        reference.filter(~pl.col("hour").is_in(backup_hours)),
        candidate.filter(~pl.col("hour").is_in(backup_hours)),
    )


def _window(hourly: pl.DataFrame) -> pl.DataFrame:
    """The first 30 days of an annual hourly frame."""
    return hourly.head(WINDOW_HOURS)


def _total_kwh(hourly: pl.DataFrame) -> float:
    return as_float(hourly["electric_kwh"].sum(), "HPWH electricity")


def _heat_pump_kwh(hourly: pl.DataFrame) -> float:
    """The heat pump water heater's electricity with the resistance-backup
    hours removed. All three resolutions (300 s, 900 s, and 3600 s) cross the
    Jan 28 threshold together; removing those backup hours isolates the
    heat-pump sub-stepping contract."""
    return as_float(
        (hourly["electric_kwh"] - hourly["backup_kwh"]).sum(),
        "HPWH heat pump electricity",
    )


def _reference_backup_free_hours(
    reference: pl.DataFrame, candidate: pl.DataFrame
) -> pl.DataFrame:
    """The candidate rows for hours where the 300 s reference reports no backup."""
    joined = reference.select("hour", pl.col("backup_h").alias("reference_h")).join(
        candidate,
        on="hour",
        how="inner",
    )
    assert joined.height == reference.height, "the candidate must cover every reference hour"
    return joined.filter(pl.col("reference_h") == 0.0)


def _relative_gap(reference_total: float, candidate_total: float) -> float:
    return abs(candidate_total - reference_total) / reference_total


def _backup_hours_the_reference_leaves_off(
    reference: pl.DataFrame, candidate: pl.DataFrame
) -> pl.DataFrame:
    """The candidate hours that report backup where the reference reports none."""
    joined = reference.select("hour", pl.col("backup_h").alias("reference_h")).join(
        candidate.select("hour", pl.col("backup_h").alias("candidate_h")),
        on="hour",
        how="inner",
    )
    assert joined.height == reference.height, "the candidate must cover every reference hour"
    return joined.filter(
        (pl.col("reference_h") == 0.0) & (pl.col("candidate_h") > 0.0)
    )


def test_reference_year_runs_the_compressor_with_bounded_january_backup(
    annual_hourly: dict[int, pl.DataFrame],
) -> None:
    """The 300 s reference must carry heat pump water heater load and run the
    compressor over the year and the 30-day window. Its resistance backup is
    bounded to the known Jan 28 coupled-envelope crossing, so the coarse
    comparisons below are not vacuous."""
    reference = annual_hourly[300]
    assert reference.height == YEAR_HOURS, "one row per hour of the year"
    assert _total_kwh(reference) > 0.0, "the reference must draw HPWH electricity"
    assert as_float(reference["heat_pump_h"].sum(), "reference compressor hours") > 0.0, (
        "the reference must run the compressor, not merely draw standby power"
    )
    backup_h = as_float(reference["backup_h"].sum(), "reference annual backup")
    assert backup_h <= MAX_ANNUAL_BACKUP_H, (
        f"the reference annual backup {backup_h:.2f} h must stay within the "
        f"{MAX_ANNUAL_BACKUP_H:.2f} h Jan 28 crossing bound"
    )
    if backup_h > 0.0:
        backup_days = (
            reference.filter(pl.col("backup_h") > 0.0)["hour"]
            .dt.strftime("%Y-%m-%d")
            .unique()
            .to_list()
        )
        assert backup_days == ["2023-01-28"], (
            "the reference's residual backup is the Jan 28 coupled-envelope "
            f"crossing, not backup on other days: {backup_days}"
        )

    window = _window(reference)
    assert window.height == WINDOW_HOURS, "one row per hour of the 30-day window"
    assert _total_kwh(window) > 0.0, "the reference window must draw HPWH electricity"
    assert as_float(window["heat_pump_h"].sum(), "window compressor hours") > 0.0, (
        "the reference window must run the compressor"
    )
    window_backup_h = as_float(window["backup_h"].sum(), "reference window backup")
    assert window_backup_h <= MAX_ANNUAL_BACKUP_H, (
        f"the reference window's Jan 28 backup {window_backup_h:.2f} h must stay "
        f"within the {MAX_ANNUAL_BACKUP_H:.2f} h crossing bound"
    )


def test_thirty_day_3600_seconds_heat_pump_total_agrees_with_the_reference(
    annual_hourly: dict[int, pl.DataFrame],
) -> None:
    """The 30-day 3600 s heat pump total stays within 2% of the 300 s
    reference: the sub-stepped coarse run delivers the same heat pump energy
    as the fine run over the hours where neither resolution used backup."""
    reference, candidate = _without_backup_hours(
        _window(annual_hourly[300]), _window(annual_hourly[3600])
    )
    reference_total = _heat_pump_kwh(reference)
    total = _heat_pump_kwh(candidate)
    relative = _relative_gap(reference_total, total)
    assert relative <= AGREEMENT_TOLERANCE, (
        f"3600 s window heat pump electricity {total:.4f} kWh must stay within 2% of "
        f"the 300 s reference {reference_total:.4f} kWh, got {relative * 100:.2f}%"
    )


def test_thirty_day_3600_seconds_adds_no_backup_hours(
    annual_hourly: dict[int, pl.DataFrame],
) -> None:
    """For every window hour the 300 s reference reports no backup element
    heat, the 3600 s run reports none either: no phantom backup dispatch."""
    violations = _backup_hours_the_reference_leaves_off(
        _window(annual_hourly[300]), _window(annual_hourly[3600])
    )
    assert violations.height == 0, (
        f"3600 s dispatched the backup element in {violations.height} window "
        "hour(s) the 300 s reference left backup free"
    )


def test_thirty_day_3600_seconds_peak_stays_below_the_backup_latch(
    annual_hourly: dict[int, pl.DataFrame],
) -> None:
    """Outside the Jan 28 hours where the 300 s reference itself enters backup,
    no 30-day window hour latches a 4.5 kW backup element: the 3600 s hourly
    heat pump power stays below the 1.5 kW latch signature."""
    backup_free = _reference_backup_free_hours(
        _window(annual_hourly[300]), _window(annual_hourly[3600])
    )
    peak = as_float(backup_free["peak_kw"].max(), "3600 s backup-free window peak")
    assert peak < BACKUP_LATCH_KW, (
        f"3600 s backup-free window hourly peak HPWH power {peak:.4f} kW must stay below "
        f"{BACKUP_LATCH_KW} kW, the full-hour backup latch signature"
    )


def test_annual_heat_pump_totals_agree_across_resolutions(
    annual_hourly: dict[int, pl.DataFrame],
) -> None:
    """The 900 s and 3600 s annual heat pump totals stay within 2% of the
    300 s reference: the residual coupling difference does not grow with the
    year."""
    reference_total = _heat_pump_kwh(annual_hourly[300])
    for time_res_s in (900, 3600):
        candidate = annual_hourly[time_res_s]
        assert candidate.height == YEAR_HOURS, (
            f"{time_res_s} s must report every one of the {YEAR_HOURS} annual hours"
        )
        total = _heat_pump_kwh(candidate)
        relative = _relative_gap(reference_total, total)
        assert relative <= AGREEMENT_TOLERANCE, (
            f"{time_res_s} s annual heat pump electricity {total:.4f} kWh must stay "
            f"within 2% of the 300 s reference {reference_total:.4f} kWh, got "
            f"{relative * 100:.2f}%"
        )


def test_annual_3600_seconds_stays_backup_free_with_bounded_peak(
    annual_hourly: dict[int, pl.DataFrame],
) -> None:
    """Across all 8,760 hours, the 3600 s run dispatches no backup in any hour
    the 300 s reference leaves backup-free, keeps backup strictly on the Jan 28
    event, keeps total annual electricity (including backup) within 2% of the
    300 s reference, and stays below the 1.5 kW latch signature on every
    backup-free hour."""
    reference = annual_hourly[300]
    candidate = annual_hourly[3600]
    violations = _backup_hours_the_reference_leaves_off(reference, candidate)
    assert violations.height == 0, (
        f"3600 s dispatched the backup element in {violations.height} annual "
        "hour(s) the 300 s reference left backup free"
    )
    backup_days = (
        candidate.filter(pl.col("backup_h") > 0.0)["hour"]
        .dt.strftime("%Y-%m-%d")
        .unique()
        .to_list()
    )
    assert backup_days in ([], ["2023-01-28"]), (
        "3600 s backup must stay confined to the Jan 28 event shared with the "
        f"300 s reference, not backup on other days: {backup_days}"
    )
    total_gap = _relative_gap(_total_kwh(reference), _total_kwh(candidate))
    assert total_gap <= AGREEMENT_TOLERANCE, (
        f"3600 s total annual HPWH electricity {_total_kwh(candidate):.4f} kWh "
        f"must stay within 2% of 300 s reference {_total_kwh(reference):.4f} kWh, "
        f"got {total_gap * 100:.2f}%"
    )
    backup_free = _reference_backup_free_hours(reference, candidate)
    peak = as_float(backup_free["peak_kw"].max(), "3600 s backup-free annual peak")
    assert peak < BACKUP_LATCH_KW, (
        f"3600 s backup-free annual hourly peak HPWH power {peak:.4f} kW must stay below "
        f"{BACKUP_LATCH_KW} kW, the full-hour backup latch signature"
    )


def test_annual_900_seconds_has_no_systemic_backup_latching(
    annual_hourly: dict[int, pl.DataFrame],
) -> None:
    """The 900 s run's residual is confined to the single Jan 28 envelope
    boundary crossing: total annual backup stays within the 2.0 h bound rather
    than latching the backup element systemically."""
    candidate = annual_hourly[900]
    assert candidate.height == YEAR_HOURS, "the 900 s run must cover the full year"
    backup_h = as_float(candidate["backup_h"].sum(), "900 s annual backup")
    assert backup_h <= MAX_ANNUAL_BACKUP_H, (
        f"900 s annual backup {backup_h:.2f} h must stay within "
        f"{MAX_ANNUAL_BACKUP_H:.2f} h across {YEAR_HOURS} hours"
    )
    if backup_h > 0.0:
        backup_days = (
            candidate.filter(pl.col("backup_h") > 0.0)["hour"]
            .dt.strftime("%Y-%m-%d")
            .unique()
            .to_list()
        )
        assert backup_days == ["2023-01-28"], (
            "the accepted residual is the Jan 28 boundary crossing, not backup on other days: "
            f"{backup_days}"
        )
