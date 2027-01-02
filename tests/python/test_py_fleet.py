"""Tests for the Fleet API."""

import datetime
import json
from pathlib import Path
from typing import Any, assert_type, cast

import pyarrow as pa
import pyarrow.parquet as pq
import pytest
from conftest import (
    SCHEDULE,
    WEATHER,
    multizone_hpxml,
    multizone_manifest,
)

from hares import (
    Destination,
    Dwelling,
    DwellingConfig,
    ParsedDefaults,
    ReportSpec,
    Selection,
    SimulationConfig,
)
from hares import Fleet as PyFleet
from hares._hares_types import PhysicsProfileName

ROOT = Path(__file__).resolve().parents[2]
EXAMPLES = ROOT / "data" / "examples"
HARES_DEFAULTS = ROOT / "python" / "hares" / "defaults"
RESSTOCK_FIXTURES = ROOT / "tests" / "fixtures" / "resstock" / "2025.1"
RESSTOCK_FIXTURE_WEATHER = RESSTOCK_FIXTURES / "weather"
SHARED_DENVER_EPW = ROOT / "data" / "examples" / "USA_CO_Denver.epw"

_RESSTOCK_HPXML = """<?xml version="1.0" encoding="UTF-8"?>
<HPXML xmlns="http://hpxmlonline.com/2023/09" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site>
          <Elevation>30.0</Elevation>
          <Latitude>41.77</Latitude>
          <Longitude>-72.69</Longitude>
          <TimeZone>
            <UTCOffset>-5.0</UTCOffset>
          </TimeZone>
        </Site>
      </BuildingSummary>
      <ClimateandRiskZones>
        <WeatherStation>
          <SystemIdentifier id="WeatherStation"/>
          <Name>G0900090</Name>
        </WeatherStation>
      </ClimateandRiskZones>
    </BuildingDetails>
  </Building>
</HPXML>"""


def _write_extracted_building(buildings_dir: Path, bldg_id: int) -> Path:
    """Write one building in the extracted layout from_resstock requires."""
    bldg_dir = buildings_dir / f"bldg{bldg_id:07d}"
    bldg_dir.mkdir(parents=True, exist_ok=True)
    (bldg_dir / "home.xml").write_text(_RESSTOCK_HPXML)
    (bldg_dir / "in.schedules.csv").write_text("occupants\n1\n")
    return buildings_dir


def _write_typical_epw_weather(tmp_path: Path) -> Path:
    """Write the typical-year (TMY3) weather directory the 2024.x
    constructor resolves: the shared Denver EPW at the synthetic building's
    own station name."""
    import shutil

    weather_dir = tmp_path / "weather"
    weather_dir.mkdir(exist_ok=True)
    shutil.copyfile(SHARED_DENVER_EPW, weather_dir / "G0900090.epw")
    return weather_dir


def _create_minimal_dwelling_config(tmp_path: Path):
    """Create minimal HPXML, schedule, and weather files for testing."""
    hpxml_content = """<?xml version="1.0" encoding="UTF-8"?>
<HPXML xmlns="http://hpxmlonline.com/2019/10" xml="http://hpxmlonline.com/2019/10">
  <Building>
    <BuildingID>1</BuildingID>
    <Site>
      <Address><City>TestCity</City><State>CO</State></Address>
    </Site>
  </Building>
</HPXML>"""
    hpxml_file = tmp_path / "building.xml"
    hpxml_file.write_text(hpxml_content)

    schedule_content = "timestamp,occupancy\n2019-01-01 00:00:00,1\n"
    schedule_file = tmp_path / "schedules.csv"
    schedule_file.write_text(schedule_content)

    weather_file = tmp_path / "weather.epw"
    weather_file.write_text(
        "2024 \n"
        "1 1 1 0 0 0\n"
        "50 50 50 50 50 50 50 50 50 50 50 50\n"
        "0 0 0 0 0 0 0 0 0 0 0 0\n"
        "0 0 0 0 0 0 0 0 0 0 0 0\n"
        "0 0 0 0 0 0 0 0 0 0 0 0\n"
        "0 0 0 0 0 0 0 0 0 0 0 0\n"
        "0 0 0 0 0 0 0 0 0 0 0 0\n"
    )

    return str(hpxml_file), str(schedule_file), str(weather_file)


def _build_simulatable_fleet(output_dir: Path, n: int = 1):
    """Build a fleet from the committed BEopt example inputs."""
    hpxml = str(EXAMPLES / "BEopt_example.xml")
    schedule = str(EXAMPLES / "BEopt_example_schedule.csv")
    weather = str(EXAMPLES / "USA_CO_Denver.Intl.AP.725650_TMY3.epw")

    return PyFleet.from_buildings(
        [
            DwellingConfig(
                hpxml=hpxml, schedule=schedule, weather=weather,
                config=SimulationConfig(
                    start_time="2019-01-01T00:00:00",
                    duration=3600,
                    time_res=60,
                    reports=[
                        ReportSpec("frame", Selection.verbosity(0), Destination.memory()),
                        ReportSpec(
                            "file",
                            Selection.verbosity(0),
                            Destination.csv(str(output_dir / f"fleet_{i + 1}.csv")),
                        ),
                    ],
                ),
                bldg_id=i + 1,
            )
            for i in range(n)
        ]
    )


def test_from_buildings_constructs_fleet(tmp_path: Path) -> None:
    """Verify from_buildings([DwellingConfig(...)]) constructs a fleet with correct length."""
    hpxml, schedule, weather = _create_minimal_dwelling_config(tmp_path)

    config = DwellingConfig(
        hpxml=hpxml, schedule=schedule, weather=weather,
        config=SimulationConfig(start_time="2019-01-01T00:00:00", duration=86400), bldg_id=1,
    )
    fleet = PyFleet.from_buildings([config])

    assert len(fleet) == 1


def test_from_buildings_with_custom_weights(tmp_path: Path) -> None:
    """Verify from_buildings with custom sample_weights=[2.0, 1.0]."""
    hpxml, schedule, weather = _create_minimal_dwelling_config(tmp_path)

    config1 = DwellingConfig(
        hpxml=hpxml, schedule=schedule, weather=weather,
        config=SimulationConfig(start_time="2019-01-01T00:00:00", duration=86400), bldg_id=1,
    )
    config2 = DwellingConfig(
        hpxml=hpxml, schedule=schedule, weather=weather,
        config=SimulationConfig(start_time="2019-01-01T00:00:00", duration=86400), bldg_id=2,
    )

    fleet = PyFleet.from_buildings([config1, config2], sample_weights=[2.0, 1.0])

    assert len(fleet) == 2


def test_from_buildings_rejects_mixed_physics_profiles(tmp_path: Path) -> None:
    """One fleet aggregates one physics profile: the first differing valid
    pair is reported deterministically with both homes and both profiles."""
    hpxml, schedule, weather = _create_minimal_dwelling_config(tmp_path)
    profiles: tuple[PhysicsProfileName, ...] = ("accurate", "accurate", "fast")
    configs = [
        DwellingConfig(
            hpxml=hpxml,
            schedule=schedule,
            weather=weather,
            config=SimulationConfig(
                start_time="2019-01-01T00:00:00",
                duration=3600,
                physics_profile=profile,
            ),
            bldg_id=index + 1,
        )
        for index, profile in enumerate(profiles)
    ]

    with pytest.raises(ValueError) as exc:
        PyFleet.from_buildings(configs)
    message = str(exc.value)
    assert "different physics profiles" in message
    assert "index 0 (bldg_id 1, physics profile 'accurate')" in message
    assert "index 2 (bldg_id 3, physics profile 'fast')" in message


def test_from_buildings_raises_on_weight_length_mismatch(tmp_path: Path) -> None:
    """Verify from_buildings raises if sample_weights length != configs length."""
    hpxml, schedule, weather = _create_minimal_dwelling_config(tmp_path)

    config = DwellingConfig(
        hpxml=hpxml, schedule=schedule, weather=weather,
        config=SimulationConfig(start_time="2019-01-01T00:00:00", duration=86400), bldg_id=1,
    )

    with pytest.raises(ValueError, match="sample_weights length"):
        PyFleet.from_buildings([config], sample_weights=[1.0, 2.0])


@pytest.mark.parametrize("bad_weight", [float("nan"), float("inf"), -1.0])
def test_from_buildings_rejects_invalid_weight(tmp_path: Path, bad_weight: float) -> None:
    """Verify from_buildings rejects NaN/infinite/negative sample weights.

    A non-finite or negative weight would silently corrupt fleet-level weighted
    aggregation, so it must be rejected at construction rather than propagating
    into the simulation results.
    """
    hpxml, schedule, weather = _create_minimal_dwelling_config(tmp_path)

    config1 = DwellingConfig(
        hpxml=hpxml, schedule=schedule, weather=weather,
        config=SimulationConfig(start_time="2019-01-01T00:00:00", duration=86400), bldg_id=1,
    )
    config2 = DwellingConfig(
        hpxml=hpxml, schedule=schedule, weather=weather,
        config=SimulationConfig(start_time="2019-01-01T00:00:00", duration=86400), bldg_id=2,
    )

    with pytest.raises(ValueError, match="invalid sample_weight"):
        PyFleet.from_buildings([config1, config2], sample_weights=[1.0, bad_weight])


def test_from_buildings_empty_list_raises(tmp_path: Path) -> None:
    """Verify from_buildings([]) with empty list raises ValueError."""
    with pytest.raises(ValueError, match="at least one dwelling config"):
        PyFleet.from_buildings([])


def test_len_returns_correct_count(tmp_path: Path) -> None:
    """Verify __len__ returns correct count."""
    hpxml, schedule, weather = _create_minimal_dwelling_config(tmp_path)

    config1 = DwellingConfig(
        hpxml=hpxml, schedule=schedule, weather=weather,
        config=SimulationConfig(start_time="2019-01-01T00:00:00", duration=86400), bldg_id=1,
    )
    config2 = DwellingConfig(
        hpxml=hpxml, schedule=schedule, weather=weather,
        config=SimulationConfig(start_time="2019-01-01T00:00:00", duration=86400), bldg_id=2,
    )
    config3 = DwellingConfig(
        hpxml=hpxml, schedule=schedule, weather=weather,
        config=SimulationConfig(start_time="2019-01-01T00:00:00", duration=86400), bldg_id=3,
    )

    fleet = PyFleet.from_buildings([config1, config2, config3])

    assert len(fleet) == 3


def test_from_resstock_accepts_enum(tmp_path: Path) -> None:
    """Verify from_resstock still works (regression)."""
    from hares import ResStockVersion

    fleet = PyFleet.from_resstock(
        str(RESSTOCK_FIXTURES / "metadata_fleet3.parquet"),
        str(RESSTOCK_FIXTURES),
        str(RESSTOCK_FIXTURE_WEATHER),
        resstock_version=ResStockVersion.V2025_1,
    )

    assert isinstance(fleet, PyFleet)
    assert len(fleet) == 3


def test_from_resstock_accepts_string(tmp_path: Path) -> None:
    """Verify from_resstock accepts string fallback."""
    metadata = tmp_path / "metadata.parquet"
    table = pa.table(
        {
            "building_id": pa.array([12345]),
            "upgrade": pa.array([0]),
            "sample_weight": pa.array([1.0]),
            "in.state": pa.array(["CO"]),
        }
    )
    pq.write_table(table, metadata)
    _write_extracted_building(tmp_path, 12345)
    weather_dir = _write_typical_epw_weather(tmp_path)

    fleet = PyFleet.from_resstock(
        str(metadata),
        str(tmp_path),
        str(weather_dir),
        resstock_version="2024.2",
        typical_year=2018,
    )

    assert isinstance(fleet, PyFleet)


def test_from_resstock_physics_profile_reaches_built_homes() -> None:
    """The profile keyword reaches every home Fleet.from_resstock builds:
    the omitted default matches explicit accurate bitwise and the fast
    profile produces a distinct run on the same homes."""
    from hares import FleetReport, Frequency, Selection

    def run(physics_profile: PhysicsProfileName | None):
        if physics_profile is None:
            fleet = PyFleet.from_resstock(
                str(RESSTOCK_FIXTURES / "metadata_fleet3.parquet"),
                str(RESSTOCK_FIXTURES),
                str(RESSTOCK_FIXTURE_WEATHER),
                duration_s=900,
            )
        else:
            fleet = PyFleet.from_resstock(
                str(RESSTOCK_FIXTURES / "metadata_fleet3.parquet"),
                str(RESSTOCK_FIXTURES),
                str(RESSTOCK_FIXTURE_WEATHER),
                duration_s=900,
                physics_profile=physics_profile,
            )
        result = fleet.simulate(
            FleetReport(Selection.verbosity(0), Frequency.hourly()), n_threads=1
        )
        assert result.n_failed == 0
        assert result.n_succeeded >= 1
        return result.aggregate.table()

    frames = {
        "default": run(None),
        "accurate": run("accurate"),
        "fast": run("fast"),
    }

    assert frames["default"].equals(frames["accurate"])
    assert not frames["fast"].equals(frames["accurate"])


def test_from_resstock_default_version_is_2025_1(tmp_path: Path) -> None:
    """Verify from_resstock defaults to V2025_1 when no version specified."""
    fleet = PyFleet.from_resstock(
        str(RESSTOCK_FIXTURES / "metadata_fleet3.parquet"),
        str(RESSTOCK_FIXTURES),
        str(RESSTOCK_FIXTURE_WEATHER),
    )

    assert isinstance(fleet, PyFleet)
    assert len(fleet) == 3


def test_from_resstock_accepts_a_defaults_path(tmp_path: Path) -> None:
    """The binding takes the defaults_path keyword its stub declares."""
    fleet = PyFleet.from_resstock(
        str(RESSTOCK_FIXTURES / "metadata_fleet3.parquet"),
        str(RESSTOCK_FIXTURES),
        str(RESSTOCK_FIXTURE_WEATHER),
        defaults_path=str(HARES_DEFAULTS),
    )

    assert len(fleet) == 3


def test_from_resstock_hpxml_dir_names_buildings_dir(tmp_path: Path) -> None:
    """The parameter is buildings_dir; the old hpxml_dir keyword errors
    with the removed-keys table's message, which names the replacement."""
    metadata = tmp_path / "metadata.parquet"
    table = pa.table(
        {
            "building_id": pa.array([12345]),
            "upgrade_id": pa.array([0]),
            "weight": pa.array([1.0]),
            "in.state": pa.array(["CO"]),
        }
    )
    pq.write_table(table, metadata)
    _write_extracted_building(tmp_path, 12345)

    # The static surface no longer carries the removed keyword, so the call
    # goes through getattr on purpose. All three required positionals are
    # passed so Python's own missing-argument TypeError cannot satisfy the
    # match before the removed-keys machinery runs.
    legacy_from_resstock = getattr(PyFleet, "from_resstock")  # noqa: B009
    with pytest.raises(TypeError, match="pass the unpacked buildings directory"):
        legacy_from_resstock(
            str(metadata),
            str(tmp_path),
            str(tmp_path),
            hpxml_dir=str(tmp_path),
        )


def test_resstock_version_rejects_invalid_string(tmp_path: Path) -> None:
    """Verify from_resstock rejects invalid version string."""
    metadata = tmp_path / "metadata.parquet"
    table = pa.table(
        {
            "building_id": pa.array([12345]),
            "upgrade": pa.array([0]),
            "sample_weight": pa.array([1.0]),
            "in.state": pa.array(["CO"]),
        }
    )
    pq.write_table(table, metadata)

    with pytest.raises(ValueError, match="invalid ResStockVersion"):
        PyFleet.from_resstock(
            str(metadata),
            str(tmp_path),
            str(tmp_path),
            resstock_version="invalid",
        )


# ---------------------------------------------------------------------------
# simulate() tests -- require OCHRE vendor fixtures
# ---------------------------------------------------------------------------


def _minutes_15_report():
    """The fleet report at quarter hours over tier 2 of every home."""
    from hares import FleetReport, Frequency

    return FleetReport(Selection.verbosity(2), Frequency.minutes(15))


def _hourly_fleet_report():
    """The fleet report at calendar hours over tier 2 of every home,
    independent of the file-report helper."""
    from hares import FleetReport, Frequency

    return FleetReport(Selection.verbosity(2), Frequency.hourly())


def _hourly_report():
    """The fleet report at calendar hours over tier 2 of every home."""
    from hares import FleetReport, Frequency

    return FleetReport(Selection.verbosity(2), Frequency.hourly())


@pytest.mark.slow
def test_simulate_minutes_15_report(tmp_path: Path) -> None:
    """Verify the quarter-hour report: four rows over the hour, one home."""
    fleet = _build_simulatable_fleet(tmp_path, 1)
    results = fleet.simulate(_minutes_15_report())
    assert results.n_succeeded == 1
    # One hour at 60 s reduces onto four quarter hours.
    assert results.aggregate.table().height == 4


@pytest.mark.slow
def test_simulate_hourly_report(tmp_path: Path) -> None:
    """Verify the hourly report: one row over the hour, one home."""
    fleet = _build_simulatable_fleet(tmp_path, 1)
    results = fleet.simulate(_hourly_report())
    assert results.n_succeeded == 1
    assert results.aggregate.table().height == 1


@pytest.mark.slow
def test_no_failed_homes_on_success(tmp_path: Path) -> None:
    """Verify the homes table carries no failed row on an all-success run."""
    fleet = _build_simulatable_fleet(tmp_path, 1)
    results = fleet.simulate(_minutes_15_report())
    assert results.n_failed == 0
    assert results.homes.table()["status"].to_list() != ["failed"]


@pytest.mark.slow
def test_n_succeeded_and_n_failed_properties(tmp_path: Path) -> None:
    """Verify n_succeeded and n_failed properties."""
    fleet = _build_simulatable_fleet(tmp_path, 2)
    results = fleet.simulate(_minutes_15_report())
    assert results.n_succeeded == 2
    assert results.n_failed == 0


@pytest.mark.slow
def test_progress_callback_invoked(tmp_path: Path) -> None:
    """Verify progress callback is invoked with (completed, total)."""
    fleet = _build_simulatable_fleet(tmp_path, 2)
    calls = []

    def on_progress(completed: int, total: int) -> None:
        calls.append((completed, total))

    results = fleet.simulate(_minutes_15_report(), progress=on_progress)
    assert results.n_succeeded == 2
    assert len(calls) == 2
    # All calls should have total == 2
    assert all(total == 2 for _, total in calls)
    # completed values should include 1 and 2 (order depends on threading)
    completed_values = sorted(c for c, _ in calls)
    assert completed_values == [1, 2]


def test_simulate_raise_on_failure_true_raises(tmp_path: Path) -> None:
    """Verify simulate(raise_on_failure=True) raises naming every failed home."""
    from hares._hares import HaresSimulationError

    hpxml = str(EXAMPLES / "BEopt_example.xml")
    schedule = str(EXAMPLES / "BEopt_example_schedule.csv")
    weather = str(EXAMPLES / "USA_CO_Denver.Intl.AP.725650_TMY3.epw")

    sim_config = SimulationConfig(start_time="2019-01-01T00:00:00", duration=3600, time_res=60)

    # One valid home so the fleet's ok weight is not zero, one home whose
    # inputs do not exist; raise_on_failure names the failed home.
    good = DwellingConfig(
        hpxml=hpxml, schedule=schedule, weather=weather,
        config=sim_config, bldg_id=1,
    )
    bad = DwellingConfig(
        hpxml="/nonexistent/building.xml",
        schedule="/nonexistent/schedule.csv",
        weather="/nonexistent/weather.epw",
        config=sim_config,
        bldg_id=2,
    )
    fleet = PyFleet.from_buildings([good, bad])

    with pytest.raises(HaresSimulationError, match="home 2") as info:
        fleet.simulate(_hourly_report(), raise_on_failure=True)
    failures = getattr(info.value, "failures")  # noqa: B009
    assert isinstance(failures, list)
    assert len(failures) == 1
    assert failures[0].startswith("home 2: ")


def test_fleet_simulate_memory_budget_and_result_memory_usage(tmp_path: Path) -> None:
    """A fitting budgeted batch run matches unbudgeted and exposes the
    finished result's on-demand accounted memory usage."""
    from hares import FleetMemoryUsage

    unbudgeted_dir = tmp_path / "unbudgeted"
    budgeted_dir = tmp_path / "budgeted"
    unbudgeted_dir.mkdir()
    budgeted_dir.mkdir()
    unbudgeted_fleet = _build_simulatable_fleet(unbudgeted_dir, 2)
    budgeted_fleet = _build_simulatable_fleet(budgeted_dir, 2)
    report = _hourly_report()
    unbudgeted = unbudgeted_fleet.simulate(report)
    budgeted = budgeted_fleet.simulate(
        report,
        memory_budget_bytes=1_000_000_000,
        per_dwelling_bytes=4_096,
        fixed_reserve_bytes=8_192,
    )
    assert budgeted.n_succeeded == unbudgeted.n_succeeded
    assert budgeted.n_failed == unbudgeted.n_failed
    assert budgeted.coverage.weight_ok == unbudgeted.coverage.weight_ok
    assert budgeted.aggregate.table().equals(unbudgeted.aggregate.table())
    assert budgeted.covered_weight.table().equals(unbudgeted.covered_weight.table())

    usage = budgeted.memory_usage
    assert isinstance(usage, FleetMemoryUsage)
    assert usage.homes == 2
    assert usage.live_home_count == 0
    assert usage.shared_input_bytes == 0
    assert usage.live_home_bytes == 0
    assert usage.fold_bytes == 0
    assert usage.checkpoint_bytes == 0
    assert usage.has_unestimated_shared is False
    assert usage.budget_bytes == 1_000_000_000
    assert usage.fixed_reserve_bytes == 8_192
    assert usage.per_dwelling_charge_bytes == 4_096
    assert usage.result_bytes > 0
    assert usage.accounted_bytes == usage.result_bytes
    assert usage.result_bytes == unbudgeted.memory_usage.result_bytes
    assert usage.process_memory.source in ("linux-proc-status", "unavailable")
    with pytest.raises(AttributeError):
        cast("Any", budgeted).memory_usage = None


def test_budget_fixed_reserve_signatures_default_to_literal_zero() -> None:
    """``inspect.signature`` exposes the literal default ``0`` for the
    fixed-reserve keyword on every public budget surface."""
    import inspect

    from hares import FleetShardPlan, SteppableFleet

    surfaces = [
        PyFleet.simulate,
        PyFleet.merge_shards,
        PyFleet.simulate_to_fragment,
        FleetShardPlan.merge_shards,
        SteppableFleet.from_configs,
        SteppableFleet.from_hpxml_batch,
    ]
    for surface in surfaces:
        signature = inspect.signature(surface)
        parameter = signature.parameters["fixed_reserve_bytes"]
        assert parameter.default == 0, f"{surface}: {parameter.default!r}"
        assert not isinstance(parameter.default, str), f"{surface}: {parameter.default!r}"


def test_fleet_simulate_budget_kwargs_validate_and_refuse_structured(tmp_path: Path) -> None:
    """Invalid budget kwargs raise ValueError before Rust work; a too-tight
    budget raises HaresSimulationError with the structured refusal fields."""
    from hares._hares import HaresSimulationError

    fleet = _build_simulatable_fleet(tmp_path, 1)
    report = _hourly_report()
    invalid_kwargs: list[dict[str, object]] = [
        {"memory_budget_bytes": True},
        {"memory_budget_bytes": "100"},
        {"memory_budget_bytes": 100.5},
        {"memory_budget_bytes": 0},
        {"memory_budget_bytes": -5},
        {"memory_budget_bytes": 1 << 200},
        {"per_dwelling_bytes": 1_000},
        {"fixed_reserve_bytes": 1_024},
        {"memory_budget_bytes": 1_000, "per_dwelling_bytes": 0},
        {"memory_budget_bytes": 1_000, "per_dwelling_bytes": -1},
        {"memory_budget_bytes": 1_000, "per_dwelling_bytes": True},
        {"memory_budget_bytes": 1_000, "fixed_reserve_bytes": -1},
        {"memory_budget_bytes": 1_000, "fixed_reserve_bytes": False},
        {"memory_budget_bytes": 1_000, "fixed_reserve_bytes": None},
        {"memory_budget_bytes": 1_000, "fixed_reserve_bytes": 1 << 200},
    ]
    for kwargs in invalid_kwargs:
        with pytest.raises(ValueError) as exc:
            fleet.simulate(report, **cast("dict[str, Any]", kwargs))
        message = str(exc.value)
        assert any(
            name in message
            for name in (
                "memory_budget_bytes",
                "per_dwelling_bytes",
                "fixed_reserve_bytes",
            )
        ), message
        for value in kwargs.values():
            if isinstance(value, int) and not isinstance(value, bool) and not (
                0 <= value <= (1 << 64) - 1
            ):
                assert "unsigned 64-bit integer" in message, message
                assert "18446744073709551615" in message, message

    with pytest.raises(HaresSimulationError) as info:
        fleet.simulate(report, memory_budget_bytes=1)
    error = info.value
    assert error.component == "live_homes"
    assert error.budget_bytes == 1
    assert error.fixed_reserve_bytes == 0
    assert error.home_index == 0
    assert error.bldg_id == 1
    assert error.homes_admitted == 0


@pytest.mark.slow
def test_simulate_fault_tolerant_lists_failed_homes(tmp_path: Path) -> None:
    """Verify the default mode lists a failed home as a homes row."""
    hpxml = str(EXAMPLES / "BEopt_example.xml")
    schedule = str(EXAMPLES / "BEopt_example_schedule.csv")
    weather = str(EXAMPLES / "USA_CO_Denver.Intl.AP.725650_TMY3.epw")

    sim_config = SimulationConfig(start_time="2019-01-01T00:00:00", duration=3600, time_res=60)

    # One valid config, one invalid -- partial failure
    good = DwellingConfig(
        hpxml=hpxml, schedule=schedule, weather=weather,
        config=sim_config, bldg_id=1,
    )
    bad = DwellingConfig(
        hpxml="/nonexistent/building.xml",
        schedule="/nonexistent/schedule.csv",
        weather="/nonexistent/weather.epw",
        config=sim_config,
        bldg_id=2,
    )
    fleet = PyFleet.from_buildings([good, bad])

    results = fleet.simulate(_hourly_report())
    assert results.n_succeeded == 1
    assert results.n_failed == 1
    homes = results.homes.table()
    statuses = dict(zip(homes["bldg_id"].to_list(), homes["status"].to_list(), strict=True))
    assert statuses[1] != "failed"
    assert statuses[2] == "failed"
    reasons = dict(zip(homes["bldg_id"].to_list(), homes["reason"].to_list(), strict=True))
    assert reasons[2], "the failed home's reason is its message"


@pytest.mark.slow
def test_heterogeneous_equipment_aggregates_the_union_of_columns() -> None:
    """Verify the aggregate is the union when the homes' column sets differ.

    Two dwellings with different equipment types produce different output
    column sets (e.g., a battery-equipped dwelling has extra battery
    columns). The aggregate's columns are the union of the two homes'
    variables, and a mismatch no longer empties it.
    """
    fixture_dir = ROOT / "tests" / "fixtures" / "hpxml" / "ochre_samples"
    schedule = str(EXAMPLES / "BEopt_example_schedule.csv")
    weather = str(EXAMPLES / "USA_CO_Denver.Intl.AP.725650_TMY3.epw")

    sim_config = SimulationConfig(
        start_time="2019-01-01T00:00:00",
        duration=3600,
        time_res=60,
        reports=[ReportSpec("frame", Selection.verbosity(1), Destination.memory())],
    )

    # The battery dwelling declares the control it tests: `Manual`, the
    # idle battery the column-mismatch scenario was built on.
    battery_overrides = {"Battery": {"bms_mode": '"Manual"'}}

    config1 = DwellingConfig(
        config=sim_config,
        hpxml=str(fixture_dir / "base.xml"),
        schedule=schedule,
        weather=weather,
        defaults=_closed_gap_defaults(),
        bldg_id=1,
    )
    config2 = DwellingConfig(
        config=sim_config,
        hpxml=str(fixture_dir / "base-battery.xml"),
        schedule=schedule,
        weather=weather,
        defaults=_closed_gap_defaults(),
        overrides=battery_overrides,
        bldg_id=2,
    )
    fleet = PyFleet.from_buildings([config1, config2])

    results = fleet.simulate(_hourly_report())

    # The canary: both homes are ok, so a warning a fixture carries fails
    # here, naming it.
    assert results.n_succeeded == 2, (
        f"Expected both dwellings to succeed, got n_succeeded={results.n_succeeded}"
    )
    statuses = dict(
        zip(
            results.homes.table()["bldg_id"].to_list(),
            results.homes.table()["status"].to_list(),
            strict=True,
        )
    )
    assert statuses[1] == "ok", f"home 1 must be ok, got {statuses[1]}"
    assert statuses[2] == "ok", f"home 2 must be ok, got {statuses[2]}"

    # The aggregate is the union of the homes' columns: non-empty, and
    # wider than either home's own set. The covered weight behind it is
    # the two homes' weights in every shared cell.
    assert results.aggregate.table().height == 1
    assert results.covered_weight.table().height == 1
    assert results.aggregate.table().width > 1
    assert results.covered_weight.table().width == results.aggregate.table().width


# The two `Envelope Boundary Types.csv` rows that close the shipped table's
# construction gaps for `base.xml` and the `bldg0176227` corpus home. Each
# copies the boundary type and assembly R of the row the relaxed lookup
# already selected, so the assembled RC is unchanged; the Garage Roof row also
# closes the corresponding gap in the Rust tests' `tests/support/lut_gap_defaults.rs` overlay.
_CLOSED_GAP_BOUNDARY_ROWS = (
    'Garage Roof,"asphalt or fiberglass shingles, Unfinished, Uninsulated, '
    'Pitched",asphalt or fiberglass shingles,Flat,'
    '"Unfinished, Uninsulated",Copied from the Pitched row,'
    "0.2447144981\n"
    'Foundation Wall,"FB, R5",,Finished Basement,R9,"Copied from FB, R5",'
    "1.2905439903\n"
)


def _closed_gap_defaults() -> ParsedDefaults:
    """The shipped defaults with the two envelope construction-table gaps the
    `base.xml` and `bldg0176227` fixtures hit closed. The relaxed lookup would
    otherwise warn on each gap and degrade the home's fleet status, masking the
    mechanic under test; closing the gaps keeps the home clean without changing
    the assembled RC."""
    boundary = (HARES_DEFAULTS / "envelope" / "Envelope Boundary Types.csv").read_text()
    return ParsedDefaults(
        str(HARES_DEFAULTS),
        files={
            "envelope/Envelope Boundary Types.csv": boundary + _CLOSED_GAP_BOUNDARY_ROWS
        },
    )


def test_closed_gap_defaults_preserve_the_relaxed_fallback_layers() -> None:
    """The overlay closes the roof filter gap without changing its RC stack."""
    home = RESSTOCK_FIXTURES / "bldg0176227"
    config = SimulationConfig(start_time="2018-01-01T00:00:00", duration=300, time_res=60)
    relaxed = Dwelling.from_hpxml(
        str(home / "home.xml"),
        str(home / "in.schedules.csv"),
        str(RESSTOCK_FIXTURE_WEATHER / "G0600770_2018.csv"),
        config=config,
        defaults=str(HARES_DEFAULTS),
    )
    closed = Dwelling.from_hpxml(
        str(home / "home.xml"),
        str(home / "in.schedules.csv"),
        str(RESSTOCK_FIXTURE_WEATHER / "G0600770_2018.csv"),
        config=config,
        defaults=_closed_gap_defaults(),
    )

    def layers(model: dict) -> list[tuple[str, list[tuple[float, float]]]]:
        return [
            (
                boundary["id"],
                [(layer["r_m2k_w"], layer["c_j_m2k"]) for layer in boundary["layers"]],
            )
            for boundary in model["boundaries"]
        ]

    relaxed_model = relaxed.resolved_model()
    closed_model = closed.resolved_model()
    assert any("envelope_lut.unmatched_filter" in w for w in relaxed_model["warnings"])
    assert closed_model["warnings"] == []
    assert layers(closed_model) == layers(relaxed_model)


def _schedule_with_unread_column(dest: Path) -> Path:
    """The stock schedule with one added column `unread_load` (every value
    0.0), which no mapping reads: the run carries the unmapped-column
    `Warning`."""
    stock = (EXAMPLES / "BEopt_example_schedule.csv").read_text()
    lines = stock.splitlines()
    out = [lines[0] + ",unread_load"]
    out.extend(line + ",0.0" for line in lines[1:])
    dest.write_text("\n".join(out) + "\n")
    return dest


def _base_home(tmp_path: Path, bldg_id: int, schedule: Path) -> DwellingConfig:
    """The base fixture at 24 h and 900 s over the given schedule."""
    fixture = ROOT / "tests" / "fixtures" / "hpxml" / "ochre_samples" / "base.xml"
    return DwellingConfig(
        hpxml=str(fixture),
        schedule=str(schedule),
        weather=str(EXAMPLES / "USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        config=SimulationConfig(start_time="2019-01-01T00:00:00", duration=86400, time_res=900),
        defaults=_closed_gap_defaults(),
        bldg_id=bldg_id,
    )


@pytest.mark.slow
def test_zero_ok_weight_raises_with_every_home(tmp_path: Path) -> None:
    """A fleet whose every home is degraded raises the simulation error:
    the counts are in the message and the homes table is the exception's
    `homes` attribute, holding both building ids with status `degraded`
    and a reason naming the unread column."""
    from hares._hares import HaresSimulationError

    unread = _schedule_with_unread_column(tmp_path / "unread_load_schedule.csv")
    fleet = PyFleet.from_buildings([
        _base_home(tmp_path, 1, unread),
        _base_home(tmp_path, 2, unread),
    ])

    with pytest.raises(HaresSimulationError, match="ok weight is zero") as info:
        fleet.simulate(_hourly_fleet_report())
    message = str(info.value)
    assert "0 ok" in message
    assert "2 degraded" in message
    assert "0 failed" in message
    # The attribute is set by the binding on the raised instance, so it
    # is read dynamically: the class carries no homes.
    homes = getattr(info.value, "homes")  # noqa: B009
    assert homes["bldg_id"].to_list() == [1, 2]
    assert homes["status"].to_list() == ["degraded", "degraded"]
    for reason in homes["reason"].to_list():
        assert "unread_load" in reason


def _mixed_offset_configs() -> list[DwellingConfig]:
    """The mixed-offset golden's homes: UTC-5, UTC-6 and UTC-8."""
    return [
        DwellingConfig(
            hpxml=str(ROOT / "tests/fixtures/resstock/2025.1" / home / "home.xml"),
            schedule=str(ROOT / "tests/fixtures/resstock/2025.1" / home / "in.schedules.csv"),
            weather=str(
                ROOT / "tests/fixtures/resstock/2025.1/weather" / weather
            ),
            config=SimulationConfig(
                start_time="2018-01-01T00:00:00", duration=86400, time_res=3600
            ),
            defaults=_closed_gap_defaults(),
            bldg_id=i + 1,
        )
        for i, (home, weather) in enumerate(
            [
                ("bldg0000002", "G0900090_2018.csv"),
                ("bldg0000004", "G4803030_2018.csv"),
                ("bldg0176227", "G0600770_2018.csv"),
            ]
        )
    ]


@pytest.mark.slow
def test_mixed_offset_fleet_requires_a_declared_alignment() -> None:
    """A fleet whose homes span UTC offsets fails without a declared
    alignment, naming the distinct offsets, and runs with one declared."""
    from hares import Alignment

    mixed = PyFleet.from_buildings(_mixed_offset_configs())
    with pytest.raises(ValueError, match=r"-18000"):
        mixed.simulate(_hourly_report())

    aligned = PyFleet.from_buildings(
        _mixed_offset_configs(), alignment=Alignment.instant("+00:00")
    )
    results = aligned.simulate(_hourly_report())
    assert results.n_succeeded == 3


@pytest.mark.slow
def test_local_clock_alignment_runs_the_mixed_offset_fleet() -> None:
    """The LocalClock alignment runs a fleet whose homes span UTC offsets:
    every home reduces on its own local calendar and the rows align by the
    shared naive local period start, labelled with no offset."""
    from hares import Alignment, FleetReport, Frequency, Selection

    fleet = PyFleet.from_buildings(
        _mixed_offset_configs(), alignment=Alignment.local_clock()
    )
    report = FleetReport(
        Selection.named(["Total Electric Power (kW)"]), Frequency.hourly()
    )
    results = fleet.simulate(report)
    assert results.n_succeeded == 3
    assert results.aggregate.table().height == 24
    first = results.aggregate.table()["Time"][0]
    assert first == datetime.datetime(2018, 1, 1, 0, 0), (
        "the first Time is the homes' shared local wall clock, a naive "
        "datetime (the fleet's Time is a naive Timestamp, B-12)"
    )


def test_fleet_result_zone_metrics_maps_building_to_zone_records() -> None:
    """A fleet home built through ``DwellingConfig.zone_manifest`` runs
    multi-zone and exposes its per-zone metrics under its building id, while
    the homes table and coverage stay unchanged."""
    from hares import FleetReport, Frequency, Selection, ZoneMetrics

    config = DwellingConfig(
        hpxml=multizone_hpxml(),
        schedule=SCHEDULE,
        weather=WEATHER,
        config=SimulationConfig(
            start_time="2019-01-01T00:00:00",
            duration=600,
            time_res=600,
            warmup=None,
            metrics=True,
        ),
        defaults=str(HARES_DEFAULTS),
        bldg_id=5,
        zone_manifest=multizone_manifest(),
    )
    fleet = PyFleet.from_buildings([config])
    results = fleet.simulate(FleetReport(Selection.verbosity(0), Frequency.hourly()))

    assert results.n_succeeded == 1
    assert results.coverage.weight_ok == 1.0
    assert results.homes.table().height == 1
    assert_type(results.zone_metrics, dict[int, dict[str, ZoneMetrics]])
    zone_metrics = results.zone_metrics
    assert list(zone_metrics) == [5]
    assert list(zone_metrics[5]) == ["attic", "living", "sunroom"]
    living = zone_metrics[5]["living"]
    assert isinstance(living, ZoneMetrics)
    assert living.display_name == "Living"
    assert living.comfort_hours is not None
    assert zone_metrics[5]["sunroom"].comfort_hours is None
    assert zone_metrics[5]["attic"].comfort_hours is None

    no_metrics = DwellingConfig(
        hpxml=multizone_hpxml(),
        schedule=SCHEDULE,
        weather=WEATHER,
        config=SimulationConfig(
            start_time="2019-01-01T00:00:00",
            duration=600,
            time_res=600,
            warmup=None,
            metrics=False,
        ),
        defaults=str(HARES_DEFAULTS),
        bldg_id=6,
        zone_manifest=multizone_manifest(),
    )
    assert PyFleet.from_buildings([no_metrics]).simulate(
        FleetReport(Selection.verbosity(0), Frequency.hourly())
    ).zone_metrics == {}


def test_fleet_result_zone_metrics_rejects_duplicate_building_ids() -> None:
    """Two homes may share a building id, but one nested mapping entry cannot
    represent both homes' metrics; the read-back fails rather than dropping one."""
    from hares import FleetReport, Frequency, Selection

    manifests = [multizone_manifest(), multizone_manifest()]
    second_zones = manifests[1].get("zones")
    assert second_zones is not None
    second_zones[0]["display_name"] = "Bedroom"
    configs = [
        DwellingConfig(
            hpxml=multizone_hpxml(),
            schedule=SCHEDULE,
            weather=WEATHER,
            config=SimulationConfig(
                start_time="2019-01-01T00:00:00",
                duration=600,
                time_res=600,
                warmup=None,
                metrics=True,
            ),
            defaults=str(HARES_DEFAULTS),
            bldg_id=5,
            zone_manifest=manifest,
        )
        for manifest in manifests
    ]
    results = PyFleet.from_buildings(configs).simulate(
        FleetReport(Selection.verbosity(0), Frequency.hourly())
    )

    assert results.n_succeeded == 2
    assert results.homes.table().height == 2
    with pytest.raises(ValueError, match="duplicate building id 5"):
        _ = results.zone_metrics

def test_fleet_shard_plan_contiguous_and_shard_slicing(tmp_path: Path) -> None:
    from hares import Fleet, FleetShardPlan, FleetShardSpec

    plan = FleetShardPlan.contiguous(5, 2)
    assert plan.home_count == 5
    assert plan.shard_count == 2
    ranges = plan.ranges
    assert len(ranges) == 2
    assert all(isinstance(spec, FleetShardSpec) for spec in ranges)
    assert [
        (
            spec.shard_index,
            spec.shard_count,
            spec.home_range.start,
            spec.home_range.stop,
        )
        for spec in ranges
    ] == [(0, 2, 0, 3), (1, 2, 3, 5)]
    assert plan.shard_of(0) == ranges[0]
    last_spec = plan.shard_of(4)
    assert last_spec is not None
    assert last_spec.shard_index == 1
    assert plan.shard_of(5) is None

    for homes, shards in [(0, 1), (1, 0), (2, 3), (-1, 1), (1, -1), (True, 1)]:
        with pytest.raises(ValueError):
            FleetShardPlan.contiguous(cast("Any", homes), cast("Any", shards))

    fleet_dir = tmp_path / "fleet"
    fleet_dir.mkdir()
    fleet = _build_simulatable_fleet(fleet_dir, 3)
    sliced = fleet.shard(FleetShardPlan.contiguous(3, 2).ranges[1])
    assert_type(sliced, Fleet)
    assert len(sliced) == 1


def test_fleet_simulate_to_fragment_publishes_manifest_and_summary(
    tmp_path: Path,
) -> None:
    import hashlib
    import json

    from hares import FleetMemoryUsage, FleetRunSummary, FleetShardPlan

    def make_fleet(name: str, count: int) -> PyFleet:
        output = tmp_path / name
        output.mkdir()
        return _build_simulatable_fleet(output, count)

    report = _hourly_report()
    fleet = make_fleet("fleet0", 2)
    calls: list[tuple[int, int]] = []
    target0 = tmp_path / "fragment0"
    summary = fleet.simulate_to_fragment(
        report,
        target0,
        n_threads=1,
        chunk_size=1,
        progress=lambda completed, total: calls.append((completed, total)),
        shard_index=0,
        shard_count=2,
        memory_budget_bytes=1_000_000_000,
        per_dwelling_bytes=4_096,
        fixed_reserve_bytes=128,
    )
    assert isinstance(summary, FleetRunSummary)
    assert summary.homes == 1
    assert summary.n_succeeded == 1
    assert summary.n_failed == 0
    assert summary.effective_chunk_size == 1
    assert sorted(completed for completed, _ in calls) == [1]
    usage = summary.memory_usage
    assert isinstance(usage, FleetMemoryUsage)
    assert usage.homes == 1
    assert usage.live_home_count == 0
    assert usage.shared_input_bytes == 0
    assert usage.live_home_bytes == 0
    assert usage.fold_bytes == 0
    assert usage.checkpoint_bytes == 0
    assert usage.budget_bytes == 1_000_000_000
    assert usage.fixed_reserve_bytes == 128
    assert usage.per_dwelling_charge_bytes == 4_096
    with pytest.raises(AttributeError):
        cast("Any", summary).memory_usage = None

    manifest = json.loads((target0 / "manifest.json").read_text())
    assert manifest["format_version"] == 1
    assert manifest["shard_index"] == 0
    assert manifest["shard_count"] == 2
    assert manifest["first_home"] == 0
    assert manifest["home_count"] == 1
    assert manifest["complete"] is True
    assert manifest["declared_alignment"]["kind"] == "undeclared"
    assert manifest["report_frequency"] == "hourly"
    assert len(manifest["schema_digest"]) == 64
    assert [entry["path"] for entry in manifest["files"]] == [
        "aggregate.arrow",
        "covered_weight.arrow",
        "fields.arrow",
        "homes.arrow",
        "periods.arrow",
        "values.arrow",
    ]
    for entry in manifest["files"]:
        payload = (target0 / entry["path"]).read_bytes()
        assert entry["byte_len"] == len(payload)
        assert entry["sha256"] == hashlib.sha256(payload).hexdigest()
    assert sorted(path.name for path in target0.iterdir()) == [
        "aggregate.arrow",
        "covered_weight.arrow",
        "fields.arrow",
        "homes.arrow",
        "manifest.json",
        "periods.arrow",
        "values.arrow",
    ]

    fleet1 = make_fleet("fleet1", 2)
    target1 = tmp_path / "fragment1"
    fleet1.simulate_to_fragment(
        report, target1, shard_index=1, shard_count=2
    )
    manifest1 = json.loads((target1 / "manifest.json").read_text())
    assert manifest1["shard_index"] == 1
    assert manifest1["shard_count"] == 2
    assert manifest1["first_home"] == 1
    assert manifest1["home_count"] == 1

    plan = FleetShardPlan.contiguous(2, 2)
    spec = plan.ranges[1]
    fleet2 = make_fleet("fleet2", 2)
    sliced = fleet2.shard(spec)
    target2 = tmp_path / "fragment2"
    sliced.simulate_to_fragment(report, target2, shard=spec)
    manifest2 = json.loads((target2 / "manifest.json").read_text())
    assert manifest2["shard_index"] == 1
    assert manifest2["shard_count"] == 2
    assert manifest2["first_home"] == 1
    assert manifest2["home_count"] == 1


def test_fleet_simulate_to_fragment_rejects_invalid_combinations_and_existing_target(
    tmp_path: Path,
) -> None:
    from hares import FleetShardPlan
    from hares._hares import HaresSimulationError

    output = tmp_path / "fleet"
    output.mkdir()
    fleet = _build_simulatable_fleet(output, 2)
    report = _hourly_report()
    spec = FleetShardPlan.contiguous(2, 2).ranges[0]
    invalid_kwargs: list[dict[str, object]] = [
        {"shard_index": 0},
        {"shard_count": 2},
        {"shard_index": 0, "shard_count": 2, "shard": spec},
        {"shard_index": -1, "shard_count": 2},
        {"shard_index": 2, "shard_count": 2},
        {"shard_index": 0, "shard_count": 0},
        {"home_index_offset": -1},
        {"home_index_offset": True},
        {"memory_budget_bytes": 0},
        {"per_dwelling_bytes": 1_000},
        {"memory_budget_bytes": 1_000, "fixed_reserve_bytes": -1},
    ]
    for index, kwargs in enumerate(invalid_kwargs):
        target = tmp_path / f"invalid-{index}"
        with pytest.raises(ValueError):
            fleet.simulate_to_fragment(
                report, target, **cast("dict[str, Any]", kwargs)
            )
        assert not target.exists(), f"invalid kwargs {kwargs!r} must not create {target}"

    existing = tmp_path / "existing"
    existing.mkdir()
    (existing / "marker.txt").write_text("keep")
    with pytest.raises(HaresSimulationError):
        fleet.simulate_to_fragment(report, existing)
    assert (existing / "marker.txt").read_text() == "keep"
    assert not (existing / "manifest.json").exists()


def test_fleet_merge_shards_matches_single_process_and_wraps_tables(
    tmp_path: Path,
) -> None:
    from hares import FleetMergedResult, FleetShardPlan
    from hares._hares import FleetTable

    def make_fleet(name: str) -> PyFleet:
        output = tmp_path / name
        output.mkdir()
        return _build_simulatable_fleet(output, 3)

    report = _hourly_report()
    reference = make_fleet("reference").simulate(report)
    producer = make_fleet("producer")
    fragments: list[Path] = []
    for shard_index in range(2):
        target = tmp_path / f"fragment-{shard_index}"
        producer.simulate_to_fragment(
            report,
            target,
            shard_index=shard_index,
            shard_count=2,
            chunk_size=1,
        )
        fragments.append(target)

    plan = FleetShardPlan.contiguous(3, 2)
    merged = plan.merge_shards(report, fragments)
    assert_type(merged, FleetMergedResult)
    assert merged.aggregate.table().equals(reference.aggregate.table())
    assert merged.covered_weight.table().equals(reference.covered_weight.table())
    assert merged.homes.table().equals(reference.homes.table())
    assert merged.coverage.weight_ok == reference.coverage.weight_ok
    assert merged.n_succeeded == reference.n_succeeded
    assert merged.n_degraded == 0
    assert merged.n_failed == 0
    assert isinstance(merged.aggregate, FleetTable)
    with pytest.raises(AttributeError):
        cast("Any", merged).n_succeeded = 0

    convenience = producer.merge_shards(
        report,
        [str(path) for path in fragments],
        memory_budget_bytes=1_000_000_000,
        fixed_reserve_bytes=128,
    )
    assert convenience.homes.table().equals(reference.homes.table())


def test_fleet_merge_shards_rejects_invalid_kwargs_and_validation_errors(
    tmp_path: Path,
) -> None:
    from hares import FleetShardPlan
    from hares._hares import HaresSimulationError

    output = tmp_path / "fleet"
    output.mkdir()
    fleet = _build_simulatable_fleet(output, 2)
    report = _hourly_report()
    fragments: list[Path] = []
    for shard_index in range(2):
        target = tmp_path / f"fragment-{shard_index}"
        fleet.simulate_to_fragment(
            report, target, shard_index=shard_index, shard_count=2
        )
        fragments.append(target)
    plan = FleetShardPlan.contiguous(2, 2)

    invalid_kwargs: list[dict[str, object]] = [
        {"memory_budget_bytes": True},
        {"memory_budget_bytes": 0},
        {"memory_budget_bytes": -1},
        {"memory_budget_bytes": 1 << 200},
        {"fixed_reserve_bytes": 128},
        {"fixed_reserve_bytes": -1},
        {"memory_budget_bytes": 1_000, "fixed_reserve_bytes": -1},
        {"per_dwelling_bytes": 4_096},
    ]
    for kwargs in invalid_kwargs:
        with pytest.raises((TypeError, ValueError)):
            plan.merge_shards(
                report, fragments, **cast("dict[str, Any]", kwargs)
            )

    with pytest.raises(HaresSimulationError) as tiny:
        plan.merge_shards(report, fragments, memory_budget_bytes=1)
    assert getattr(tiny.value, "component") == "results"  # noqa: B009  # structured exception attributes are attached dynamically in the binding

    with pytest.raises(ValueError):
        plan.merge_shards(report, fragments[:1])

    manifest_path = fragments[0] / "manifest.json"
    manifest = json.loads(manifest_path.read_text())
    manifest["format_version"] = 2
    manifest_path.write_text(json.dumps(manifest))
    with pytest.raises(ValueError):
        plan.merge_shards(report, fragments)


def test_fleet_merge_shards_zero_weight_and_raise_on_failure(tmp_path: Path) -> None:
    from hares import FleetShardPlan
    from hares._hares import HaresSimulationError

    report = _hourly_report()
    bad_configs = [
        DwellingConfig(
            hpxml=str(tmp_path / "missing.xml"),
            schedule=str(EXAMPLES / "BEopt_example_schedule.csv"),
            weather=str(tmp_path / "missing.epw"),
            config=SimulationConfig(
                start_time="2019-01-01T00:00:00", duration=3600, time_res=60
            ),
            bldg_id=bid,
        )
        for bid in (1, 2)
    ]
    failed = PyFleet.from_buildings(bad_configs)
    fragments: list[Path] = []
    for shard_index in range(2):
        target = tmp_path / f"failed-{shard_index}"
        failed.simulate_to_fragment(
            report, target, shard_index=shard_index, shard_count=2
        )
        fragments.append(target)
    plan = FleetShardPlan.contiguous(2, 2)
    with pytest.raises(
        HaresSimulationError, match="ok weight is zero: 0 ok home\\(s\\), 0 degraded, 2 failed"
    ) as zero:
        plan.merge_shards(report, fragments, raise_on_failure=True)
    homes = getattr(zero.value, "homes")  # noqa: B009  # structured exception attributes are attached dynamically in the binding
    assert homes.height == 2
    assert homes["periods_folded"].to_list() == [0, 0]

    good_config = DwellingConfig(
        hpxml=str(EXAMPLES / "BEopt_example.xml"),
        schedule=str(EXAMPLES / "BEopt_example_schedule.csv"),
        weather=str(EXAMPLES / "USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        config=SimulationConfig(
            start_time="2019-01-01T00:00:00",
            duration=3600,
            time_res=60,
            reports=[ReportSpec("frame", Selection.verbosity(0), Destination.memory())],
        ),
        bldg_id=1,
    )
    bad = DwellingConfig(
        hpxml=str(tmp_path / "missing.xml"),
        schedule=str(EXAMPLES / "BEopt_example_schedule.csv"),
        weather=str(tmp_path / "missing.epw"),
        config=SimulationConfig(
            start_time="2019-01-01T00:00:00", duration=3600, time_res=60
        ),
        bldg_id=2,
    )
    mixed_fleet = PyFleet.from_buildings([good_config, bad])
    mixed_fragments: list[Path] = []
    for shard_index in range(2):
        target = tmp_path / f"mixed-{shard_index}"
        mixed_fleet.simulate_to_fragment(
            report, target, shard_index=shard_index, shard_count=2
        )
        mixed_fragments.append(target)
    with pytest.raises(HaresSimulationError) as raised:
        plan.merge_shards(report, mixed_fragments, raise_on_failure=True)
    failures = getattr(raised.value, "failures")  # noqa: B009  # structured exception attributes are attached dynamically in the binding
    assert len(failures) == 1 and failures[0].startswith("home 2: ")


def test_assembled_budgeted_checkpoint_fleet_snapshot_and_shard_merge_workflow(
    tmp_path: Path,
) -> None:
    """The combined fleet workflow through the production Python entry points:
    binary single-dwelling checkpoints, budgeted resident fleet snapshots
    restored bitwise, and budgeted sharded fragments merged to the unbudgeted
    single-process Fleet result, with clean fragment directories on success
    and closed failures on injected read/write and budget errors."""
    import struct

    from conftest import make_dwelling
    from steppable_fleet_helpers import step_keys

    from hares import FleetShardPlan, SteppableFleet
    from hares._hares import HaresSimulationError
    from hares._hares_types import StepResult

    def bitwise_step(step: StepResult) -> tuple[tuple[str, object], ...]:
        return tuple(
            sorted(
                (key, struct.pack("<d", value) if isinstance(value, float) else value)
                for key, value in step.items()
            )
        )

    # Binary single-dwelling checkpoint: opt-in frame, auto-detected restore,
    # bitwise continuation through the staged thermal restore.
    source = make_dwelling(duration_s=1800, time_res_s=300, seed=11)
    for _ in range(2):
        source.step()
    binary = bytes(source.save_checkpoint(format="binary"))
    assert binary.startswith(b"HARESDC\0")
    forward = [bitwise_step(source.step()) for _ in range(2)]
    resumed = make_dwelling(duration_s=1800, time_res_s=300, seed=11)
    resumed.load_state(binary)
    assert [bitwise_step(resumed.step()) for _ in range(2)] == forward

    # Budgeted resident fleet snapshot/restore against an unbudgeted twin.
    configs = [
        DwellingConfig(
            hpxml=str(EXAMPLES / "BEopt_example.xml"),
            schedule=str(EXAMPLES / "BEopt_example_schedule.csv"),
            weather=str(EXAMPLES / "USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
            config=SimulationConfig(
                start_time="2019-01-01T00:00:00",
                duration=3600,
                time_res=900,
                physics_profile="fast",
            ),
            bldg_id=index + 1,
        )
        for index in range(2)
    ]
    unbudgeted = SteppableFleet.from_configs(configs, n_threads=0)
    budgeted = SteppableFleet.from_configs(
        configs,
        n_threads=2,
        memory_budget_bytes=1_000_000_000,
    )
    usage = budgeted.memory_usage()
    assert usage.budget_bytes == 1_000_000_000
    assert (
        usage.accounted_bytes + usage.fixed_reserve_bytes <= usage.budget_bytes
    )
    assert step_keys(budgeted) == step_keys(unbudgeted)
    frame = budgeted.snapshot_state()
    assert frame[:8] == b"HARESFS\0"
    forward_fleet = step_keys(unbudgeted)
    assert step_keys(budgeted) == forward_fleet
    budgeted.restore_state(frame)
    assert step_keys(budgeted) == forward_fleet

    # Budgeted sharded fragment production and coordinator merge parity.
    report = _hourly_report()

    def make_fleet(name: str, count: int) -> PyFleet:
        output = tmp_path / name
        output.mkdir()
        return _build_simulatable_fleet(output, count)

    reference = make_fleet("assembled-reference", 4).simulate(report)
    producer = make_fleet("assembled-producer", 4)
    plan = FleetShardPlan.contiguous(4, 2)
    fragments: list[Path] = []
    expected_files = [
        "aggregate.arrow",
        "covered_weight.arrow",
        "fields.arrow",
        "homes.arrow",
        "manifest.json",
        "periods.arrow",
        "values.arrow",
    ]
    for spec in plan.ranges:
        target = tmp_path / f"assembled-fragment-{spec.shard_index}"
        summary = producer.shard(spec).simulate_to_fragment(
            report,
            target,
            shard=spec,
            chunk_size=1,
            memory_budget_bytes=1_000_000_000,
            fixed_reserve_bytes=128,
        )
        assert summary.homes == len(spec.home_range)
        assert sorted(path.name for path in target.iterdir()) == expected_files
        fragments.append(target)
    merged = plan.merge_shards(
        report,
        fragments,
        memory_budget_bytes=1_000_000_000,
        fixed_reserve_bytes=128,
    )
    assert merged.aggregate.table().equals(reference.aggregate.table())
    assert merged.covered_weight.table().equals(reference.covered_weight.table())
    assert merged.homes.table().equals(reference.homes.table())
    assert merged.coverage.weight_ok == reference.coverage.weight_ok
    assert merged.n_succeeded == reference.n_succeeded

    # Repeated success cycles leave no temporary files behind.
    for cycle in range(2):
        target = tmp_path / f"assembled-cycle-{cycle}"
        producer.simulate_to_fragment(
            report,
            target,
            shard_index=0,
            shard_count=2,
            memory_budget_bytes=1_000_000_000,
        )
        assert sorted(path.name for path in target.iterdir()) == expected_files

    # Injected fragment read I/O error: a listed file disappears before merge.
    missing = fragments[0] / "values.arrow"
    missing.unlink()
    with pytest.raises(ValueError):
        plan.merge_shards(report, fragments)

    # Injected fragment write I/O error: the target lives under a regular file.
    blocked_parent = tmp_path / "assembled-blocked-parent"
    blocked_parent.write_text("not a directory")
    blocked_target = blocked_parent / "fragment"
    with pytest.raises(HaresSimulationError):
        producer.simulate_to_fragment(report, blocked_target, shard_index=0, shard_count=2)
    assert not blocked_target.exists()

    # Budget refusal on fragment production leaves no partial staging directory.
    refused_target = tmp_path / "assembled-refused"
    with pytest.raises(HaresSimulationError):
        producer.simulate_to_fragment(
            report,
            refused_target,
            shard_index=0,
            shard_count=2,
            memory_budget_bytes=1,
        )
    assert not refused_target.exists()
