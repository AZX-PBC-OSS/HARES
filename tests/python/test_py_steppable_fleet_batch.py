"""Tests for SteppableFleet.from_hpxml_batch, ZIP voltage toggle, handles, and validation."""

from __future__ import annotations

import shutil
import tomllib
from collections.abc import Callable
from pathlib import Path

import pytest
from steppable_fleet_helpers import (
    BASE_HPXML,
    BATCH_START,
    BATCH_VOLTAGES,
    BEOPT_HPXML,
    BEOPT_SCHEDULE,
    DENVER_EPW,
    EXAMPLES,
    PACKAGED_DEFAULTS,
    batch_fleet,
    entry_key,
    hvac_free_hpxml_text,
    step_keys,
)

from hares import (
    DwellingBlueprint,
    DwellingConfig,
    ParsedDefaults,
    ParsedHpxml,
    ParsedSchedule,
    ParsedWeather,
    SimulationConfig,
    SteppableFleet,
)
from hares._hares import HaresSimulationError
from hares._hares_types import PhysicsProfileName

_TWO_HOMES = [str(BEOPT_HPXML), str(BEOPT_HPXML)]

# An always-on event load, so a custom defaults row for the Microwave class
# reaches active power on the first step without a random draw.
_ALWAYS_ON_MICROWAVE = (
    "<Microwave><SystemIdentifier id='Microwave1'/><extension>"
    "<active_power_w>1000.0</active_power_w>"
    "<active_duration_s>1800</active_duration_s>"
    "<cooldown_duration_s>0</cooldown_duration_s>"
    "<event_window_source>constant</event_window_source>"
    "<event_probability_source>constant</event_probability_source>"
    "<event_probability_constant>1.0</event_probability_constant>"
    "<sensible_gain_fraction>0.0</sensible_gain_fraction>"
    "<latent_gain_fraction>0.0</latent_gain_fraction>"
    "</extension></Microwave>"
)


def _voltage_sweep(fleet: SteppableFleet, dwelling_index: int = 0) -> list[tuple[float, float]]:
    """The dwelling's active and reactive power at each voltage, each step
    run from the same captured state so the bus voltage is the only
    difference between readings."""
    state = fleet.snapshot_state()
    readings: list[tuple[float, float]] = []
    for voltage in BATCH_VOLTAGES:
        fleet.restore_state(state)
        fleet.set_grid_voltage_all(voltage)
        result = fleet.step()[dwelling_index].get("result")
        assert result is not None, "the batch fixture's first step succeeds"
        assert "reactive_power_var" in result
        readings.append((result["net_electric_power_w"], result["reactive_power_var"]))
    return readings


def _equipment_power_w(fleet: SteppableFleet, dwelling_index: int, name: str) -> float:
    equipment = fleet.telemetry(dwelling_index).equipment()
    names = equipment["names"]
    assert name in names, f"the fixture builds {name}"
    return float(equipment["power_w"][names.index(name)])


def _defaults_with_voltage_dependent_microwave() -> ParsedDefaults:
    """The packaged table with every canonical row at constant power and one
    voltage-dependent custom row for the Microwave class, which is not a
    canonical ZIP class: only the custom row can drive a CVR response."""
    rows = tomllib.loads((PACKAGED_DEFAULTS / "zip_parameters.toml").read_text())
    constant = {"zp": 0.0, "ip": 0.0, "pp": 1.0, "zq": 0.0, "iq": 0.0, "pq": 1.0}
    for row in rows.values():
        row.update(constant)
    rows["microwave"] = {
        "zp": 0.5,
        "ip": 0.5,
        "pp": 0.0,
        "zq": 0.5,
        "iq": 0.5,
        "pq": 0.0,
        "pf": 0.9,
    }
    text = "\n\n".join(
        "\n".join([f"[{name}]", *(f"{field} = {value}" for field, value in row.items())])
        for name, row in rows.items()
    )
    return ParsedDefaults(str(PACKAGED_DEFAULTS), {"zip_parameters.toml": text})


def _microwave_fleet(*, enable_zip_voltage: bool) -> SteppableFleet:
    text = hvac_free_hpxml_text()
    injected = text.replace("</Appliances>", _ALWAYS_ON_MICROWAVE + "</Appliances>")
    assert injected != text, "the fixture declares an Appliances section"
    return SteppableFleet.from_hpxml_batch(
        [ParsedHpxml.from_text(injected)],
        str(DENVER_EPW),
        start_time=BATCH_START,
        duration=3600,
        defaults=_defaults_with_voltage_dependent_microwave(),
        enable_zip_voltage=enable_zip_voltage,
    )


def _microwave_voltage_sweep(fleet: SteppableFleet) -> list[tuple[float, float]]:
    state = fleet.snapshot_state()
    readings: list[tuple[float, float]] = []
    for voltage in BATCH_VOLTAGES:
        fleet.restore_state(state)
        fleet.set_grid_voltage_all(voltage)
        result = fleet.step()[0].get("result")
        assert result is not None, "the batch fixture's first step succeeds"
        assert "reactive_power_var" in result
        readings.append(
            (_equipment_power_w(fleet, 0, "Microwave"), result["reactive_power_var"])
        )
    return readings


def test_from_hpxml_batch_zip_voltage_toggle_drives_active_and_reactive_cvr() -> None:
    """The default ZIP table responds to voltage in both active and reactive
    power; ``enable_zip_voltage=False`` makes every class constant power, so
    the identical sweep leaves both readings unchanged."""
    cvr = _voltage_sweep(batch_fleet(enable_zip_voltage=True))
    flat = _voltage_sweep(batch_fleet(enable_zip_voltage=False))
    defaulted = _voltage_sweep(
        SteppableFleet.from_hpxml_batch(
            [ParsedHpxml.from_text(hvac_free_hpxml_text())],
            str(DENVER_EPW),
            start_time=BATCH_START,
            duration=3600,
        )
    )
    assert defaulted == cvr, "enable_zip_voltage defaults to the voltage-dependent table"

    active = [reading[0] for reading in cvr]
    reactive = [reading[1] for reading in cvr]
    assert active[0] < active[1] < active[2], f"active CVR response: {active}"
    assert len(set(reactive)) == 3, f"reactive CVR response: {reactive}"

    assert len({reading[0] for reading in flat}) == 1, f"constant active power: {flat}"
    assert len({reading[1] for reading in flat}) == 1, f"constant reactive power: {flat}"
    assert flat != cvr, "the toggle changed the fleet's voltage response"


def test_from_hpxml_batch_zip_toggle_covers_a_custom_defaults_row() -> None:
    """A custom ``zip_parameters.toml`` row (Microwave, not a canonical ZIP
    class) drives the CVR response when voltage dependence is enabled and is
    rewritten to constant active and reactive power when it is disabled."""
    cvr = _microwave_voltage_sweep(_microwave_fleet(enable_zip_voltage=True))
    flat = _microwave_voltage_sweep(_microwave_fleet(enable_zip_voltage=False))

    microwave = [reading[0] for reading in cvr]
    reactive = [reading[1] for reading in cvr]
    assert microwave[0] > 0.0, "the custom row's equipment draws power"
    assert microwave[0] < microwave[1] < microwave[2], f"custom-row CVR response: {microwave}"
    assert len(set(reactive)) == 3, f"custom-row reactive response: {reactive}"

    assert len({reading[0] for reading in flat}) == 1, f"constant custom-row power: {flat}"
    assert len({reading[1] for reading in flat}) == 1, f"constant reactive power: {flat}"
    assert flat[0][1] > 0.0, "reactive power is present, so its constancy is meaningful"


@pytest.mark.parametrize("handle", [False, True], ids=["path", "parsed-handle"])
def test_from_hpxml_batch_broadcasts_one_weather_over_every_home(handle: bool) -> None:
    weather: str | ParsedWeather = (
        ParsedWeather.from_path(str(DENVER_EPW)) if handle else str(DENVER_EPW)
    )
    fleet = SteppableFleet.from_hpxml_batch(
        _TWO_HOMES, weather, start_time=BATCH_START, duration=1800
    )

    assert len(fleet) == 2
    entries = fleet.step()
    assert [entry["bldg_id"] for entry in entries] == [0, 1]
    assert all(entry["ok"] for entry in entries)


def test_from_hpxml_batch_accepts_a_per_home_weather_sequence() -> None:
    fleet = SteppableFleet.from_hpxml_batch(
        _TWO_HOMES,
        [str(DENVER_EPW), ParsedWeather.from_path(str(DENVER_EPW))],
        start_time=BATCH_START,
        duration=1800,
    )

    assert len(fleet) == 2
    entries = fleet.step()
    assert [entry["bldg_id"] for entry in entries] == [0, 1]
    assert all(entry["ok"] for entry in entries)


@pytest.mark.parametrize(
    "detached_source",
    ["hpxml", "weather", "schedule", "defaults"],
)
@pytest.mark.parametrize("enable_zip_voltage", [True, False])
def test_from_hpxml_batch_reuses_parsed_handles_after_source_removal(
    tmp_path: Path, detached_source: str, enable_zip_voltage: bool
) -> None:
    """A parsed handle owns its parse, so batch construction does not read
    the path it was parsed from again, with either voltage setting."""
    hpxml: list[str | ParsedHpxml] = [str(BEOPT_HPXML)]
    weather: str | ParsedWeather = str(DENVER_EPW)
    schedule: str | ParsedSchedule = str(BEOPT_SCHEDULE)
    defaults: str | ParsedDefaults = str(PACKAGED_DEFAULTS)

    if detached_source == "hpxml":
        source = tmp_path / "home.xml"
        shutil.copy(BEOPT_HPXML, source)
        handle = ParsedHpxml.from_path(str(source))
        source.unlink()
        hpxml = [handle]
    elif detached_source == "weather":
        source = tmp_path / "weather.epw"
        shutil.copy(DENVER_EPW, source)
        handle = ParsedWeather.from_path(str(source))
        source.unlink()
        weather = handle
    elif detached_source == "schedule":
        source = tmp_path / "schedule.csv"
        shutil.copy(BEOPT_SCHEDULE, source)
        handle = ParsedSchedule.from_path(
            str(source), weather_meta=ParsedWeather.from_path(str(DENVER_EPW))
        )
        source.unlink()
        schedule = handle
    else:
        source = tmp_path / "defaults"
        shutil.copytree(PACKAGED_DEFAULTS, source)
        handle = ParsedDefaults(str(source))
        shutil.rmtree(source)
        defaults = handle

    fleet = SteppableFleet.from_hpxml_batch(
        hpxml,
        weather,
        schedule_paths=schedule,
        defaults=defaults,
        start_time=BATCH_START,
        duration=1800,
        enable_zip_voltage=enable_zip_voltage,
    )

    assert len(fleet) == 1
    assert fleet.step()[0]["ok"] is True


def test_from_hpxml_batch_accepts_a_generated_schedule_handle() -> None:
    """A generated schedule exposed by a blueprint is a valid
    ``ParsedSchedule``, not an empty CSV source."""
    config = SimulationConfig(start_time=BATCH_START, duration=1800)
    dwelling = DwellingBlueprint.from_hpxml(
        str(BEOPT_HPXML), None, str(DENVER_EPW), config
    ).build()
    schedule = dwelling.blueprint().parsed_inputs().schedule

    fleet = SteppableFleet.from_hpxml_batch(
        [str(BEOPT_HPXML)],
        str(DENVER_EPW),
        schedule_paths=schedule,
        config=config,
    )

    assert len(fleet) == 1
    assert fleet.step()[0]["ok"] is True


def test_from_hpxml_batch_keeps_valid_homes_when_one_source_fails() -> None:
    """One unreadable home is reported in ``build_errors`` without
    discarding the other homes, matching ``from_configs`` partial success."""
    fleet = SteppableFleet.from_hpxml_batch(
        [str(BEOPT_HPXML), str(EXAMPLES / "missing_building.xml")],
        str(DENVER_EPW),
        schedule_paths=str(BEOPT_SCHEDULE),
        start_time=BATCH_START,
        duration=1800,
        bldg_ids=[7, 8],
    )

    assert len(fleet) == 1
    assert [entry["bldg_id"] for entry in fleet.step()] == [7]
    assert len(fleet.build_errors) == 1
    assert fleet.build_errors[0]["bldg_id"] == 8
    assert "missing_building.xml" in fleet.build_errors[0]["error"]


def test_from_hpxml_batch_all_failed_error_keeps_every_cause() -> None:
    """When no home survives, source and blueprint failures both remain
    visible in the aggregate construction error."""
    with pytest.raises(ValueError) as exc_info:
        SteppableFleet.from_hpxml_batch(
            [
                str(EXAMPLES / "missing_building.xml"),
                str(EXAMPLES / "pv_battery_example.xml"),
            ],
            str(DENVER_EPW),
            schedule_paths=str(BEOPT_SCHEDULE),
            start_time=BATCH_START,
            duration=1800,
            bldg_ids=[7, 8],
            overrides=[None, {"Battery": {"totally_unknown": 1.0}}],
        )

    message = str(exc_info.value)
    assert "all dwellings failed to initialize (2 failure(s))" in message
    assert "dwelling 7:" in message
    assert "missing_building.xml" in message
    assert "dwelling 8:" in message
    assert "totally_unknown" in message


def test_from_hpxml_batch_forwards_bldg_ids_schedules_and_overrides() -> None:
    """The batch constructor forwards each per-home input to its home: the
    result is bitwise the fleet the same ``DwellingConfig`` list builds
    through ``from_configs``, and a dropped override would fail the battery's
    build outright."""
    hpxml = str(EXAMPLES / "pv_battery_example.xml")
    schedule = str(BEOPT_SCHEDULE)
    weather = str(DENVER_EPW)
    config = SimulationConfig(start_time="2019-07-01T12:00:00", duration=7200, time_res=900)
    overrides: list[dict[str, object]] = [
        {"Battery": {"bms_mode": "Manual"}},
        {
            "Battery": {
                "bms_mode": {
                    "SelfConsumption": {
                        "min_soc": 0.1,
                        "max_soc": 0.95,
                        "solar_only_charging": False,
                    }
                }
            }
        },
    ]
    bldg_ids = [7, 8]

    batch = SteppableFleet.from_hpxml_batch(
        [hpxml, hpxml],
        weather,
        schedule_paths=schedule,
        config=config,
        defaults=str(PACKAGED_DEFAULTS),
        bldg_ids=bldg_ids,
        overrides=overrides,
    )
    reference = SteppableFleet.from_configs(
        [
            DwellingConfig(
                hpxml=hpxml,
                schedule=schedule,
                weather=weather,
                config=config,
                defaults=str(PACKAGED_DEFAULTS),
                bldg_id=bldg_id,
                overrides=home_overrides,
            )
            for bldg_id, home_overrides in zip(bldg_ids, overrides, strict=True)
        ],
        n_threads=0,
    )

    assert batch.build_errors == []
    batch_first = batch.step()
    reference_first = reference.step()
    assert [entry["bldg_id"] for entry in batch_first] == bldg_ids
    assert [entry_key(entry) for entry in batch_first] == [
        entry_key(entry) for entry in reference_first
    ]
    assert step_keys(batch) == step_keys(reference)


def test_from_hpxml_batch_forwards_distinct_per_home_schedules(
    tmp_path: Path,
) -> None:
    """A schedule sequence keeps each path or handle on its own home,
    rather than broadcasting one entry or letting parsed handles change the
    positional mapping."""
    rows = BEOPT_SCHEDULE.read_text().splitlines()
    for index, row in enumerate(rows[1:], start=1):
        fields = row.split(",")
        fields[1] = "1.0"
        rows[index] = ",".join(fields)
    high_schedule = tmp_path / "high_cooking_schedule.csv"
    high_schedule.write_text("\n".join(rows) + "\n")
    weather = ParsedWeather.from_path(str(DENVER_EPW))
    high_handle = ParsedSchedule.from_path(str(high_schedule), weather_meta=weather)
    config = SimulationConfig(
        start_time=BATCH_START,
        duration=3600,
        time_res=60,
        schedule_diversity="off",
    )

    batch = SteppableFleet.from_hpxml_batch(
        _TWO_HOMES,
        weather,
        schedule_paths=[str(BEOPT_SCHEDULE), high_handle],
        config=config,
        bldg_ids=[7, 8],
    )
    low_reference = SteppableFleet.from_configs(
        [
            DwellingConfig(
                hpxml=str(BEOPT_HPXML),
                schedule=str(BEOPT_SCHEDULE),
                weather=str(DENVER_EPW),
                config=config,
                bldg_id=7,
            )
        ]
    )
    high_reference = SteppableFleet.from_configs(
        [
            DwellingConfig(
                hpxml=str(BEOPT_HPXML),
                schedule=str(high_schedule),
                weather=str(DENVER_EPW),
                config=config,
                bldg_id=8,
            )
        ]
    )

    entries = batch.step()
    assert entry_key(entries[0]) == entry_key(low_reference.step()[0])
    assert entry_key(entries[1]) == entry_key(high_reference.step()[0])
    low_result = entries[0].get("result")
    high_result = entries[1].get("result")
    assert low_result is not None and high_result is not None
    assert high_result["net_electric_power_w"] > low_result["net_electric_power_w"]


def test_from_hpxml_batch_defaults_the_timestep_to_900_seconds() -> None:
    assert batch_fleet().time_res_s() == 900.0


def test_from_hpxml_batch_honours_an_explicit_timestep() -> None:
    fleet = SteppableFleet.from_hpxml_batch(
        [str(BEOPT_HPXML)],
        str(DENVER_EPW),
        start_time=BATCH_START,
        duration=3600,
        dt_seconds=1800.0,
    )
    assert fleet.time_res_s() == 1800.0


def test_from_hpxml_batch_uses_a_supplied_config_verbatim() -> None:
    config = SimulationConfig(
        start_time=BATCH_START,
        duration=3600,
        time_res=300,
        master_seed=42,
        schedule_diversity="off",
        warmup=None,
    )
    fleet = SteppableFleet.from_hpxml_batch(
        [str(BEOPT_HPXML)], str(DENVER_EPW), config=config
    )
    reference = SteppableFleet.from_configs(
        [
            DwellingConfig(
                hpxml=str(BEOPT_HPXML),
                schedule=None,
                weather=str(DENVER_EPW),
                config=config,
            )
        ]
    )

    assert fleet.time_res_s() == 300.0
    assert fleet.total_steps() == 12
    assert step_keys(fleet) == step_keys(reference)


def test_from_hpxml_batch_broadcasts_one_physics_profile() -> None:
    """The batch constructor takes one SimulationConfig, so one profile
    reaches every built home: the fast batch matches a fast per-home build
    and differs from an accurate batch of the same homes."""

    def config(profile: PhysicsProfileName) -> SimulationConfig:
        return SimulationConfig(
            start_time=BATCH_START,
            duration=900,
            time_res=900,
            master_seed=42,
            schedule_diversity="off",
            warmup=None,
            physics_profile=profile,
        )

    fast = SteppableFleet.from_hpxml_batch(
        _TWO_HOMES, str(DENVER_EPW), config=config("fast")
    )
    fast_reference = SteppableFleet.from_configs(
        [
            DwellingConfig(
                hpxml=str(BEOPT_HPXML),
                schedule=None,
                weather=str(DENVER_EPW),
                config=config("fast"),
                bldg_id=bldg_id,
            )
            for bldg_id in (0, 1)
        ],
        n_threads=0,
    )
    accurate = SteppableFleet.from_hpxml_batch(
        _TWO_HOMES, str(DENVER_EPW), config=config("accurate")
    )

    fast_steps = step_keys(fast)
    assert fast_steps == step_keys(fast_reference)
    assert fast_steps != step_keys(accurate)


def test_from_hpxml_batch_requires_the_span_without_a_config() -> None:
    with pytest.raises(ValueError, match="start_time is required"):
        SteppableFleet.from_hpxml_batch(
            [str(BEOPT_HPXML)], str(DENVER_EPW), duration=3600
        )
    with pytest.raises(ValueError, match="duration is required"):
        SteppableFleet.from_hpxml_batch(
            [str(BEOPT_HPXML)], str(DENVER_EPW), start_time=BATCH_START
        )


@pytest.mark.parametrize(
    "call",
    [
        pytest.param(
            lambda: SteppableFleet.from_hpxml_batch(
                [str(BEOPT_HPXML)],
                str(DENVER_EPW),
                config=SimulationConfig(start_time=BATCH_START, duration=3600),
                start_time=BATCH_START,
            ),
            id="start_time",
        ),
        pytest.param(
            lambda: SteppableFleet.from_hpxml_batch(
                [str(BEOPT_HPXML)],
                str(DENVER_EPW),
                config=SimulationConfig(start_time=BATCH_START, duration=3600),
                duration=3600,
            ),
            id="duration",
        ),
        pytest.param(
            lambda: SteppableFleet.from_hpxml_batch(
                [str(BEOPT_HPXML)],
                str(DENVER_EPW),
                config=SimulationConfig(start_time=BATCH_START, duration=3600),
                dt_seconds=900.0,
            ),
            id="dt_seconds",
        ),
    ],
)
def test_from_hpxml_batch_config_excludes_the_span_keywords(
    call: Callable[[], SteppableFleet],
) -> None:
    with pytest.raises(ValueError, match="alongside config"):
        call()


@pytest.mark.parametrize(
    ("call", "match"),
    [
        pytest.param(
            lambda: SteppableFleet.from_hpxml_batch(
                [], str(DENVER_EPW), start_time=BATCH_START, duration=3600
            ),
            "at least one",
            id="empty-batch",
        ),
        pytest.param(
            lambda: SteppableFleet.from_hpxml_batch(
                str(BEOPT_HPXML), str(DENVER_EPW), start_time=BATCH_START, duration=3600
            ),
            "hpxml_paths must be a sequence",
            id="single-string-batch",
        ),
        pytest.param(
            lambda: SteppableFleet.from_hpxml_batch(
                _TWO_HOMES, [str(DENVER_EPW)], start_time=BATCH_START, duration=3600
            ),
            "expected one per HPXML document",
            id="weather_paths",
        ),
        pytest.param(
            lambda: SteppableFleet.from_hpxml_batch(
                _TWO_HOMES,
                str(DENVER_EPW),
                start_time=BATCH_START,
                duration=3600,
                schedule_paths=[str(BEOPT_SCHEDULE)],
            ),
            "expected one per HPXML document",
            id="schedule_paths",
        ),
        pytest.param(
            lambda: SteppableFleet.from_hpxml_batch(
                _TWO_HOMES,
                str(DENVER_EPW),
                start_time=BATCH_START,
                duration=3600,
                bldg_ids=[1],
            ),
            "expected one per HPXML document",
            id="bldg_ids",
        ),
        pytest.param(
            lambda: SteppableFleet.from_hpxml_batch(
                _TWO_HOMES,
                str(DENVER_EPW),
                start_time=BATCH_START,
                duration=3600,
                overrides=[None],
            ),
            "expected one per HPXML document",
            id="overrides",
        ),
    ],
)
def test_from_hpxml_batch_rejects_malformed_batches(
    call: Callable[[], SteppableFleet], match: str
) -> None:
    with pytest.raises(ValueError, match=match):
        call()


@pytest.mark.parametrize("dt_seconds", [float("nan"), float("inf"), 0.0, -900.0, 60.5])
def test_from_hpxml_batch_rejects_an_invalid_timestep(dt_seconds: float) -> None:
    with pytest.raises(ValueError, match="dt_seconds"):
        SteppableFleet.from_hpxml_batch(
            [str(BEOPT_HPXML)],
            str(DENVER_EPW),
            start_time=BATCH_START,
            duration=3600,
            dt_seconds=dt_seconds,
        )


def test_from_hpxml_batch_rejects_a_negative_thread_count() -> None:
    with pytest.raises(ValueError, match="n_threads"):
        SteppableFleet.from_hpxml_batch(
            [str(BEOPT_HPXML)],
            str(DENVER_EPW),
            start_time=BATCH_START,
            duration=3600,
            n_threads=-1,
        )


@pytest.mark.parametrize("schedule_diversity", ["on", "off"])
def test_from_hpxml_batch_parallel_preparation_matches_serial_bitwise_and_preserves_error_order(
    schedule_diversity: str,
) -> None:
    """Parallel preparation with generated schedules (``schedule_paths=None``)
    reproduces ``n_threads=1`` bitwise for both diversity modes and keeps
    mixed source and blueprint failures in exact ``0..N`` input order."""
    config = SimulationConfig(
        start_time=BATCH_START,
        duration=3600,
        time_res=900,
        schedule_diversity=schedule_diversity,
    )
    hpxml_paths = [
        str(EXAMPLES / "missing_first.xml"),
        str(BEOPT_HPXML),
        str(EXAMPLES / "pv_battery_example.xml"),
        str(BASE_HPXML),
        str(EXAMPLES / "missing_last.xml"),
    ]
    bldg_ids = [10, 11, 12, 13, 14]
    overrides: list[dict[str, object] | None] = [
        None,
        None,
        {"Battery": {"totally_unknown": 1.0}},
        None,
        None,
    ]

    serial = SteppableFleet.from_hpxml_batch(
        hpxml_paths,
        str(DENVER_EPW),
        config=config,
        bldg_ids=bldg_ids,
        overrides=overrides,
        n_threads=1,
    )
    parallel = SteppableFleet.from_hpxml_batch(
        hpxml_paths,
        str(DENVER_EPW),
        config=config,
        bldg_ids=bldg_ids,
        overrides=overrides,
        n_threads=4,
    )

    assert len(serial) == len(parallel) == 2
    assert [err["bldg_id"] for err in serial.build_errors] == [10, 12, 14]
    assert [err["bldg_id"] for err in parallel.build_errors] == [10, 12, 14]
    assert serial.build_errors == parallel.build_errors
    for _ in range(int(serial.total_steps())):
        assert step_keys(parallel) == step_keys(serial)


def test_from_hpxml_batch_memory_budget_kwargs_and_usage() -> None:
    fleet = SteppableFleet.from_hpxml_batch(
        _TWO_HOMES,
        str(DENVER_EPW),
        start_time=BATCH_START,
        duration=3600,
        memory_budget_bytes=1_000_000_000,
        fixed_reserve_bytes=1_048_576,
    )
    usage = fleet.memory_usage()
    assert usage.homes == 2
    assert usage.live_home_count == 2
    assert usage.budget_bytes == 1_000_000_000
    assert usage.fixed_reserve_bytes == 1_048_576
    assert usage.accounted_bytes == (
        usage.shared_input_bytes + usage.live_home_bytes + usage.result_bytes
    )

    with pytest.raises(ValueError, match="memory_budget_bytes"):
        SteppableFleet.from_hpxml_batch(
            [],
            str(DENVER_EPW),
            start_time=BATCH_START,
            duration=3600,
            memory_budget_bytes=True,
        )
    with pytest.raises(ValueError, match="per_dwelling_bytes"):
        SteppableFleet.from_hpxml_batch(
            _TWO_HOMES,
            str(DENVER_EPW),
            start_time=BATCH_START,
            duration=3600,
            per_dwelling_bytes=1000,
        )
    with pytest.raises(HaresSimulationError) as exc:
        SteppableFleet.from_hpxml_batch(
            _TWO_HOMES,
            str(DENVER_EPW),
            start_time=BATCH_START,
            duration=3600,
            memory_budget_bytes=1,
        )
    assert exc.value.component == "live_homes"
    assert exc.value.budget_bytes == 1
    assert exc.value.homes_admitted == 0


def test_from_hpxml_batch_charges_inputs_cached_by_failed_preparation(
    tmp_path: Path,
) -> None:
    reference = SteppableFleet.from_hpxml_batch(
        [str(BEOPT_HPXML)],
        str(DENVER_EPW),
        schedule_paths=str(BEOPT_SCHEDULE),
        start_time=BATCH_START,
        duration=3600,
    )
    distinct_weather = tmp_path / "distinct-weather.epw"
    shutil.copy(DENVER_EPW, distinct_weather)
    missing_schedule = tmp_path / "missing-schedule.csv"

    with pytest.raises(HaresSimulationError) as exc:
        SteppableFleet.from_hpxml_batch(
            _TWO_HOMES,
            [str(DENVER_EPW), str(distinct_weather)],
            schedule_paths=[str(BEOPT_SCHEDULE), str(missing_schedule)],
            start_time=BATCH_START,
            duration=3600,
            memory_budget_bytes=reference.memory_usage().accounted_bytes,
            n_threads=0,
        )

    assert exc.value.component == "live_homes"
    assert exc.value.home_index == 0
    assert exc.value.homes_admitted == 0
    attempted_bytes = exc.value.attempted_bytes
    assert attempted_bytes is not None
    assert attempted_bytes > reference.memory_usage().accounted_bytes


def test_from_hpxml_batch_admits_roster_before_reading_defaults(tmp_path: Path) -> None:
    missing_defaults = tmp_path / "missing-defaults"

    with pytest.raises(HaresSimulationError) as exc:
        SteppableFleet.from_hpxml_batch(
            _TWO_HOMES,
            str(DENVER_EPW),
            start_time=BATCH_START,
            duration=3600,
            defaults=str(missing_defaults),
            memory_budget_bytes=1,
        )

    assert exc.value.component == "live_homes"
    assert exc.value.home_index == 0
    assert exc.value.homes_admitted == 0
