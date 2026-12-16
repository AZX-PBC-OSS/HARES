"""The HRV/ERV economizer bypass's Python surface, end to end: a default
HPXML HRV runs with the bypass disabled, an explicit three-field override
opts in and gates on the thermodynamics, invalid or coreless bypass
configurations fail closed with ``ValueError`` at the boundary, and the
resolved-parameter read-back reports what the physics actually uses."""

from __future__ import annotations

from pathlib import Path
from typing import Any

import pytest
from conftest import HARES_DEFAULTS, ROOT, SCHEDULE, WEATHER

from hares import Destination, Dwelling, DwellingBlueprint, ReportSpec, Selection, SimulationConfig
from hares._hares import Equipment

HRV_FIXTURE = ROOT / "vendors/OCHRE/test/OS-HPXML Sample Files/base-mechvent-hrv.xml"
ERV_FIXTURE = ROOT / "vendors/OCHRE/test/OS-HPXML Sample Files/base-mechvent-erv.xml"
BALANCED_FIXTURE = ROOT / "vendors/OCHRE/test/OS-HPXML Sample Files/base-mechvent-balanced.xml"

# The full three-field opt-in: outdoor band [10, 25] C with a 20 C indoor
# comfort floor. The constant-weather scenarios below hold the zone near
# its cooling setpoint, so every step's gate decision is the same.
BYPASS_OVERRIDE: dict[str, float] = {
    "bypass_temp_min_c": 10.0,
    "bypass_temp_max_c": 25.0,
    "bypass_indoor_min_temp_c": 20.0,
}

def sim_config() -> SimulationConfig:
    """A fresh July-day config per call: no two dwellings share one.

    A July day at 3600 s steps: warm enough that the air conditioner runs,
    short enough that each scenario stays fast. The verbosity-8 memory
    frame is what the run's envelope-load metrics are computed from.
    """
    return SimulationConfig(
        start_time="2019-07-15T00:00:00",
        duration=86400,
        time_res=3600,
        metrics=True,
        reports=[ReportSpec("frame", Selection.verbosity(8), Destination.memory())],
    )


STEPS_PER_DAY = 24

# The rated supply fan power the HRV fixture resolves to; bypass scaling
# multiplies it by 0.6.
RATED_SUPPLY_FAN_POWER_W = 30.0


def constant_weather(tmp_path: Path, dry_bulb_c: float, dew_point_c: float) -> str:
    """A deterministic weather year: the committed Denver EPW's calendar,
    solar and pressure with every hour's dry-bulb and dew-point pinned, so
    each scenario's per-step gate decision is the same on every step."""
    lines = Path(WEATHER).read_text(encoding="utf-8").splitlines()
    header, data_rows = lines[:8], lines[8:]
    assert header[-1].startswith("DATA PERIODS"), "the committed EPW carries its headers"
    assert len(data_rows) == 8760, "the committed EPW carries a standard year"
    pinned = []
    for row in data_rows:
        fields = row.split(",")
        fields[6] = f"{dry_bulb_c:.1f}"
        fields[7] = f"{dew_point_c:.1f}"
        pinned.append(",".join(fields))
    path = tmp_path / f"constant_{dry_bulb_c:g}c_dewpoint_{dew_point_c:g}c.epw"
    path.write_text("\n".join(header + pinned) + "\n", encoding="utf-8")
    return str(path)


def ventilation_dwelling(
    tmp_path: Path,
    overrides: dict[str, Any] | None = None,
    hpxml: str | Path = HRV_FIXTURE,
    dry_bulb_c: float = 23.5,
    dew_point_c: float = 12.0,
) -> Dwelling:
    """An assembled, initialized dwelling whose ventilation unit is the
    fixture's own HPXML-resolved fan under the caller's dwelling-level
    overrides, run on the pinned constant weather."""
    dwelling = Dwelling.from_hpxml(
        str(hpxml),
        SCHEDULE,
        constant_weather(tmp_path, dry_bulb_c, dew_point_c),
        defaults=str(HARES_DEFAULTS),
        bldg_id=42,
        config=sim_config(),
        overrides=overrides,
    )
    dwelling.initialize()
    return dwelling


def ventilation_fan(dwelling: Dwelling) -> Equipment:
    fans = [eq for eq in dwelling.equipment() if eq.name == "Ventilation Fan"]
    assert len(fans) == 1, "the fixture resolves exactly one whole-building fan"
    return fans[0]


def bypass_series(dwelling: Dwelling) -> list[float]:
    """The fan's ``bypass_active`` telemetry on every step of the day."""
    series = []
    for _ in range(STEPS_PER_DAY):
        dwelling.step()
        series.append(ventilation_fan(dwelling).telemetry()["bypass_active"])
    return series


def ventilation_parameters(dwelling: Dwelling) -> dict[str, tuple[float, str]]:
    """The ventilation unit's resolved-parameter read-back, keyed by name."""
    model = dwelling.resolved_model()
    entries = [
        eq
        for eq in model["equipment"]
        if eq["name"] == "Ventilation Fan"
    ]
    assert len(entries) == 1, "the read-back carries one ventilation unit"
    return {
        parameter["name"]: (parameter["value"], parameter["unit"])
        for parameter in entries[0]["parameters"]
    }


class TestDefaultHpxmlHrvRunsBypassDisabled:
    """The default-disabled contract: an HPXML HRV with no bypass elements
    defaults to a disabled bypass, so warm outdoor air never actuates it."""

    @pytest.mark.parametrize(
        ("hpxml_fixture", "label"),
        [(HRV_FIXTURE, "HRV"), (ERV_FIXTURE, "ERV")],
        ids=["hrv", "erv"],
    )
    def test_read_back_reports_bypass_disabled_without_thresholds(
        self, tmp_path, hpxml_fixture: Path, label: str
    ):
        dwelling = ventilation_dwelling(tmp_path, hpxml=hpxml_fixture)

        parameters = ventilation_parameters(dwelling)

        assert parameters["bypass_configured"] == (0.0, "-"), (
            f"{label} with bypass disabled must publish bypass_configured = 0.0"
        )
        for threshold in (
            "bypass_temp_min_c",
            "bypass_temp_max_c",
            "bypass_indoor_min_temp_c",
        ):
            assert threshold not in parameters, (
                f"a disabled {label} bypass publishes no {threshold} read-back"
            )

    @pytest.mark.parametrize(
        "coreless_fixture",
        ["balanced", "exhaust-only"],
        ids=["balanced", "exhaust-only"],
    )
    def test_coreless_unit_omits_bypass_configured_from_read_back(
        self, tmp_path, coreless_fixture: str
    ):
        hpxml = (
            exhaust_only_hpxml(tmp_path)
            if coreless_fixture == "exhaust-only"
            else BALANCED_FIXTURE
        )
        dwelling = ventilation_dwelling(tmp_path, hpxml=hpxml)

        parameters = ventilation_parameters(dwelling)

        for key in (
            "bypass_configured",
            "bypass_temp_min_c",
            "bypass_temp_max_c",
            "bypass_indoor_min_temp_c",
        ):
            assert key not in parameters, (
                f"coreless {coreless_fixture} ventilation must not publish {key}"
            )

    @pytest.mark.parametrize("dry_bulb_c", [23.5, 24.5], ids=["warm-23_5c", "warm-24_5c"])
    def test_warm_outdoor_weather_keeps_the_bypass_inactive(self, tmp_path, dry_bulb_c):
        dwelling = ventilation_dwelling(tmp_path, dry_bulb_c=dry_bulb_c)

        series = bypass_series(dwelling)
        telemetry = ventilation_fan(dwelling).telemetry()

        assert series == [0.0] * STEPS_PER_DAY
        assert telemetry["vent_supply_fan_power_w"] == RATED_SUPPLY_FAN_POWER_W, (
            "the bypass's 0.6 fan-power scaling must not apply while disabled"
        )

    def test_higher_sensible_recovery_lowers_cooling_energy(self, tmp_path):
        """With the bypass disabled, warm outdoor air is pre-cooled by the
        recovery core: the higher the sensible recovery efficiency, the
        less cooling energy the day needs."""

        def cooling_kwh(sensible_effectiveness: float) -> float:
            dwelling = ventilation_dwelling(
                tmp_path,
                overrides={"Ventilation Fan": {"sensible_effectiveness": sensible_effectiveness}},
                dry_bulb_c=28.0,
            )
            result = dwelling.simulate()
            metrics = result.metrics
            assert metrics is not None, "the run carries its metrics"
            loads = metrics.envelope_loads_kwh
            assert loads is not None, "the run carries the envelope-load metrics"
            return loads.hvac_cooling_kwh

        efficient = cooling_kwh(0.76)
        inefficient = cooling_kwh(0.01)

        assert efficient < inefficient - 0.5, (
            f"SRE 0.76 must cool materially less than SRE 0.01, got {efficient} vs {inefficient}"
        )


class TestExplicitBypassOverride:
    """The full three-field override opts the HRV in and gates the damper
    on the outdoor band, the indoor comfort floor, and, for an ERV, the
    moist-air enthalpy comparison."""

    @pytest.mark.parametrize(
        ("hpxml_fixture", "label"),
        [(HRV_FIXTURE, "HRV"), (ERV_FIXTURE, "ERV")],
        ids=["hrv", "erv"],
    )
    def test_read_back_reports_bypass_configured_with_thresholds(
        self, tmp_path, hpxml_fixture: Path, label: str
    ):
        dwelling = ventilation_dwelling(
            tmp_path,
            hpxml=hpxml_fixture,
            overrides={"Ventilation Fan": BYPASS_OVERRIDE},
        )

        parameters = ventilation_parameters(dwelling)

        assert parameters["bypass_configured"] == (1.0, "-"), f"{label} bypass_configured"
        assert parameters["bypass_temp_min_c"] == (10.0, "C"), f"{label} bypass_temp_min_c"
        assert parameters["bypass_temp_max_c"] == (25.0, "C"), f"{label} bypass_temp_max_c"
        assert parameters["bypass_indoor_min_temp_c"] == (20.0, "C"), (
            f"{label} bypass_indoor_min_temp_c"
        )

    def test_bypass_activates_in_free_cooling_weather(self, tmp_path):
        """Warm outdoor air below the indoor zone inside the band: the
        damper opens, the recovery core contributes nothing, and the
        supply fan scales to 0.6 of rated."""
        dwelling = ventilation_dwelling(tmp_path, overrides={"Ventilation Fan": BYPASS_OVERRIDE})

        series = bypass_series(dwelling)
        telemetry = ventilation_fan(dwelling).telemetry()

        assert series == [1.0] * STEPS_PER_DAY
        assert telemetry["supply_temp_c"] == pytest.approx(23.5), (
            "the bypassed core passes outdoor air through unchanged"
        )
        assert telemetry["sensible_recovery_w"] == 0.0
        assert telemetry["vent_supply_fan_power_w"] == pytest.approx(
            RATED_SUPPLY_FAN_POWER_W * 0.6
        )

    def test_blueprint_build_applies_the_bypass_override(self, tmp_path):
        """The two-phase Python entry point lands the same override before
        its build, rather than only the direct dwelling constructor."""
        blueprint = DwellingBlueprint.from_hpxml(
            str(HRV_FIXTURE),
            SCHEDULE,
            constant_weather(tmp_path, 23.5, 12.0),
            defaults=str(HARES_DEFAULTS),
            bldg_id=42,
            config=sim_config(),
            overrides={"Ventilation Fan": BYPASS_OVERRIDE},
        )

        dwelling = blueprint.build()
        dwelling.initialize()

        assert ventilation_parameters(dwelling)["bypass_configured"] == (1.0, "-")
        dwelling.step()
        assert ventilation_fan(dwelling).telemetry()["bypass_active"] == 1.0

    def test_blueprint_build_rejects_an_incomplete_bypass_override(self, tmp_path):
        """Validation remains fail-closed when assembly is deferred until
        ``build()`` on the blueprint entry point."""
        blueprint = DwellingBlueprint.from_hpxml(
            str(HRV_FIXTURE),
            SCHEDULE,
            constant_weather(tmp_path, 23.5, 12.0),
            defaults=str(HARES_DEFAULTS),
            bldg_id=42,
            config=sim_config(),
            overrides={"Ventilation Fan": {"bypass_temp_min_c": 10.0}},
        )

        with pytest.raises(ValueError, match="missing bypass_temp_max_c, bypass_indoor_min_temp_c"):
            blueprint.build()

    def test_bypass_locks_out_above_the_outdoor_band(self, tmp_path):
        """Outdoor air above the band re-engages the recovery core: the
        bypass telemetry drops back to inactive with the full exchange and
        fan power restored."""
        dwelling = ventilation_dwelling(
            tmp_path,
            overrides={"Ventilation Fan": BYPASS_OVERRIDE},
            dry_bulb_c=26.5,
        )

        series = bypass_series(dwelling)
        telemetry = ventilation_fan(dwelling).telemetry()

        assert series == [0.0] * STEPS_PER_DAY
        assert telemetry["sensible_recovery_w"] != 0.0, (
            "the locked-out core must exchange heat again"
        )
        assert telemetry["vent_supply_fan_power_w"] == RATED_SUPPLY_FAN_POWER_W

    def test_bypass_respects_the_indoor_comfort_floor(self, tmp_path):
        """An indoor zone below the configured floor keeps the recovery
        core engaged even with the outdoor air favourable inside the band:
        the floor protects the heating mode."""
        dwelling = ventilation_dwelling(
            tmp_path,
            overrides={
                "Ventilation Fan": {**BYPASS_OVERRIDE, "bypass_indoor_min_temp_c": 30.0}
            },
        )

        series = bypass_series(dwelling)
        telemetry = ventilation_fan(dwelling).telemetry()

        assert series == [0.0] * STEPS_PER_DAY
        assert telemetry["sensible_recovery_w"] != 0.0
        assert telemetry["vent_supply_fan_power_w"] == RATED_SUPPLY_FAN_POWER_W

    def test_hrv_bypass_ignores_outdoor_enthalpy(self, tmp_path):
        """An HRV has no latent recovery to protect, so the enthalpy gate
        is the ERV's alone: the same humid outdoor air that locks an ERV
        out leaves the HRV's bypass active."""
        dwelling = ventilation_dwelling(
            tmp_path,
            overrides={"Ventilation Fan": BYPASS_OVERRIDE},
            dew_point_c=19.0,
        )

        assert bypass_series(dwelling) == [1.0] * STEPS_PER_DAY


class TestErvEnthalpyGate:
    """The ERV's bypass also requires the outdoor air's moist-air enthalpy
    to be strictly below the indoor air's, so humid outdoor air cannot
    race past the core's latent recovery."""

    def test_humid_outdoor_air_locks_the_erv_bypass_out(self, tmp_path):
        dwelling = ventilation_dwelling(
            tmp_path,
            hpxml=ERV_FIXTURE,
            overrides={"Ventilation Fan": BYPASS_OVERRIDE},
            dew_point_c=19.0,
        )

        assert bypass_series(dwelling) == [0.0] * STEPS_PER_DAY
        telemetry = ventilation_fan(dwelling).telemetry()

        assert telemetry["latent_recovery_w"] != 0.0, (
            "the lockout must come from the enthalpy gate, not from a dead "
            "latent core: the ERV's latent recovery must be live"
        )

    def test_dry_outdoor_air_leaves_the_erv_bypass_active(self, tmp_path):
        """The same outdoor dry-bulb with a dry dew point flips the
        enthalpy comparison, so the lockout above is the enthalpy gate's
        own decision."""
        dwelling = ventilation_dwelling(
            tmp_path,
            hpxml=ERV_FIXTURE,
            overrides={"Ventilation Fan": BYPASS_OVERRIDE},
            dew_point_c=5.0,
        )

        assert bypass_series(dwelling) == [1.0] * STEPS_PER_DAY


def exhaust_only_hpxml(tmp_path: Path) -> str:
    """The balanced fixture's whole-building fan rewritten to exhaust only:
    a coreless unit the override channel targets by the same class name."""
    hpxml = tmp_path / "exhaust-only.xml"
    hpxml.write_text(
        BALANCED_FIXTURE.read_text(encoding="utf-8").replace(
            "<FanType>balanced</FanType>", "<FanType>exhaust only</FanType>"
        ),
        encoding="utf-8",
    )
    return str(hpxml)


# The fail-closed validation matrix through the Python boundary: an
# incomplete or inconsistent triple, a non-finite threshold, and any
# bypass field on a coreless unit raise ``ValueError`` while the dwelling
# assembles, with the message naming the offending field(s) or unit.
INVALID_BYPASS_OVERRIDES = [
    # The missing-field fragments anchor on the message's "missing " tail:
    # every field name also appears in its "all three fields (...)" list,
    # so a bare name would pass even if the wrong field were named missing.
    pytest.param(
        {"bypass_temp_min_c": 10.0},
        ["missing bypass_temp_max_c, bypass_indoor_min_temp_c"],
        id="single-field",
    ),
    pytest.param(
        {"bypass_temp_min_c": 10.0, "bypass_indoor_min_temp_c": 20.0},
        ["missing bypass_temp_max_c"],
        id="two-fields-missing-max",
    ),
    pytest.param(
        {"bypass_temp_min_c": 10.0, "bypass_temp_max_c": 25.0},
        ["missing bypass_indoor_min_temp_c"],
        id="two-fields-missing-indoor-min",
    ),
    pytest.param(
        {
            "bypass_temp_min_c": 25.0,
            "bypass_temp_max_c": 20.0,
            "bypass_indoor_min_temp_c": 20.0,
        },
        ["bypass_temp_min_c (25) must be <= bypass_temp_max_c (20)"],
        id="inverted-outdoor-range",
    ),
    pytest.param(
        {
            "bypass_temp_min_c": float("nan"),
            "bypass_temp_max_c": 20.0,
            "bypass_indoor_min_temp_c": 20.0,
        },
        ["non-finite float value", "bypass_temp_min_c"],
        id="nan-threshold",
    ),
    pytest.param(
        {
            "bypass_temp_min_c": 10.0,
            "bypass_temp_max_c": float("inf"),
            "bypass_indoor_min_temp_c": 20.0,
        },
        ["non-finite float value", "bypass_temp_max_c"],
        id="infinite-threshold",
    ),
    pytest.param(
        {"bypass_temp_min_c": 10.0, "bypass_temp_max_c": 20.0},
        ["missing bypass_indoor_min_temp_c"],
        id="legacy-two-field-opt-in",
    ),
]


class TestBypassOverrideValidation:
    """Invalid bypass configurations fail closed at the Python boundary:
    the dwelling's assembly (inside ``Dwelling.from_hpxml``) runs the
    equipment's init and raises before any dwelling exists."""

    @pytest.mark.parametrize(("override", "fragments"), INVALID_BYPASS_OVERRIDES)
    def test_invalid_override_raises_value_error_naming_the_offender(
        self, tmp_path, override: dict[str, Any], fragments: list[str]
    ):
        with pytest.raises(ValueError) as raised:
            ventilation_dwelling(tmp_path, overrides={"Ventilation Fan": override})

        for fragment in fragments:
            assert fragment in str(raised.value), (
                f"the error must name '{fragment}': {raised.value}"
            )

    @pytest.mark.parametrize(
        ("coreless_fixture", "coreless_type"),
        [("balanced", "Balanced"), ("exhaust-only", "ExhaustFan")],
        ids=["balanced", "exhaust-only"],
    )
    def test_coreless_unit_rejects_any_bypass_field(
        self, tmp_path, coreless_fixture: str, coreless_type: str
    ):
        hpxml = (
            exhaust_only_hpxml(tmp_path)
            if coreless_fixture == "exhaust-only"
            else BALANCED_FIXTURE
        )
        with pytest.raises(ValueError) as raised:
            ventilation_dwelling(
                tmp_path, hpxml=hpxml, overrides={"Ventilation Fan": BYPASS_OVERRIDE}
            )

        message = str(raised.value)
        assert "Ventilation Fan" in message, f"the error must name the unit: {message}"
        assert f"{coreless_type} ventilation has no heat-recovery core" in message, (
            f"the error must name the coreless type: {message}"
        )
