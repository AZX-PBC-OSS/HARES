"""Tests for Python-side simulation metrics exposure."""

import math
from pathlib import Path
from typing import Any

import pytest

ROOT = Path(__file__).resolve().parents[2]
HARES_DEFAULTS = ROOT / "python" / "hares" / "defaults"

HPXML = str(ROOT / "tests/fixtures/hpxml/ochre_samples/base.xml")
HPXML_PV = str(ROOT / "tests/fixtures/hpxml/ochre_samples/base-pv.xml")
WEATHER = str(ROOT / "data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw")
SCHEDULE = str(ROOT / "data/examples/BEopt_example_schedule.csv")

from hares import Dwelling, ReportSpec, RunMetrics, RunResult, SimulationConfig  # noqa: E402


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
        # A January window delivers no cooling: the COP's numerator is the
        # zero thermal, the denominator the AC's standing draw, so the
        # ratio reads 0.0 (Some now: both inputs resolve from the
        # producer surface at every verbosity).
        assert eff.hvac_cooling_cop is None or (
            math.isfinite(eff.hvac_cooling_cop) and eff.hvac_cooling_cop >= 0.0
        )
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
        assert isinstance(repr(metrics.efficiency), str)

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
            "absorption is not a summable zone load — use "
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
            "base.xml has no PV — gross_pv_generation_kwh should be zero"
        )
        # gross_consumption should equal net_energy when there's no PV
        assert abs(annual.gross_consumption_kwh - annual.net_energy_kwh) < 0.01, (
            "without PV, gross_consumption_kwh ~= net_energy_kwh"
        )

    @pytest.mark.slow
    def test_pv_equipped_dwelling_metrics_show_consumption_net_split(self):
        """PV dwelling: gross consumption > net because PV offsets load.

        Verifies the primary regression from the ticket: net_energy_kwh (which
        sums all total_kw including PV export) is meaningfully less than
        gross_consumption_kwh (which counts only positive total_kw) when PV
        is present.

        gross_pv_generation_kwh is asserted to be >= 0 (sanity only) — a
        positive-value assertion requires the \"PV End Use Electric Power
        (kW)\" aggregate column, which is a pre-existing infrastructure gap
        (see T-0326 Known Limitations).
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
