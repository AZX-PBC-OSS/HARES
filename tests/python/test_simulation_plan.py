"""Test multi-segment simulation with equipment swapping."""

import os
import subprocess
import sys
from datetime import datetime
from typing import Any, cast

import polars as pl
import pytest
from conftest import HARES_DEFAULTS, HPXML, PYTHON_SRC, SCHEDULE, WEATHER
from offline_guard import child_environment

from hares import ASHPCooler, ASHPHeater, Battery, DwellingBlueprint, EndUse
from hares.simulation_plan import SimulationPlan

# Import isolation is only observable in a fresh interpreter: this pytest
# process imports polars itself, so a child interpreter runs the check and
# fails loudly if any polars module lands in sys.modules.
_NO_POLARS_CHECK = (
    "loaded = [m for m in sys.modules if m == 'polars' or m.startswith('polars.')]\n"
    "assert not loaded, f'polars modules loaded: {loaded}'\n"
    "print('ok')\n"
)


def _run_python(script: str, *args: str) -> subprocess.CompletedProcess[str]:
    """Run ``script`` as a guarded Python child with ``python/`` importable."""
    environment = {**os.environ, **child_environment()}
    environment["PYTHONPATH"] = os.pathsep.join(
        [str(PYTHON_SRC), environment["PYTHONPATH"]]
    )
    return subprocess.run(
        [sys.executable, "-c", script, *args],
        capture_output=True,
        text=True,
        timeout=120,
        env=environment,
        check=False,
    )


def test_import_hares_does_not_import_polars():
    proc = _run_python("import sys\nimport hares\n" + _NO_POLARS_CHECK)
    assert proc.returncode == 0, proc.stderr


def test_empty_plan_validation_does_not_import_polars():
    """The polars import sits inside run() after the empty-segments guard,
    so validating an empty plan never loads polars."""
    script = (
        "import sys\n"
        "from hares.simulation_plan import SimulationPlan\n"
        "plan = SimulationPlan(*sys.argv[1:4], defaults=sys.argv[4])\n"
        "failed = False\n"
        "try:\n"
        "    plan.run()\n"
        "except ValueError:\n"
        "    failed = True\n"
        "assert failed, 'run() with no segments did not raise ValueError'\n"
        + _NO_POLARS_CHECK
    )
    proc = _run_python(script, HPXML, SCHEDULE, WEATHER, str(HARES_DEFAULTS))
    assert proc.returncode == 0, proc.stderr
    assert proc.stdout.strip() == "ok"


def test_simulation_plan_single_segment():
    plan = SimulationPlan(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=42,
        time_res_s=60,
    )
    plan.add_segment(
        start=datetime(2024, 1, 1, 0, 0),
        end=datetime(2024, 1, 1, 0, 10),
    )
    results = plan.run()
    assert results is not None
    assert len(results) > 0
    assert "segment" in results.columns


def test_simulation_plan_two_segments_same_equipment():
    plan = SimulationPlan(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=42,
        time_res_s=60,
    )
    plan.add_segment(
        start=datetime(2024, 1, 1, 0, 0),
        end=datetime(2024, 1, 1, 0, 5),
    )
    plan.add_segment(
        start=datetime(2024, 1, 1, 0, 5),
        end=datetime(2024, 1, 1, 0, 10),
    )
    results = plan.run()
    assert len(results) > 0
    segments = sorted(results["segment"].unique().to_list())
    assert segments == [0, 1], f"Expected segments [0, 1], got {segments}"


def test_simulation_plan_preserves_one_physics_profile_across_segments():
    """The plan builds every segment from one SimulationConfig carry, so a
    fast plan runs fast in every segment and its cross-segment checkpoint
    restore succeeds under the same profile."""
    seen: list[tuple[str, str]] = []

    def record_profile(dw) -> None:
        seen.append(
            (dw.config().physics_profile, dw.resolved_model()["physics"]["profile"])
        )

    plan = SimulationPlan(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=42,
        time_res_s=60,
        physics_profile="fast",
    )
    plan.add_segment(
        start=datetime(2024, 1, 1, 0, 0),
        end=datetime(2024, 1, 1, 0, 5),
        post_build=record_profile,
    )
    plan.add_segment(
        start=datetime(2024, 1, 1, 0, 5),
        end=datetime(2024, 1, 1, 0, 10),
        post_build=record_profile,
    )

    results = plan.run()

    assert len(results) > 0
    assert seen == [("fast", "fast"), ("fast", "fast")]


def test_simulation_plan_rejects_invalid_physics_profile():
    with pytest.raises(ValueError) as exc:
        SimulationPlan(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=42,
            time_res_s=60,
            physics_profile=cast("Any", "provisional"),
        )
    message = str(exc.value)
    assert "accurate" in message and "fast" in message


def test_simulation_plan_empty_segments_raises():
    plan = SimulationPlan(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=42,
        time_res_s=300,
    )
    with pytest.raises(ValueError, match="no segments"):
        plan.run()


def test_run_returns_the_full_batch_schema(tmp_path):
    """run()'s frame is the memory report's batch schema, not the two-column
    steps fallback: the plan defaults to a verbosity memory report because
    its contract is returning the run's report table, whose full schema
    exists only when a memory report retains the flushed batches."""
    plan = SimulationPlan(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=42,
        time_res_s=60,
        verbosity=0,
        output_chunk_size=4,
    )
    plan.add_segment(
        start=datetime(2024, 1, 1, 0, 0),
        end=datetime(2024, 1, 1, 0, 10),
    )
    results = plan.run()
    assert "segment" in results.columns
    # Batch-schema columns the steps fallback cannot carry.
    assert "Outdoor Dry Bulb (C)" in results.columns
    assert "Temperature - Indoor (C)" in results.columns


def test_simulation_plan_swap_furnace_to_ashp():
    plan = SimulationPlan(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=42,
        time_res_s=60,
    )
    # Hour-long segments: the furnace segment can end with the zone above the
    # heating setpoint, and under the zone's full air capacitance it takes
    # several minutes to drift down to the heat pump's turn-on; a few-minute
    # segment can end before the heat pump is ever called.
    plan.add_segment(
        start=datetime(2024, 1, 1, 0, 0),
        end=datetime(2024, 1, 1, 1, 0),
    )

    def setup_ashp(bp: DwellingBlueprint) -> None:
        bp.remove_equipment_by_end_use([EndUse.HVAC_HEATING, EndUse.HVAC_COOLING])
        bp.add_equipment(
            ASHPHeater("ASHP", capacity_w=12000, hspf=9.5, backup_capacity_w=10000)
        )
        bp.add_equipment(ASHPCooler("ASHP Cooler", capacity_w=10000, seer=18.0))

    plan.add_segment(
        start=datetime(2024, 1, 1, 1, 0),
        end=datetime(2024, 1, 1, 2, 0),
        setup=setup_ashp,
    )
    results = plan.run()
    assert results is not None
    assert len(results) > 0
    # Verify both segments produced data
    segments = results["segment"].unique().sort().to_list()
    assert segments == [0, 1], f"Expected segments [0, 1], got {segments}"
    # Verify equipment actually changed: electric power differs between segments
    # (gas furnace draws minimal electricity; ASHP draws substantial power)
    power = results["Total Electric Power (kW)"]
    assert power.is_not_nan().all()
    power_col = "Total Electric Power (kW)"
    seg0_mean = results.filter(pl.col("segment") == 0)[power_col].mean()
    seg1_mean = results.filter(pl.col("segment") == 1)[power_col].mean()
    assert isinstance(seg0_mean, (int, float)) and isinstance(seg1_mean, (int, float))
    assert seg1_mean > seg0_mean, (
        f"Expected ASHP segment electric power (mean={seg1_mean:.3f}) "
        f"to exceed gas-furnace segment (mean={seg0_mean:.3f})"
    )


def test_thermal_continuity_across_segments():
    """Indoor temperature is continuous across segment boundaries."""
    plan = SimulationPlan(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=42,
        time_res_s=300,
    )

    plan.add_segment(
        start=datetime(2024, 1, 1, 0, 0),
        end=datetime(2024, 1, 1, 1, 0),
    )
    plan.add_segment(
        start=datetime(2024, 1, 1, 1, 0),
        end=datetime(2024, 1, 1, 2, 0),
    )

    results = plan.run()

    seg0 = results.filter(pl.col("segment") == 0)
    seg1 = results.filter(pl.col("segment") == 1)

    assert not seg0.is_empty(), "Segment 0 produced no data"
    assert not seg1.is_empty(), "Segment 1 produced no data"

    temp_cols = [c for c in results.columns if "temp" in c.lower() and "indoor" in c.lower()]
    if temp_cols:
        temp_col = temp_cols[0]
        seg0_last = seg0[temp_col].tail(1).item()
        seg1_first = seg1[temp_col].head(1).item()
        assert abs(seg0_last - seg1_first) < 0.5, (
            f"Thermal discontinuity: seg0={seg0_last:.1f}C, seg1={seg1_first:.1f}C"
        )


def test_post_build_callback_adds_battery():
    """post_build callback can add equipment before initialize."""
    plan = SimulationPlan(
        HPXML, SCHEDULE, WEATHER,
        defaults=str(HARES_DEFAULTS), bldg_id=42,
        time_res_s=300,
    )
    battery_added = []

    def add_battery_post_build(dw):
        battery_added.append(True)
        assert hasattr(dw, "add_battery"), "Dwelling has no add_battery method"
        dw.add_battery(Battery("TestBat", capacity_j=36000000))

    plan.add_segment(
        start=datetime(2024, 1, 1, 0, 0),
        end=datetime(2024, 1, 1, 0, 10),
        post_build=add_battery_post_build,
    )
    results = plan.run()
    assert len(battery_added) == 1, "post_build callback was not invoked"
    assert results is not None
