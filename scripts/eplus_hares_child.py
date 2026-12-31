#!/usr/bin/env python3
"""Fresh-process HARES runner for the EnergyPlus benchmark harness.

Run only as a child of ``bench_energyplus.py run``: it imports the shipped
HARES extension after the parent has measured process startup separately, times
the construction (including warm-up inside ``Dwelling.from_hpxml``), initialize
state setup, simulate and report-table phases, and writes the phase telemetry
and warm-up outcome to a JSON file.
"""

from __future__ import annotations

import argparse
import json
import sys
import time
from datetime import timedelta
from pathlib import Path
from typing import Any

from eplus_outputs import OUTPUT_MODE_SPECS, output_mode_spec


def _vm_hwm_kib() -> int | None:
    try:
        for line in Path("/proc/self/status").read_text(encoding="utf-8").splitlines():
            if line.startswith("VmHWM:"):
                parts = line.split()
                return int(parts[1])
    except (OSError, ValueError, IndexError):
        return None
    return None


def _parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--hpxml", type=Path, required=True)
    parser.add_argument("--schedule", type=Path, required=True)
    parser.add_argument("--weather", type=Path, required=True)
    parser.add_argument("--start-time", required=True)
    parser.add_argument("--duration-days", type=int, required=True)
    parser.add_argument("--time-res-s", type=int, required=True)
    parser.add_argument("--weather-year", choices=["actual", "typical"], required=True)
    parser.add_argument("--site-latitude-deg", type=float, required=True)
    parser.add_argument("--site-longitude-deg", type=float, required=True)
    parser.add_argument("--site-elevation-m", type=float, required=True)
    parser.add_argument("--site-utc-offset-h", type=float, required=True)
    parser.add_argument("--warmup-max-days", type=int, required=True)
    parser.add_argument("--warmup-min-days", type=int, required=True)
    parser.add_argument("--warmup-temperature-tolerance-c", type=float, required=True)
    parser.add_argument("--warmup-loads-tolerance", type=float, required=True)
    parser.add_argument("--output-mode", choices=sorted(OUTPUT_MODE_SPECS), required=True)
    parser.add_argument("--report-verbosity", type=int, default=None)
    parser.add_argument("--output-json", type=Path, required=True)
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = _parse_args(sys.argv[1:] if argv is None else argv)
    spec = output_mode_spec(args.output_mode)
    if args.report_verbosity is not None and args.report_verbosity != spec.hares_verbosity:
        raise ValueError(
            f"--report-verbosity {args.report_verbosity} does not match "
            f"output mode {args.output_mode!r} verbosity {spec.hares_verbosity}"
        )
    from hares import (
        Destination,
        Dwelling,
        ReportSpec,
        Selection,
        SimulationConfig,
        SiteLocationOverride,
        WarmupConfig,
    )

    total_start = time.perf_counter()
    config = SimulationConfig(
        start_time=args.start_time,
        duration=timedelta(days=args.duration_days),
        time_res=args.time_res_s,
        reports=[
            ReportSpec(
                "frame",
                Selection.verbosity(spec.hares_verbosity),
                Destination.memory(),
            )
        ],
        weather_year=args.weather_year,
        daylight_saving="off",
        site_location=SiteLocationOverride(
            latitude_deg=args.site_latitude_deg,
            longitude_deg=args.site_longitude_deg,
            elevation_m=args.site_elevation_m,
            utc_offset_h=args.site_utc_offset_h,
        ),
        warmup=WarmupConfig(
            temperature_tolerance_c=args.warmup_temperature_tolerance_c,
            loads_tolerance=args.warmup_loads_tolerance,
            min_days=args.warmup_min_days,
            max_days=args.warmup_max_days,
        ),
    )

    construct_start = time.perf_counter()
    dwelling = Dwelling.from_hpxml(
        hpxml=str(args.hpxml),
        schedule=str(args.schedule),
        weather=str(args.weather),
        config=config,
    )
    construct_s = time.perf_counter() - construct_start

    initialize_start = time.perf_counter()
    dwelling.initialize()
    initialize_s = time.perf_counter() - initialize_start

    simulate_start = time.perf_counter()
    result = dwelling.simulate()
    simulate_s = time.perf_counter() - simulate_start

    report_start = time.perf_counter()
    report_rows = 0
    report_columns: list[str] = []
    output_bytes = 0
    if result.reports:
        table = result.reports[0].table()
        report_rows = len(table)
        report_columns = list(table.columns)
        report_bytes = table.estimated_size("b")
        output_bytes = report_bytes if isinstance(report_bytes, int) else int(report_bytes)
    report_s = time.perf_counter() - report_start

    warmup = result.health.warmup
    payload: dict[str, Any] = {
        "phase_timings_s": {
            "construct": construct_s,
            "initialize": initialize_s,
            "simulate": simulate_s,
            "report_table": report_s,
            "total": time.perf_counter() - total_start,
        },
        "warmup_days": warmup.days_run,
        "warmup_converged": warmup.converged,
        "warmup_outcome": warmup.outcome,
        "output_mode": args.output_mode,
        "report_verbosity": spec.hares_verbosity,
        "report_rows": report_rows,
        "report_columns": report_columns,
        "output_bytes": output_bytes,
        "output_bytes_source": "polars_estimated_size_bytes",
        "vm_hwm_kib": _vm_hwm_kib(),
    }
    args.output_json.parent.mkdir(parents=True, exist_ok=True)
    args.output_json.write_text(
        json.dumps(payload, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
