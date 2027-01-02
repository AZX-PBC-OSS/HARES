"""OR-10: the checkpoint carries billing, metrics, reports, health and warnings.

A PV+battery dwelling with the PG&E E-TOU-C tariff runs across the July to
August billing boundary; checkpointed mid-period via ``save_state``, restored
into a fresh dwelling via ``load_state``, and run to the end, it finishes to
the uninterrupted run's metrics, billing summaries, health and warnings.
"""

import struct
from array import array
from datetime import datetime
from pathlib import Path

import pytest

from hares import SimulationConfig
from hares._hares_types import PhysicsProfileName

HARES_ROOT = Path(__file__).resolve().parent.parent.parent
EXAMPLES = HARES_ROOT / "data" / "examples"
FIXTURES = HARES_ROOT / "tests" / "fixtures"
DEFAULTS = HARES_ROOT / "python" / "hares" / "defaults"

HPXML = EXAMPLES / "pv_battery_example.xml"
SCHEDULE = EXAMPLES / "BEopt_example_schedule.csv"
WEATHER = EXAMPLES / "USA_CO_Denver.epw"
URDB_TOU = FIXTURES / "urdb" / "pge_e_tou_c.json"

TIME_RES_S = 900
SIM_DURATION_S = 4 * 86400
SIM_START = datetime(2019, 7, 30, 0, 0)
# The July period closes at the step whose end reaches 2019-08-01T00:00
# (step 192); the checkpoint lands mid-August-period, after the close.
CHECKPOINT_STEP = 240

BMS_MODE = (
    '{"SelfConsumption": {"min_soc": 0.1, "max_soc": 1.0, '
    '"solar_only_charging": false, "surplus_deadband_w": 0}}'
)
BATTERY_OVERRIDES = {"Battery": {"bms_mode": BMS_MODE}}


def _build_dwelling():
    from hares import Destination, Dwelling, ElectricTariff, ReportSpec, Selection

    dw = Dwelling.from_hpxml(
        str(HPXML),
        str(SCHEDULE),
        str(WEATHER),
        defaults=str(DEFAULTS),
        bldg_id=1,
        overrides=BATTERY_OVERRIDES,
        config=SimulationConfig(
            start_time="2019-07-30T00:00:00",
            duration=SIM_DURATION_S,
            time_res=TIME_RES_S,
            master_seed=42,
            metrics=True,
            reports=[
                ReportSpec("frame", Selection.verbosity(3), Destination.memory())
            ],
        ),
    )
    dw.initialize()
    dw.set_electric_tariff(ElectricTariff.from_urdb_json(str(URDB_TOU)))
    return dw


def _summaries(dw):
    return [s.to_dict() for s in dw.billing_summaries()]


@pytest.fixture(scope="module")
def runs():
    continuous = _build_dwelling()
    for _ in range(CHECKPOINT_STEP):
        continuous.step()
    state = bytes(continuous.save_state())
    continuous_result = continuous.simulate()

    interrupted = _build_dwelling()
    interrupted.load_state(state)
    resumed_result = interrupted.simulate()
    return continuous, continuous_result, interrupted, resumed_result


class TestCheckpointResume:
    def test_metrics_match(self, runs):
        _continuous, continuous_result, _interrupted, resumed_result = runs
        assert resumed_result.metrics is not None
        assert continuous_result.metrics is not None
        a = continuous_result.metrics
        b = resumed_result.metrics
        assert a.total_energy_kwh.net_energy_kwh == b.total_energy_kwh.net_energy_kwh
        assert (
            a.total_energy_kwh.gross_consumption_kwh
            == b.total_energy_kwh.gross_consumption_kwh
        )
        assert a.comfort_hours == b.comfort_hours
        assert a.unmet_load_hours == b.unmet_load_hours
        assert (
            a.rows_with_partial_setpoint_data_fraction
            == b.rows_with_partial_setpoint_data_fraction
        )
        assert a.nan_step_count == b.nan_step_count
        assert a.simulation_duration_hours == b.simulation_duration_hours
        # The checkpoint carries the HVAC active-step counters, so the
        # seasonal efficiency surface resumes bit for bit. The cooling
        # season is active in this July run, so the seasonal EER (and with
        # it the guarded COP and both runtime fractions) is present,
        # keeping the comparison non-vacuous.
        assert a.efficiency.hvac_cooling_seasonal_eer is not None
        assert (
            a.efficiency.hvac_cooling_seasonal_eer
            == b.efficiency.hvac_cooling_seasonal_eer
        )
        assert (
            a.efficiency.hvac_heating_runtime_fraction
            == b.efficiency.hvac_heating_runtime_fraction
        )
        assert (
            a.efficiency.hvac_cooling_runtime_fraction
            == b.efficiency.hvac_cooling_runtime_fraction
        )
        assert a.efficiency.hvac_cooling_runtime_fraction is not None

    def test_billing_summaries_match(self, runs):
        continuous, _continuous_result, interrupted, _resumed_result = runs
        a = _summaries(continuous)
        b = _summaries(interrupted)
        assert a, "the uninterrupted run holds the closed July period"
        assert a == b

    def test_health_and_warnings_match(self, runs):
        _continuous, continuous_result, _interrupted, resumed_result = runs
        a = [(w.source, w.message, w.step_index) for w in continuous_result.warnings]
        b = [(w.source, w.message, w.step_index) for w in resumed_result.warnings]
        assert a == b
        assert continuous_result.warnings_dropped == resumed_result.warnings_dropped
        assert (
            continuous_result.health.port_rollbacks == resumed_result.health.port_rollbacks
        )
        assert (
            continuous_result.health.rejected_control_signals
            == resumed_result.health.rejected_control_signals
        )

    def test_frames_match(self, runs):
        _continuous, continuous_result, _interrupted, resumed_result = runs
        a = continuous_result.reports[0]
        b = resumed_result.reports[0]
        assert a.rows == b.rows
        assert a.batches_delivered == b.batches_delivered


def _build_hybrid_dwelling():
    """The base dwelling with a runtime DC-coupled hybrid battery: the
    checkpoint must carry its pack SOC and Kimber soiling state across the
    save/load boundary."""
    from conftest import make_dwelling, make_hybrid_battery, reports_for

    from hares import GridServiceConfig

    cfg = SimulationConfig(
        start_time="2019-07-01T06:00:00",
        duration=86400,
        time_res=3600,
        master_seed=0,
        metrics=True,
        reports=reports_for(0),
        grid=GridServiceConfig(site_export_limit_w=0.0),
    )
    dw = make_dwelling(sim_config=cfg)
    dw.add_battery(
        make_hybrid_battery(
            "Hybrid",
            capacity_w=8000.0,
            bms_mode={
                "SelfConsumption": {
                    "min_soc": 0.1,
                    "max_soc": 1.0,
                    "solar_only_charging": False,
                }
            },
            initial_soc=0.0,
            min_soc=0.0,
            soiling={
                "rain_accum_period_s": 86400.0,
                "cleaning_threshold_m": 0.006,
                "soiling_loss_rate_per_s": 1.736e-8,
                "grace_period_s": 0.0,
                "max_soiling": 0.3,
                "initial_soiling": 0.0,
            },
        )
    )
    return dw


def _hybrid_state(dw):
    telemetry = next(eq for eq in dw.equipment() if eq.name == "Hybrid").telemetry()
    return float(telemetry["soc"]), float(telemetry["soiling_ratio"])


class TestHybridBatteryCheckpointResume:
    def test_hybrid_state_round_trips_across_a_checkpoint(self):
        continuous = _build_hybrid_dwelling()
        for _ in range(6):
            continuous.step()
        soc, soiling_ratio = _hybrid_state(continuous)
        assert soc > 0.0, "the pack must store solar charge before the checkpoint"
        assert soiling_ratio < 1.0, "the array must accumulate soiling before the checkpoint"
        state = bytes(continuous.save_state())

        resumed = _build_hybrid_dwelling()
        resumed.load_state(state)

        for _ in range(6):
            continuous_step = continuous.step()
            resumed_step = resumed.step()
            assert resumed_step["net_electric_power_w"] == continuous_step["net_electric_power_w"]
            assert _hybrid_state(resumed) == _hybrid_state(continuous)


def _build_sub_bus_dwelling():
    """A multi-bus UPS dwelling: a whole-home battery, a charging EV on
    bus 1, and an inline hybrid UPS backing bus 1 with an immediate
    switchover. The checkpoint must carry the per-bus and switchover state
    across the save/load boundary mid-outage."""
    from conftest import make_dwelling, reports_for

    from hares import EV, Battery, GridServiceConfig, IslandTransfer, SimulationConfig

    cfg = SimulationConfig(
        start_time="2019-07-01T12:00:00",
        duration=900,
        time_res=60,
        master_seed=0,
        metrics=True,
        reports=reports_for(0),
        grid=GridServiceConfig(service="north_america_split_phase"),
    )
    dw = make_dwelling(sim_config=cfg)
    dw.add_ev(
        EV(
            "SubEv",
            capacity_j=2.7e8,
            max_charging_power_w=2000.0,
            electrical_bus_id=1,
            initial_soc=0.2,
            battery_temp_c=20.0,
        )
    )
    dw.add_battery(
        Battery(
            "WholeHome",
            capacity_j=1.0e8,
            max_charge_w=5000.0,
            max_discharge_w=5000.0,
            initial_soc=0.8,
        )
    )
    dw.add_battery(
        Battery(
            "Ups",
            capacity_j=5.0e7,
            max_charge_w=5000.0,
            max_discharge_w=5000.0,
            initial_soc=0.8,
            backed_buses=[1],
            bypass_mode=True,
            pass_through_limit_w=5000.0,
            bypass_efficiency=0.95,
            bypass_charge_limit_w=0.0,
            island_transfer=IslandTransfer.immediate(20.0),
            bms_mode="Manual",
        )
    )
    return dw


def _run_through_immediate_switchover(dw) -> None:
    dw.step()  # utility up
    dw.set_grid_voltage(0.0)
    dw.step()  # the immediate switchover step


class TestSubBusImmediateSwitchoverCheckpointResume:
    def test_restore_preserves_the_committed_bus_view(self):
        donor = _build_sub_bus_dwelling()
        _run_through_immediate_switchover(donor)
        checkpoint = bytes(donor.save_state())
        buses_at_checkpoint = donor.latest_env()["grid_buses"]

        resumed = _build_sub_bus_dwelling()
        # The utility outage is run configuration, not checkpoint state.
        resumed.set_grid_voltage(0.0)
        resumed.load_state(checkpoint)

        assert resumed.latest_env()["grid_buses"] == buses_at_checkpoint

    def test_mid_outage_resume_matches_the_uninterrupted_run(self):
        uninterrupted = _build_sub_bus_dwelling()
        _run_through_immediate_switchover(uninterrupted)
        checkpoint = bytes(uninterrupted.save_state())

        uninterrupted_steps = [uninterrupted.step() for _ in range(4)]
        uninterrupted_result = uninterrupted.finish()

        resumed = _build_sub_bus_dwelling()
        # The utility outage is run configuration, not checkpoint state: the
        # scenario re-applies it before restoring, so the restored dwelling's
        # environment reads the same grid the uninterrupted run stepped into.
        resumed.set_grid_voltage(0.0)
        resumed.load_state(checkpoint)
        resumed_steps = [resumed.step() for _ in range(4)]
        resumed_result = resumed.finish()

        assert resumed_steps == uninterrupted_steps, (
            "every post-resume step field must be bit-identical"
        )

        a = uninterrupted_result.reports[0].table()
        b = resumed_result.reports[0].table()
        assert a.columns == b.columns
        assert "Bus 1 Switchover Unserved Energy (J)" in a.columns
        for column in a.columns:
            assert a[column].to_list() == b[column].to_list(), column

    def test_mid_outage_resume_with_outage_applied_after_restore_matches(self):
        uninterrupted = _build_sub_bus_dwelling()
        _run_through_immediate_switchover(uninterrupted)
        checkpoint = bytes(uninterrupted.save_state())

        uninterrupted_steps = [uninterrupted.step() for _ in range(4)]
        uninterrupted_result = uninterrupted.finish()

        resumed = _build_sub_bus_dwelling()
        resumed.load_state(checkpoint)
        resumed.set_grid_voltage(0.0)
        resumed_steps = [resumed.step() for _ in range(4)]
        resumed_result = resumed.finish()

        assert resumed_steps == uninterrupted_steps, (
            "post-resume steps must be bit-identical when set_grid_voltage(0.0) "
            "is called after load_state"
        )

        a = uninterrupted_result.reports[0].table()
        b = resumed_result.reports[0].table()
        assert a.columns == b.columns
        for column in a.columns:
            assert a[column].to_list() == b[column].to_list(), column


TWO_STAGE_HPXML = FIXTURES / "hpxml" / "ochre_samples" / "base.xml"


def _build_two_stage_dwelling():
    """A two-stage HPXML heat pump dwelling whose January heating load lands
    mid-bracket on the ideal 900 s path."""
    from hares import ASHPHeater, DwellingBlueprint, EndUse, SimulationConfig

    bp = DwellingBlueprint.from_hpxml(
        str(TWO_STAGE_HPXML),
        str(SCHEDULE),
        str(WEATHER),
        defaults=str(DEFAULTS),
        bldg_id=42,
        config=SimulationConfig(
            start_time="2019-01-01T00:00:00",
            duration=12 * 3600,
            time_res=TIME_RES_S,
            master_seed=0,
        ),
        overrides={"ASHP Heater": {"er_lockout_temp_c": 100.0}},
    )
    bp.remove_equipment_by_end_use([EndUse.HVAC_HEATING, EndUse.HVAC_COOLING])
    bp.add_equipment(
        ASHPHeater(
            "Two Stage Heater",
            autosize=False,
            stage_capacities_w=[6_000.0, 10_000.0],
            stage_eirs=[0.40, 0.35],
            backup_capacity_w=10_000.0,
            speed_control_mode="two_speed_setpoint",
        )
    )
    dw = bp.build()
    dw.initialize()
    return dw


def _heater_telemetry(dwelling):
    return next(eq for eq in dwelling.equipment() if eq.name == "Two Stage Heater").telemetry()


class TestTwoStageMidBracketCheckpointResume:
    """A two-stage ideal heating bracket checkpointed at a fractional
    ``speed_frac`` resumes bit for bit, including the staged telemetry."""

    def test_mid_bracket_speed_fraction_resumes_bit_for_bit(self):
        continuous = _build_two_stage_dwelling()
        checkpointed = False
        for _ in range(48):
            continuous.step()
            telemetry = _heater_telemetry(continuous)
            if telemetry["speed_index"] == 0.0 and 0.4 <= telemetry["speed_frac"] <= 0.6:
                checkpointed = True
                break
        assert checkpointed, "the run must reach a mid-bracket heating step near speed_frac 0.5"
        assert _heater_telemetry(continuous)["speed_index"] == 0.0

        state = bytes(continuous.save_state())
        resumed = _build_two_stage_dwelling()
        resumed.load_state(state)

        for _ in range(3):
            continuous_step = continuous.step()
            resumed_step = resumed.step()
            assert resumed_step == continuous_step
            assert _heater_telemetry(resumed) == _heater_telemetry(continuous)


class TestNaturalVentilationCheckpointResume:
    """A natural-ventilation policy with the default HVAC interlock survives
    a mid-run checkpoint.

    The ``cz4a`` fixture's heat pump calls across the January morning, so the
    checkpointed midday state carries interlocked-closed window steps behind
    it. The natural-ventilation control state is step-local transient by
    design (it rides no checkpoint), so the restored run must reproduce the
    uninterrupted run's frames and metrics bit for bit.
    """

    FIXTURE = Path(__file__).resolve().parent.parent / "fixtures" / "parity" / "cz4a_ashp_hpwh"
    CHECKPOINT_STEP = 48  # noon of the 96-step January day

    @pytest.fixture(scope="class")
    @classmethod
    def nv_runs(cls):
        from hares import (
            Destination,
            Dwelling,
            NaturalVentilationConfig,
            ReportSpec,
            Selection,
        )

        def build():
            dw = Dwelling.from_hpxml(
                str(cls.FIXTURE / "building.xml"),
                str(cls.FIXTURE / "schedule.csv"),
                str(WEATHER),
                defaults=str(DEFAULTS),
                bldg_id=1,
                natural_ventilation=NaturalVentilationConfig(
                    mode="forced_open", open_fraction=1.0
                ),
                config=SimulationConfig(
                    start_time="2023-01-01T00:00:00-07:00",
                    duration=24 * 3600,
                    time_res=TIME_RES_S,
                    metrics=True,
                    reports=[
                        ReportSpec("frame", Selection.verbosity(3), Destination.memory())
                    ],
                ),
            )
            dw.initialize()
            return dw

        continuous = build()
        for _ in range(cls.CHECKPOINT_STEP):
            continuous.step()
        state = bytes(continuous.save_state())
        continuous_result = continuous.simulate()

        resumed = build()
        resumed.load_state(state)
        resumed_result = resumed.simulate()
        return continuous_result, resumed_result

    def test_frames_match_bitwise(self, nv_runs):
        from test_py_replay import assert_frames_bitwise_equal

        continuous_result, resumed_result = nv_runs
        assert_frames_bitwise_equal(
            continuous_result.reports[0].table(), resumed_result.reports[0].table()
        )

    def test_metrics_match_bitwise(self, nv_runs):
        from test_py_replay import assert_metrics_bitwise_equal

        continuous_result, resumed_result = nv_runs
        assert continuous_result.metrics is not None
        assert resumed_result.metrics is not None
        assert_metrics_bitwise_equal(continuous_result.metrics, resumed_result.metrics)

    def test_health_and_warnings_match(self, nv_runs):
        continuous_result, resumed_result = nv_runs
        assert [(w.source, w.message, w.step_index) for w in continuous_result.warnings] == [
            (w.source, w.message, w.step_index) for w in resumed_result.warnings
        ]
        assert continuous_result.warnings_dropped == resumed_result.warnings_dropped
        assert continuous_result.health == resumed_result.health


class TestPanelHeadroomCheckpointResume:
    """A live panel upgrade or whole-service replacement survives the
    checkpoint round trip, and the restored dwelling reads its headroom
    immediately, before the next step."""

    def _build(self):
        from conftest import make_resstock_dwelling

        dwelling = make_resstock_dwelling(
            SimulationConfig(
                start_time="2019-01-01T00:00:00",
                duration=600,
                time_res=60,
                master_seed=7,
            )
        )
        dwelling.initialize()
        return dwelling

    def _headroom_bits(self, dwelling) -> tuple[bytes, bytes]:
        telemetry = dwelling.telemetry()
        return (
            struct.pack("<d", telemetry.panel_headroom_w),
            struct.pack("<d", telemetry.panel_headroom_va),
        )

    def _observe_headroom_bits(self, dwelling) -> tuple[bytes, bytes]:
        plan = dwelling.observation_plan(["panel_headroom_w", "panel_headroom_va"])
        row = array("d", [0.0, 0.0])
        dwelling.observe_into(plan, row)
        return struct.pack("<d", row[0]), struct.pack("<d", row[1])

    def test_panel_upgrade_survives_checkpoint_with_immediate_headroom(self):
        donor = self._build()
        for _ in range(2):
            donor.step()
        donor.upgrade_panel(300, busbar_rating_a=325)
        expected_service = donor.resolved_model()["electrical_service"]
        assert expected_service["main_breaker_a"] == 300
        assert expected_service["busbar_rating_a"] == 325
        pre_save_headroom = self._headroom_bits(donor)
        pre_save_observed = self._observe_headroom_bits(donor)
        assert pre_save_observed == pre_save_headroom
        state = bytes(donor.save_checkpoint())
        forward_steps = [donor.step() for _ in range(2)]

        resumed = self._build()
        resumed.load_state(state)
        assert resumed.resolved_model()["electrical_service"] == expected_service
        assert self._headroom_bits(resumed) == pre_save_headroom
        assert self._observe_headroom_bits(resumed) == pre_save_headroom
        assert [resumed.step() for _ in range(2)] == forward_steps

    def test_whole_service_replacement_survives_checkpoint_resume(self):
        from hares import ElectricalService

        replacement: ElectricalService = {
            "phase": "split_phase",
            "line_to_neutral_v": 120.0,
            "line_to_line_v": 240.0,
            "standard": "nec",
            "busbar_rule": "service_rated",
            "main_breaker_a": 150,
            "busbar_rating_a": 200,
        }
        donor = self._build()
        for _ in range(2):
            donor.step()
        donor.set_electrical_service(replacement)
        expected_service = donor.resolved_model()["electrical_service"]
        assert expected_service["main_breaker_a"] == 150
        assert expected_service["busbar_rule"] == "service_rated"
        pre_save_headroom = self._headroom_bits(donor)
        state = bytes(donor.save_checkpoint())
        forward_steps = [donor.step() for _ in range(2)]

        resumed = self._build()
        resumed.load_state(state)
        assert resumed.resolved_model()["electrical_service"] == expected_service
        assert self._headroom_bits(resumed) == pre_save_headroom
        assert [resumed.step() for _ in range(2)] == forward_steps


class TestRuntimeSidecarCheckpointRestore:
    @pytest.mark.parametrize("corruption", ["truncated", "trailing", "version"])
    def test_invalid_runtime_sidecar_leaves_dwelling_unchanged(self, corruption: str):
        from conftest import make_dwelling

        source = make_dwelling(duration_s=600, time_res_s=60)
        source.set_grid_voltage(0.95)
        source.step()
        checkpoint = bytes(source.save_checkpoint())
        runtime = bytes(source.save_runtime_state())
        if corruption == "truncated":
            invalid_runtime = runtime[:-1]
        elif corruption == "trailing":
            invalid_runtime = runtime + b"\0"
        else:
            invalid_runtime = b"\x03" + runtime[1:]

        target = make_dwelling(duration_s=600, time_res_s=60)
        target.step()
        checkpoint_before = bytes(target.save_checkpoint())
        runtime_before = bytes(target.save_runtime_state())
        error = (
            r"runtime state version 3; expected 2"
            if corruption == "version"
            else "runtime state"
        )
        with pytest.raises(ValueError, match=error):
            target.load_state_with_runtime(checkpoint, invalid_runtime)

        assert bytes(target.save_checkpoint()) == checkpoint_before
        assert bytes(target.save_runtime_state()) == runtime_before
        target.step()


class TestRuntimeMultiplierCheckpointResume:
    """The persistent occupancy multiplier and operable-window override ride
    the checkpoint and continue to the uninterrupted run's exact steps."""

    def test_runtime_multipliers_round_trip_and_resume_bitwise(self):
        import struct

        from conftest import make_dwelling

        donor = make_dwelling(duration_s=600)
        donor.set_occupancy_multiplier(2.5)
        donor.set_natural_ventilation_open_fraction_override(0.35)
        donor.step()
        state = bytes(donor.save_checkpoint())
        forward = [donor.step() for _ in range(3)]

        resumed = make_dwelling(duration_s=600)
        resumed.load_state(state)
        assert resumed.occupancy_multiplier == 2.5
        assert resumed.natural_ventilation_open_fraction_override == 0.35
        assert struct.pack("<d", resumed.occupancy_multiplier) == struct.pack(
            "<d", 2.5
        )
        assert [resumed.step() for _ in range(3)] == forward
        assert resumed.occupancy_multiplier == 2.5
        assert resumed.natural_ventilation_open_fraction_override == 0.35


class TestHvacControllerCheckpointResume:
    def _controller_dwelling(self):
        from conftest import make_dwelling

        return make_dwelling(duration_s=600, time_res_s=60)

    def test_mutated_controller_state_survives_checkpoint_and_restores_trajectory(self):
        source = self._controller_dwelling()
        assert source.update_hvac_controller(
            "Gas Furnace",
            smart_thermostat=True,
            line_voltage_controller=True,
            deadband_precision_c=1.5,
            remote_dr_addressable=True,
        )
        assert source.update_hvac_controller(
            "Air Conditioner",
            smart_thermostat=True,
            remote_dr_addressable=False,
            deadband_precision_c=2.0,
        )
        for _ in range(2):
            source.step()
        mutated = {
            name: source.hvac_controller(name)
            for name in ("Gas Furnace", "Air Conditioner")
        }
        state = bytes(source.save_checkpoint())

        restored = self._controller_dwelling()
        assert restored.hvac_controller("Gas Furnace") != mutated["Gas Furnace"]
        restored.load_state(state)
        for name, controller in mutated.items():
            assert restored.hvac_controller(name) == controller, name
            entry = next(
                candidate
                for candidate in restored.resolved_model()["equipment"]
                if candidate["name"] == name
            )
            assert entry["hvac_controller"] == controller, name

        for _ in range(2):
            assert restored.step() == source.step()

    def test_checkpoint_restore_resets_the_transient_dr_non_addressable_count(self):
        from conftest import make_dwelling

        from hares import ControlSignal, DRLevel, EndUse

        source = make_dwelling(duration_s=300, time_res_s=60)
        source.update_hvac_controller("Air Conditioner", remote_dr_addressable=False)
        source.queue_end_use_control(
            EndUse.HVAC_COOLING,
            ControlSignal.demand_response(DRLevel.High, duration_s=3600.0),
        )
        source.step()
        assert source.telemetry().dr_non_addressable_signals == 1.0
        state = bytes(source.save_checkpoint())

        restored = make_dwelling(duration_s=300, time_res_s=60)
        restored.load_state(state)
        assert restored.telemetry().dr_non_addressable_signals == 0.0
        assert (
            restored.resolved_model()
            == source.resolved_model()
        )


def _live_spec_checkpoint_dwelling():
    from conftest import make_dwelling

    from hares import CookingRange, FuelType, GasWaterHeater

    dw = make_dwelling(duration_s=3600, time_res_s=60)
    dw.step()
    dw.replace_equipment(
        "Electric Resistance Water Heater",
        GasWaterHeater(
            "Electric Resistance Water Heater",
            autosize=True,
            uniform_energy_factor=0.65,
            zone_id=1,
            avg_water_draw_l_per_day=150.0,
        ),
    )
    dw.replace_equipment(
        "Cooking Range",
        CookingRange(
            "Cooking Range",
            fuel_type=FuelType.Electric,
            is_induction=True,
            annual_electric_j=500.0 * 3.6e6,
        ),
    )
    dw.step()
    return dw


def _bitwise_step(step):
    return tuple(
        sorted(
            (key, struct.pack("<d", value) if isinstance(value, float) else value)
            for key, value in step.items()
        )
    )


class TestLiveRosterCheckpointRoundTrip:
    def test_same_roster_checkpoint_and_snapshot_round_trip_bitwise(self):
        import json

        continuous = _live_spec_checkpoint_dwelling()
        checkpoint = bytes(continuous.save_checkpoint())
        snapshot = bytes(continuous.snapshot_state())
        assert json.loads(checkpoint)["format_version"] == 45
        assert json.loads(snapshot)["format_version"] == 45
        forward = [_bitwise_step(continuous.step()) for _ in range(2)]

        restored_cp = _live_spec_checkpoint_dwelling()
        restored_cp.load_state(checkpoint)
        assert json.loads(
            bytes(restored_cp.save_checkpoint()), parse_float=str
        ) == json.loads(checkpoint, parse_float=str)
        assert [_bitwise_step(restored_cp.step()) for _ in range(2)] == forward

        restored_snap = _live_spec_checkpoint_dwelling()
        restored_snap.restore_state(snapshot)
        assert json.loads(
            bytes(restored_snap.save_checkpoint()), parse_float=str
        ) == json.loads(checkpoint, parse_float=str)
        assert [_bitwise_step(restored_snap.step()) for _ in range(2)] == forward

    def test_divergent_roster_restore_fails_closed(self):
        from hares import CookingRange, FuelType
        from hares._hares import HaresConfigError

        source = _live_spec_checkpoint_dwelling()
        checkpoint = bytes(source.save_checkpoint())
        divergent = _live_spec_checkpoint_dwelling()
        divergent.replace_equipment(
            "Cooking Range",
            CookingRange(
                "Cooking Range",
                fuel_type=FuelType.Gas,
                annual_electric_j=30.0 * 3.6e6,
                annual_gas_j=25.0 * 105_505_600.0,
            ),
        )
        before = divergent.resolved_model()
        with pytest.raises(HaresConfigError, match="equipment id mismatch"):
            divergent.load_state(checkpoint)
        assert divergent.resolved_model() == before


class TestDuctSealingCheckpointResume:
    def _dwelling(self):
        from conftest import make_dwelling

        return make_dwelling(duration_s=900, time_res_s=60)

    def test_sealed_duct_state_survives_checkpoint_and_resumes_bitwise(self):
        source = self._dwelling()
        source.step()
        source.update_duct_sealing(
            "Gas Furnace",
            supply_leakage_frac=0.04,
            return_leakage_frac=0.02,
            dse=0.8,
        )
        source.update_duct_sealing(
            "Air Conditioner",
            supply_leakage_frac=0.02,
            return_leakage_frac=0.01,
            dse=0.85,
        )
        readbacks = {
            name: source.duct_distribution(name)
            for name in ("Gas Furnace", "Air Conditioner")
        }
        state = bytes(source.save_state())

        restored = self._dwelling()
        restored.load_state(state)
        for name, distribution in readbacks.items():
            assert restored.duct_distribution(name) == distribution, name

        for _ in range(3):
            assert restored.step() == source.step()


    def test_preserved_hvac_swap_then_seal_all_resumes_bitwise(self):
        from conftest import make_dwelling

        import hares

        def furnace_telemetry(dw):
            return next(eq for eq in dw.equipment() if eq.name == "Gas Furnace").telemetry()

        def build_swapped():
            dw = make_dwelling(duration_s=6 * 3600, time_res_s=900, metrics=False, verbosity=-1)
            dw.apply_control(
                "Gas Furnace",
                hares.ControlSignal.thermal_setpoint(heat_c=21.5, cool_c=25.0, deadband_c=0.5),
            )
            dw.step()
            dw.replace_equipment(
                "Gas Furnace",
                hares.ElectricFurnace(
                    "Gas Furnace",
                    capacity_w=50_000.0,
                    eir=1.0,
                    zone_id=1,
                    heating_setpoint_c=19.0,
                    cooling_setpoint_c=35.0,
                ),
                transfer_state=True,
            )
            preserved = furnace_telemetry(dw)
            assert preserved["heating_setpoint_c"] == pytest.approx(21.5, abs=1e-9)
            assert preserved["runtime_heating_setpoint_c"] == pytest.approx(
                21.5, abs=1e-9
            )
            return dw

        source = build_swapped()
        ducted = [
            name
            for name in source.equipment_names()
            if source.duct_distribution(name) is not None
        ]
        assert "Air Conditioner" in ducted
        changed = source.seal_all_ducts(dse=0.8)
        assert changed >= 1
        readbacks = {name: source.duct_distribution(name) for name in ducted}
        air_conditioner = readbacks["Air Conditioner"]
        assert air_conditioner is not None
        assert air_conditioner["effective_duct_dse"] == pytest.approx(0.8)
        for _ in range(2):
            source.step()
        state = bytes(source.save_state())

        restored = build_swapped()
        restored.load_state(state)
        for name, distribution in readbacks.items():
            assert restored.duct_distribution(name) == distribution, name
        assert furnace_telemetry(restored)["runtime_heating_setpoint_c"] == pytest.approx(
            21.5, abs=1e-9
        )
        for _ in range(3):
            assert restored.step() == source.step()


class TestPhysicsProfileCheckpointContract:
    """The checkpoint and pickle carry the configured physics profile; a
    foreign-profile restore fails before mutation while matching-profile
    continuation stays bitwise."""

    def _dwelling(self, physics_profile: PhysicsProfileName):
        from conftest import make_dwelling

        return make_dwelling(
            sim_config=SimulationConfig(
                start_time="2019-01-01T00:00:00",
                duration=600,
                time_res=60,
                warmup=None,
                physics_profile=physics_profile,
            )
        )

    @pytest.mark.parametrize(
        ("source_profile", "target_profile"),
        [("fast", "accurate"), ("accurate", "fast")],
        ids=["fast-to-accurate", "accurate-to-fast"],
    )
    def test_cross_profile_checkpoint_restore_is_rejected_before_mutation(
        self, source_profile: PhysicsProfileName, target_profile: PhysicsProfileName
    ) -> None:
        import json

        from hares._hares import HaresSimulationError

        source = self._dwelling(source_profile)
        source.step()
        checkpoint = bytes(source.save_checkpoint())
        assert json.loads(checkpoint)["physics_profile"] == source_profile

        target = self._dwelling(target_profile)
        target.step()
        before = bytes(target.save_checkpoint())
        for restore in (
            target.load_state,
            target.restore_state,
            target.restore_building_state,
        ):
            with pytest.raises(HaresSimulationError) as exc:
                restore(checkpoint)
            message = str(exc.value)
            assert "physics profile mismatch" in message
            assert f"'{source_profile}'" in message
            assert f"'{target_profile}'" in message
            assert "bldg_id 42" in message
            assert bytes(target.save_checkpoint()) == before, (
                f"a refused cross-profile restore through {restore.__name__} must leave "
                "the target unmodified"
            )
        assert target.resolved_model()["physics"]["profile"] == target_profile

    @pytest.mark.parametrize("physics_profile", ["accurate", "fast"])
    def test_same_profile_checkpoint_restore_resumes_bitwise(
        self, physics_profile: PhysicsProfileName
    ) -> None:
        import json

        source = self._dwelling(physics_profile)
        assert source.resolved_model()["physics"]["profile"] == physics_profile
        for _ in range(2):
            source.step()
        checkpoint = bytes(source.save_checkpoint())
        assert json.loads(checkpoint)["physics_profile"] == physics_profile
        forward = [_bitwise_step(source.step()) for _ in range(3)]

        restored = self._dwelling(physics_profile)
        restored.load_state(checkpoint)
        assert restored.resolved_model()["physics"]["profile"] == physics_profile
        assert [_bitwise_step(restored.step()) for _ in range(3)] == forward

    def _pickle_reduce(self, dwelling):
        reduction = dwelling.__reduce__()
        assert isinstance(reduction, tuple)
        rebuild, args = reduction
        assert callable(rebuild)
        assert isinstance(args, tuple)
        return rebuild, args

    @pytest.mark.parametrize("physics_profile", ["accurate", "fast"])
    def test_pickle_round_trip_preserves_the_physics_profile(
        self, physics_profile: PhysicsProfileName
    ) -> None:
        import pickle

        source = self._dwelling(physics_profile)
        source.step()
        resumed = pickle.loads(pickle.dumps(source))
        assert resumed.config().physics_profile == physics_profile
        assert resumed.resolved_model()["physics"] == source.resolved_model()["physics"]
        assert _bitwise_step(resumed.step()) == _bitwise_step(source.step())

    def test_cross_profile_pickle_rebuild_is_rejected(self) -> None:
        """The real pickle rebuild callable refuses a checkpoint saved
        under another profile with the same typed simulation error."""
        from hares._hares import HaresSimulationError

        accurate = self._dwelling("accurate")
        accurate.step()
        accurate_rebuild, (accurate_config, actor_count, _) = self._pickle_reduce(
            accurate
        )
        fast = self._dwelling("fast")
        fast.step()
        _, (_, _, fast_checkpoint) = self._pickle_reduce(fast)

        with pytest.raises(HaresSimulationError) as exc:
            accurate_rebuild(accurate_config, actor_count, fast_checkpoint)
        message = str(exc.value)
        assert "physics profile mismatch" in message
        assert "'fast'" in message and "'accurate'" in message


class TestSnapshotCodecFormats:
    """Single-dwelling snapshot codecs: JSON remains the default and the
    framed binary form is an opt-in keyword, auto-detected on every restore
    entry point and used by the pickle reduction."""

    def test_default_is_json_and_binary_opt_in_round_trips_bitwise(self):
        from conftest import make_dwelling

        source = make_dwelling(duration_s=600, time_res_s=60, seed=5)
        for _ in range(3):
            source.step()
        json_checkpoint = bytes(source.save_checkpoint())
        assert json_checkpoint.startswith(b"{")
        assert json_checkpoint == bytes(source.save_checkpoint(format="json"))
        assert json_checkpoint == bytes(source.save_state())
        assert json_checkpoint == bytes(source.save_state(format="json"))
        assert json_checkpoint == bytes(source.snapshot_state())
        assert json_checkpoint == bytes(source.snapshot_state(format="json"))

        binary_checkpoint = bytes(source.save_checkpoint(format="binary"))
        assert binary_checkpoint.startswith(b"HARESDC\0")
        assert binary_checkpoint == bytes(source.save_checkpoint(format="binary"))
        assert binary_checkpoint == bytes(source.save_state(format="binary"))
        assert binary_checkpoint == bytes(source.snapshot_state(format="binary"))

        forward = [_bitwise_step(source.step()) for _ in range(3)]
        for label, blob in (("json", json_checkpoint), ("binary", binary_checkpoint)):
            resumed = make_dwelling(duration_s=600, time_res_s=60, seed=5)
            resumed.load_state(blob)
            assert [_bitwise_step(resumed.step()) for _ in range(3)] == forward, label

    def test_restore_entry_points_auto_detect_both_formats(self):
        import json

        from conftest import make_dwelling

        source = make_dwelling(duration_s=600, time_res_s=60, seed=7)
        for _ in range(2):
            source.step()
        json_checkpoint = bytes(source.save_checkpoint(format="json"))
        binary_checkpoint = bytes(source.save_checkpoint(format="binary"))
        runtime = bytes(source.save_runtime_state())
        forward = [_bitwise_step(source.step()) for _ in range(2)]

        for label, blob in (("json", json_checkpoint), ("binary", binary_checkpoint)):
            resumed = make_dwelling(duration_s=600, time_res_s=60, seed=7)
            resumed.load_state(blob)
            assert [_bitwise_step(resumed.step()) for _ in range(2)] == forward, label

            restored = make_dwelling(duration_s=600, time_res_s=60, seed=7)
            restored.restore_state(blob)
            assert [_bitwise_step(restored.step()) for _ in range(2)] == forward, label

            with_runtime = make_dwelling(duration_s=600, time_res_s=60, seed=7)
            with_runtime.load_state_with_runtime(blob, runtime)
            assert [
                _bitwise_step(with_runtime.step()) for _ in range(2)
            ] == forward, label

        json_target = make_dwelling(duration_s=600, time_res_s=60, seed=7)
        binary_target = make_dwelling(duration_s=600, time_res_s=60, seed=7)
        json_target.restore_building_state(json_checkpoint)
        binary_target.restore_building_state(binary_checkpoint)
        assert json.loads(
            bytes(json_target.save_checkpoint()), parse_float=str
        ) == json.loads(bytes(binary_target.save_checkpoint()), parse_float=str)

    def test_invalid_format_values_raise_value_error_before_any_save(self):
        from typing import Any, cast

        from conftest import make_dwelling

        dwelling = make_dwelling(duration_s=600, time_res_s=60)
        for method_name in ("save_state", "snapshot_state", "save_checkpoint"):
            method = getattr(dwelling, method_name)
            for bad in (True, False, 1, None, "", "pickle", b"json", object()):
                with pytest.raises(ValueError, match="format must be"):
                    method(format=cast(Any, bad))
            with pytest.raises(TypeError):
                method("binary")

    def test_binary_tampering_raises_config_error_and_bad_content_simulation_error(self):
        import json
        import struct

        from conftest import make_dwelling

        from hares._hares import HaresConfigError, HaresSimulationError

        source = make_dwelling(duration_s=600, time_res_s=60)
        source.step()
        valid = bytes(source.save_checkpoint(format="binary"))
        bad_frames = [
            b"X" + valid[1:],
            valid[:20],
            valid[:-1],
            valid + b"\0",
            valid[:8] + struct.pack("<H", 2) + valid[10:],
            valid[:10] + struct.pack("<H", 1) + valid[12:],
            valid[:12] + struct.pack("<I", 44) + valid[16:],
            valid[:16] + struct.pack("<Q", 0) + valid[24:],
            valid[:16] + struct.pack("<Q", 2**64 - 1) + valid[24:],
            valid[:-1] + bytes([valid[-1] ^ 0x01]),
            b"",
            b"not a checkpoint",
        ]
        target = make_dwelling(duration_s=600, time_res_s=60)
        for frame in bad_frames:
            with pytest.raises(HaresConfigError):
                target.load_state(frame)

        document = json.loads(bytes(source.save_checkpoint(format="json")))
        document["occupancy_multiplier"] = -1.0
        with pytest.raises(HaresSimulationError):
            target.load_state(json.dumps(document).encode())

    def test_pickle_reduce_emits_binary_and_legacy_json_pickle_still_restores(self):
        import pickle
        from collections.abc import Callable
        from typing import Any, cast

        from conftest import make_dwelling

        source = make_dwelling(duration_s=600, time_res_s=60, seed=3)
        for _ in range(2):
            source.step()
        reduction = source.__reduce__()
        assert isinstance(reduction, tuple)
        rebuild, args = reduction
        assert callable(rebuild)
        assert isinstance(args, tuple)
        config_json, actor_count, checkpoint = args
        assert bytes(checkpoint).startswith(b"HARESDC\0")
        assert bytes(checkpoint) == bytes(source.save_checkpoint(format="binary"))
        legacy_json = bytes(source.save_checkpoint(format="json"))
        pickled = pickle.dumps(source)

        forward = [_bitwise_step(source.step()) for _ in range(2)]
        unpickled = pickle.loads(pickled)
        assert [_bitwise_step(unpickled.step()) for _ in range(2)] == forward
        legacy_rebuilt = cast(Callable[..., Any], rebuild)(
            config_json, actor_count, legacy_json
        )
        assert [_bitwise_step(legacy_rebuilt.step()) for _ in range(2)] == forward
