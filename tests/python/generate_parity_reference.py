"""Regenerate OCHRE reference parquet files for the HARES parity test corpus.

For each complete parity fixture (building.xml + schedule.csv + config.toml), runs
OCHRE with the fixture simulation parameters and the fixture's weather source (the
canonical data/examples/USA_CO_Denver.epw unless the fixture carries its own
weather.epw override), and writes the output DataFrame to reference_output.parquet.

OCHRE's HVAC runs on its ideal load-to-setpoint capacity path
(`use_ideal_capacity = True` for `HVAC Heating` and `HVAC Cooling`) so the
comparator matches HARES's unified sub-300 s control law instead of OCHRE's
default discrete bang-bang cycling for single- and two-speed equipment below
5 minutes. Water heaters keep OCHRE's default path: HARES's water-heater
model is unchanged by that control law, and its cold-start reference path
remains the baseline.

Usage (from repo root):
    uv run --group ochre python tests/python/generate_parity_reference.py

Optional flags:
    --fixture <name>   Only regenerate a specific fixture (by directory name).
    --dry-run          Print what would be run without writing any files.
"""

from __future__ import annotations

import argparse
import datetime as dt
import math
import os
import sys
import tomllib
from pathlib import Path
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    import pandas as pd

from parity_paths import FIXTURE_ROOT, ROOT, fixture_weather_epw

VENDOR_OCHRE = ROOT / "vendors" / "OCHRE"

REQUIRED_FILES = ("building.xml", "schedule.csv", "config.toml")

# Comparator control-law contract: HARES's unified load-to-setpoint controller
# holds setpoints through the deadband at sub-300 s steps. OCHRE defaults
# `use_ideal_capacity` to False below 5 minutes for single- and two-speed
# equipment (discrete bang-bang), so set HVAC equipment to ideal capacity
# explicitly. Water heaters are intentionally absent here and keep OCHRE's
# default path.
OCHRE_HVAC_EQUIPMENT_OVERRIDES: dict[str, dict[str, bool]] = {
    "HVAC Heating": {"use_ideal_capacity": True},
    "HVAC Cooling": {"use_ideal_capacity": True},
}

# Pin Python's string hash seed before importing OCHRE so dict and set
# iteration order stays deterministic across generation runs. Python reads
# PYTHONHASHSEED only at interpreter start, so re-exec once when unset or
# different.
DETERMINISTIC_HASH_SEED = "0"


def _pin_hash_seed() -> None:
    if os.environ.get("PYTHONHASHSEED") == DETERMINISTIC_HASH_SEED:
        return
    os.environ["PYTHONHASHSEED"] = DETERMINISTIC_HASH_SEED
    os.execv(sys.executable, [sys.executable, *sys.argv])


def _ensure_ochre_importable() -> None:
    vendor_str = str(VENDOR_OCHRE)
    if vendor_str not in sys.path:
        sys.path.insert(0, vendor_str)
    try:
        # Imported inside the try block so running without the optional
        # ochre dependency group (which provides pint for ochre_units) fails
        # with the actionable uv command below instead of a raw ImportError.
        import ochre
        import ochre.utils.units
        from ochre_units import register_removed_units
    except ImportError as exc:
        raise SystemExit(
            f"OCHRE is not importable from {VENDOR_OCHRE}. "
            "Run: uv run --group ochre python tests/python/generate_parity_reference.py"
        ) from exc

    # OCHRE's infiltration model converts with a unit name pint 0.25 removed
    # from the default registry; re-register it before any dwelling is built.
    register_removed_units(ochre.utils.units.ureg)


def _load_sim_config(config_path: Path) -> dict:
    cfg = tomllib.loads(config_path.read_text())
    sim = cfg.get("simulation", cfg)
    start_iso = sim["start_time"]
    # Strip timezone offset for OCHRE (it takes naive local time)
    start_dt = dt.datetime.fromisoformat(start_iso)
    start_local = start_dt.replace(tzinfo=None)
    duration_s = int(sim["duration"])
    time_res_s = int(sim["time_res"])
    verbosity = int(sim["reports"][0]["selection"]["verbosity"])
    master_seed = int(sim.get("master_seed", 0))
    return {
        "start_local": start_local,
        "duration": dt.timedelta(seconds=duration_s),
        "time_res": dt.timedelta(seconds=time_res_s),
        "verbosity": verbosity,
        "master_seed": master_seed,
    }


def _discover_fixtures() -> list[Path]:
    fixtures = []
    for entry in sorted(FIXTURE_ROOT.iterdir()):
        if not entry.is_dir():
            continue
        missing = [f for f in REQUIRED_FILES if not (entry / f).exists()]
        if missing:
            print(f"  [skip] {entry.name}: missing {missing}")
            continue
        fixtures.append(entry)
    return fixtures


def _load_ev_config(config_path: Path) -> dict:
    """Load the fixture's optional [ev] section (the parity harness's EV
    policy; only `ochre_event_file` is consumed here; the override keys
    pin the HARES side, handled by the Rust harness)."""
    cfg = tomllib.loads(config_path.read_text())
    return cfg.get("ev", {})


def _hpwh_initial_tank_temp_c(overrides: dict, fixture_name: str) -> float | None:
    """The fixture's validated cold-start tank temperature, or None.

    Reads `[overrides."Heat Pump Water Heater"].initial_tank_temp_c`, the same
    entry HARES applies, and returns it as a float to hand to OCHRE's native
    `Water Tank` `Initial Temperature (C)` kwarg, so both sides start the
    tank from one source of truth. Rejects a boolean, non-number, non-finite
    value, or `initial_tank_temp_c` declared under another override key rather
    than silently leaving OCHRE at its default hot tank.
    """
    for equipment_name, entry in overrides.items():
        if (
            equipment_name != "Heat Pump Water Heater"
            and isinstance(entry, dict)
            and "initial_tank_temp_c" in entry
        ):
            raise ValueError(
                f'[{fixture_name}] [overrides."{equipment_name}"].initial_tank_temp_c is not '
                'passed through to OCHRE; only [overrides."Heat Pump Water Heater"] is supported'
            )

    hpwh_overrides = overrides.get("Heat Pump Water Heater", {})
    if not isinstance(hpwh_overrides, dict):
        raise ValueError(
            f'[{fixture_name}] [overrides."Heat Pump Water Heater"] must be a table, '
            f"got {hpwh_overrides!r}"
        )
    if "initial_tank_temp_c" not in hpwh_overrides:
        return None
    tank_temp_c = hpwh_overrides["initial_tank_temp_c"]
    if (
        isinstance(tank_temp_c, bool)
        or not isinstance(tank_temp_c, (int, float))
        or not math.isfinite(tank_temp_c)
    ):
        raise ValueError(
            f'[{fixture_name}] [overrides."Heat Pump Water Heater"]'
            f".initial_tank_temp_c must be a finite number, got {tank_temp_c!r}"
        )
    return float(tank_temp_c)


def _run_ochre_for_fixture(fixture_dir: Path) -> pd.DataFrame:
    """Run OCHRE on a fixture and return the minute-resolution output DataFrame."""
    import numpy as np
    from ochre import Dwelling as OchreDwelling

    config_path = fixture_dir / "config.toml"
    sim_cfg = _load_sim_config(config_path)
    ev_cfg = _load_ev_config(config_path)
    fixture_cfg = tomllib.loads(config_path.read_text())
    ochre_cfg = fixture_cfg.get("ochre", {})
    overrides_cfg = fixture_cfg.get("overrides", {})

    # OCHRE draws random inputs (its starting indoor temperature,
    # Envelope.py:997-1008) through numpy's global generator, unseeded; a
    # seeded run makes the reference reproducible, which the two-pass check
    # in the fixture's record relies on. The fixture's own master_seed, the
    # one HARES's draw uses, seeds it.
    np.random.seed(sim_cfg["master_seed"])

    extra: dict = {
        "Equipment": {
            end_use: dict(equipment_args)
            for end_use, equipment_args in OCHRE_HVAC_EQUIPMENT_OVERRIDES.items()
        }
    }
    # OCHRE draws the starting indoor temperature at random within half the
    # deadband, unseeded (Envelope.py:997-1008), and HARES draws its own,
    # seeded; a window that starts cold then measures the two draws. A
    # fixture's [ochre] initial_temp_setpoint_c pins OCHRE to the
    # temperature HARES starts from, which the Rust harness checks.
    if "initial_temp_setpoint_c" in ochre_cfg:
        extra["initial_temp_setpoint"] = float(ochre_cfg["initial_temp_setpoint_c"])
    # A charging-EV fixture pins OCHRE's event-driven EV with a fixed
    # event list (see the fixture's config.toml [ev] section). The kwarg
    # propagates to every EventBasedLoad, but only event loads WITHOUT a
    # schedule column consume it, exactly the EV (the fixture's other
    # event loads are schedule-driven).
    if ev_cfg.get("ochre_event_file"):
        extra["equipment_event_file"] = str(
            (fixture_dir / ev_cfg["ochre_event_file"]).resolve()
        )
    # The cold-start water heater's tank temperature: the same `[overrides]`
    # entry HARES reads, passed natively to OCHRE's `Water Tank`
    # `Initial Temperature (C)` kwarg (WaterHeater.py, Water.py).
    tank_temp_c = _hpwh_initial_tank_temp_c(overrides_cfg, fixture_dir.name)
    if tank_temp_c is not None:
        extra["Water Tank"] = {"Initial Temperature (C)": tank_temp_c}

    dwelling = OchreDwelling(
        name=f"parity_ref_{fixture_dir.name}",
        start_time=sim_cfg["start_local"],
        time_res=sim_cfg["time_res"],
        duration=sim_cfg["duration"],
        hpxml_file=str((fixture_dir / "building.xml").resolve()),
        hpxml_schedule_file=str((fixture_dir / "schedule.csv").resolve()),
        weather_file=str(fixture_weather_epw(fixture_dir).resolve()),
        verbosity=sim_cfg["verbosity"],
        save_results=False,
        **extra,
    )
    import pandas as pd

    sim_result = dwelling.simulate()
    assert isinstance(sim_result, tuple) and len(sim_result) == 3, (
        "OCHRE simulate must return (df, metrics_by_end_use, ...)"
    )
    df = sim_result[0]
    assert isinstance(df, pd.DataFrame), "OCHRE simulate must return a results DataFrame"
    return df


def _df_to_parquet(df: pd.DataFrame, out_path: Path) -> None:
    """Write a pandas DataFrame to parquet via pyarrow, coercing all numeric columns to float64."""
    import pandas as pd  # runtime import, TYPE_CHECKING has the static one
    import pyarrow as pa
    import pyarrow.parquet as pq

    # Reset index so Time becomes a column
    out = df.copy()
    if out.index.name == "Time" or (hasattr(out.index, "name") and out.index.name):
        out = out.reset_index()

    # Coerce all non-Time columns to float64; drop non-numeric columns that can't be cast
    float_cols: list[str] = []
    for col in out.columns:
        if col == "Time":
            float_cols.append(col)
            continue
        try:
            out[col] = pd.to_numeric(out[col], errors="raise").astype("float64")
            float_cols.append(col)
        except (ValueError, TypeError):
            pass  # drop columns that cannot be cast to float

    out = out[float_cols]

    # Deterministic column order: Time first, the rest sorted. OCHRE's
    # results DataFrame orders its columns through hashed collections, so
    # two runs of one fixture write the same values in different orders
    # otherwise, and no two regenerations are byte-identical.
    ordered = ["Time"] + sorted(c for c in out.columns if c != "Time")
    out = out[ordered]

    table = pa.Table.from_pandas(out, preserve_index=False)
    pq.write_table(table, out_path, compression="snappy")


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--fixture",
        default=None,
        help="Only regenerate this fixture (directory name under tests/fixtures/parity/).",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Print what would be run without writing any files.",
    )
    return parser.parse_args()


def main() -> None:
    _pin_hash_seed()
    args = parse_args()
    _ensure_ochre_importable()

    fixtures = _discover_fixtures()

    if args.fixture:
        fixtures = [f for f in fixtures if f.name == args.fixture]
        if not fixtures:
            raise SystemExit(
                f"Fixture '{args.fixture}' not found or missing required files under {FIXTURE_ROOT}"
            )

    if not fixtures:
        raise SystemExit(f"No complete fixtures found under {FIXTURE_ROOT}")

    print(f"Found {len(fixtures)} fixture(s) to regenerate:")
    for fixture in fixtures:
        print(f"  {fixture.name}")

    errors: list[str] = []
    for fixture_dir in fixtures:
        out_path = fixture_dir / "reference_output.parquet"
        print(f"\n[{fixture_dir.name}] running OCHRE ...", flush=True)

        if args.dry_run:
            print(f"  [dry-run] would write {out_path}")
            continue

        try:
            df = _run_ochre_for_fixture(fixture_dir)
            _df_to_parquet(df, out_path)
            print(f"  wrote {out_path} ({len(df)} rows, {len(df.columns)} columns)")
        except (RuntimeError, ValueError, OSError, ImportError, KeyError) as exc:
            msg = f"[{fixture_dir.name}] FAILED: {exc}"
            print(f"  ERROR: {exc}", file=sys.stderr)
            errors.append(msg)

    if errors:
        print("\nErrors encountered:")
        for err in errors:
            print(f"  {err}")
        raise SystemExit(1)

    print("\nDone. All reference parquets regenerated.")


if __name__ == "__main__":
    main()
