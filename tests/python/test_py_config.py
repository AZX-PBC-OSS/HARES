"""Tests for SimulationConfig, SiteLocationOverride and DwellingConfig bindings.

Row 34: one config type across TOML, synthetic TOML and Python. The
constructor's keywords are the Rust field names, its defaults the Rust serde
defaults, and the validation the TOML path runs runs here too.
"""

import inspect
import re
import tomllib
from typing import Any, assert_type, cast

import pytest
from conftest import (
    HARES_DEFAULTS,
    HPXML,
    REMOVED_SITE_KEYWORD_MESSAGES,
    SCHEDULE,
    WEATHER,
    multizone_hpxml,
    multizone_manifest,
    multizone_manifest_toml,
)

from hares import (
    Destination,
    Dwelling,
    DwellingBlueprint,
    DwellingConfig,
    ElectricalService,
    ElectricalServiceName,
    GridServiceConfig,
    HealthPolicy,
    NaturalVentilationConfig,
    NaturalVentilationSchedule,
    ReportSpec,
    Selection,
    SimulationConfig,
    SiteLocationOverride,
    defaults_dir,
    input_schema,
)

START = "2024-01-01T00:00:00Z"


def required_kwargs() -> dict[str, Any]:
    return {"start_time": START, "duration": 3600}


class TestSimulationConfig:
    """Test SimulationConfig Python type."""

    def test_python_and_toml_defaults_come_from_one_table(self):
        """A config built in Python with only the required arguments and a
        config parsed from the same two required keys resolve field for
        field equal: the defaults come from the one serde table."""
        toml_text = f'start_time = "{START}"\nduration = 3600\n'
        toml_cfg = SimulationConfig.from_toml(toml_text)
        py_cfg = SimulationConfig(**required_kwargs())
        assert py_cfg.start_time == toml_cfg.start_time
        assert py_cfg.duration == toml_cfg.duration
        assert py_cfg.time_res == toml_cfg.time_res
        assert py_cfg.reports == toml_cfg.reports
        assert py_cfg.output_chunk_size == toml_cfg.output_chunk_size
        assert py_cfg.setpoint_deadband_c == toml_cfg.setpoint_deadband_c
        assert (
            py_cfg.metrics_min_hvac_runtime_fraction
            == toml_cfg.metrics_min_hvac_runtime_fraction
        )
        assert py_cfg.metrics_min_hvac_delivered_j == toml_cfg.metrics_min_hvac_delivered_j
        assert py_cfg.master_seed == toml_cfg.master_seed
        assert py_cfg.civil_timezone == toml_cfg.civil_timezone
        assert py_cfg.daylight_saving == toml_cfg.daylight_saving
        assert py_cfg.max_consecutive_step_failures == toml_cfg.max_consecutive_step_failures
        assert py_cfg.site_location.latitude_deg == toml_cfg.site_location.latitude_deg
        assert py_cfg.site_location.longitude_deg == toml_cfg.site_location.longitude_deg
        assert py_cfg.site_location.elevation_m == toml_cfg.site_location.elevation_m
        assert py_cfg.site_location.utc_offset_h == toml_cfg.site_location.utc_offset_h
        # And the Python-built config serialises to exactly what from_toml
        # parses back to the same config.
        assert SimulationConfig.from_toml(py_cfg.to_toml()) == py_cfg or (
            py_cfg.to_toml() == toml_cfg.to_toml()
        )

    def test_construction_with_kwargs(self):
        cfg = SimulationConfig(start_time=START, duration=3600, time_res=60, master_seed=42)
        assert cfg.duration == 3600
        assert cfg.time_res == 60
        assert cfg.master_seed == 42
        assert cfg.start_time == "2024-01-01T00:00:00+00:00"
        assert cfg.reports == []

    def test_health_policy_defaults_to_empty(self):
        """A config built without a health policy carries the empty one."""
        cfg = SimulationConfig(**required_kwargs())
        assert cfg.health_policy == HealthPolicy()
        assert cfg.health_policy.max_port_rollbacks is None
        assert cfg.health_policy.max_rejected_control_signals is None
        assert cfg.health_policy.max_clamped_actions is None
        assert cfg.health_policy.max_curve_index_clamps is None
        assert cfg.health_policy.require_warmup_convergence is False

    def test_health_policy_strict_sets_every_limit(self):
        policy = HealthPolicy.strict()
        assert policy.max_port_rollbacks == 0
        assert policy.max_rejected_control_signals == 0
        assert policy.max_clamped_actions == 0
        assert policy.max_curve_index_clamps == 0
        assert policy.require_warmup_convergence is True

    def test_health_policy_python_round_trip(self):
        """A strict policy passed to SimulationConfig survives to_toml and
        from_toml as an equal policy."""
        policy = HealthPolicy.strict()
        cfg = SimulationConfig(**required_kwargs(), health_policy=policy)
        assert cfg.health_policy == policy
        round_tripped = SimulationConfig.from_toml(cfg.to_toml())
        assert round_tripped.health_policy == policy
        # A custom policy round-trips field for field, the unset fields
        # staying unset.
        custom = HealthPolicy(
            max_port_rollbacks=2,
            max_clamped_actions=4,
            require_warmup_convergence=True,
        )
        cfg = SimulationConfig(**required_kwargs(), health_policy=custom)
        assert cfg.health_policy == custom
        assert cfg.health_policy.max_rejected_control_signals is None
        round_tripped = SimulationConfig.from_toml(cfg.to_toml())
        assert round_tripped.health_policy == custom

    def test_duration_and_time_res_accept_timedelta(self):
        from datetime import timedelta

        cfg = SimulationConfig(
            start_time=START, duration=timedelta(hours=1), time_res=timedelta(minutes=1)
        )
        assert cfg.duration == 3600
        assert cfg.time_res == 60
        whole = timedelta(hours=1, milliseconds=500)
        with pytest.raises(ValueError, match="whole number of seconds"):
            SimulationConfig(start_time=START, duration=whole)

    def test_custom_values_accepted_and_round_trip(self):
        reports = [
            ReportSpec("frame", Selection.verbosity(5), Destination.memory()),
            ReportSpec(
                "archive",
                Selection.named(["Total Electric Power (kW)"]),
                Destination.parquet("/tmp/output.parquet", overwrite=True),
            ),
        ]
        cfg = SimulationConfig(
            start_time="2024-06-15T12:00:00Z",
            duration=7200,
            time_res=300,
            reports=reports,
            output_chunk_size=5000,
            master_seed=42,
            civil_timezone="America/Denver",
            setpoint_deadband_c=1.5,
        )
        assert cfg.start_time == "2024-06-15T12:00:00+00:00"
        assert cfg.duration == 7200
        assert cfg.time_res == 300
        assert len(cfg.reports) == 2
        assert cfg.reports[0].name == "frame"
        assert repr(cfg.reports[0].destination) == "Destination.memory()"
        assert repr(cfg.reports[1].destination) == (
            "Destination.parquet(/tmp/output.parquet, overwrite=true)"
        )
        assert cfg.output_chunk_size == 5000
        assert cfg.master_seed == 42
        assert cfg.civil_timezone == "America/Denver"
        assert cfg.setpoint_deadband_c == 1.5

    def test_repr_includes_key_info(self):
        cfg = SimulationConfig(
            start_time=START, duration=3600, master_seed=42, strict_envelope_lut=True
        )
        r = repr(cfg)
        assert "SimulationConfig" in r
        assert "2024-01-01" in r
        assert "3600" in r
        assert "master_seed=42" in r
        assert "strict_envelope_lut=true" in r
        assert "physics_profile='accurate'" in r

    def test_physics_profile_defaults_accurate_and_round_trips(self):
        """The profile defaults to accurate on both construction paths,
        accepts fast explicitly, round-trips through the getter, setter,
        repr and TOML, and absent TOML means accurate."""
        cfg = SimulationConfig(**required_kwargs())
        assert cfg.physics_profile == "accurate"
        assert "physics_profile='accurate'" in repr(cfg)

        fast = SimulationConfig(**required_kwargs(), physics_profile="fast")
        assert fast.physics_profile == "fast"
        assert "physics_profile='fast'" in repr(fast)
        assert 'physics_profile = "fast"' in fast.to_toml()
        assert SimulationConfig.from_toml(fast.to_toml()).physics_profile == "fast"

        explicit = SimulationConfig(
            **required_kwargs(), physics_profile="accurate"
        )
        assert explicit.physics_profile == "accurate"
        assert (
            SimulationConfig.from_toml(explicit.to_toml()).to_toml()
            == explicit.to_toml()
        )

        parsed = SimulationConfig.from_toml(
            f'start_time = "{START}"\nduration = 3600\nphysics_profile = "fast"\n'
        )
        assert parsed.physics_profile == "fast"
        absent = SimulationConfig.from_toml(
            f'start_time = "{START}"\nduration = 3600\n'
        )
        assert absent.physics_profile == "accurate"

        cfg.physics_profile = "fast"
        assert cfg.physics_profile == "fast"
        cfg.physics_profile = "accurate"
        assert cfg.physics_profile == "accurate"

    @pytest.mark.parametrize(
        "token", ["provisional", "Accurate", "", "script_f"], ids=repr
    )
    def test_physics_profile_rejects_invalid_tokens_naming_both(self, token):
        """An unknown profile fails closed at the constructor, the setter,
        and the TOML parser, naming both accepted labels; a refused setter
        leaves the config unchanged."""
        with pytest.raises(ValueError) as exc:
            SimulationConfig(**required_kwargs(), physics_profile=token)
        message = str(exc.value)
        assert "accurate" in message and "fast" in message

        cfg = SimulationConfig(**required_kwargs())
        with pytest.raises(ValueError) as set_exc:
            cfg.physics_profile = token
        set_message = str(set_exc.value)
        assert "accurate" in set_message and "fast" in set_message
        assert cfg.physics_profile == "accurate"

        with pytest.raises(ValueError) as toml_exc:
            SimulationConfig.from_toml(
                f'start_time = "{START}"\nduration = 3600\n'
                f'physics_profile = "{token}"\n'
            )
        toml_message = str(toml_exc.value)
        assert "accurate" in toml_message and "fast" in toml_message

    def test_invalid_start_time_string_raises_value_error(self):
        with pytest.raises(ValueError, match="invalid start_time format"):
            SimulationConfig(start_time="not-a-valid-date", duration=3600)

    def test_invalid_duration_raises_value_error(self):
        with pytest.raises(ValueError, match="duration must be positive"):
            SimulationConfig(start_time=START, duration=0)

    def test_invalid_time_res_raises_value_error(self):
        with pytest.raises(ValueError, match="time_res must be positive"):
            SimulationConfig(start_time=START, duration=3600, time_res=0)

    def test_duration_not_divisible_by_time_res_raises_value_error(self):
        with pytest.raises(ValueError, match="divisible"):
            SimulationConfig(start_time=START, duration=100, time_res=60)

    def test_invalid_report_verbosity_raises_value_error(self):
        with pytest.raises(ValueError, match="verbosity must be 0-8"):
            SimulationConfig(
                start_time=START,
                duration=3600,
                reports=[ReportSpec("frame", Selection.verbosity(9), Destination.memory())],
            )

    def test_invalid_setpoint_deadband_raises_value_error(self):
        with pytest.raises(ValueError, match="setpoint_deadband_c must be finite"):
            SimulationConfig(start_time=START, duration=3600, setpoint_deadband_c=-1.0)

    def test_metrics_min_hvac_guard_defaults_and_round_trip(self):
        """The seasonal COP guard thresholds default to 0.01 and 3.6 MJ,
        round-trip through the getters, setters and TOML, and the Python
        default equals the TOML path's."""
        cfg = SimulationConfig(**required_kwargs())
        assert cfg.metrics_min_hvac_runtime_fraction == 0.01
        assert cfg.metrics_min_hvac_delivered_j == 3_600_000.0

        cfg.metrics_min_hvac_runtime_fraction = 0.25
        cfg.metrics_min_hvac_delivered_j = 7_200_000.0
        assert cfg.metrics_min_hvac_runtime_fraction == 0.25
        assert cfg.metrics_min_hvac_delivered_j == 7_200_000.0

        parsed = SimulationConfig.from_toml(cfg.to_toml())
        assert parsed.metrics_min_hvac_runtime_fraction == 0.25
        assert parsed.metrics_min_hvac_delivered_j == 7_200_000.0

        default = SimulationConfig.from_toml(f'start_time = "{START}"\nduration = 3600\n')
        assert default.metrics_min_hvac_runtime_fraction == 0.01
        assert default.metrics_min_hvac_delivered_j == 3_600_000.0

    @pytest.mark.parametrize(
        ("field", "value"),
        [
            ("metrics_min_hvac_runtime_fraction", -0.1),
            ("metrics_min_hvac_runtime_fraction", 1.5),
            ("metrics_min_hvac_runtime_fraction", float("nan")),
            ("metrics_min_hvac_delivered_j", -1.0),
            ("metrics_min_hvac_delivered_j", float("inf")),
        ],
        ids=[
            "fraction-below-zero",
            "fraction-above-one",
            "fraction-nan",
            "delivered-negative",
            "delivered-infinity",
        ],
    )
    def test_invalid_metrics_min_hvac_guard_raises_value_error(self, field, value):
        """An out-of-bound guard fails closed at construction and at the
        setter, naming the field, and a refused mutation leaves the config
        unchanged."""
        with pytest.raises(ValueError, match=field):
            SimulationConfig(**required_kwargs(), **{field: value})

        cfg = SimulationConfig(**required_kwargs())
        with pytest.raises(ValueError, match=field):
            setattr(cfg, field, value)
        assert cfg.metrics_min_hvac_runtime_fraction == 0.01
        assert cfg.metrics_min_hvac_delivered_j == 3_600_000.0

    def test_metrics_guard_keyword_on_a_dwelling_names_the_typed_config(self):
        """The guard thresholds are config fields, not dwelling keywords:
        the unexpected-keyword guidance names the ``SimulationConfig(...)``
        field on both dwelling constructors."""
        cfg = SimulationConfig(**required_kwargs())
        for key in (
            "metrics_min_hvac_runtime_fraction",
            "metrics_min_hvac_delivered_j",
        ):
            for constructor in (
                DwellingConfig,
                Dwelling.from_hpxml,
                DwellingBlueprint.from_hpxml,
            ):
                with pytest.raises(
                    TypeError, match=rf"SimulationConfig\({key}=\.\.\.\)"
                ) as exc:
                    constructor(
                        HPXML,
                        SCHEDULE,
                        WEATHER,
                        config=cfg,
                        **cast("dict[str, Any]", {key: 0.0}),
                    )
                assert key in str(exc.value)

    def test_every_config_field_keyword_on_a_dwelling_names_the_typed_config(self):
        """Every field published by ``input_schema()["config_fields"]`` is
        accepted by ``SimulationConfig(...)`` and, when passed on a dwelling
        constructor, directs the caller to ``SimulationConfig(<field>=...)``."""
        schema_fields = sorted(field["name"] for field in input_schema()["config_fields"])
        assert schema_fields, "input_schema() must publish SimulationConfig fields"
        sig = inspect.signature(SimulationConfig)
        ctor_keywords = sorted(
            name
            for name, param in sig.parameters.items()
            if param.kind is not param.kind.VAR_KEYWORD
        )
        assert schema_fields == ctor_keywords, (
            "every schema config field must match SimulationConfig's Python constructor"
        )
        cfg = SimulationConfig(**required_kwargs())
        for key in schema_fields:
            with pytest.raises(
                TypeError, match=rf"SimulationConfig\({re.escape(key)}=\.\.\.\)"
            ) as exc:
                Dwelling.from_hpxml(
                    HPXML,
                    SCHEDULE,
                    WEATHER,
                    config=cfg,
                    **cast("dict[str, Any]", {key: 0.0}),
                )
            assert key in str(exc.value)

    def test_weather_year_defaults_to_typical_and_accepts_actual(self):
        cfg = SimulationConfig(start_time=START, duration=3600)
        assert cfg.weather_year == "typical", (
            "the default is EnergyPlus's (Treat Weather as Actual = No)"
        )
        actual = SimulationConfig(start_time=START, duration=3600, weather_year="actual")
        assert actual.weather_year == "actual"
        with pytest.raises(ValueError, match="weather_year must be 'typical' or 'actual'"):
            SimulationConfig(start_time=START, duration=3600, weather_year="mayan")

    def test_weather_year_round_trips_through_toml(self):
        cfg = SimulationConfig(start_time=START, duration=3600, weather_year="actual")
        assert SimulationConfig.from_toml(cfg.to_toml()).weather_year == "actual"

    def test_schedule_diversity_defaults_on_and_round_trips(self):
        """The generated-schedule diversity knob defaults on, its getter and
        setter round-trip the two values, the TOML path carries the same
        default, and a bad value is a ValueError naming them."""
        cfg = SimulationConfig(**required_kwargs())
        assert cfg.schedule_diversity == "on"
        cfg.schedule_diversity = "off"
        assert cfg.schedule_diversity == "off"
        assert SimulationConfig.from_toml(cfg.to_toml()).schedule_diversity == "off"
        with pytest.raises(ValueError, match="schedule_diversity must be 'on' or 'off'"):
            SimulationConfig(**required_kwargs(), schedule_diversity="maybe")

    def test_daylight_saving_defaults_to_hpxml_and_round_trips(self):
        """The daylight-saving mode defaults to `hpxml`, its getter and setter
        round-trip both values, the TOML path carries the same default and
        value, and a bad value is a ValueError naming the two modes."""
        cfg = SimulationConfig(**required_kwargs())
        assert cfg.daylight_saving == "hpxml"
        assert "daylight_saving='hpxml'" in repr(cfg)

        cfg.daylight_saving = "off"
        assert cfg.daylight_saving == "off"
        assert "daylight_saving='off'" in repr(cfg)
        assert SimulationConfig.from_toml(cfg.to_toml()).daylight_saving == "off"
        cfg.daylight_saving = "hpxml"
        assert cfg.daylight_saving == "hpxml"
        assert SimulationConfig.from_toml(cfg.to_toml()).daylight_saving == "hpxml"

        parsed = SimulationConfig.from_toml(
            f'start_time = "{START}"\nduration = 3600\ndaylight_saving = "off"\n'
        )
        assert parsed.daylight_saving == "off"
        default = SimulationConfig.from_toml(f'start_time = "{START}"\nduration = 3600\n')
        assert default.daylight_saving == "hpxml"

        with pytest.raises(ValueError, match="daylight_saving"):
            SimulationConfig.from_toml(
                f'start_time = "{START}"\nduration = 3600\ndaylight_saving = "maybe"\n'
            )
        with pytest.raises(ValueError, match="daylight_saving must be 'hpxml' or 'off'"):
            SimulationConfig(**required_kwargs(), daylight_saving=cast("Any", "maybe"))
        with pytest.raises(ValueError, match="daylight_saving must be 'hpxml' or 'off'"):
            cfg.daylight_saving = cast("Any", "maybe")
        assert cfg.daylight_saving == "hpxml", "a refused mutation leaves the config unchanged"

    def test_daylight_saving_off_with_civil_timezone_is_a_value_error(self):
        """An explicit civil-time zone and `daylight_saving="off"` contradict:
        the constructor and the setter both refuse the pair."""
        with pytest.raises(ValueError, match="contradict"):
            SimulationConfig(
                **required_kwargs(), civil_timezone="America/Denver", daylight_saving="off"
            )

        cfg = SimulationConfig(**required_kwargs(), civil_timezone="America/Denver")
        assert cfg.daylight_saving == "hpxml"
        with pytest.raises(ValueError, match="contradict"):
            cfg.daylight_saving = "off"
        assert cfg.daylight_saving == "hpxml", "a refused mutation leaves the config unchanged"

        off_cfg = SimulationConfig(**required_kwargs(), daylight_saving="off")
        with pytest.raises(ValueError, match="contradict"):
            off_cfg.civil_timezone = "America/Denver"
        assert off_cfg.civil_timezone is None, "a refused mutation leaves the config unchanged"

    def test_invalid_civil_timezone_is_a_value_error(self):
        """An unknown IANA zone is rejected at construction, not deferred to
        runtime construction."""
        with pytest.raises(ValueError, match="Mars/Olympus_Mons"):
            SimulationConfig(**required_kwargs(), civil_timezone="Mars/Olympus_Mons")

        cfg = SimulationConfig(**required_kwargs())
        with pytest.raises(ValueError, match="Mars/Olympus_Mons"):
            cfg.civil_timezone = "Mars/Olympus_Mons"
        assert cfg.civil_timezone is None, "a refused mutation leaves the config unchanged"

    def test_daylight_saving_keyword_on_a_dwelling_names_the_typed_config(self):
        """The daylight-saving mode is a config field, not a dwelling keyword:
        the unexpected-keyword guidance names
        ``SimulationConfig(daylight_saving=...)``."""
        cfg = SimulationConfig(**required_kwargs())
        for constructor in (Dwelling.from_hpxml, DwellingBlueprint.from_hpxml):
            with pytest.raises(
                TypeError, match=r"SimulationConfig\(daylight_saving=\.\.\.\)"
            ) as exc:
                constructor(
                    HPXML,
                    SCHEDULE,
                    WEATHER,
                    config=cfg,
                    daylight_saving="off",
                )
            assert "daylight_saving" in str(exc.value)

    def test_step_failure_budget_is_configurable(self):
        cfg = SimulationConfig(start_time=START, duration=3600, max_consecutive_step_failures=0)
        assert cfg.max_consecutive_step_failures == 0
        cfg.max_consecutive_step_failures = 5
        assert cfg.max_consecutive_step_failures == 5

    def test_strict_envelope_lut_defaults_false_and_round_trips(self):
        """The fail-closed envelope LUT switch defaults off, the getter and
        setter round-trip it, and the TOML path carries the same default and
        the same value."""
        cfg = SimulationConfig(**required_kwargs())
        assert cfg.strict_envelope_lut is False
        cfg.strict_envelope_lut = True
        assert cfg.strict_envelope_lut is True
        assert SimulationConfig.from_toml(cfg.to_toml()).strict_envelope_lut is True
        default = SimulationConfig.from_toml(f'start_time = "{START}"\nduration = 3600\n')
        assert default.strict_envelope_lut is False

    def test_strict_envelope_lut_keyword_on_a_dwelling_names_the_typed_config(self):
        """The fail-closed switch is a config field, not a dwelling keyword:
        the unexpected-keyword guidance names
        ``SimulationConfig(strict_envelope_lut=...)`` on both dwelling
        constructors."""
        cfg = SimulationConfig(**required_kwargs())
        for constructor in (Dwelling.from_hpxml, DwellingBlueprint.from_hpxml):
            with pytest.raises(
                TypeError, match=r"SimulationConfig\(strict_envelope_lut=\.\.\.\)"
            ) as exc:
                constructor(
                    HPXML,
                    SCHEDULE,
                    WEATHER,
                    config=cfg,
                    strict_envelope_lut=True,
                )
            assert "strict_envelope_lut" in str(exc.value)

    def test_max_memory_rows_cap_rejects_an_over_cap_memory_report(self):
        """The memory reports' soft row cap: a Memory report whose run
        projects more rows than `max_memory_rows` fails validation naming
        the report, the projection and the remediation; under the cap
        validates; the default (`None`) accepts any row count; a file
        destination retains nothing and is never capped. The setter runs
        the same check, so a config object is valid after every
        successful mutation."""
        reports = [ReportSpec("frame", Selection.verbosity(2), Destination.memory())]

        # The constructor runs the same validation: the over-cap config
        # is refused at construction, naming the report, the projection
        # and the remediation.
        with pytest.raises(ValueError) as exc:
            SimulationConfig(
                start_time=START, duration=3600, time_res=60, max_memory_rows=50, reports=reports
            )
        message = str(exc.value)
        assert "frame" in message
        assert "60" in message, "the error states the projected rows"
        assert "50" in message, "the error states the cap"
        assert "max_memory_rows" in message, "the error names the raising knob"

        # The setter runs it too: a config object is valid after every
        # successful mutation.
        over = SimulationConfig(
            start_time=START, duration=3600, time_res=60, max_memory_rows=100, reports=reports
        )
        with pytest.raises(ValueError, match="max_memory_rows"):
            over.max_memory_rows = 50

        under = SimulationConfig(
            start_time=START, duration=3600, time_res=60, max_memory_rows=60, reports=reports
        )
        under.validate()

        uncapped = SimulationConfig(
            start_time=START, duration=864000, time_res=60, reports=reports
        )
        assert uncapped.max_memory_rows is None
        uncapped.validate()

        file_dest = SimulationConfig(
            start_time=START,
            duration=3600,
            time_res=60,
            max_memory_rows=100,
            reports=[
                ReportSpec(
                    "frame", Selection.verbosity(2), Destination.parquet("/tmp/frame.parquet")
                )
            ],
        )
        file_dest.validate()

        cfg = SimulationConfig(start_time=START, duration=3600, max_memory_rows=500)
        assert cfg.max_memory_rows == 500
        cfg.max_memory_rows = None
        assert cfg.max_memory_rows is None

    def test_duration_above_chrono_bound_raises_value_error(self):
        # i64::MAX / 1_000 ~ 9.22e15; 10**18 exceeds it.
        with pytest.raises(ValueError, match="too large for chrono Duration"):
            SimulationConfig(start_time=START, duration=10**18, time_res=60)

    def test_time_res_above_chrono_bound_raises_value_error(self):
        with pytest.raises(ValueError, match="too large for chrono Duration"):
            SimulationConfig(start_time=START, duration=3600, time_res=10**18)

    def test_removed_keyword_names_replacement(self):
        """The Python-only removed keywords name their replacement: the four
        site keywords raise the removed-keys table's full message (the one
        shared constant, the same string the Rust pins assert), and
        `output_to_parquet` names `SimulationConfig.reports`."""
        for key, message in REMOVED_SITE_KEYWORD_MESSAGES.items():
            kwargs = required_kwargs() | {key: 1.0}
            with pytest.raises(TypeError, match=re.escape(message)):
                # The constructor rejects the key before any value
                # extraction, so the value's type never matters.
                SimulationConfig(**cast("dict[str, Any]", kwargs))

        for key, replacement in [("output_to_parquet", "reports")]:
            kwargs = required_kwargs() | {key: 1.0}
            with pytest.raises(TypeError, match=f"'{key}'.*{replacement}|{replacement}.*'{key}'"):
                SimulationConfig(**cast("dict[str, Any]", kwargs))

    def test_removed_simulation_keyword_names_replacement(self):
        """The removed [simulation] keys name their replacements here too:
        the output booleans name the report list."""
        for key, replacement in [
            ("duration_s", "duration"),
            ("time_res_s", "time_res"),
            ("write_output", "reports"),
            ("output_format", "reports"),
            ("output_path", "reports"),
            ("output_verbosity", "reports"),
            ("retain_batches", "reports"),
            ("rotation", "reports"),
        ]:
            kwargs = required_kwargs() | {key: 3600}
            with pytest.raises(TypeError, match=f"'{key}'.*{replacement}|{replacement}.*'{key}'"):
                SimulationConfig(**cast("dict[str, Any]", kwargs))

    def test_unknown_keyword_is_type_error(self):
        kwargs = required_kwargs() | {"not_a_real_keyword": 1}
        with pytest.raises(TypeError, match="not_a_real_keyword"):
            SimulationConfig(**cast("dict[str, Any]", kwargs))

    def test_python_keyword_names_equal_rust_field_names(self):
        """The constructor's keyword names (pyo3 generates the constructor's
        signature, skipping the VAR_KEYWORD parameter `unexpected`) equal the
        keys `to_toml()` writes after every optional field is set to a
        non-default value; the test holds no list of field names."""
        sig = inspect.signature(SimulationConfig)
        keyword_names = [
            name
            for name, param in sig.parameters.items()
            if param.kind is not param.kind.VAR_KEYWORD
        ]
        cfg = SimulationConfig(
            start_time="2024-06-15T12:00:00Z",
            duration=7200,
            time_res=300,
            reports=[ReportSpec("frame", Selection.verbosity(5), Destination.memory())],
            diagnostics=True,
            output_chunk_size=5000,
            max_memory_rows=12345,
            setpoint_deadband_c=1.5,
            master_seed=42,
            scenario_seed=11,
            civil_timezone="America/Denver",
            site_location=SiteLocationOverride(latitude_deg=40.0),
            max_consecutive_step_failures=3,
        )
        assert cfg.diagnostics is True
        toml_keys = tomllib.loads(cfg.to_toml()).keys()
        assert sorted(keyword_names) == sorted(toml_keys), (
            "the keyword surface and the TOML keys must be the same name map"
        )
        parsed = SimulationConfig.from_toml(cfg.to_toml())
        assert parsed.diagnostics is True

    def test_diagnostics_defaults_false_and_round_trips(self):
        """The diagnostics request defaults to false, the getter and setter
        round-trip it, and the TOML path carries the same default."""
        cfg = SimulationConfig(**required_kwargs())
        assert cfg.diagnostics is False
        cfg.diagnostics = True
        assert cfg.diagnostics is True
        assert SimulationConfig.from_toml(cfg.to_toml()).diagnostics is True
        assert SimulationConfig.from_toml(
            f'start_time = "{START}"\nduration = 3600\n'
        ).diagnostics is False

    def test_site_location_override_round_trips(self):
        """`SiteLocationOverride(latitude_deg=40.0)` through the config,
        `to_toml()` and `from_toml()` is equal, and an out-of-range latitude
        is a `ValueError` naming the field."""
        site = SiteLocationOverride(latitude_deg=40.0)
        cfg = SimulationConfig(start_time=START, duration=3600, site_location=site)
        assert cfg.site_location.latitude_deg == pytest.approx(40.0)
        round_tripped = SimulationConfig.from_toml(cfg.to_toml())
        assert round_tripped.site_location.latitude_deg == pytest.approx(40.0)
        assert round_tripped.site_location.longitude_deg is None
        with pytest.raises(ValueError, match="latitude"):
            SiteLocationOverride(latitude_deg=95.0)

    def test_toml_site_location_out_of_range_is_a_validate_error(self):
        """A TOML config and a Python-built config with the same
        out-of-range site coordinate fail with the message the constructor
        raises: the one validate() check."""
        toml_text = (
            f'start_time = "{START}"\nduration = 3600\n\n[site_location]\nlatitude_deg = 95.0\n'
        )
        with pytest.raises(ValueError) as toml_exc:
            SimulationConfig.from_toml(toml_text)
        with pytest.raises(ValueError) as py_exc:
            SiteLocationOverride(latitude_deg=95.0)
        assert str(py_exc.value) in str(toml_exc.value) or (
            str(toml_exc.value) in str(py_exc.value)
            or "latitude must be finite and within [-90, 90]" in str(toml_exc.value)
        )

    def test_validate_method_runs_the_same_checks(self):
        cfg = SimulationConfig(start_time=START, duration=3600)
        cfg.validate()
        # A setter that would leave the config invalid is refused by the
        # same validation, so a config object is valid after every
        # successful mutation.
        with pytest.raises(ValueError, match="divisible"):
            cfg.time_res = 500
        cfg.validate()
        cfg.time_res = 600
        cfg.validate()


class TestGridServiceConfig:
    """The declarative grid service: the nominal frequency and baseline
    voltage the simulation is connected to, validated on every construction
    path and attached through ``SimulationConfig.grid``."""

    def test_defaults_match_the_60hz_service(self):
        grid = GridServiceConfig()
        assert grid.frequency_hz == 60.0
        assert grid.voltage_pu == 1.0
        assert grid.service is None
        assert grid.site_export_limit_w is None
        assert repr(grid) == "GridServiceConfig(frequency_hz=60, voltage_pu=1)"

    def test_accepts_standard_frequencies_and_voltage_band_edges(self):
        for frequency_hz in (50.0, 60.0):
            for voltage_pu in (0.5, 1.0, 1.5):
                grid = GridServiceConfig(frequency_hz=frequency_hz, voltage_pu=voltage_pu)
                assert grid.frequency_hz == frequency_hz
                assert grid.voltage_pu == voltage_pu

    def test_rejects_off_nominal_frequency_naming_the_remediation(self):
        for invalid in (58.0, 0.0, float("nan"), float("inf"), float("-inf")):
            with pytest.raises(ValueError, match="frequency_hz") as exc:
                GridServiceConfig(frequency_hz=invalid)
            assert "set_frequency()" in str(exc.value), (
                "an off-nominal disturbance is directed to the runtime setter"
            )

    def test_rejects_out_of_band_voltage_naming_the_range(self):
        for invalid in (0.0, 0.4, 1.6, float("nan")):
            with pytest.raises(ValueError, match="voltage_pu") as exc:
                GridServiceConfig(voltage_pu=invalid)
            assert "[0.5, 1.5]" in str(exc.value), "the error states the required band"

    def test_accepts_a_preset_service_name_and_returns_it(self):
        grid = GridServiceConfig(service="iec_three_phase_400v")
        assert grid.service == "iec_three_phase_400v"
        assert repr(grid) == (
            "GridServiceConfig(frequency_hz=60, voltage_pu=1, "
            "service='iec_three_phase_400v')"
        )
        round_tripped = SimulationConfig.from_toml(
            SimulationConfig(**required_kwargs(), grid=grid).to_toml()
        )
        assert round_tripped.grid.service == "iec_three_phase_400v"

    def test_accepts_an_explicit_service_table_and_returns_it(self):
        service: ElectricalService = {
            "phase": "three_phase_wye",
            "line_to_neutral_v": 240.0,
            "line_to_line_v": 415.0,
            "standard": "iec",
            "busbar_rule": "iec_load_side_summation",
            "main_breaker_a": 63,
            "busbar_rating_a": 100,
        }
        grid = GridServiceConfig(service=service)
        assert grid.service == service
        cfg = SimulationConfig(**required_kwargs(), grid=grid)
        round_tripped = SimulationConfig.from_toml(cfg.to_toml())
        assert round_tripped.grid == grid
        assert round_tripped.grid.service == service

    def test_defaulted_phase_and_rule_are_reported_back(self):
        """An explicit table may omit ``phase`` and ``busbar_rule``; the
        getter returns the resolved values."""
        service: ElectricalService = {
            "line_to_neutral_v": 120.0,
            "line_to_line_v": 240.0,
            "standard": "nec",
        }
        grid = GridServiceConfig(service=service)
        assert grid.service == {
            "phase": "split_phase",
            "line_to_neutral_v": 120.0,
            "line_to_line_v": 240.0,
            "standard": "nec",
            "busbar_rule": "service_rated",
        }

    def test_rejects_an_unknown_preset_service_name(self):
        with pytest.raises(ValueError, match="european_230v"):
            GridServiceConfig(service=cast("ElectricalServiceName", "european_230v"))

    def test_rejects_an_unknown_explicit_service_key(self):
        with pytest.raises(ValueError, match="phase_count"):
            GridServiceConfig(
                service=cast(
                    "ElectricalService",
                    {"line_to_neutral_v": 230.0, "standard": "iec", "phase_count": 3},
                )
            )

    def test_rejects_an_invalid_service(self):
        """A split-phase service whose line-to-line voltage is outside 1%
        of twice the line-to-neutral voltage fails at construction."""
        service: ElectricalService = {
            "phase": "split_phase",
            "line_to_neutral_v": 120.0,
            "line_to_line_v": 230.0,
            "standard": "nec",
        }
        with pytest.raises(ValueError, match="line_to_line_v"):
            GridServiceConfig(service=service)

    def test_service_round_trips_through_toml(self):
        grid = GridServiceConfig(frequency_hz=50.0, service="iec_single_phase_230v")
        cfg = SimulationConfig(**required_kwargs(), grid=grid)
        round_tripped = SimulationConfig.from_toml(cfg.to_toml())
        assert round_tripped.grid == grid
        assert "service = \"iec_single_phase_230v\"" in cfg.to_toml()

    def test_site_export_limit_defaults_to_none_and_round_trips(self):
        """The site-level export ceiling defaults uncapped, accepts strict
        zero-export, is exposed by the getter and repr, participates in
        equality, and survives the config and TOML round trip."""
        assert GridServiceConfig().site_export_limit_w is None

        limited = GridServiceConfig(site_export_limit_w=0.0)
        assert limited.site_export_limit_w == 0.0
        assert "site_export_limit_w=0" in repr(limited)
        assert limited == GridServiceConfig(site_export_limit_w=0.0)
        assert limited != GridServiceConfig()

        cfg = SimulationConfig(**required_kwargs(), grid=limited)
        round_tripped = SimulationConfig.from_toml(cfg.to_toml())
        assert round_tripped.grid == limited
        assert round_tripped.grid.site_export_limit_w == 0.0

    def test_site_export_limit_accepts_a_finite_ceiling(self):
        grid = GridServiceConfig(site_export_limit_w=10000.0)
        assert grid.site_export_limit_w == 10000.0
        assert "site_export_limit_w=10000" in repr(grid)

    def test_site_export_limit_rejects_negative_and_non_finite(self):
        for invalid in (-1.0, float("nan"), float("inf"), float("-inf")):
            with pytest.raises(ValueError, match="site_export_limit_w"):
                GridServiceConfig(site_export_limit_w=invalid)

    def test_attaches_to_the_config_and_round_trips_through_toml(self):
        grid = GridServiceConfig(frequency_hz=50.0, voltage_pu=0.96)
        cfg = SimulationConfig(**required_kwargs(), grid=grid)
        assert cfg.grid == grid
        round_tripped = SimulationConfig.from_toml(cfg.to_toml())
        assert round_tripped.grid == grid
        # The TOML path carries the same default when the table is absent.
        default = SimulationConfig.from_toml(
            f'start_time = "{START}"\nduration = 3600\n'
        )
        assert default.grid == GridServiceConfig()

    def test_config_defaults_to_the_60hz_service(self):
        cfg = SimulationConfig(**required_kwargs())
        assert cfg.grid == GridServiceConfig()
        assert cfg.grid.frequency_hz == 60.0

    def test_property_setter_replaces_the_grid_service(self):
        cfg = SimulationConfig(**required_kwargs(), grid=GridServiceConfig(frequency_hz=50.0))

        cfg.grid = GridServiceConfig(frequency_hz=60.0, voltage_pu=0.9)

        assert cfg.grid.frequency_hz == 60.0
        assert cfg.grid.voltage_pu == 0.9

    def test_property_setter_rejects_a_wrong_type_without_mutation(self):
        cfg = SimulationConfig(**required_kwargs(), grid=GridServiceConfig(frequency_hz=50.0))

        with pytest.raises(TypeError):
            cfg.grid = cast("GridServiceConfig", object())

        assert cfg.grid == GridServiceConfig(frequency_hz=50.0)

    def test_grid_keyword_on_a_dwelling_names_the_typed_config(self):
        """The grid service is a config field, not a dwelling keyword: the
        unexpected-keyword guidance names ``SimulationConfig(grid=...)``."""
        cfg = SimulationConfig(**required_kwargs())
        with pytest.raises(TypeError, match=r"SimulationConfig\(grid=\.\.\.\)") as exc:
            Dwelling.from_hpxml(
                HPXML,
                SCHEDULE,
                WEATHER,
                config=cfg,
                grid=GridServiceConfig(),
            )
        assert "grid" in str(exc.value)


class TestDwellingConfig:
    """Test DwellingConfig Python type."""

    def test_minimal_construction_works(self):
        cfg = DwellingConfig(
            hpxml="path/to/building.xml",
            schedule="path/to/schedules.csv",
            weather="path/to/weather.epw",
            config=SimulationConfig(start_time=START, duration=3600),
        )
        assert cfg.hpxml == "path/to/building.xml"
        assert cfg.schedule == "path/to/schedules.csv"
        assert cfg.weather == "path/to/weather.epw"
        assert cfg.bldg_id == 0
        assert cfg.config.duration == 3600
        assert cfg.defaults == str(defaults_dir()), (
            "the defaults getter records the packaged tree the dwelling reads"
        )

    def test_generated_schedule_handle_has_no_config_record(self):
        """A `ParsedSchedule` over a generated schedule carries no file: the
        record-based `DwellingConfig` refuses it rather than silently stepping a
        schedule regenerated for the config's own span, while the handle-based
        dwelling constructor keeps the handle and builds."""
        config = SimulationConfig(start_time=START, duration=3600)
        generated = (
            DwellingBlueprint.from_hpxml(HPXML, None, WEATHER, config)
            .build()
            .blueprint()
            .parsed_inputs()
            .schedule
        )
        with pytest.raises(ValueError, match="generated ParsedSchedule"):
            DwellingConfig(HPXML, generated, WEATHER, config=config)

        dwelling = Dwelling.from_hpxml(HPXML, generated, WEATHER, config=config)
        dwelling.initialize()
        assert dwelling.config().duration == config.duration

    def test_initialization_duration_names_the_warmup_field(self):
        """The removed `initialization_duration` keyword errors with the
        removed-keys table's message, which names `SimulationConfig.warmup`
        (the warm-up lives on the config). The class is `TypeError`, the
        same class an unknown keyword raises."""
        for constructor in [DwellingConfig, Dwelling.from_hpxml]:
            kwargs: dict[str, Any] = {
                "hpxml": "path/to/building.xml",
                "schedule": "path/to/schedules.csv",
                "weather": "path/to/weather.epw",
                "config": SimulationConfig(start_time=START, duration=3600),
                "initialization_duration": 3600,
            }
            with pytest.raises(TypeError, match="initialization_duration"):
                constructor(**cast("dict[str, Any]", kwargs))
            with pytest.raises(TypeError, match="warmup"):
                constructor(**cast("dict[str, Any]", kwargs))

    def test_removed_key_resample_overrides_names_the_adapter(self):
        """The removed `resample_overrides` keyword errors with the
        removed-keys table's message, which points at the Python adapter
        that holds the weather now. The class is `TypeError`, the same
        `DwellingConfig(...)` raises for an unexpected keyword."""
        removed: dict[str, Any] = {
            "hpxml": "path/to/building.xml",
            "schedule": "path/to/schedules.csv",
            "weather": "path/to/weather.epw",
            "config": SimulationConfig(start_time=START, duration=3600),
            "resample_overrides": {"dry_bulb": "zoh"},
        }
        with pytest.raises(TypeError, match="hares\\.adapters\\.ochre\\.hold_weather"):
            DwellingConfig(**cast("dict[str, Any]", removed))

    def test_removed_key_resample_overrides_on_from_hpxml_names_the_adapter(self):
        """The same removed key on `Dwelling.from_hpxml` errors the same way:
        the message names the adapter, before any input file is read."""
        removed: dict[str, Any] = {
            "resample_overrides": {"dry_bulb": "zoh"},
        }
        with pytest.raises(TypeError, match="hares\\.adapters\\.ochre\\.hold_weather"):
            Dwelling.from_hpxml(
                "path/to/building.xml",
                "path/to/schedules.csv",
                "path/to/weather.epw",
                SimulationConfig(start_time=START, duration=3600),
                **removed,
            )

    def test_removed_simulation_key_names_replacement_on_every_dwelling_constructor(self):
        """A removed [simulation] key on the dwelling constructors names its
        replacement: the SimulationConfig-scope rows fire on every
        constructor, not only on `SimulationConfig` itself. One case per
        scope per constructor pins the scope list."""
        for key, replacement in [
            ("duration_s", "pass duration"),
            ("initialization_duration_s", "warmup"),
        ]:
            kwargs: dict[str, Any] = {
                "hpxml": "path/to/building.xml",
                "schedule": "path/to/schedules.csv",
                "weather": "path/to/weather.epw",
                "config": SimulationConfig(start_time=START, duration=3600),
                key: 3600,
            }
            with pytest.raises(TypeError, match=key):
                DwellingConfig(**cast("dict[str, Any]", kwargs))
            with pytest.raises(TypeError, match=replacement):
                DwellingConfig(**cast("dict[str, Any]", kwargs))
            with pytest.raises(TypeError, match=key):
                Dwelling.from_hpxml(**cast("dict[str, Any]", kwargs))

    def test_removed_python_keyword_names_replacement_on_every_dwelling_constructor(self):
        """A removed Python keyword on the dwelling constructors names its
        replacement: the PythonKeyword-scope rows fire on every constructor
        too. One case per scope per constructor pins the scope list."""
        kwargs: dict[str, Any] = {
            "hpxml": "path/to/building.xml",
            "schedule": "path/to/schedules.csv",
            "weather": "path/to/weather.epw",
            "config": SimulationConfig(start_time=START, duration=3600),
            "latitude": 40.0,
        }
        with pytest.raises(TypeError, match="site_location"):
            DwellingConfig(**cast("dict[str, Any]", kwargs))
        with pytest.raises(TypeError, match="site_location"):
            Dwelling.from_hpxml(**cast("dict[str, Any]", kwargs))

    def test_dwelling_config_unknown_keyword_is_type_error(self):
        """Another unknown keyword on `DwellingConfig(...)` raises `TypeError`
        naming it, as Python's own signature check would."""
        unknown: dict[str, Any] = {
            "hpxml": "path/to/building.xml",
            "schedule": "path/to/schedules.csv",
            "weather": "path/to/weather.epw",
            "config": SimulationConfig(start_time=START, duration=3600),
            "not_a_real_keyword": 1,
        }
        with pytest.raises(TypeError, match="not_a_real_keyword"):
            DwellingConfig(**cast("dict[str, Any]", unknown))

    def test_non_finite_overrides_value_fails_loudly(self):
        """A NaN/±inf float inside a DwellingConfig `overrides` object
        must fail loudly at construction. The shared Python→JSON boundary
        converter guards this channel (the config-object entry point for
        the same equipment-override semantics
        `Dwelling.from_hpxml(overrides=...)` carries): a non-finite value
        it let through would be written as `null` by serde_json (JSON
        cannot represent non-finite floats), silently becoming the
        field's documented default — the silent-substitution class the
        sibling entry points gate (`Dwelling.from_hpxml`'s overrides,
        the tariff dicts) and the spec channel's `make_spec` rejects.
        A separate gate from the dwelling-level one because the channel
        is a separate entry point.

        The huge-int face (a Python int too large for i64, e.g. 10**400)
        is asserted only as "an exception is raised", never which layer
        raised it — the boundary-test convention: it is rejected loudly
        by the converter's unsupported-type catch-all ("cannot convert
        Python object of type 'int' to JSON"), which is the same
        loud-never-silent contract by a different arm than the
        non-finite-float rejection.
        """
        base: dict[str, Any] = {
            "hpxml": "path/to/building.xml",
            "schedule": "path/to/schedules.csv",
            "weather": "path/to/weather.epw",
            "config": SimulationConfig(start_time=START, duration=3600),
        }
        # Control: a finite override value crosses cleanly and constructs.
        cfg = DwellingConfig(
            **cast("dict[str, Any]", base | {"overrides": {"EV": {"battery_temp_c": 15.0}}})
        )
        assert cfg.overrides is not None

        # The defect face: non-finite float values must raise the
        # converter's non-finite rejection, not silently default.
        for bad in (float("nan"), float("inf"), float("-inf")):
            with pytest.raises(ValueError, match="non-finite"):
                DwellingConfig(
                    **cast("dict[str, Any]", base | {"overrides": {"EV": {"battery_temp_c": bad}}})
                )

        # The huge-int face: too large for i64, rejected loudly by the
        # converter's unsupported-type arm — never silently defaulted.
        with pytest.raises((ValueError, TypeError)):
            DwellingConfig(
                **cast("dict[str, Any]", base | {"overrides": {"EV": {"battery_temp_c": 10**400}}})
            )

    def test_non_string_overrides_key_fails_loudly(self):
        """A non-string key inside a DwellingConfig `overrides` dict must
        fail loudly, never be silently skipped — a skipped key would
        silently drop that equipment's overrides with no error anywhere,
        the same silent-substitution class the value guard rejects.

        The two key faces are pinned per layer, both loud: a non-string
        key *nested* inside a value dict is rejected by the shared
        converter's dict arm ("dict keys must be strings"); a non-string
        *top-level* key is rejected at pyo3's string extraction in the
        config channel's own key loop — asserted only as "an exception
        is raised", never which layer raised it (the boundary-test
        convention).
        """
        base: dict[str, Any] = {
            "hpxml": "path/to/building.xml",
            "schedule": "path/to/schedules.csv",
            "weather": "path/to/weather.epw",
            "config": SimulationConfig(start_time=START, duration=3600),
        }
        # Control: string keys cross cleanly and construct.
        cfg = DwellingConfig(
            **cast("dict[str, Any]", base | {"overrides": {"EV": {"battery_temp_c": 15.0}}})
        )
        assert cfg.overrides is not None

        # Nested face: the converter's own dict-arm rejection.
        with pytest.raises(ValueError, match="dict keys must be strings"):
            DwellingConfig(**cast("dict[str, Any]", base | {"overrides": {"EV": {1: 1.0}}}))

        # Top-level face: rejected loudly at the channel's key extraction
        # (pyo3's own TypeError), never silently skipped.
        with pytest.raises((ValueError, TypeError)):
            DwellingConfig(
                **cast("dict[str, Any]", base | {"overrides": {1: 1.0}}),
            )

    def test_with_simulation_config_round_trips(self):
        sim_cfg = SimulationConfig(start_time=START, duration=7200)
        dw_cfg = DwellingConfig(
            hpxml="path/to/building.xml",
            schedule="path/to/schedules.csv",
            weather="path/to/weather.epw",
            config=sim_cfg,
        )
        assert dw_cfg.config.duration == 7200

    def test_missing_required_fields_raises_type_error(self):
        kwargs: dict[str, Any] = {"hpxml": "path/to/building.xml"}
        with pytest.raises(TypeError):
            DwellingConfig(**cast("dict[str, Any]", kwargs))

    def test_overrides_round_trips_as_dict(self):
        overrides = {"hvac": {"capacity_w": 5000}}
        cfg = DwellingConfig(
            hpxml="path/to/building.xml",
            schedule="path/to/schedules.csv",
            weather="path/to/weather.epw",
            config=SimulationConfig(start_time=START, duration=3600),
            overrides=overrides,
        )
        result = cfg.overrides
        assert result is not None
        assert "hvac" in result
        assert result["hvac"]["capacity_w"] == 5000.0


class TestDefaultsKeyword:
    """The dwelling-level defaults keyword is `defaults`: `defaults_path`
    is a removed key whose message names `defaults`, on every construction
    surface, and `defaults` builds the dwelling the old keyword built."""

    @pytest.fixture
    def short_config(self) -> SimulationConfig:
        return SimulationConfig(start_time="2019-01-01T00:00:00", duration=300, time_res=60)

    def _call(self, surface: str, config: SimulationConfig, **kw: Any) -> Any:
        if surface == "dwelling":
            return Dwelling.from_hpxml(HPXML, SCHEDULE, WEATHER, config=config, bldg_id=42, **kw)
        if surface == "blueprint":
            return DwellingBlueprint.from_hpxml(
                HPXML, SCHEDULE, WEATHER, config=config, bldg_id=42, **kw
            )
        return DwellingConfig(HPXML, SCHEDULE, WEATHER, config=config, bldg_id=42, **kw)

    @pytest.mark.parametrize("surface", ["dwelling", "blueprint", "config"])
    def test_defaults_path_names_defaults(self, short_config: SimulationConfig, surface: str):
        with pytest.raises(TypeError, match="'defaults_path'.*defaults|defaults.*'defaults_path'"):
            self._call(surface, short_config, defaults_path=str(HARES_DEFAULTS))

    def test_defaults_keyword_builds_the_dwelling(self, short_config: SimulationConfig):
        dw = self._call("dwelling", short_config, defaults=str(HARES_DEFAULTS))
        dw.initialize()
        assert dw.config().duration == short_config.duration


def _daily_profile(fraction: float = 0.5) -> NaturalVentilationSchedule:
    return {
        "kind": "daily_profile",
        "weekday": [fraction] * 24,
        "weekend": [fraction] * 24,
    }


class TestNaturalVentilationConfig:
    """The frozen operable-window control policy: mode-dependent defaults,
    read-only getters, strict schedule dicts, and fail-closed validation."""

    def test_automatic_comfort_defaults_match_the_engine(self):
        config = NaturalVentilationConfig()
        assert config.mode == "automatic_comfort"
        assert config.open_fraction == pytest.approx(0.20)
        assert config.close_on_hvac is True
        assert config.t_base_c == pytest.approx(22.778)
        assert config.min_outdoor_temp_c is None
        assert config.max_outdoor_temp_c is None
        assert config.max_outdoor_humidity_ratio == pytest.approx(0.0115)
        assert config.max_ach == pytest.approx(20.0)
        assert config.schedule is None

    def test_mode_dependent_defaults(self):
        scheduled = NaturalVentilationConfig(mode="scheduled", schedule=_daily_profile())
        assert scheduled.t_base_c is None
        assert scheduled.max_outdoor_humidity_ratio is None, (
            "scheduled mode defaults every cutoff off, so no silent humidity gate"
        )
        assert scheduled.schedule is not None

        forced = NaturalVentilationConfig(mode="forced_open", open_fraction=1.0)
        assert forced.t_base_c is None
        assert forced.max_outdoor_humidity_ratio is None
        assert forced.open_fraction == 1.0

        no_vent = NaturalVentilationConfig(mode="no_vent")
        assert no_vent.t_base_c is None
        assert no_vent.max_outdoor_humidity_ratio is None

    def test_getters_are_read_only(self):
        config = NaturalVentilationConfig()
        with pytest.raises(AttributeError):
            config.mode = "no_vent"  # pyright: ignore[reportAttributeAccessIssue]  # frozen-contract check
        with pytest.raises(AttributeError):
            config.open_fraction = 1.0  # pyright: ignore[reportAttributeAccessIssue]  # frozen-contract check

    def test_equality_and_repr(self):
        assert NaturalVentilationConfig() == NaturalVentilationConfig()
        assert NaturalVentilationConfig(mode="forced_open") != NaturalVentilationConfig()
        assert "automatic_comfort" in repr(NaturalVentilationConfig())

    def test_humidity_absent_takes_the_default_and_none_clears_it(self):
        absent = NaturalVentilationConfig(mode="automatic_comfort")
        assert absent.max_outdoor_humidity_ratio == pytest.approx(0.0115)
        cleared = NaturalVentilationConfig(
            mode="automatic_comfort", max_outdoor_humidity_ratio=None
        )
        assert cleared.max_outdoor_humidity_ratio is None
        assert absent != cleared

    def test_schedule_dict_round_trips(self):
        config = NaturalVentilationConfig(mode="scheduled", schedule=_daily_profile(0.4))
        schedule = config.schedule
        assert schedule is not None
        assert schedule["kind"] == "daily_profile"
        assert schedule["weekday"] == [0.4] * 24

    def test_time_windows_schedule_round_trips(self):
        config = NaturalVentilationConfig(
            mode="scheduled",
            schedule={
                "kind": "time_windows",
                "windows": [
                    {
                        "day": "Weekdays",
                        "start_minute": 1320,
                        "end_minute": 360,
                        "value": 0.8,
                    },
                    {
                        "day": {"Day": "Sat"},
                        "start_minute": 0,
                        "end_minute": 1440,
                        "value": 0.3,
                    },
                ],
                "default": 0.0,
            },
        )
        schedule = config.schedule
        assert schedule is not None
        assert schedule["kind"] == "time_windows"
        assert schedule["default"] == 0.0  # pyright: ignore[reportTypedDictNotRequiredAccess]  # the round trip preserves the declared default
        assert len(schedule["windows"]) == 2

    @pytest.mark.parametrize(
        "window",
        [
            pytest.param(
                {"day": "Any", "start_minute": 1440, "end_minute": 1440, "value": 0.5},
                id="start-at-end-of-day",
            ),
            pytest.param(
                {"day": "Any", "start_minute": 0, "end_minute": 1441, "value": 0.5},
                id="end-after-end-of-day",
            ),
            pytest.param(
                {"day": "Any", "start_minute": 60, "end_minute": 60, "value": 0.5},
                id="zero-width",
            ),
        ],
    )
    def test_time_windows_reject_invalid_minute_ranges(self, window: dict[str, Any]):
        with pytest.raises(ValueError, match="start_minute|end_minute"):
            NaturalVentilationConfig(
                mode="scheduled",
                schedule={"kind": "time_windows", "windows": [window], "default": 0.0},  # pyright: ignore[reportArgumentType]  # runtime rejection check
            )

    def test_column_ref_and_solar_aware_schedules_round_trip(self):
        column = NaturalVentilationConfig(
            mode="scheduled", schedule={"kind": "column_ref", "col_idx": 3}
        )
        assert column.schedule is not None
        assert column.schedule["kind"] == "column_ref"
        assert column.schedule["col_idx"] == 3

        solar = NaturalVentilationConfig(
            mode="scheduled",
            schedule={
                "kind": "solar_aware",
                "daytime_fraction": 0.1,
                "evening_fraction": 0.2,
                "overnight_fraction": 0.3,
                "dusk_altitude_threshold_deg": 0.0,
                "dawn_altitude_threshold_deg": -6.0,
            },
        )
        assert solar.schedule is not None
        assert solar.schedule["kind"] == "solar_aware"

    def test_scheduled_mode_requires_a_schedule(self):
        with pytest.raises(ValueError, match="schedule"):
            NaturalVentilationConfig(mode="scheduled")

    def test_constant_schedule_names_forced_open(self):
        with pytest.raises(ValueError, match="forced_open"):
            NaturalVentilationConfig(
                mode="scheduled",
                schedule={"kind": "constant", "value": 0.5},  # pyright: ignore[reportArgumentType]  # runtime rejection check
            )

    def test_noisy_schedule_is_rejected(self):
        noisy: dict[str, object] = {
            "kind": "time_windows",
            "windows": [
                {
                    "day": "Any",
                    "start_minute": 0,
                    "end_minute": 1440,
                    "value": 0.5,
                    "noise": {"Gaussian": {"mean": 0.0, "std_dev": 0.01}},
                }
            ],
            "default": 0.5,
        }
        with pytest.raises(ValueError, match="stochastic"):
            NaturalVentilationConfig(
                mode="scheduled",
                schedule=noisy,  # pyright: ignore[reportArgumentType]  # runtime rejection check
            )

    def test_unknown_schedule_key_is_rejected(self):
        with pytest.raises(ValueError, match="typo"):
            NaturalVentilationConfig(
                mode="scheduled",
                schedule={**_daily_profile(), "typo": 1.0},  # pyright: ignore[reportArgumentType]  # runtime rejection check
            )

    @pytest.mark.parametrize(
        ("kwargs", "field"),
        [
            ({"open_fraction": 1.5}, "open_fraction"),
            ({"open_fraction": -0.1}, "open_fraction"),
            ({"max_ach": 0.0}, "max_ach"),
            ({"max_outdoor_humidity_ratio": 0.0}, "max_outdoor_humidity_ratio"),
            (
                {"min_outdoor_temp_c": 30.0, "max_outdoor_temp_c": 20.0},
                "max_outdoor_temp_c",
            ),
            ({"mode": "scheduled", "schedule": _daily_profile(), "t_base_c": 20.0}, "t_base_c"),
            ({"mode": "forced_open", "schedule": _daily_profile()}, "schedule"),
            ({"mode": "no_vent", "min_outdoor_temp_c": 5.0}, "min_outdoor_temp_c"),
        ],
    )
    def test_invalid_inputs_fail_closed(self, kwargs: dict[str, Any], field: str):
        with pytest.raises(ValueError, match=field):
            NaturalVentilationConfig(**kwargs)

    def test_unknown_mode_names_the_accepted_modes(self):
        with pytest.raises(ValueError, match="automatic_comfort.*scheduled.*forced_open"):
            NaturalVentilationConfig(mode="bogus")  # pyright: ignore[reportArgumentType]  # runtime rejection check

    def test_non_numeric_humidity_is_a_type_error(self):
        with pytest.raises(TypeError, match="max_outdoor_humidity_ratio"):
            NaturalVentilationConfig(
                max_outdoor_humidity_ratio="wet"  # pyright: ignore[reportArgumentType]  # runtime rejection check
            )

    def test_unknown_keyword_is_a_type_error(self):
        with pytest.raises(TypeError, match="not_a_field"):
            NaturalVentilationConfig(not_a_field=1.0)

    def test_dwelling_config_zone_manifest_accepts_path_inline_and_dict(self, tmp_path):
        """The record-based config accepts every manifest source form, reports
        the retained source, and builds the same multi-zone fleet home."""
        import json

        from hares import SteppableFleet

        config = SimulationConfig(
            start_time="2019-01-01T00:00:00",
            duration=600,
            time_res=600,
            warmup=None,
        )
        path = tmp_path / "manifest.json"
        path.write_text(json.dumps(multizone_manifest()))
        for form, expected in [
            (str(path), str(path)),
            (multizone_manifest_toml(), "<content text>"),
            (multizone_manifest(), "<content text>"),
        ]:
            cfg = DwellingConfig(
                multizone_hpxml(),
                SCHEDULE,
                WEATHER,
                config=config,
                defaults=str(HARES_DEFAULTS),
                bldg_id=9,
                zone_manifest=form,
            )
            assert cfg.zone_manifest == expected
            assert_type(cfg.zone_manifest, str | None)
            fleet = SteppableFleet.from_configs([cfg], n_threads=0)
            assert fleet.build_errors == []
            step = fleet.step()[0].get("result")
            assert step is not None
            assert [key for key in step if key.startswith("Temperature - ")] == [
                "Temperature - Living (C)",
                "Temperature - Sunroom (C)",
                "Temperature - attic (C)",
            ]

    def test_zone_manifest_unknown_key_fails_closed(self):
        """A manifest mapping with an unknown key crosses the same
        deny_unknown_fields schema as the Rust config path and raises a
        typed configuration error naming the field."""
        bad = cast(
            "Any",
            {**multizone_manifest(), "unexpected_key": 1},
        )
        with pytest.raises(ValueError, match="unknown field.*unexpected_key"):
            DwellingConfig(
                multizone_hpxml(),
                SCHEDULE,
                WEATHER,
                config=SimulationConfig(start_time=START, duration=3600, warmup=None),
                defaults=str(HARES_DEFAULTS),
                zone_manifest=bad,
            )
        with pytest.raises(ValueError, match="unknown field.*unexpected_key"):
            Dwelling.from_hpxml(
                multizone_hpxml(),
                SCHEDULE,
                WEATHER,
                config=SimulationConfig(start_time=START, duration=3600, warmup=None),
                defaults=str(HARES_DEFAULTS),
                zone_manifest=bad,
            )

    def test_zone_manifest_wrong_type_names_the_accepted_forms(self):
        with pytest.raises(ValueError, match="path, inline TOML/JSON string, dict"):
            Dwelling.from_hpxml(
                multizone_hpxml(),
                SCHEDULE,
                WEATHER,
                config=SimulationConfig(start_time=START, duration=3600, warmup=None),
                defaults=str(HARES_DEFAULTS),
                zone_manifest=cast("Any", 123),
            )

    def test_dwelling_constructor_refuses_the_override_supplied_twice(self):
        with pytest.raises(ValueError, match="natural_ventilation.*twice"):
            Dwelling.from_hpxml(
                HPXML,
                SCHEDULE,
                WEATHER,
                config=SimulationConfig(start_time=START, duration=3600),
                defaults=str(HARES_DEFAULTS),
                bldg_id=42,
                overrides={"natural_ventilation": {"mode": "no_vent"}},
                natural_ventilation=NaturalVentilationConfig(mode="no_vent"),
            )
