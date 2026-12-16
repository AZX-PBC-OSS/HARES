"""`resample_weather`: the engine's own per-step weather channels, exposed
through Python. The acceptance: the exposed channels match the run's
internal series bitwise."""

from pathlib import Path

import pytest
from conftest import (
    DENVER_ELEVATION_M,
    DENVER_ISA_PRESSURE_KPA,
    HARES_DEFAULTS,
    INVALID_ELEVATIONS_M,
    RESSTOCK_DENVER_SITE,
    RESSTOCK_HOME,
    RESSTOCK_SCHEDULE,
    RESSTOCK_WEATHER,
)

from hares import (
    Destination,
    Dwelling,
    ParsedWeather,
    ReportSpec,
    Selection,
    SimulationConfig,
    SiteLocationOverride,
    resample_weather,
)

ROOT = Path(__file__).resolve().parents[2]
FIXTURE = ROOT / "tests/fixtures/parity/cz4a_ashp_hpwh"

WEATHER_VARIABLES = [
    "Outdoor Dry Bulb (C)",
    "Outdoor Humidity Ratio (kg/kg)",
    "Outdoor Pressure (kPa)",
    "Wind Speed (m/s)",
    "Sky Temperature (C)",
    "GHI (W/m2)",
    "DNI (W/m2)",
    "DHI (W/m2)",
    "Temperature - Ground (C)",
    "Hot Water Mains Temperature (C)",
]


def _config(time_res: int) -> SimulationConfig:
    return SimulationConfig(
        duration=48 * 3600,
        time_res=time_res,
        start_time="2023-01-01T00:00:00-07:00",
        reports=[],
    )


def _report_config(time_res: int) -> SimulationConfig:
    return SimulationConfig(
        duration=48 * 3600,
        time_res=time_res,
        start_time="2023-01-01T00:00:00-07:00",
        reports=[
            ReportSpec(
                "weather",
                Selection.named(WEATHER_VARIABLES),
                Destination.memory(),
            )
        ],
    )


def _site_dict() -> dict[str, float]:
    """The resolved site, the values the run's dwelling was built with:
    the fixture's HPXML site, whose elevation falls back to the weather
    header's."""
    weather = ParsedWeather.from_path(str(FIXTURE / "weather.epw"))
    return {
        "latitude_deg": 40.01,
        "longitude_deg": -105.27,
        "elevation_m": weather.elevation_m,
        "utc_offset_h": -7.0,
    }


def test_resample_weather_matches_in_python():
    site = _site_dict()
    config = _config(900)
    frame = resample_weather(str(FIXTURE / "weather.epw"), site, config)

    dwelling = Dwelling.from_hpxml(
        str(FIXTURE / "building.xml"),
        str(FIXTURE / "schedule.csv"),
        str(FIXTURE / "weather.epw"),
        config=_report_config(900),
        defaults=str(HARES_DEFAULTS),
        bldg_id=1,
    )
    dwelling.initialize()
    result = dwelling.simulate()
    run = result.reports[0].table()

    assert frame.height == run.height, "one row per step"
    assert frame.columns[:1] == ["Time"]
    assert frame.columns[1:] == WEATHER_VARIABLES

    for name in WEATHER_VARIABLES:
        exposed = frame.get_column(name).to_list()
        internal = run.get_column(name).to_list()
        assert len(exposed) == len(internal)
        for exposed_value, internal_value in zip(exposed, internal, strict=True):
            assert exposed_value == internal_value, (
                f"{name}: the exposed channel equals the run's series on bits"
            )


@pytest.mark.parametrize("time_res", [900, 3600])
def test_resample_weather_row_counts(time_res: int):
    site = _site_dict()
    frame = resample_weather(str(FIXTURE / "weather.epw"), site, _config(time_res))
    steps = (48 * 3600) // time_res
    assert frame.height == steps
    assert frame.columns == ["Time", *WEATHER_VARIABLES]


PRESSURE_HUMIDITY_VARIABLES = [
    "Outdoor Pressure (kPa)",
    "Outdoor Humidity Ratio (kg/kg)",
]


def _resstock_config(time_res: int) -> SimulationConfig:
    """A day over the ResStock CSV weather, resolved to Denver's elevation."""
    return SimulationConfig(
        start_time="2018-01-01T00:00:00-08:00",
        duration=24 * 3600,
        time_res=time_res,
        site_location=SiteLocationOverride(elevation_m=DENVER_ELEVATION_M),
        reports=[
            ReportSpec(
                "weather",
                Selection.named(PRESSURE_HUMIDITY_VARIABLES),
                Destination.memory(),
            )
        ],
    )


class TestResStockSitePressure:
    def test_pressure_and_humidity_match_dwelling_bitwise(self):
        """The exposed channels for an elevation-derived ResStock CSV at
        Denver's elevation are the run's own series: the pressure and
        humidity columns equal the dwelling report's bitwise."""
        config = _resstock_config(900)
        frame = resample_weather(RESSTOCK_WEATHER, RESSTOCK_DENVER_SITE, config)

        dwelling = Dwelling.from_hpxml(
            RESSTOCK_HOME,
            RESSTOCK_SCHEDULE,
            RESSTOCK_WEATHER,
            config=config,
            bldg_id=176227,
        )
        dwelling.initialize()
        run = dwelling.simulate().reports[0].table()

        assert frame.height == run.height, "one row per step"
        for name in PRESSURE_HUMIDITY_VARIABLES:
            exposed = frame.get_column(name).to_list()
            internal = run.get_column(name).to_list()
            assert exposed == internal, (
                f"{name}: the exposed channel equals the run's series on bits"
            )
        pressures = run.get_column("Outdoor Pressure (kPa)").to_list()
        assert set(pressures) == {DENVER_ISA_PRESSURE_KPA}, (
            "the run evaluates the CSV weather at the resolved site's ISA pressure"
        )

    @pytest.mark.parametrize("elevation_m", INVALID_ELEVATIONS_M)
    def test_invalid_elevation_raises_value_error(self, elevation_m: float):
        site = dict(RESSTOCK_DENVER_SITE, elevation_m=elevation_m)
        with pytest.raises(ValueError, match="elevation") as exc_info:
            resample_weather(RESSTOCK_WEATHER, site, _resstock_config(900))
        message = str(exc_info.value)
        assert "[-500, 9000] m" in message
        assert str(elevation_m).lower() in message.lower()

    @pytest.mark.parametrize(
        ("field", "value", "expected_field", "expected_bounds", "expected_value"),
        [
            ("latitude_deg", -200.0, "latitude", "[-90, 90] degrees", "-200"),
            ("latitude_deg", float("nan"), "latitude", "[-90, 90] degrees", "nan"),
            ("longitude_deg", 200.0, "longitude", "[-180, 180] degrees", "200"),
            ("longitude_deg", float("nan"), "longitude", "[-180, 180] degrees", "nan"),
            ("utc_offset_h", 20.0, "UTC offset", "[-14, 14] hours", "20"),
            ("utc_offset_h", float("nan"), "UTC offset", "[-14, 14] hours", "nan"),
        ],
        ids=[
            "latitude_below_min",
            "latitude_nan",
            "longitude_above_max",
            "longitude_nan",
            "utc_offset_above_max",
            "utc_offset_nan",
        ],
    )
    def test_invalid_site_coordinates_and_utc_offset_raise_value_error(
        self,
        field: str,
        value: float,
        expected_field: str,
        expected_bounds: str,
        expected_value: str,
    ):
        site = dict(RESSTOCK_DENVER_SITE, **{field: value})
        with pytest.raises(ValueError, match=expected_field) as exc_info:
            resample_weather(RESSTOCK_WEATHER, site, _resstock_config(900))
        message = str(exc_info.value)
        assert expected_bounds in message
        assert expected_value in message.lower()

    def test_malformed_epw_header_latitude_raises_value_error(self, tmp_path: Path):
        epw_text = (FIXTURE / "weather.epw").read_text(encoding="utf-8")
        first_line, rest = epw_text.split("\n", 1)
        fields = first_line.split(",")
        fields[6] = "-200.0"
        bad_epw = tmp_path / "bad_lat.epw"
        bad_epw.write_text(",".join(fields) + "\n" + rest, encoding="utf-8")

        with pytest.raises(ValueError, match="location latitude"):
            ParsedWeather.from_path(str(bad_epw))
