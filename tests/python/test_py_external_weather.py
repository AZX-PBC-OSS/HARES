"""Python external-weather bindings: WeatherTick, WeatherBatch, climate/site
configs, external dwelling and fleet stepping, atomic rejections, and
checkpoint/snapshot counterfactual continuity."""

from __future__ import annotations

import math
import pickle
import struct
from array import array
from collections.abc import Buffer, Callable
from datetime import datetime
from pathlib import Path
from typing import Any, cast

import numpy as np
import pytest
from steppable_fleet_helpers import (
    BASE_HPXML,
    BEOPT_SCHEDULE,
    DENVER_EPW,
    PACKAGED_DEFAULTS,
    entry_key,
)

from hares import (
    ActionPlan,
    AnnualClimateSummary,
    Destination,
    Dwelling,
    DwellingBlueprint,
    DwellingConfig,
    ExternalWeatherConfig,
    Fleet,
    FleetObservationPlan,
    FleetReport,
    Frequency,
    ParsedWeather,
    ReportSpec,
    Selection,
    SimulationConfig,
    SiteLocation,
    SiteLocationOverride,
    SteppableFleet,
    WeatherBatch,
    WeatherTick,
    resample_weather,
)
from hares._hares import HaresConfigError, HaresSimulationError
from hares._hares_types import StepResult

START_TIME = "2023-01-01T00:00:00-07:00"
START_UNIX_S = int(datetime.fromisoformat(START_TIME).timestamp())
EXTERNAL_SITE = SiteLocation(39.83, -104.65, 1650.0, -7.0)
# The base HPXML's Site coordinates win over the weather header's Denver
# airport coordinates during file-backed resolution, so an external config
# compared bitwise against that file must carry the same resolved site.
BASE_HPXML_SITE = SiteLocation(40.01, -105.27, 1650.0, -7.0)
# The constant fixture weather's annual mean dry-bulb and wind are exactly
# 5 C and 2 m/s at every resolution; the file-backed mains range clamps to
# its 1 C floor, so the half-swing is 0.5 C.
EXTERNAL_CLIMATE = AnnualClimateSummary(5.0, 0.5, 2.0)
WEATHER_FIELDS = (
    "outdoor_temp_c",
    "outdoor_humidity_ratio",
    "outdoor_wet_bulb_c",
    "outdoor_enthalpy_j_kg",
    "ghi_w_m2",
    "dni_w_m2",
    "dhi_w_m2",
    "pressure_kpa",
    "wind_speed_m_s",
    "sky_temp_c",
    "solar_altitude_deg",
    "solar_azimuth_deg",
    "mains_temp_c",
    "day_of_year",
)


def _write_constant_epw(path: Path) -> Path:
    """A Denver EPW copy whose every row carries one physically valid
    constant weather state, so file-backed and external runs use the same
    site, climate summary, and per-step weather at every resolution."""
    lines = Path(DENVER_EPW).read_text().splitlines()
    out = list(lines[:8])
    for line in lines[8:]:
        cols = line.split(",")
        cols[6] = "5.0"  # dry bulb C
        cols[7] = "-5.0"  # dew point C
        cols[8] = "60"  # RH percent (observed, not authoritative)
        cols[9] = "101325"  # pressure Pa
        cols[12] = "0"  # horizontal infrared
        cols[13] = "0"  # GHI
        cols[14] = "0"  # DNI
        cols[15] = "0"  # DHI
        cols[20] = "180.0"  # wind direction
        cols[21] = "2.0"  # wind speed m/s
        cols[23] = "0"  # opaque sky cover
        out.append(",".join(cols))
    path.write_text("\n".join(out) + "\n")
    return path


@pytest.fixture(scope="module")
def constant_epw(tmp_path_factory: pytest.TempPathFactory) -> Path:
    return _write_constant_epw(tmp_path_factory.mktemp("weather") / "constant.epw")


def _sim_config(
    time_res_s: int,
    steps: int = 3,
    *,
    start_time: str = START_TIME,
    reports: list[Any] | None = None,
) -> SimulationConfig:
    return SimulationConfig(
        start_time=start_time,
        duration=time_res_s * steps,
        time_res=time_res_s,
        reports=[] if reports is None else reports,
        warmup=None,
    )


def _external_config(initial_weather: WeatherTick | None = None) -> ExternalWeatherConfig:
    return ExternalWeatherConfig(
        EXTERNAL_SITE,
        EXTERNAL_CLIMATE,
        initial_weather=initial_weather,
    )


def _callback_report_config() -> SimulationConfig:
    """An external-weather run whose report targets an unattached callback,
    so the first step latches terminal_error without marking the dwelling
    failed."""
    return SimulationConfig(
        start_time=START_TIME,
        duration=900,
        time_res=900,
        reports=[
            ReportSpec("frame", Selection.verbosity(2), Destination.callback())
        ],
        warmup=None,
    )


def _tick(
    timestamp_unix_s: int,
    *,
    dry_bulb_c: float = 5.0,
    rh: float = 0.6,
    dew_point_c: float | None = -5.0,
    ghi: float = 0.0,
    dni: float = 0.0,
    dhi: float = 0.0,
    wind: float = 2.0,
    pressure_kpa: float = 101.325,
    sky_temp_c: float = -30.0,
    opaque_sky_cover: float = 0.0,
) -> WeatherTick:
    return WeatherTick(
        timestamp_unix_s,
        dry_bulb_c,
        rh,
        ghi,
        dni,
        dhi,
        wind,
        pressure_kpa=pressure_kpa,
        dew_point_c=dew_point_c,
        sky_temp_c=sky_temp_c,
        opaque_sky_cover=opaque_sky_cover,
    )


def _external_dwelling(
    config: SimulationConfig,
    external: ExternalWeatherConfig | None = None,
    *,
    bldg_id: int = 1,
) -> Dwelling:
    return Dwelling.from_hpxml(
        str(BASE_HPXML),
        str(BEOPT_SCHEDULE),
        _external_config() if external is None else external,
        config=config,
        defaults=str(PACKAGED_DEFAULTS),
        bldg_id=bldg_id,
    )


def _file_dwelling(
    weather: Path, config: SimulationConfig, *, bldg_id: int = 1
) -> Dwelling:
    return Dwelling.from_hpxml(
        str(BASE_HPXML),
        str(BEOPT_SCHEDULE),
        str(weather),
        config=config,
        defaults=str(PACKAGED_DEFAULTS),
        bldg_id=bldg_id,
    )


def _bits(value: float) -> bytes:
    return struct.pack("<d", value)


def _weather_bits(env: dict[str, Any]) -> tuple[bytes, ...]:
    return tuple(_bits(float(env[key])) for key in WEATHER_FIELDS)


def _result_bits(result: StepResult) -> tuple[Any, ...]:
    floats = tuple(
        sorted(
            (key, _bits(value))
            for key, value in result.items()
            if isinstance(value, float)
        )
    )
    return (result["timestamp"], floats)


def _weather_columns(
    weather: Path, config: SimulationConfig
) -> dict[str, list[float]]:
    frame = resample_weather(
        str(weather),
        {
            "latitude_deg": EXTERNAL_SITE.latitude_deg,
            "longitude_deg": EXTERNAL_SITE.longitude_deg,
            "elevation_m": EXTERNAL_SITE.elevation_m,
            "utc_offset_h": EXTERNAL_SITE.utc_offset_h,
        },
        config,
    )
    names = [
        "Outdoor Dry Bulb (C)",
        "GHI (W/m2)",
        "DNI (W/m2)",
        "DHI (W/m2)",
        "Wind Speed (m/s)",
        "Outdoor Pressure (kPa)",
        "Sky Temperature (C)",
    ]
    return {
        name: [float(value) for value in frame.get_column(name).to_list()]
        for name in names
    }


def _step_ticks(
    weather: Path, config: SimulationConfig, start_unix_s: int
) -> list[WeatherTick]:
    columns = _weather_columns(weather, config)
    ticks: list[WeatherTick] = []
    for index in range(len(columns["Outdoor Dry Bulb (C)"])):
        ticks.append(
            _tick(
                start_unix_s + index * int(config.time_res),
                dry_bulb_c=columns["Outdoor Dry Bulb (C)"][index],
                rh=0.6,
                dew_point_c=-5.0,
                ghi=columns["GHI (W/m2)"][index],
                dni=columns["DNI (W/m2)"][index],
                dhi=columns["DHI (W/m2)"][index],
                wind=columns["Wind Speed (m/s)"][index],
                pressure_kpa=columns["Outdoor Pressure (kPa)"][index],
                sky_temp_c=columns["Sky Temperature (C)"][index],
                opaque_sky_cover=0.0,
            )
        )
    return ticks


def _batch_for_ticks(ticks: list[WeatherTick]) -> WeatherBatch:
    first = ticks[0]

    def required_channel(
        getter: Callable[[WeatherTick], float],
    ) -> np.ndarray[Any, np.dtype[np.float64]]:
        return np.array([getter(tick) for tick in ticks], dtype=np.float64)

    def optional_channel(
        getter: Callable[[WeatherTick], float | None],
    ) -> np.ndarray[Any, np.dtype[np.float64]]:
        values = [getter(tick) for tick in ticks]
        assert all(value is not None for value in values)
        return np.array([value for value in values if value is not None], dtype=np.float64)

    pressure = optional_channel(lambda tick: tick.pressure_kpa)
    dew_point = optional_channel(lambda tick: tick.dew_point_c)
    sky_temp = optional_channel(lambda tick: tick.sky_temp_c)
    opaque = optional_channel(lambda tick: tick.opaque_sky_cover)
    return WeatherBatch(
        first.timestamp_unix_s,
        required_channel(lambda tick: tick.outdoor_drybulb_c),
        required_channel(lambda tick: tick.outdoor_rh_frac),
        required_channel(lambda tick: tick.ghi_w_m2),
        required_channel(lambda tick: tick.dni_w_m2),
        required_channel(lambda tick: tick.dhi_w_m2),
        required_channel(lambda tick: tick.wind_speed_m_s),
        pressure_kpa=pressure,
        dew_point_c=dew_point,
        sky_temp_c=sky_temp,
        opaque_sky_cover=opaque,
    )


def _external_fleet(
    time_res_s: int,
    *,
    steps: int = 3,
    n_homes: int = 2,
    offsets: tuple[float, ...] | None = None,
    n_threads: int = 0,
) -> SteppableFleet:
    configs: list[DwellingConfig] = []
    for index in range(n_homes):
        offset = -7.0 if offsets is None else offsets[index]
        site = SiteLocation(39.83, -104.65, 1650.0, offset)
        external = ExternalWeatherConfig(site, EXTERNAL_CLIMATE)
        configs.append(
            DwellingConfig(
                hpxml=str(BASE_HPXML),
                schedule=str(BEOPT_SCHEDULE),
                weather=external,
                config=_sim_config(time_res_s, steps),
                defaults=str(PACKAGED_DEFAULTS),
                bldg_id=index + 1,
            )
        )
    fleet = SteppableFleet.from_configs(configs, n_threads=n_threads)
    assert fleet.build_errors == []
    return fleet


def _fleet_tick(fleet: SteppableFleet, index: int, *, dry_bulb_c: float = 5.0) -> WeatherTick:
    return _tick(fleet.current_timestamp_unix_s(index), dry_bulb_c=dry_bulb_c)


class TestWeatherTick:
    def test_properties_and_optional_fields_round_trip(self) -> None:
        tick = WeatherTick(
            1700000000,
            -5.0,
            0.6,
            10.0,
            20.0,
            30.0,
            2.5,
            pressure_kpa=101.325,
            dew_point_c=-10.0,
            sky_temp_c=-25.0,
            opaque_sky_cover=4.0,
        )
        assert tick.timestamp_unix_s == 1700000000
        assert tick.outdoor_drybulb_c == -5.0
        assert tick.outdoor_rh_frac == 0.6
        assert tick.ghi_w_m2 == 10.0
        assert tick.dni_w_m2 == 20.0
        assert tick.dhi_w_m2 == 30.0
        assert tick.wind_speed_m_s == 2.5
        assert tick.pressure_kpa == 101.325
        assert tick.dew_point_c == -10.0
        assert tick.sky_temp_c == -25.0
        assert tick.opaque_sky_cover == 4.0
        assert tick == WeatherTick(
            1700000000,
            -5.0,
            0.6,
            10.0,
            20.0,
            30.0,
            2.5,
            pressure_kpa=101.325,
            dew_point_c=-10.0,
            sky_temp_c=-25.0,
            opaque_sky_cover=4.0,
        )
        assert tick != _tick(1700000000)
        assert "WeatherTick" in repr(tick)

    @pytest.mark.parametrize("timestamp", [True, False])
    def test_bool_timestamp_is_rejected(self, timestamp: bool) -> None:
        with pytest.raises(TypeError, match="timestamp_unix_s.*bool"):
            WeatherTick(timestamp, 5.0, 0.5, 0.0, 0.0, 0.0, 2.0)

    @pytest.mark.parametrize(
        ("field", "value"),
        [
            ("outdoor_drybulb_c", float("nan")),
            ("outdoor_drybulb_c", -60.1),
            ("outdoor_rh_frac", 1.1),
            ("outdoor_rh_frac", float("inf")),
            ("ghi_w_m2", -1.0),
            ("dni_w_m2", -1.0),
            ("dhi_w_m2", -1.0),
            ("wind_speed_m_s", -0.1),
            ("pressure_kpa", 59.0),
            ("sky_temp_c", -151.0),
            ("opaque_sky_cover", 10.1),
        ],
    )
    def test_out_of_bounds_and_non_finite_fields_are_rejected(
        self, field: str, value: float
    ) -> None:
        kwargs: dict[str, Any] = {
            "timestamp_unix_s": 1700000000,
            "outdoor_drybulb_c": 5.0,
            "outdoor_rh_frac": 0.5,
            "ghi_w_m2": 0.0,
            "dni_w_m2": 0.0,
            "dhi_w_m2": 0.0,
            "wind_speed_m_s": 2.0,
        }
        kwargs[field] = value
        with pytest.raises(ValueError):
            WeatherTick(**kwargs)

    def test_dew_point_above_dry_bulb_uses_rounding_tolerance(self) -> None:
        accepted = WeatherTick(
            1700000000, 10.0, 0.5, 0.0, 0.0, 0.0, 2.0, dew_point_c=10.0 + 5e-10
        )
        assert accepted.dew_point_c == 10.0 + 5e-10
        with pytest.raises(ValueError, match="dew_point_c"):
            WeatherTick(
                1700000000, 10.0, 0.5, 0.0, 0.0, 0.0, 2.0, dew_point_c=10.0 + 2e-9
            )
        with pytest.raises(ValueError, match="dew_point_c"):
            WeatherTick(
                1700000000, 10.0, 0.5, 0.0, 0.0, 0.0, 2.0, dew_point_c=-100.1
            )

    def test_dew_point_is_authoritative_and_rh_is_not_reconciled(self) -> None:
        dry_bulb = _external_dwelling(_sim_config(900, 1))
        dry_bulb.initialize()
        wet_a = _external_dwelling(_sim_config(900, 1))
        wet_a.initialize()
        wet_b = _external_dwelling(_sim_config(900, 1))
        wet_b.initialize()
        wet_no_dp = _external_dwelling(_sim_config(900, 1))
        wet_no_dp.initialize()
        ts = dry_bulb.current_timestamp_unix_s()
        dry_bulb.step(weather=_tick(ts, rh=0.1, dew_point_c=-5.0))
        wet_a.step(weather=_tick(ts, rh=0.9, dew_point_c=-5.0))
        wet_b.step(weather=_tick(ts, rh=0.2, dew_point_c=-5.0))
        wet_no_dp.step(weather=_tick(ts, rh=0.9, dew_point_c=None))
        humidity_dry = dry_bulb.latest_env()["outdoor_humidity_ratio"]
        humidity_a = wet_a.latest_env()["outdoor_humidity_ratio"]
        humidity_b = wet_b.latest_env()["outdoor_humidity_ratio"]
        humidity_rh = wet_no_dp.latest_env()["outdoor_humidity_ratio"]
        assert _bits(float(humidity_a)) == _bits(float(humidity_dry))
        assert _bits(float(humidity_b)) == _bits(float(humidity_a))
        assert _bits(float(humidity_rh)) != _bits(float(humidity_a))


class TestClimateSiteAndConfig:
    def test_site_location_properties_and_validation(self) -> None:
        site = SiteLocation(39.83, -104.65, 1650.0, -7.0)
        assert site.latitude_deg == 39.83
        assert site.longitude_deg == -104.65
        assert site.elevation_m == 1650.0
        assert site.utc_offset_h == -7.0
        assert "SiteLocation" in repr(site)
        with pytest.raises(ValueError, match="latitude"):
            SiteLocation(91.0, 0.0, 0.0, 0.0)
        with pytest.raises(ValueError, match="longitude"):
            SiteLocation(0.0, 181.0, 0.0, 0.0)
        with pytest.raises(ValueError, match="elevation"):
            SiteLocation(0.0, 0.0, 9001.0, 0.0)
        with pytest.raises(ValueError, match="UTC offset"):
            SiteLocation(0.0, 0.0, 0.0, 15.0)

    def test_annual_climate_summary_properties_defaults_and_validation(self) -> None:
        summary = AnnualClimateSummary(
            10.0,
            12.0,
            3.0,
            ashrae_622_wsf=0.35,
            ground_phase_day=40.0,
            sky_model="berdahl_martin",
        )
        assert summary.annual_mean_temp_c == 10.0
        assert summary.annual_temp_amplitude_c == 12.0
        assert summary.annual_mean_wind_speed_m_s == 3.0
        assert summary.ashrae_622_wsf == 0.35
        assert summary.ground_phase_day == 40.0
        assert summary.sky_model == "berdahl_martin"
        assert summary == AnnualClimateSummary(
            10.0,
            12.0,
            3.0,
            ashrae_622_wsf=0.35,
            ground_phase_day=40.0,
            sky_model="berdahl_martin",
        )
        default = AnnualClimateSummary(10.0, 12.0, 3.0)
        assert default.ashrae_622_wsf is None
        assert default.ground_phase_day is None
        assert default.sky_model is None
        assert "AnnualClimateSummary" in repr(default)
        with pytest.raises(ValueError, match="annual_mean_temp_c"):
            AnnualClimateSummary(-61.0, 12.0, 3.0)
        with pytest.raises(ValueError, match="annual_temp_amplitude_c"):
            AnnualClimateSummary(10.0, -0.1, 3.0)
        with pytest.raises(ValueError, match="annual_mean_wind_speed_m_s"):
            AnnualClimateSummary(10.0, 12.0, 61.0)
        with pytest.raises(ValueError, match="ashrae_622_wsf"):
            AnnualClimateSummary(10.0, 12.0, 3.0, ashrae_622_wsf=0.0)
        with pytest.raises(ValueError, match="ground_phase_day"):
            AnnualClimateSummary(10.0, 12.0, 3.0, ground_phase_day=0.0)
        with pytest.raises(ValueError, match="unknown sky_model"):
            AnnualClimateSummary(10.0, 12.0, 3.0, sky_model=cast(Any, "bogus"))

    def test_external_config_accepts_site_forms_and_validates(self) -> None:
        initial = _tick(START_UNIX_S)
        config = ExternalWeatherConfig(
            EXTERNAL_SITE, EXTERNAL_CLIMATE, initial_weather=initial
        )
        assert config.site_location.latitude_deg == 39.83
        assert config.climate == EXTERNAL_CLIMATE
        assert config.initial_weather == initial
        assert "ExternalWeatherConfig" in repr(config)

        as_dict = ExternalWeatherConfig(
            {
                "latitude_deg": 39.83,
                "longitude_deg": -104.65,
                "elevation_m": 1650.0,
                "utc_offset_h": -7.0,
            },
            EXTERNAL_CLIMATE,
        )
        assert as_dict.site_location.elevation_m == 1650.0

        as_override = ExternalWeatherConfig(
            SiteLocationOverride(
                latitude_deg=39.83,
                longitude_deg=-104.65,
                elevation_m=1650.0,
                utc_offset_h=-7.0,
            ),
            EXTERNAL_CLIMATE,
        )
        assert as_override.site_location.utc_offset_h == -7.0

        with pytest.raises(ValueError, match="latitude_deg"):
            ExternalWeatherConfig(
                SiteLocationOverride(latitude_deg=39.83), EXTERNAL_CLIMATE
            )
        with pytest.raises(KeyError, match="elevation_m"):
            ExternalWeatherConfig(
                {"latitude_deg": 39.83, "longitude_deg": -104.65, "utc_offset_h": -7.0},
                EXTERNAL_CLIMATE,
            )
        with pytest.raises(TypeError, match="AnnualClimateSummary"):
            ExternalWeatherConfig(EXTERNAL_SITE, cast(Any, "bad"))
        with pytest.raises(TypeError, match="WeatherTick"):
            ExternalWeatherConfig(
                EXTERNAL_SITE, EXTERNAL_CLIMATE, initial_weather=cast(Any, "bad")
            )

    def test_parsed_weather_external_handle_and_metadata(self) -> None:
        handle = ParsedWeather.from_external(_external_config())
        assert handle.is_external is True
        assert handle.latitude == 39.83
        assert handle.longitude == -104.65
        assert handle.elevation_m == 1650.0
        assert handle.timezone_offset_h == -7.0
        assert ParsedWeather.from_external(_external_config()).is_external is True
        with pytest.raises(ValueError, match="ExternalWeatherConfig"):
            ParsedWeather.from_external(cast(Any, "bad"))

    def test_external_weather_batch_constructor_accepts_config_and_parsed_handles(
        self,
    ) -> None:
        fleet = SteppableFleet.from_hpxml_batch(
            [str(BASE_HPXML), str(BASE_HPXML)],
            [_external_config(), ParsedWeather.from_external(_external_config())],
            config=_sim_config(1, 2),
            defaults=str(PACKAGED_DEFAULTS),
        )
        assert fleet.build_errors == []

        entries = fleet.step(
            weather=[_fleet_tick(fleet, 0), _fleet_tick(fleet, 1)]
        )

        assert len(entries) == 2
        assert all(entry.get("ok") for entry in entries)

    def test_external_dwelling_config_blueprint_and_warmup_gate(self) -> None:
        config = _sim_config(900, 2)
        cfg = DwellingConfig(
            hpxml=str(BASE_HPXML),
            schedule=str(BEOPT_SCHEDULE),
            weather=_external_config(),
            config=config,
            defaults=str(PACKAGED_DEFAULTS),
        )
        assert cfg.weather == "<external weather>"
        blueprint = DwellingBlueprint.from_hpxml(
            str(BASE_HPXML),
            str(BEOPT_SCHEDULE),
            _external_config(),
            config=config,
            defaults=str(PACKAGED_DEFAULTS),
        )
        assert blueprint.equipment_names()
        blueprint.build()
        with pytest.raises(HaresConfigError, match="warmup"):
            _external_dwelling(
                SimulationConfig(
                    start_time=START_TIME,
                    duration=900,
                    time_res=900,
                    reports=[],
                )
            )
        with pytest.raises(HaresConfigError, match="initial_weather timestamp"):
            _external_dwelling(
                _sim_config(900, 1),
                _external_config(_tick(START_UNIX_S + 1)),
            )


class TestExternalWeatherParity:
    @pytest.mark.parametrize("time_res_s", [900, 300, 60, 1])
    def test_file_and_external_weather_match_bitwise_across_resolutions(
        self, constant_epw: Path, time_res_s: int
    ) -> None:
        config = _sim_config(time_res_s, 3)
        ticks = _step_ticks(constant_epw, config, START_UNIX_S)
        initial = ticks[0]
        file_dwelling = _file_dwelling(constant_epw, config)
        external_dwelling = _external_dwelling(
            config,
            ExternalWeatherConfig(
                BASE_HPXML_SITE, EXTERNAL_CLIMATE, initial_weather=initial
            ),
        )
        file_dwelling.initialize()
        external_dwelling.initialize()
        for tick in ticks:
            assert external_dwelling.current_timestamp_unix_s() == tick.timestamp_unix_s
            file_dwelling.step()
            external_dwelling.step(weather=tick)
            assert _weather_bits(file_dwelling.latest_env()) == _weather_bits(
                external_dwelling.latest_env()
            ), f"weather differs at {time_res_s} s step {tick.timestamp_unix_s}"

    def test_file_backed_one_step_override_matches_and_next_step_reverts(
        self, constant_epw: Path
    ) -> None:
        config = _sim_config(900, 3)
        ticks = _step_ticks(constant_epw, config, START_UNIX_S)
        plain = _file_dwelling(constant_epw, config)
        overridden = _file_dwelling(constant_epw, config)
        plain.initialize()
        overridden.initialize()
        plain_first = plain.step(weather=ticks[0])
        overridden_first = overridden.step(weather=ticks[0])
        assert _weather_bits(plain.latest_env()) == _weather_bits(
            overridden.latest_env()
        )
        assert _result_bits(plain_first) == _result_bits(overridden_first)
        assert _result_bits(plain.step()) == _result_bits(overridden.step())

    def test_external_missing_tick_fails_closed_and_retries(self) -> None:
        config = _sim_config(900, 2)
        dwelling = _external_dwelling(config)
        dwelling.initialize()
        with pytest.raises(HaresSimulationError, match="requires a WeatherTick"):
            dwelling.step()
        assert dwelling.current_timestamp_unix_s() == START_UNIX_S
        tick = _tick(START_UNIX_S)
        result = dwelling.step(weather=tick)
        assert result["timestamp"] is not None
        assert dwelling.current_timestamp_unix_s() == START_UNIX_S + 900

    def test_external_ticks_use_exact_utc_epoch_across_dst_transition(self) -> None:
        # 2023-03-12 02:00 America/Denver springs forward to 03:00; the
        # run's standard-time offset stays -07 and the tick timestamp check
        # stays on the exact UTC epoch independent of the civil display.
        start = "2023-03-12T01:00:00-07:00"
        config = SimulationConfig(
            start_time=start,
            duration=4 * 3600,
            time_res=3600,
            civil_timezone="America/Denver",
            daylight_saving="hpxml",
            reports=[],
            warmup=None,
        )
        dwelling = _external_dwelling(config)
        dwelling.initialize()
        for _ in range(2):
            ts = dwelling.current_timestamp_unix_s()
            dwelling.step(weather=_tick(ts))
        expected = int(datetime.fromisoformat("2023-03-12T03:00:00-07:00").timestamp())
        ts = dwelling.current_timestamp_unix_s()
        assert ts == expected
        for offset in (-3600, -1, 1, 3600):
            with pytest.raises(HaresSimulationError, match="timestamp"):
                dwelling.step(weather=_tick(ts + offset))
            assert dwelling.current_timestamp_unix_s() == ts
        dwelling.step(weather=_tick(ts))
        assert dwelling.current_timestamp_unix_s() == ts + 3600

    def test_external_stale_and_future_ticks_fail_without_mutation(self) -> None:
        config = _sim_config(900, 2)
        dwelling = _external_dwelling(config)
        dwelling.initialize()
        for timestamp in (START_UNIX_S - 1, START_UNIX_S + 3600):
            with pytest.raises(HaresSimulationError, match="timestamp"):
                dwelling.step(weather=_tick(timestamp))
            assert dwelling.current_timestamp_unix_s() == START_UNIX_S
        dwelling.step(weather=_tick(START_UNIX_S))
        assert dwelling.current_timestamp_unix_s() == START_UNIX_S + 900


class TestWeatherBatch:
    def test_dwelling_and_fleet_batch_steps_match_tick_steps_bitwise(
        self, constant_epw: Path
    ) -> None:
        config = _sim_config(900, 2)
        ticks = _step_ticks(constant_epw, config, START_UNIX_S)

        tick_dwelling = _external_dwelling(config)
        tick_dwelling.initialize()
        batch_dwelling = _external_dwelling(config)
        batch_dwelling.initialize()
        single_batch = _batch_for_ticks([ticks[0]])
        assert len(single_batch) == 1
        assert single_batch.timestamp_unix_s == START_UNIX_S
        assert tick_dwelling.current_timestamp_unix_s() == START_UNIX_S
        assert _result_bits(tick_dwelling.step(weather=ticks[0])) == _result_bits(
            batch_dwelling.step(weather=single_batch)
        )
        with pytest.raises(ValueError, match="exactly one tick"):
            batch_dwelling.step(weather=_batch_for_ticks([ticks[1], ticks[1]]))

        # Deterministic 2-step comparison across all three fleet input forms:
        # broadcast, per-premise sequence, and WeatherBatch agree bitwise.
        ticks_by_step = _step_ticks(constant_epw, _sim_config(900, 2), START_UNIX_S)
        forms: list[list[list[tuple[Any, ...]]]] = []
        for form in ("broadcast", "sequence", "batch"):
            fleet = _external_fleet(900, steps=2, n_homes=2)
            trajectory: list[list[tuple[Any, ...]]] = []
            for step in range(2):
                ts = fleet.current_timestamp_unix_s(0)
                assert fleet.current_timestamp_unix_s() == ts
                tick = _tick(
                    ts,
                    dry_bulb_c=ticks_by_step[step].outdoor_drybulb_c,
                    rh=0.6,
                    dew_point_c=-5.0,
                    ghi=0.0,
                    dni=0.0,
                    dhi=0.0,
                    wind=2.0,
                    pressure_kpa=101.325,
                    sky_temp_c=-30.0,
                    opaque_sky_cover=0.0,
                )
                if form == "broadcast":
                    entries = fleet.step(weather=tick)
                elif form == "sequence":
                    entries = fleet.step(weather=[tick, tick])
                else:
                    entries = fleet.step(weather=_batch_for_ticks([tick, tick]))
                trajectory.append([entry_key(entry) for entry in entries])
            forms.append(trajectory)
        assert forms[0] == forms[1] == forms[2]

    def test_batch_step_into_buffers_matches_ticks_and_refusal_preserves_output(
        self,
    ) -> None:
        batch_fleet = _external_fleet(900, steps=3, n_homes=2)
        tick_fleet = _external_fleet(900, steps=3, n_homes=2)
        plan = batch_fleet.observation_plan(["total_power_w"])
        output = np.full(2, -1.0, dtype=np.float64)

        for _ in range(2):
            ts = batch_fleet.current_timestamp_unix_s()
            ticks = [
                _tick(ts, dry_bulb_c=5.0),
                _tick(ts, dry_bulb_c=6.0),
            ]
            expected = tick_fleet.step(weather=ticks)
            assert batch_fleet.step_into_buffers(
                [(plan, output)], weather=_batch_for_ticks(ticks)
            ) == []
            for index, entry in enumerate(expected):
                result = entry.get("result")
                assert result is not None
                assert _bits(float(output[index])) == _bits(
                    float(result["net_electric_power_w"])
                )

        snapshot = batch_fleet.snapshot_state()
        step = batch_fleet.current_step()
        output_before = output.copy()
        ts = batch_fleet.current_timestamp_unix_s()
        stale = _batch_for_ticks([_tick(ts - 1), _tick(ts - 1)])
        with pytest.raises(ValueError, match="UTC epoch"):
            batch_fleet.step_into_buffers([(plan, output)], weather=stale)
        assert batch_fleet.current_step() == step
        assert batch_fleet.snapshot_state() == snapshot
        assert np.array_equal(output, output_before)

    def test_fleet_wrong_length_weather_is_rejected_atomically_and_retryable(
        self,
    ) -> None:
        fleet = _external_fleet(900, steps=3, n_homes=2)
        plan = fleet.observation_plan(["total_power_w"])
        output = np.full(2, -1.0, dtype=np.float64)
        snapshot = fleet.snapshot_state()
        step = fleet.current_step()
        ts = fleet.current_timestamp_unix_s()
        long_ticks = [_tick(ts, dry_bulb_c=5.0) for _ in range(3)]
        long_batch = _batch_for_ticks(long_ticks)

        for call in (
            lambda: fleet.step(weather=long_batch),
            lambda: fleet.step(weather=long_ticks),
            lambda: fleet.step_into_buffers([(plan, output)], weather=long_batch),
            lambda: fleet.step_into_buffers([(plan, output)], weather=long_ticks),
        ):
            with pytest.raises(ValueError, match="holds 3 ticks for 2 dwellings"):
                call()
            assert fleet.snapshot_state() == snapshot
            assert fleet.current_step() == step
            assert np.array_equal(output, np.full(2, -1.0, dtype=np.float64))

        short_ticks = [_tick(ts, dry_bulb_c=5.0)]
        with pytest.raises(ValueError, match="holds 1 ticks for 2 dwellings"):
            fleet.step(weather=_batch_for_ticks(short_ticks))

        entries = fleet.step(
            weather=_batch_for_ticks([_tick(ts, dry_bulb_c=5.0), _tick(ts, dry_bulb_c=6.0)])
        )
        assert all(entry.get("ok") for entry in entries)
        assert fleet.current_step() == step + 1

    def test_batch_channels_are_validated_and_arrays_can_be_updated_in_place(
        self,
    ) -> None:
        config = _sim_config(900, 3)
        dwelling = _external_dwelling(config)
        dwelling.initialize()
        arrays = {
            "dry": np.array([5.0], dtype=np.float64),
            "rh": np.array([0.6], dtype=np.float64),
            "ghi": np.array([0.0], dtype=np.float64),
            "dni": np.array([0.0], dtype=np.float64),
            "dhi": np.array([0.0], dtype=np.float64),
            "wind": np.array([2.0], dtype=np.float64),
            "pressure": np.array([101.325], dtype=np.float64),
            "dew": np.array([-5.0], dtype=np.float64),
            "sky": np.array([-30.0], dtype=np.float64),
            "opaque": np.array([0.0], dtype=np.float64),
        }
        batch = WeatherBatch(
            START_UNIX_S,
            arrays["dry"],
            arrays["rh"],
            arrays["ghi"],
            arrays["dni"],
            arrays["dhi"],
            arrays["wind"],
            pressure_kpa=arrays["pressure"],
            dew_point_c=arrays["dew"],
            sky_temp_c=arrays["sky"],
            opaque_sky_cover=arrays["opaque"],
        )
        start_state = bytes(dwelling.snapshot_state())
        first = dwelling.step(weather=batch)
        assert first["timestamp"] is not None
        assert dwelling.latest_env()["outdoor_temp_c"] == 5.0

        # The same batch object re-reads mutated arrays when restored to the
        # same epoch.
        arrays["dry"][0] = 15.0
        arrays["dew"][0] = 5.0
        dwelling.restore_state(start_state)
        changed = dwelling.step(weather=batch)
        assert changed["timestamp"] is not None
        assert dwelling.latest_env()["outdoor_temp_c"] == 15.0

        # A mutation that violates the physical bounds is rejected at the
        # next copy before any state mutation.
        ts = dwelling.current_timestamp_unix_s()
        arrays["dry"][0] = 5.0
        arrays["dew"][0] = -5.0
        bad_batch = WeatherBatch(
            ts,
            arrays["dry"],
            arrays["rh"],
            arrays["ghi"],
            arrays["dni"],
            arrays["dhi"],
            arrays["wind"],
            pressure_kpa=arrays["pressure"],
            dew_point_c=arrays["dew"],
            sky_temp_c=arrays["sky"],
            opaque_sky_cover=arrays["opaque"],
        )
        arrays["dry"][0] = float("nan")
        with pytest.raises(ValueError, match="outdoor_drybulb_c"):
            dwelling.step(weather=bad_batch)
        assert dwelling.current_timestamp_unix_s() == ts
        arrays["dry"][0] = 5.0
        assert dwelling.step(weather=bad_batch)["timestamp"] is not None

    @pytest.mark.parametrize("timestamp", [True, False])
    def test_batch_bool_timestamp_is_rejected(self, timestamp: bool) -> None:
        with pytest.raises(TypeError, match="timestamp_unix_s.*bool"):
            WeatherBatch(
                timestamp,
                np.zeros(1),
                np.zeros(1),
                np.zeros(1),
                np.zeros(1),
                np.zeros(1),
                np.zeros(1),
            )

    def test_batch_rejects_bad_buffers_shapes_dtypes_and_bounds(self) -> None:
        def make(**overrides: Any) -> WeatherBatch:
            channels: dict[str, Buffer] = {
                "dry": np.zeros(2, dtype=np.float64),
                "rh": np.zeros(2, dtype=np.float64),
                "ghi": np.zeros(2, dtype=np.float64),
                "dni": np.zeros(2, dtype=np.float64),
                "dhi": np.zeros(2, dtype=np.float64),
                "wind": np.zeros(2, dtype=np.float64),
            }
            optional: dict[str, Buffer] = {}
            for name in (
                "pressure_kpa",
                "dew_point_c",
                "sky_temp_c",
                "opaque_sky_cover",
            ):
                if name in overrides:
                    optional[name] = overrides[name]
            for name in channels:
                if name in overrides:
                    channels[name] = overrides[name]
            return WeatherBatch(
                1700000000,
                channels["dry"],
                channels["rh"],
                channels["ghi"],
                channels["dni"],
                channels["dhi"],
                channels["wind"],
                **optional,
            )

        with pytest.raises(ValueError, match="C-contiguous"):
            make(dry=np.zeros(4, dtype=np.float64)[::2])
        with pytest.raises(ValueError, match="float64"):
            make(dry=np.zeros(2, dtype=np.int64))
        misaligned = memoryview(bytearray(1 + 8 * 2))[1:].cast("d")
        with pytest.raises(ValueError, match="aligned"):
            make(dry=misaligned)
        with pytest.raises(ValueError, match="1-D"):
            make(dry=np.zeros((2, 1), dtype=np.float64))
        with pytest.raises(ValueError, match="expected 2"):
            make(rh=np.zeros(3, dtype=np.float64))
        with pytest.raises(ValueError, match="at least one"):
            empty = np.zeros(0, dtype=np.float64)
            WeatherBatch(1700000000, empty, empty, empty, empty, empty, empty)
        shared = np.zeros(2, dtype=np.float64)
        with pytest.raises(ValueError, match="must not overlap"):
            make(dry=shared, rh=shared)
        bad_dry = np.zeros(2, dtype=np.float64)
        bad_dry[1] = 100.0
        with pytest.raises(ValueError, match="outdoor_drybulb_c"):
            make(dry=bad_dry)
        with pytest.raises(ValueError, match="dew_point_c"):
            make(dew_point_c=np.array([0.0, 20.0], dtype=np.float64))

    def test_batch_buffer_overlap_with_output_voltage_and_action_is_refused(
        self,
    ) -> None:
        fleet = _external_fleet(900, steps=2, n_homes=2)
        plan: FleetObservationPlan = fleet.observation_plan(["total_power_w"])
        ts = fleet.current_timestamp_unix_s(0)

        def batch_from(channel: np.ndarray[Any, np.dtype[np.float64]]) -> WeatherBatch:
            return WeatherBatch(
                ts,
                channel,
                np.full(2, 0.5, dtype=np.float64),
                np.zeros(2, dtype=np.float64),
                np.zeros(2, dtype=np.float64),
                np.zeros(2, dtype=np.float64),
                np.full(2, 2.0, dtype=np.float64),
            )

        # The output buffer (flat shape [2] accepted) shares memory with the
        # dry-bulb weather channel.
        output = np.zeros(2, dtype=np.float64)
        snapshot = fleet.snapshot_state()
        with pytest.raises(ValueError, match="must not overlap the output buffer"):
            fleet.step_into_buffers([(plan, output)], weather=batch_from(output))
        assert fleet.snapshot_state() == snapshot

        # The voltages buffer shares memory with the dry-bulb channel.
        voltages = np.full(2, 1.0, dtype=np.float64)
        snapshot = fleet.snapshot_state()
        with pytest.raises(ValueError, match="must not overlap the voltages_pu"):
            fleet.step_into_buffers(
                [(plan, np.zeros(2, dtype=np.float64))],
                voltages_pu=voltages,
                weather=batch_from(voltages),
            )
        assert fleet.snapshot_state() == snapshot

        # The actions buffer shares memory with the dry-bulb channel.
        actions = np.zeros((2, 1), dtype=np.float64)
        action_plan = ActionPlan(
            [("Gas Furnace", "heating_setpoint_c")],
            {"Gas Furnace": "ThermalSetpoint"},
            [(-50.0, 80.0)],
        )
        snapshot = fleet.snapshot_state()
        with pytest.raises(ValueError, match="must not overlap the actions buffer"):
            fleet.step_into_buffers(
                [(plan, np.zeros(2, dtype=np.float64))],
                actions=actions,
                action_plan=action_plan,
                weather=batch_from(actions.reshape(2)),
            )
        assert fleet.snapshot_state() == snapshot


class TestFleetAtomicityAndMixedOffsets:
    def test_invalid_fleet_weather_is_atomic_and_retryable(self) -> None:
        fleet = _external_fleet(900, steps=3, n_homes=2)
        fleet.step(weather=[_fleet_tick(fleet, 0), _fleet_tick(fleet, 1)])
        ts = fleet.current_timestamp_unix_s(0)
        before_snapshot = fleet.snapshot_state()
        before_step = fleet.current_step()
        before_timestamps = [fleet.current_timestamp_unix_s(i) for i in range(2)]

        invalid_calls: list[Any] = [
            lambda: fleet.step(),
            lambda: fleet.step(weather=[_tick(ts)]),
            lambda: fleet.step(weather=[_tick(ts), _tick(ts + 1)]),
            lambda: fleet.step(weather=[_tick(ts), _tick(ts + 3600)]),
            lambda: fleet.step(weather=[_tick(ts), _tick(ts - 1)]),
        ]
        for call in invalid_calls:
            with pytest.raises(ValueError):
                call()
            assert fleet.snapshot_state() == before_snapshot
            assert fleet.current_step() == before_step
            assert [
                fleet.current_timestamp_unix_s(i) for i in range(2)
            ] == before_timestamps

        # A batch mutated to a non-finite channel value is also refused
        # atomically before any premise mutates.
        dry = np.array([5.0, 5.0], dtype=np.float64)
        batch = WeatherBatch(
            ts,
            dry,
            np.full(2, 0.5, dtype=np.float64),
            np.zeros(2, dtype=np.float64),
            np.zeros(2, dtype=np.float64),
            np.zeros(2, dtype=np.float64),
            np.full(2, 2.0, dtype=np.float64),
        )
        dry[1] = float("nan")
        with pytest.raises(ValueError, match="outdoor_drybulb_c"):
            fleet.step(weather=batch)
        assert fleet.snapshot_state() == before_snapshot
        assert fleet.current_step() == before_step
        dry[1] = 5.0
        entries = fleet.step(weather=batch)
        assert all(entry.get("ok") for entry in entries)
        assert fleet.current_step() == before_step + 1

    def test_mixed_offset_fleet_requires_per_premise_ticks_and_broadcast_is_atomic(
        self,
    ) -> None:
        fleet = _external_fleet(
            900, steps=2, n_homes=2, offsets=(-7.0, -8.0)
        )
        ts0 = fleet.current_timestamp_unix_s(0)
        ts1 = fleet.current_timestamp_unix_s(1)
        assert ts0 != ts1
        with pytest.raises(ValueError, match="common|differ"):
            fleet.current_timestamp_unix_s()
        with pytest.raises(ValueError):
            fleet.step(weather=_tick(ts0))
        assert fleet.current_step() == 0
        assert fleet.current_timestamp_unix_s(0) == ts0
        assert fleet.current_timestamp_unix_s(1) == ts1
        entries = fleet.step(weather=[_tick(ts0), _tick(ts1)])
        assert all(entry.get("ok") for entry in entries)
        assert fleet.current_step() == 1


class TestAlignedTimestampAndInactivePremises:
    def test_aligned_timestamp_tracks_active_premises_and_rejects_unaligned(self) -> None:
        fleet = _external_fleet(900, steps=2, n_homes=2)
        assert fleet.aligned_current_timestamp_unix_s() == START_UNIX_S
        ts = fleet.current_timestamp_unix_s(0)
        fleet.step(weather=[_tick(ts), _tick(ts)])
        assert fleet.aligned_current_timestamp_unix_s() == START_UNIX_S + 900

        mixed = _external_fleet(900, steps=2, n_homes=2, offsets=(-7.0, -8.0))
        with pytest.raises(ValueError, match="common|differ"):
            mixed.aligned_current_timestamp_unix_s()

    def test_terminal_error_premises_do_not_block_active_alignment(self) -> None:
        active_config = _sim_config(900, 1)
        configs = [
            DwellingConfig(
                hpxml=str(BASE_HPXML),
                schedule=str(BEOPT_SCHEDULE),
                weather=_external_config(),
                config=active_config,
                defaults=str(PACKAGED_DEFAULTS),
                bldg_id=1,
            ),
            DwellingConfig(
                hpxml=str(BASE_HPXML),
                schedule=str(BEOPT_SCHEDULE),
                weather=_external_config(),
                config=_callback_report_config(),
                defaults=str(PACKAGED_DEFAULTS),
                bldg_id=2,
            ),
        ]
        fleet = SteppableFleet.from_configs(configs, n_threads=0)
        assert fleet.build_errors == []
        entries = fleet.step(weather=_tick(START_UNIX_S))
        assert entries[0].get("ok") is True
        assert entries[1].get("ok") is False
        assert fleet.current_timestamp_unix_s(0) == START_UNIX_S + 900
        assert fleet.current_timestamp_unix_s(1) == START_UNIX_S
        assert fleet.aligned_current_timestamp_unix_s() == START_UNIX_S + 900

        # A fleet whose only premise latched terminal_error has no active
        # instant and reports HaresSimulationError, not ValueError.
        ended_configs = [
            DwellingConfig(
                hpxml=str(BASE_HPXML),
                schedule=str(BEOPT_SCHEDULE),
                weather=_external_config(),
                config=_callback_report_config(),
                defaults=str(PACKAGED_DEFAULTS),
                bldg_id=1,
            )
        ]
        ended = SteppableFleet.from_configs(ended_configs, n_threads=0)
        assert ended.step(weather=_tick(START_UNIX_S))[0].get("ok") is False
        with pytest.raises(HaresSimulationError, match="no active dwellings"):
            ended.aligned_current_timestamp_unix_s()


class TestUnsupportedEntryPoints:
    def test_refusal_messages_do_not_leak_rust_only_names(self) -> None:
        rust_only = (
            "step_with_weather",
            "step_batch_into_with_weather",
            "WeatherInput::External",
        )

        def assert_neutral(message: str, label: str) -> None:
            for token in rust_only:
                assert token not in message, f"{label} message leaks {token}: {message}"

        config = _sim_config(900, 1)
        dwelling = _external_dwelling(config)
        dwelling.initialize()
        with pytest.raises(HaresSimulationError) as exc:
            dwelling.step()
        assert "requires a WeatherTick" in str(exc.value)
        assert_neutral(str(exc.value), "dwelling missing tick")

        fleet = _external_fleet(900, steps=1, n_homes=1)
        with pytest.raises(ValueError) as exc:
            fleet.step()
        assert_neutral(str(exc.value), "fleet batch missing tick")

        cfg = DwellingConfig(
            hpxml=str(BASE_HPXML),
            schedule=str(BEOPT_SCHEDULE),
            weather=_external_config(),
            config=config,
            defaults=str(PACKAGED_DEFAULTS),
        )
        batch_fleet = Fleet.from_buildings([cfg])
        report = FleetReport(Selection.verbosity(0), Frequency.hourly())
        with pytest.raises(ValueError) as exc:
            batch_fleet.simulate(report)
        assert "External" in str(exc.value)
        assert_neutral(str(exc.value), "fleet simulate")

        site = {
            "latitude_deg": EXTERNAL_SITE.latitude_deg,
            "longitude_deg": EXTERNAL_SITE.longitude_deg,
            "elevation_m": EXTERNAL_SITE.elevation_m,
            "utc_offset_h": EXTERNAL_SITE.utc_offset_h,
        }
        with pytest.raises(ValueError) as exc:
            resample_weather(_external_config(), site, config)
        assert "External" in str(exc.value)
        assert_neutral(str(exc.value), "resample_weather config")
        with pytest.raises(ValueError) as exc:
            resample_weather(ParsedWeather.from_external(_external_config()), site, config)
        assert_neutral(str(exc.value), "resample_weather handle")

    def test_fleet_simulate_and_resample_weather_refuse_external(self) -> None:
        config = _sim_config(900, 2)
        cfg = DwellingConfig(
            hpxml=str(BASE_HPXML),
            schedule=str(BEOPT_SCHEDULE),
            weather=_external_config(),
            config=config,
            defaults=str(PACKAGED_DEFAULTS),
        )
        fleet = Fleet.from_buildings([cfg])
        report = FleetReport(Selection.verbosity(0), Frequency.hourly())
        with pytest.raises(ValueError, match="External"):
            fleet.simulate(report)

        site = {
            "latitude_deg": EXTERNAL_SITE.latitude_deg,
            "longitude_deg": EXTERNAL_SITE.longitude_deg,
            "elevation_m": EXTERNAL_SITE.elevation_m,
            "utc_offset_h": EXTERNAL_SITE.utc_offset_h,
        }
        with pytest.raises(ValueError, match="External"):
            resample_weather(_external_config(), site, config)
        with pytest.raises(ValueError, match="External"):
            resample_weather(ParsedWeather.from_external(_external_config()), site, config)


class TestExternalContinuity:
    def test_dwelling_weather_batch_checkpoint_restore_round_trips(
        self, constant_epw: Path
    ) -> None:
        config = _sim_config(900, 4)
        ticks = _step_ticks(constant_epw, config, START_UNIX_S)
        continuous = _external_dwelling(config)
        continuous.initialize()
        for tick in ticks[:2]:
            continuous.step(weather=_batch_for_ticks([tick]))
        checkpoint = bytes(continuous.save_checkpoint())
        forward = [
            _result_bits(continuous.step(weather=_batch_for_ticks([ticks[2]]))),
            _result_bits(continuous.step(weather=_batch_for_ticks([ticks[3]]))),
        ]

        restored = _external_dwelling(config)
        restored.initialize()
        restored.load_state(checkpoint)
        assert restored.current_timestamp_unix_s() == ticks[2].timestamp_unix_s
        with pytest.raises(HaresSimulationError, match="requires a WeatherTick"):
            restored.step()
        assert restored.current_timestamp_unix_s() == ticks[2].timestamp_unix_s
        replay = [
            _result_bits(restored.step(weather=_batch_for_ticks([ticks[2]]))),
            _result_bits(restored.step(weather=_batch_for_ticks([ticks[3]]))),
        ]
        assert replay == forward

        # The restored external checkpoint never reuses the recorded
        # historical tick for the next step's runtime input.
        restored_building = _external_dwelling(config)
        restored_building.initialize()
        restored_building.restore_building_state(checkpoint)
        assert restored_building.current_timestamp_unix_s() == START_UNIX_S

    def test_external_dwelling_pickle_resumes_with_fresh_tick(self) -> None:
        config = _sim_config(900, 2)
        continuous = _external_dwelling(config)
        continuous.initialize()
        continuous.step(weather=_tick(START_UNIX_S))
        restored = pickle.loads(pickle.dumps(continuous))

        assert restored.current_timestamp_unix_s() == START_UNIX_S + 900
        with pytest.raises(HaresSimulationError, match="requires a WeatherTick"):
            restored.step()
        assert _result_bits(restored.step(weather=_tick(START_UNIX_S + 900))) == _result_bits(
            continuous.step(weather=_tick(START_UNIX_S + 900))
        )

    def test_file_backed_tick_override_checkpoint_resumes_the_file(
        self, constant_epw: Path
    ) -> None:
        config = _sim_config(900, 3)
        ticks = _step_ticks(constant_epw, config, START_UNIX_S)
        continuous = _file_dwelling(constant_epw, config)
        continuous.initialize()
        continuous.step(weather=ticks[0])
        checkpoint = bytes(continuous.save_checkpoint())
        forward = [_result_bits(continuous.step()), _result_bits(continuous.step())]

        restored = _file_dwelling(constant_epw, config)
        restored.initialize()
        restored.load_state(checkpoint)
        replay = [_result_bits(restored.step()), _result_bits(restored.step())]
        assert replay == forward

    def test_fleet_external_snapshot_restore_rolls_back_counterfactually(
        self, constant_epw: Path
    ) -> None:
        config = _sim_config(900, 3)
        ticks = _step_ticks(constant_epw, config, START_UNIX_S)
        fleet = _external_fleet(900, steps=3, n_homes=2)
        for tick in ticks[:2]:
            fleet.step(weather=_batch_for_ticks([tick, tick]))
        snapshot = fleet.snapshot_state()
        assert fleet.current_timestamp_unix_s(0) == ticks[2].timestamp_unix_s

        forward = [
            entry_key(entry) for entry in fleet.step(weather=[ticks[2], ticks[2]])
        ]
        fleet.restore_state(snapshot)
        replay = [
            entry_key(entry) for entry in fleet.step(weather=[ticks[2], ticks[2]])
        ]
        assert replay == forward

        # A divergent branch changes the trajectory; restoring the same
        # snapshot again reproduces the counterfactual continuation bitwise.
        fleet.restore_state(snapshot)
        divergent_tick = _tick(
            fleet.current_timestamp_unix_s(0),
            dry_bulb_c=15.0,
            dew_point_c=5.0,
            sky_temp_c=-30.0,
        )
        divergent = [
            entry_key(entry)
            for entry in fleet.step(weather=[divergent_tick, divergent_tick])
        ]
        assert divergent != forward
        fleet.restore_state(snapshot)
        assert [
            entry_key(entry) for entry in fleet.step(weather=[ticks[2], ticks[2]])
        ] == forward

    def test_file_backed_fleet_snapshot_restore_with_tick_override(
        self, constant_epw: Path
    ) -> None:
        config = _sim_config(900, 3)
        ticks = _step_ticks(constant_epw, config, START_UNIX_S)
        configs = [
            DwellingConfig(
                hpxml=str(BASE_HPXML),
                schedule=str(BEOPT_SCHEDULE),
                weather=str(constant_epw),
                config=config,
                defaults=str(PACKAGED_DEFAULTS),
                bldg_id=1,
            )
        ]
        fleet = SteppableFleet.from_configs(configs, n_threads=0)
        fleet.step(weather=ticks[0])
        snapshot = fleet.snapshot_state()
        forward = [entry_key(entry) for entry in fleet.step()]
        fleet.restore_state(snapshot)
        divergent = _tick(
            fleet.current_timestamp_unix_s(0),
            dry_bulb_c=15.0,
            dew_point_c=5.0,
            sky_temp_c=-30.0,
        )
        assert [
            entry_key(entry) for entry in fleet.step(weather=divergent)
        ] != forward
        fleet.restore_state(snapshot)
        assert [entry_key(entry) for entry in fleet.step()] == forward

    def test_array_buffer_and_steppable_fleet_current_timestamp_helpers(
        self, constant_epw: Path
    ) -> None:
        # stdlib array.array('d') channels satisfy the same zero-copy contract
        # as numpy arrays.
        tick = _tick(START_UNIX_S)
        batch = WeatherBatch(
            START_UNIX_S,
            array("d", [tick.outdoor_drybulb_c]),
            array("d", [tick.outdoor_rh_frac]),
            array("d", [tick.ghi_w_m2]),
            array("d", [tick.dni_w_m2]),
            array("d", [tick.dhi_w_m2]),
            array("d", [tick.wind_speed_m_s]),
        )
        dwelling = _external_dwelling(_sim_config(900, 1))
        dwelling.initialize()
        dwelling.step(weather=batch)
        assert dwelling.current_timestamp_unix_s() == START_UNIX_S + 900
        assert math.isfinite(float(dwelling.latest_env()["outdoor_temp_c"]))

        # The same stdlib array.array('d') channels feed SteppableFleet's
        # WeatherBatch path, and both timestamp helpers track the active
        # premise's advancing instance.
        fleet = _external_fleet(900, steps=2, n_homes=2)
        assert fleet.current_timestamp_unix_s(0) == START_UNIX_S
        assert fleet.current_timestamp_unix_s(1) == START_UNIX_S
        assert fleet.aligned_current_timestamp_unix_s() == START_UNIX_S
        fleet_ticks = [
            _tick(START_UNIX_S, dry_bulb_c=5.0),
            _tick(START_UNIX_S, dry_bulb_c=6.0),
        ]

        def channel(getter: Callable[[WeatherTick], float]) -> array[float]:
            return array("d", [getter(tick) for tick in fleet_ticks])

        fleet_batch = WeatherBatch(
            START_UNIX_S,
            channel(lambda tick: tick.outdoor_drybulb_c),
            channel(lambda tick: tick.outdoor_rh_frac),
            channel(lambda tick: tick.ghi_w_m2),
            channel(lambda tick: tick.dni_w_m2),
            channel(lambda tick: tick.dhi_w_m2),
            channel(lambda tick: tick.wind_speed_m_s),
        )
        entries = fleet.step(weather=fleet_batch)
        assert all(entry.get("ok") for entry in entries)
        assert fleet.current_timestamp_unix_s(0) == START_UNIX_S + 900
        assert fleet.current_timestamp_unix_s(1) == START_UNIX_S + 900
        assert fleet.aligned_current_timestamp_unix_s() == START_UNIX_S + 900
