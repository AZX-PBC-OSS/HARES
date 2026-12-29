"""Tests for Python-side simulation metrics exposure."""

import math
import re
from pathlib import Path
from typing import Any, assert_type

import pytest
from conftest import (
    as_float,
    multizone_hpxml,
    multizone_manifest,
)

ROOT = Path(__file__).resolve().parents[2]
HARES_DEFAULTS = ROOT / "python" / "hares" / "defaults"

HPXML = str(ROOT / "tests/fixtures/hpxml/ochre_samples/base.xml")
HPXML_PV = str(ROOT / "tests/fixtures/hpxml/ochre_samples/base-pv.xml")
WEATHER = str(ROOT / "data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw")
SCHEDULE = str(ROOT / "data/examples/BEopt_example_schedule.csv")

from hares import (  # noqa: E402
    Dwelling,
    ReportSpec,
    RunMetrics,
    RunResult,
    SimulationConfig,
    metrics_from_table,
)


def _run_metrics(result: RunResult) -> RunMetrics:
    """The run's metrics: a run that requested them always carries them."""
    metrics = result.metrics
    assert metrics is not None
    return metrics


def _frame_report(verbosity: int) -> list[ReportSpec]:
    """One verbosity memory report: the batches metrics() reads."""
    from hares import Destination, ReportSpec, Selection

    return [ReportSpec("frame", Selection.verbosity(verbosity), Destination.memory())]


def _base_config(
    verbosity: int = 0,
    metrics: bool = True,
    start_time: str = "2019-01-01T00:00:00",
    duration: int = 3600,
    time_res: int = 60,
    **extra: Any,
) -> SimulationConfig:
    # The verbosity memory report retains the batches metrics() reads;
    # nothing is recorded that no report requests. The tests read metrics,
    # so they request them (pass metrics=False for a run that carries
    # none).
    return SimulationConfig(
        start_time=start_time,
        duration=duration,
        time_res=time_res,
        reports=_frame_report(verbosity),
        metrics=metrics,
        **extra,
    )


class TestMetrics:
    def test_metrics_after_simulate(self):
        dw = Dwelling.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=42,
            config=_base_config(
                master_seed=0,
                verbosity=1,
            ),
        )
        dw.initialize()
        result = dw.simulate()

        metrics = result.metrics

        assert isinstance(metrics, RunMetrics)
        assert (
            metrics.zone_metrics == {}
        ), "a single-zone run carries no per-zone metric records"
        assert (
            metrics.worst_zone_unmet_load_hours is None
        ), "a single-zone run has no per-zone worst unmet-load hours"

        annual = metrics.total_energy_kwh
        assert annual.net_energy_kwh > 0, (
            "January Denver ASHP case must have positive net energy"
        )
        assert math.isfinite(annual.net_energy_kwh)
        assert annual.gross_consumption_kwh >= annual.net_energy_kwh, (
            "gross consumption must be >= net energy"
        )
        assert annual.gross_pv_generation_kwh >= 0
        assert math.isfinite(annual.gross_consumption_kwh)
        assert math.isfinite(annual.gross_pv_generation_kwh)
        assert len(annual.per_end_use) > 0
        assert all(v >= 0 for v in annual.per_end_use.values())
        assert all(math.isfinite(v) for v in annual.per_end_use.values())

        peak = metrics.peak_power_kw
        assert peak.rolling_15min_kw >= peak.rolling_30min_kw >= peak.rolling_60min_kw
        assert peak.rolling_15min_kw > 0, "Peak power must be positive for a heating case"
        assert len(peak.per_end_use) > 0

        # The reported end-use peak is the frame's own kW data: a lost or
        # doubled watts-to-kW conversion fails against the run's column.
        frame = result.reports[0].table()
        hvac_heating_kw = frame["HVAC Heating End Use Electric Power (kW)"]
        assert peak.per_end_use["hvac_heating"] == pytest.approx(
            as_float(hvac_heating_kw.max(), "HVAC heating peak power"), rel=1e-12
        )

        grid = metrics.grid_interaction
        assert math.isfinite(grid.peak_import_kw)
        assert math.isfinite(grid.peak_export_kw)

        eff = metrics.efficiency
        # The heating COP computes at every verbosity (its inputs resolve
        # from the producer surface, not the reports' selected columns).
        # The base fixture's heating plant is a gas furnace, so the COP is
        # the delivered thermal over the heating end use's electric (the
        # fan and controls draw), not a compressor COP: it sits far above
        # an ASHP's band, and the old [1.0, 5.0] assertion never ran here
        # before (the COP was None below verbosity 4).
        assert eff.hvac_heating_cop is not None
        assert math.isfinite(eff.hvac_heating_cop)
        assert eff.hvac_heating_cop > 0.0
        # A January window delivers no cooling: the low-load guard
        # suppresses the standby-dominated seasonal COP and its EER, while
        # the runtime fractions still report the observed activity (the
        # cooling fraction is an exact zero, the heating fraction the
        # season's active share).
        assert eff.hvac_cooling_cop is None
        assert eff.hvac_cooling_seasonal_eer is None
        assert eff.hvac_cooling_runtime_fraction == 0.0
        assert eff.hvac_heating_runtime_fraction is not None
        assert eff.hvac_heating_runtime_fraction > 0.0
        assert eff.water_heater_cop is None or eff.water_heater_cop > 0
        assert (
            eff.battery_round_trip_efficiency is None
            or eff.battery_round_trip_efficiency > 0
        )

    def test_metrics_repr_works(self):
        dw = Dwelling.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            config=_base_config(
                verbosity=1,
            ),
        )
        dw.initialize()
        result = dw.simulate()

        metrics = _run_metrics(result)

        assert isinstance(repr(metrics.total_energy_kwh), str)
        assert isinstance(repr(metrics.peak_power_kw), str)
        assert isinstance(repr(metrics.grid_interaction), str)
        efficiency_repr = repr(metrics.efficiency)
        assert "cooling_seasonal_eer=" in efficiency_repr
        assert "heating_runtime_fraction=" in efficiency_repr
        assert "cooling_runtime_fraction=" in efficiency_repr

    def test_metrics_none_without_the_request(self, tmp_path):
        """A run that did not request metrics carries none: RunResult.metrics
        is None exactly when SimulationConfig.metrics is not requested."""
        from hares import SimulationConfig

        dw = Dwelling.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            config=SimulationConfig(
                start_time="2019-01-01T00:00:00",
                duration=3600,
                time_res=60,
                metrics=False,
            ),
        )
        dw.initialize()

        result = dw.simulate()
        assert result.metrics is None

    def test_envelope_loads_equal_at_low_verbosity(self):
        """The envelope loads compute at every verbosity and equal the
        high-verbosity values (the metrics' inputs resolve from the
        producer surface, not the reports' selected columns)."""
        dw_low = Dwelling.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=42,
            config=_base_config(
                master_seed=0,
                verbosity=0,
            ),
        )
        dw_low.initialize()
        low = _run_metrics(dw_low.simulate()).envelope_loads_kwh

        dw_high = Dwelling.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=42,
            config=_base_config(
                master_seed=0,
                verbosity=6,
            ),
        )
        dw_high.initialize()
        high = _run_metrics(dw_high.simulate()).envelope_loads_kwh

        assert low is not None
        assert high is not None
        assert low.window_solar_kwh == high.window_solar_kwh
        assert low.opaque_conduction_kwh == high.opaque_conduction_kwh
        assert low.window_conduction_kwh == high.window_conduction_kwh
        assert low.internal_mass_kwh == high.internal_mass_kwh
        assert low.interior_lwr_kwh == high.interior_lwr_kwh
        assert low.infiltration_kwh == high.infiltration_kwh
        assert low.ventilation_kwh == high.ventilation_kwh
        assert low.hvac_heating_kwh == high.hvac_heating_kwh
        assert low.hvac_cooling_kwh == high.hvac_cooling_kwh
        assert low.internal_gains_kwh == high.internal_gains_kwh
        assert low.duct_loss_kwh == high.duct_loss_kwh

    def test_envelope_loads_present_at_high_verbosity(self, tmp_path):
        dw = Dwelling.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            config=_base_config(
                verbosity=6,
            ),
        )
        dw.initialize()
        result = dw.simulate()

        metrics = _run_metrics(result)
        env = metrics.envelope_loads_kwh

        assert env is not None
        assert math.isfinite(env.window_solar_kwh)
        assert math.isfinite(env.opaque_conduction_kwh)
        assert math.isfinite(env.window_conduction_kwh)
        assert math.isfinite(env.internal_mass_kwh)
        assert math.isfinite(env.interior_lwr_kwh)
        assert math.isfinite(env.infiltration_kwh)
        assert math.isfinite(env.ventilation_kwh)
        assert math.isfinite(env.hvac_heating_kwh)
        assert math.isfinite(env.hvac_cooling_kwh)
        assert math.isfinite(env.internal_gains_kwh)
        assert math.isfinite(env.duct_loss_kwh)

        # The gross exterior absorption was renamed when the value was
        # rewired to net conduction; scripts using the old name must fail
        # loudly rather than silently read a quantity whose meaning changed.
        assert not hasattr(env, "opaque_solar_lwr_kwh"), (
            "'opaque_solar_lwr_kwh' must not exist; the gross exterior "
            "absorption is not a summable zone load; use "
            "'opaque_conduction_kwh'"
        )

    def test_gas_energy_available_when_fuel_type_present(self):
        dw = Dwelling.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            config=_base_config(
                verbosity=1,
            ),
        )
        dw.initialize()
        result = dw.simulate()

        metrics = _run_metrics(result)

        assert metrics.gas_energy is not None
        assert metrics.gas_energy.total_therms >= 0
        assert metrics.gas_energy.total_kwh_equivalent >= 0
        if metrics.gas_energy.total_kwh_equivalent > 0:
            assert metrics.gas_energy.total_therms > 0

    def test_combined_total_energy_kwh(self):
        dw = Dwelling.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            config=_base_config(
                verbosity=1,
            ),
        )
        dw.initialize()
        result = dw.simulate()

        metrics = _run_metrics(result)
        combined = metrics.combined_total_energy_kwh

        assert math.isfinite(combined)
        assert combined >= metrics.total_energy_kwh.net_energy_kwh, (
            "combined_total_energy_kwh must be >= net electric energy"
        )

    def test_total_energy_kwh_has_expected_properties(self):
        """Verify the renamed/added TotalEnergyKwh properties are accessible."""
        dw = Dwelling.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            config=_base_config(
                verbosity=1,
            ),
        )
        dw.initialize()
        result = dw.simulate()

        annual = _run_metrics(result).total_energy_kwh
        # Verify new fields are present and consistent
        assert math.isfinite(annual.net_energy_kwh)
        assert math.isfinite(annual.gross_consumption_kwh)
        assert math.isfinite(annual.gross_pv_generation_kwh)
        # gross_consumption_kwh and gross_pv_generation_kwh must be >= 0
        assert annual.gross_consumption_kwh >= 0
        assert annual.gross_pv_generation_kwh >= 0
        # The old `total` attribute must not exist
        assert not hasattr(annual, "total"), (
            "'total' attribute must not exist; use 'net_energy_kwh'"
        )

    def test_pv_generation_is_tracked_separately(self):
        """Regression: PV generation must appear in gross_pv_generation_kwh.

        For a dwelling without PV, gross_pv_generation_kwh should be zero.
        """
        dw = Dwelling.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            config=_base_config(
                verbosity=1,
            ),
        )
        dw.initialize()
        result = dw.simulate()

        annual = _run_metrics(result).total_energy_kwh
        # The base.xml fixture has no PV, so gross_pv_generation should be 0
        assert annual.gross_pv_generation_kwh == 0.0, (
            "base.xml has no PV, so gross_pv_generation_kwh should be zero"
        )
        # gross_consumption should equal net_energy when there's no PV
        assert abs(annual.gross_consumption_kwh - annual.net_energy_kwh) < 0.01, (
            "without PV, gross_consumption_kwh ~= net_energy_kwh"
        )

    @pytest.mark.slow
    def test_pv_equipped_dwelling_metrics_show_consumption_net_split(self):
        """PV dwelling: gross consumption > net because PV offsets load.

        Verifies that net_energy_kwh (which
        sums all total_kw including PV export) is meaningfully less than
        gross_consumption_kwh (which counts only positive total_kw) when PV
        is present.

        gross_pv_generation_kwh is asserted to be >= 0 (sanity only); a
        positive-value assertion requires the \"PV End Use Electric Power
        (kW)\" aggregate column, which is a pre-existing infrastructure gap.
        """
        dw = Dwelling.from_hpxml(
            HPXML_PV,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            config=_base_config(
                start_time="2019-07-15T00:00:00Z",
                duration=86400,
                time_res=900,
            ),
        )
        dw.initialize()
        result = dw.simulate()

        annual = _run_metrics(result).total_energy_kwh
        assert annual.gross_consumption_kwh > 0, (
            "PV-equipped dwelling must have non-zero gross consumption"
        )
        gap = annual.gross_consumption_kwh - annual.net_energy_kwh
        assert gap > 0.01, (
            f"PV dwelling must show meaningful gap between gross consumption "
            f"({annual.gross_consumption_kwh:.2f}) and net ({annual.net_energy_kwh:.2f})"
        )
        assert annual.gross_pv_generation_kwh >= 0.0

    def test_metrics_none_unless_requested(self):
        """RunResult.metrics is Some exactly when the run requested them:
        a config without metrics=True carries none, one with it computes."""
        dw = Dwelling.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            config=_base_config(verbosity=0, metrics=False),
        )
        dw.initialize()
        result = dw.simulate()
        assert result.metrics is None

        requested = Dwelling.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            config=_base_config(verbosity=0, metrics=True),
        )
        requested.initialize()
        requested_result = requested.simulate()

        metrics = _run_metrics(requested_result)
        assert isinstance(metrics, RunMetrics)
        assert metrics.total_energy_kwh.net_energy_kwh > 0


@pytest.fixture(scope="module")
def comfort_run() -> RunResult:
    """One default-deadband run whose verbosity-8 frame carries the
    setpoint chain the table feed reads."""
    dw = Dwelling.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=42,
        config=_base_config(verbosity=8, master_seed=0),
    )
    dw.initialize()
    return dw.simulate()


@pytest.fixture(scope="module")
def summer_cooling_run() -> RunResult:
    """A July day whose AC runs: the cooling season's COP and seasonal EER
    are reported under the default guards."""
    dw = Dwelling.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=42,
        config=_base_config(
            verbosity=0, start_time="2019-07-15T00:00:00", duration=86400
        ),
    )
    dw.initialize()
    return dw.simulate()


@pytest.fixture(scope="module")
def guarded_summer_cooling_run() -> RunResult:
    """The same July day under a runtime guard above the observed fraction:
    the seasonal COP and EER are suppressed while the runtime fraction is
    still reported. Verbosity 8 so the table feed carries the comfort and
    setpoint columns the full-metrics parity check reads."""
    dw = Dwelling.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=42,
        config=_base_config(
            verbosity=8,
            start_time="2019-07-15T00:00:00",
            duration=86400,
            metrics_min_hvac_runtime_fraction=1.0,
        ),
    )
    dw.initialize()
    return dw.simulate()


@pytest.fixture(scope="module")
def exact_setpoint_run() -> RunResult:
    """The same run at a zero deadband: the bare setpoints, so the base
    home's sub-band indoor temperature scores unmet."""
    dw = Dwelling.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=42,
        config=_base_config(verbosity=8, master_seed=0, setpoint_deadband_c=0.0),
    )
    dw.initialize()
    return dw.simulate()


class TestComfortAndUnmetHours:
    """The comfort and unmet-hour metrics end to end: a real run reports
    them from the thermostat band, the report selection does not move them,
    the table feed scores them on the run's bits, and a frame records the
    signed band gap."""

    def test_real_run_populates_finite_comfort_and_unmet_hours(
        self, comfort_run: RunResult
    ) -> None:
        metrics = _run_metrics(comfort_run)
        duration_hours = metrics.simulation_duration_hours
        assert duration_hours > 0.0
        comfort = metrics.comfort_hours
        unmet = metrics.unmet_load_hours
        assert comfort is not None
        assert unmet is not None
        for value in (comfort, unmet):
            assert math.isfinite(value)
            assert 0.0 <= value <= duration_hours
        # Every step with a finite indoor temperature and an active bound is
        # scored exactly once, so this complete-data run's buckets sum to the
        # run's duration.
        assert comfort + unmet == duration_hours
        partial = metrics.rows_with_partial_setpoint_data_fraction
        assert partial is not None
        assert 0.0 <= partial <= 1.0

    def test_zero_deadband_scores_the_bare_setpoint_band(
        self, exact_setpoint_run: RunResult
    ) -> None:
        # Unified load-to-setpoint control holds the 20 C heating setpoint
        # exactly at 60 s, so the bare zero-deadband band is comfortable on
        # every step; the table feed's explicit zero deadband scores the same.
        metrics = _run_metrics(exact_setpoint_run)
        assert metrics.comfort_hours == metrics.simulation_duration_hours
        assert metrics.unmet_load_hours == 0.0

    def test_comfort_metrics_ignore_the_report_selection(self) -> None:
        """The metrics' inputs resolve from the producer surface, so a run
        with no report and the verbosity presets score identical comfort and
        unmet metrics."""
        configurations = {
            "no-reports": SimulationConfig(
                start_time="2019-01-01T00:00:00",
                duration=3600,
                time_res=60,
                metrics=True,
            ),
            "verbosity-0": _base_config(verbosity=0),
            "verbosity-2": _base_config(verbosity=2),
            "verbosity-8": _base_config(verbosity=8),
        }
        scored = {}
        for label, config in configurations.items():
            dw = Dwelling.from_hpxml(
                HPXML,
                SCHEDULE,
                WEATHER,
                defaults=str(HARES_DEFAULTS),
                bldg_id=42,
                config=config,
            )
            dw.initialize()
            metrics = _run_metrics(dw.simulate())
            scored[label] = (
                metrics.comfort_hours,
                metrics.unmet_load_hours,
                metrics.rows_with_partial_setpoint_data_fraction,
            )
        baseline = scored["no-reports"]
        assert baseline[0] is not None
        for label, value in scored.items():
            assert value == baseline, label

    def test_metrics_from_table_scores_the_runs_comfort_metrics(
        self, comfort_run: RunResult
    ) -> None:
        metrics = _run_metrics(comfort_run)
        table = comfort_run.reports[0].arrow()
        from_table = metrics_from_table(table, comfort_run.catalogue, 60)
        assert from_table.comfort_hours == metrics.comfort_hours
        assert from_table.unmet_load_hours == metrics.unmet_load_hours
        assert (
            from_table.rows_with_partial_setpoint_data_fraction
            == metrics.rows_with_partial_setpoint_data_fraction
        )

    def test_metrics_from_table_scores_the_explicit_deadband(
        self, exact_setpoint_run: RunResult
    ) -> None:
        metrics = _run_metrics(exact_setpoint_run)
        table = exact_setpoint_run.reports[0].arrow()
        from_table = metrics_from_table(
            table, exact_setpoint_run.catalogue, 60, setpoint_deadband_c=0.0
        )
        assert from_table.comfort_hours == metrics.comfort_hours
        assert from_table.unmet_load_hours == metrics.unmet_load_hours
        assert (
            from_table.rows_with_partial_setpoint_data_fraction
            == metrics.rows_with_partial_setpoint_data_fraction
        )

    @pytest.mark.parametrize(
        "deadband",
        [-1.0, float("nan"), float("inf"), float("-inf")],
        ids=["negative", "nan", "positive-infinity", "negative-infinity"],
    )
    def test_metrics_from_table_rejects_an_invalid_deadband(
        self, comfort_run: RunResult, deadband: float
    ) -> None:
        from hares._hares import HaresSimulationError

        table = comfort_run.reports[0].arrow()
        with pytest.raises(HaresSimulationError, match="setpoint_deadband_c"):
            metrics_from_table(
                table, comfort_run.catalogue, 60, setpoint_deadband_c=deadband
            )

    def test_frames_record_the_unmet_load_from_the_setpoint_band(
        self, exact_setpoint_run: RunResult
    ) -> None:
        """The v2 frame's "Unmet HVAC Load (C)" is the signed indoor gap
        outside the active band. At a zero deadband it is the bare setpoint
        gap, recomputed here from the frame's own columns."""
        frame = exact_setpoint_run.reports[0].table()
        indoor = frame["Temperature - Indoor (C)"].to_list()
        heating = frame["Scheduled Heating Setpoint (C)"].to_list()
        cooling = frame["Scheduled Cooling Setpoint (C)"].to_list()
        load = frame["Unmet HVAC Load (C)"].to_list()
        assert load
        assert None not in load
        assert all(math.isfinite(value) for value in load)
        expected = [
            max(indoor_c - cooling_c, 0.0) + min(indoor_c - heating_c, 0.0)
            for indoor_c, heating_c, cooling_c in zip(
                indoor, heating, cooling, strict=True
            )
        ]
        assert load == expected

    def test_metrics_from_table_degrades_reliability_on_null_and_nan_power_cells(
        self, comfort_run: RunResult
    ) -> None:
        """Null total-power and end-use power cells skip energy and degrade
        metrics_reliability just as a written NaN power cell does."""
        import polars as pl

        frame = comfort_run.reports[0].table()
        baseline = metrics_from_table(frame, comfort_run.catalogue, 60)
        assert baseline.metrics_reliability == "Reliable"
        assert baseline.nan_step_count == 0

        def _replace_cell(
            src: pl.DataFrame, col_name: str, row_idx: int, replacement: float | None
        ) -> pl.DataFrame:
            values: list[float | None] = list(src[col_name].to_list())
            values[row_idx] = replacement
            return src.with_columns(pl.Series(col_name, values, dtype=pl.Float64))

        total_col = "Total Electric Power (kW)"
        end_use_col = next(
            name
            for name in frame.columns
            if name.endswith(" End Use Electric Power (kW)")
        )

        null_total = metrics_from_table(
            _replace_cell(frame, total_col, 0, None), comfort_run.catalogue, 60
        )
        assert null_total.metrics_reliability == "Degraded"
        assert null_total.nan_step_count == 1
        assert (
            null_total.simulation_duration_hours == baseline.simulation_duration_hours
        )

        nan_total = metrics_from_table(
            _replace_cell(frame, total_col, 0, float("nan")),
            comfort_run.catalogue,
            60,
        )
        assert nan_total.metrics_reliability == "Degraded"
        assert nan_total.nan_step_count == 1
        assert (
            null_total.total_energy_kwh.net_energy_kwh
            == nan_total.total_energy_kwh.net_energy_kwh
        )

        null_end_use = metrics_from_table(
            _replace_cell(frame, end_use_col, 0, None), comfort_run.catalogue, 60
        )
        assert null_end_use.metrics_reliability == "Degraded"
        assert null_end_use.nan_step_count == 1
        assert (
            null_end_use.total_energy_kwh.net_energy_kwh
            == baseline.total_energy_kwh.net_energy_kwh
        )


class TestSeasonalCopGuards:
    """The seasonal COP guard thresholds flow from SimulationConfig into a
    real run: an active cooling season reports its COP and seasonal EER, and
    a guard above the observed runtime fraction suppresses them while the
    runtime fraction still reports the exact observed value."""

    def test_summer_cooling_seasonal_eer_is_the_cop_times_btu_per_hour_per_watt(
        self, summer_cooling_run: RunResult
    ) -> None:
        eff = _run_metrics(summer_cooling_run).efficiency
        assert eff.hvac_cooling_cop is not None
        assert eff.hvac_cooling_runtime_fraction is not None
        assert 0.0 < eff.hvac_cooling_runtime_fraction < 1.0
        assert eff.hvac_cooling_seasonal_eer == pytest.approx(
            eff.hvac_cooling_cop * 3.412141633
        )

    def test_runtime_guard_suppresses_the_cop_but_reports_the_fraction(
        self, summer_cooling_run: RunResult, guarded_summer_cooling_run: RunResult
    ) -> None:
        default_eff = _run_metrics(summer_cooling_run).efficiency
        guarded_eff = _run_metrics(guarded_summer_cooling_run).efficiency
        assert default_eff.hvac_cooling_cop is not None
        assert guarded_eff.hvac_cooling_cop is None
        assert guarded_eff.hvac_cooling_seasonal_eer is None
        assert (
            guarded_eff.hvac_cooling_runtime_fraction
            == default_eff.hvac_cooling_runtime_fraction
        )

    def test_table_feed_matches_the_custom_guard_run(
        self, guarded_summer_cooling_run: RunResult
    ) -> None:
        """The table feed with the same custom guard scores the run's own
        metrics field for field, the seasonal efficiency surface
        included."""
        metrics = _run_metrics(guarded_summer_cooling_run)
        from_table = metrics_from_table(
            guarded_summer_cooling_run.reports[0].arrow(),
            guarded_summer_cooling_run.catalogue,
            60,
            metrics_min_hvac_runtime_fraction=1.0,
        )
        assert from_table == metrics


class TestMultiZoneMetrics:
    def _simulate_multi_zone(
        self, verbosity: int = 0
    ) -> tuple[RunResult, dict[str, Any]]:
        dw = Dwelling.from_hpxml(
            multizone_hpxml(),
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=11,
            zone_manifest=multizone_manifest(),
            config=_base_config(
                verbosity=verbosity,
                start_time="2019-01-01T00:00:00",
                duration=3600,
                time_res=3600,
                warmup=None,
                master_seed=0,
            ),
        )
        zones_by_key = {zone["key"]: zone for zone in dw.zones}
        dw.initialize()
        return dw.simulate(), zones_by_key

    def test_zone_metrics_and_worst_zone_expose_per_zone_records(self) -> None:
        """A multi-zone run exposes every modelled zone's metrics keyed by
        canonical zone key: eligible conditioned zones carry band metrics,
        floating and attic zones report ``None`` bands, the dwelling summary
        matches the single eligible zone, and the worst-zone summary is its
        unmet-load hours."""
        from hares import ZoneEnvelopeLoadsKwh, ZoneMetrics

        run, zones_by_key = self._simulate_multi_zone()
        metrics = _run_metrics(run)
        assert_type(metrics.zone_metrics, dict[str, ZoneMetrics])
        assert_type(metrics.worst_zone_unmet_load_hours, float | None)

        assert list(metrics.zone_metrics) == ["attic", "living", "sunroom"]
        for key, zone in metrics.zone_metrics.items():
            assert isinstance(zone, ZoneMetrics)
            assert zone.zone_key == key
            assert zone.display_name == zones_by_key[key]["display_name"]
            assert zone.floor_area_m2 == zones_by_key[key]["floor_area_m2"]
            assert zone.is_conditioned == (zones_by_key[key]["conditioning"] == "conditioned")
            assert zone.mean_temp_c is not None and math.isfinite(zone.mean_temp_c)
            assert (
                zone.min_temp_c is not None
                and zone.mean_temp_c is not None
                and zone.max_temp_c is not None
                and zone.min_temp_c <= zone.mean_temp_c <= zone.max_temp_c
            )
            assert isinstance(zone.envelope_loads_kwh, ZoneEnvelopeLoadsKwh)
            assert math.isfinite(zone.envelope_loads_kwh.interzone_partition_kwh)
            assert math.isfinite(zone.envelope_loads_kwh.interzone_sensible_kwh)
            assert not hasattr(zone.envelope_loads_kwh, "duct_loss_kwh")

        living = metrics.zone_metrics["living"]
        assert living.is_conditioned is True
        assert living.served_by_hvac is True
        assert living.comfort_hours is not None
        assert living.unmet_load_hours is not None
        assert living.comfort_hours + living.unmet_load_hours == pytest.approx(1.0)
        assert metrics.comfort_hours == pytest.approx(living.comfort_hours)
        assert metrics.unmet_load_hours == pytest.approx(living.unmet_load_hours)
        assert metrics.worst_zone_unmet_load_hours == living.unmet_load_hours

        sunroom = metrics.zone_metrics["sunroom"]
        assert sunroom.is_conditioned is False
        assert sunroom.served_by_hvac is False
        assert sunroom.comfort_hours is None
        assert sunroom.unmet_load_hours is None
        assert sunroom.unmet_heating_hours is None
        assert sunroom.unmet_cooling_hours is None

        attic = metrics.zone_metrics["attic"]
        assert attic.comfort_hours is None
        assert attic.unmet_load_hours is None
        assert metrics.zone_metrics["living"] != metrics.zone_metrics["attic"]
        assert metrics.zone_metrics["living"] != metrics.zone_metrics["sunroom"]

    def test_legacy_zone_metrics_multi_head_fields_are_none(self) -> None:
        """Single-head and legacy zones expose the five optional multi-head
        fields as typed ``None`` getters; only multi-head zones populate
        them."""
        run, _ = self._simulate_multi_zone()
        metrics = _run_metrics(run)
        for zone in metrics.zone_metrics.values():
            assert_type(zone.hvac_electric_kwh, float | None)
            assert_type(zone.hvac_heating_delivered_kwh, float | None)
            assert_type(zone.hvac_cooling_delivered_kwh, float | None)
            assert_type(zone.unmet_heating_kwh, float | None)
            assert_type(zone.unmet_cooling_kwh, float | None)
            assert zone.hvac_electric_kwh is None
            assert zone.hvac_heating_delivered_kwh is None
            assert zone.hvac_cooling_delivered_kwh is None
            assert zone.unmet_heating_kwh is None
            assert zone.unmet_cooling_kwh is None

    def test_zone_temperatures_are_none_when_every_sample_is_null(self) -> None:
        import polars as pl

        run, _ = self._simulate_multi_zone()
        frame = run.reports[0].table().with_columns(
            pl.lit(None, dtype=pl.Float64).alias("Temperature - Living (C)"),
            pl.lit(25.0, dtype=pl.Float64).alias("Temperature - Sunroom (C)"),
            pl.lit(10.0, dtype=pl.Float64).alias("Temperature - attic (C)"),
            pl.lit(20.0, dtype=pl.Float64).alias("Scheduled Heating Setpoint - Living (C)"),
            pl.lit(27.0, dtype=pl.Float64).alias("Scheduled Cooling Setpoint - Living (C)"),
        )
        metrics = metrics_from_table(frame, run.catalogue, 3600)
        living = metrics.zone_metrics["living"]
        assert living.mean_temp_c is None
        assert living.min_temp_c is None
        assert living.max_temp_c is None
        text = repr(living)
        assert "mean_temp_c=None" in text
        assert re.search(r"comfort_hours=-?\d", text)
        assert "Some(" not in text
        sunroom = metrics.zone_metrics["sunroom"]
        sunroom_text = repr(sunroom)
        assert "comfort_hours=None" in sunroom_text
        assert "unmet_load_hours=None" in sunroom_text
        assert "Some(" not in sunroom_text

    def test_table_feed_requires_the_verbosity_seven_columns(self) -> None:
        from hares._hares import HaresSimulationError

        run_two, _ = self._simulate_multi_zone(verbosity=2)
        with pytest.raises(HaresSimulationError, match="verbosity 7") as excinfo:
            metrics_from_table(run_two.reports[0].arrow(), run_two.catalogue, 3600)
        message = str(excinfo.value)
        for expected in (
            "zone",
            "conditioned zone 'living'",
            "label 'Living'",
            "heating",
        ):
            assert expected in message, f"the refusal names {expected!r}: {message}"
        run_seven, _ = self._simulate_multi_zone(verbosity=7)
        from_table = metrics_from_table(
            run_seven.reports[0].arrow(), run_seven.catalogue, 3600
        )
        assert from_table == run_seven.metrics
        assert "Some(" not in repr(from_table.zone_metrics["living"])

    def test_multi_zone_frames_leave_the_legacy_setpoint_and_unmet_columns_null(
        self,
    ) -> None:
        run, _ = self._simulate_multi_zone(verbosity=7)
        frame = run.reports[0].table()
        for column in (
            "Scheduled Heating Setpoint (C)",
            "Scheduled Cooling Setpoint (C)",
            "Runtime Heating Setpoint (C)",
            "Runtime Cooling Setpoint (C)",
            "Unmet HVAC Load (C)",
        ):
            assert column in frame.columns, f"the frame carries the legacy {column} column"
            assert frame[column].null_count() == frame.height, (
                f"multi-zone frames leave the legacy {column} column null"
            )
        assert frame["Scheduled Heating Setpoint - Living (C)"].null_count() == 0
        assert frame["Scheduled Cooling Setpoint - Living (C)"].null_count() == 0
        assert frame["Temperature - Indoor (C)"].null_count() == 0
