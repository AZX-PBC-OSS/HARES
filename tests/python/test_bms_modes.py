"""Tests for BmsMode, BmsAction, BmsScheduleWindow, GridExportRule,
StormWatchTrigger, and DepartureConstraint bindings."""

from __future__ import annotations

from collections.abc import Callable

import pytest

from hares import (
    BmsAction,
    BmsMode,
    BmsScheduleWindow,
    ChargingStrategy,
    DepartureConstraint,
    Dwelling,
    GridExportRule,
    StormWatchTrigger,
)


def test_bms_self_consumption() -> None:
    mode = BmsMode.self_consumption(min_soc=0.1, max_soc=0.95, solar_only_charging=True)
    r = repr(mode)
    assert "self_consumption" in r
    assert "min_soc=0.1" in r
    assert "max_soc=0.95" in r
    assert "solar_only_charging=True" in r


def test_bms_self_consumption_defaults() -> None:
    mode = BmsMode.self_consumption()
    r = repr(mode)
    assert "self_consumption" in r
    assert "min_soc=0.1" in r
    assert "max_soc=1" in r or "max_soc=1.0" in r


def test_bms_tou_optimization() -> None:
    mode = BmsMode.time_of_use_optimization(
        reserve_soc=0.2,
        charge_threshold_percentile=25.0,
        discharge_threshold_percentile=75.0,
    )
    r = repr(mode)
    assert "time_of_use_optimization" in r
    assert "reserve_soc=0.2" in r
    assert "charge_threshold_percentile=25" in r
    assert "discharge_threshold_percentile=75" in r


def test_bms_tou_repr_scales_percentiles_without_float_noise() -> None:
    mode = BmsMode.time_of_use_optimization(
        charge_threshold_percentile=7.0,
        discharge_threshold_percentile=93.0,
    )
    r = repr(mode)
    assert "charge_threshold_percentile=7," in r
    assert "discharge_threshold_percentile=93," in r


def test_bms_backup_reserve() -> None:
    mode = BmsMode.backup_reserve(target_soc=0.8, charge_from_grid=True, charge_rate_fraction=0.5)
    r = repr(mode)
    assert "backup_reserve" in r
    assert "target_soc=0.8" in r
    assert "charge_from_grid=True" in r
    assert "charge_rate_fraction=0.5" in r


def test_bms_demand_response_nested() -> None:
    base = BmsMode.self_consumption(min_soc=0.1, max_soc=0.9)
    mode = BmsMode.demand_response(base_mode=base, dr_discharge_rate=0.8, min_soc_during_dr=0.15)
    r = repr(mode)
    assert "demand_response" in r
    assert "self_consumption" in r
    assert "dr_discharge_rate=0.8" in r
    assert "min_soc_during_dr=0.15" in r


def test_bms_scheduled_with_windows() -> None:
    w = BmsScheduleWindow(
        day="weekdays",
        start_minute=0,
        end_minute=360,
        action=BmsAction.charge(rate_fraction=1.0),
    )
    mode = BmsMode.scheduled(windows=[w])
    r = repr(mode)
    assert "scheduled" in r
    assert "1 window" in r


def test_bms_storm_watch_nested() -> None:
    mode = BmsMode.storm_watch(
        target_soc=1.0,
        trigger="weather_signal",
        base_mode=BmsMode.manual(),
    )
    r = repr(mode)
    assert "storm_watch" in r
    assert "target_soc=1" in r
    assert "manual" in r


def test_bms_manual() -> None:
    mode = BmsMode.manual()
    assert repr(mode) == "BmsMode.manual()"


def test_bms_equality() -> None:
    a = BmsMode.self_consumption(min_soc=0.1, max_soc=0.9)
    b = BmsMode.self_consumption(min_soc=0.1, max_soc=0.9)
    c = BmsMode.manual()
    assert a == b
    assert a != c


def test_grid_export_rule_enum() -> None:
    assert GridExportRule.SolarOnly != GridExportRule.Unrestricted
    assert GridExportRule.SolarOnly != GridExportRule.Disabled
    assert GridExportRule.Unrestricted != GridExportRule.Disabled
    assert "SolarOnly" in repr(GridExportRule.SolarOnly)
    assert "Unrestricted" in repr(GridExportRule.Unrestricted)
    assert "Disabled" in repr(GridExportRule.Disabled)


def test_storm_watch_trigger_enum() -> None:
    assert StormWatchTrigger.manual_enable() != StormWatchTrigger.weather_signal()
    assert "manual" in repr(StormWatchTrigger.manual_enable()).lower()
    assert "weather" in repr(StormWatchTrigger.weather_signal()).lower()


def test_bms_action_variants() -> None:
    c = BmsAction.charge(rate_fraction=0.5)
    d = BmsAction.discharge(rate_fraction=0.8)
    i = BmsAction.idle()
    h = BmsAction.hold(target_soc=0.6)
    assert "charge" in repr(c)
    assert "0.5" in repr(c)
    assert "discharge" in repr(d)
    assert "idle" in repr(i)
    assert "hold" in repr(h)
    assert c != d
    assert i != h


def test_departure_constraint() -> None:
    dc = DepartureConstraint(day_filter="weekdays", departure_minute=480, target_soc=0.8)
    assert dc.day_filter == "weekdays"
    assert dc.departure_minute == 480
    assert dc.target_soc == 0.8
    assert "weekdays" in repr(dc)


def test_departure_constraint_defaults() -> None:
    dc = DepartureConstraint()
    assert dc.day_filter == "weekdays"
    assert dc.departure_minute == 480
    assert dc.target_soc == 0.8


def test_charging_strategy_v2g() -> None:
    s = ChargingStrategy.v2g(min_soc=0.2, max_export_w=5000, price_threshold=0.15)
    assert "V2G" in repr(s)


def test_charging_strategy_v2h() -> None:
    s = ChargingStrategy.v2h(discharge_threshold_soc=0.8, min_soc=0.2)
    assert "V2H" in repr(s)


def test_charging_strategy_solar_surplus() -> None:
    dc = DepartureConstraint(day_filter="weekdays", departure_minute=480, target_soc=0.9)
    s = ChargingStrategy.solar_surplus(min_charge_rate_w=1200, departure_schedule=[dc])
    assert "SolarSurplus" in repr(s)


def test_bms_schedule_window_properties() -> None:
    w = BmsScheduleWindow(
        day="weekends",
        start_minute=60,
        end_minute=300,
        action=BmsAction.discharge(rate_fraction=0.7),
    )
    assert w.day == "weekends"
    assert w.start_minute == 60
    assert w.end_minute == 300
    assert "discharge" in repr(w.action)


def test_bms_mode_validation_rejects_bad_soc() -> None:
    with pytest.raises(ValueError, match="min_soc"):
        BmsMode.self_consumption(min_soc=-0.1, max_soc=1.0)
    with pytest.raises(ValueError, match="min_soc must be <= max_soc"):
        BmsMode.self_consumption(min_soc=0.9, max_soc=0.1)


@pytest.mark.parametrize("percentile", [0.0, 100.0], ids=["zero", "hundred"])
def test_bms_tou_percentile_boundaries_accepted(percentile: float) -> None:
    mode = BmsMode.time_of_use_optimization(
        charge_threshold_percentile=percentile,
        discharge_threshold_percentile=100.0,
    )
    assert f"charge_threshold_percentile={percentile:g}" in repr(mode)


@pytest.mark.parametrize(
    "percentile",
    [float("nan"), float("inf"), -1.0, 101.0],
    ids=["nan", "inf", "below_zero", "above_hundred"],
)
def test_bms_tou_percentile_out_of_range_rejected(percentile: float) -> None:
    with pytest.raises(
        ValueError, match=r"charge_threshold_percentile must be in \[0\.0, 100\.0\]"
    ):
        BmsMode.time_of_use_optimization(
            charge_threshold_percentile=percentile,
            discharge_threshold_percentile=100.0,
        )


@pytest.mark.parametrize(
    "percentile",
    [float("nan"), float("inf"), -1.0, 101.0],
    ids=["nan", "inf", "below_zero", "above_hundred"],
)
def test_bms_tou_discharge_percentile_out_of_range_rejected(percentile: float) -> None:
    with pytest.raises(
        ValueError, match=r"discharge_threshold_percentile must be in \[0\.0, 100\.0\]"
    ):
        BmsMode.time_of_use_optimization(
            charge_threshold_percentile=0.0,
            discharge_threshold_percentile=percentile,
        )


def test_bms_tou_inverted_percentiles_rejected() -> None:
    with pytest.raises(ValueError, match="charge_threshold_percentile"):
        BmsMode.time_of_use_optimization(
            charge_threshold_percentile=80.0,
            discharge_threshold_percentile=20.0,
        )


@pytest.mark.parametrize(
    ("field", "build"),
    [
        (
            "surplus_deadband_w",
            lambda: BmsMode.self_consumption(surplus_deadband_w=-1.0),
        ),
        ("soc_deadband", lambda: BmsMode.backup_reserve(soc_deadband=-1.0)),
        (
            "dr_deactivation_multiplier",
            lambda: BmsMode.demand_response(
                base_mode=BmsMode.manual(), dr_deactivation_multiplier=-1.0
            ),
        ),
        (
            "wind_speed_threshold_m_s",
            lambda: BmsMode.storm_watch(
                trigger="weather_signal", wind_speed_threshold_m_s=-1.0
            ),
        ),
        (
            "min_duration_steps",
            lambda: BmsMode.time_of_use_optimization(min_duration_steps=0),
        ),
        (
            "price_deadband",
            lambda: BmsMode.time_of_use_optimization(price_deadband=-1.0),
        ),
        (
            "min_duration_steps",
            lambda: BmsMode.demand_response(BmsMode.manual(), min_duration_steps=0),
        ),
        (
            "min_duration_steps",
            lambda: BmsMode.storm_watch(min_duration_steps=0),
        ),
        (
            "wind_speed_deactivation_threshold_m_s",
            lambda: BmsMode.storm_watch(
                trigger="weather_signal", wind_speed_deactivation_threshold_m_s=-1.0
            ),
        ),
    ],
    ids=[
        "self_consumption_surplus_deadband_w",
        "backup_reserve_soc_deadband",
        "demand_response_dr_deactivation_multiplier",
        "storm_watch_wind_speed_threshold",
        "tou_min_duration_steps",
        "tou_price_deadband",
        "demand_response_min_duration_steps",
        "storm_watch_min_duration_steps",
        "storm_watch_wind_speed_deactivation_threshold",
    ],
)
def test_bms_factories_reject_invalid_deadbands_durations_and_thresholds(
    field: str, build: Callable[[], BmsMode]
) -> None:
    with pytest.raises(ValueError, match=field):
        build()


@pytest.mark.parametrize(
    "build",
    [
        lambda: BmsMode.time_of_use_optimization(min_duration_steps=-1),
        lambda: BmsMode.demand_response(BmsMode.manual(), min_duration_steps=-1),
        lambda: BmsMode.storm_watch(min_duration_steps=-1),
    ],
    ids=["time_of_use", "demand_response", "storm_watch"],
)
def test_bms_factories_reject_negative_min_duration(build: Callable[[], BmsMode]) -> None:
    with pytest.raises(ValueError, match="min_duration_steps"):
        build()


@pytest.mark.parametrize(
    ("with_duration", "without_duration"),
    [
        (
            lambda: BmsMode.time_of_use_optimization(min_duration_steps=2),
            BmsMode.time_of_use_optimization,
        ),
        (
            lambda: BmsMode.demand_response(BmsMode.manual(), min_duration_steps=2),
            lambda: BmsMode.demand_response(BmsMode.manual()),
        ),
        (
            lambda: BmsMode.storm_watch(min_duration_steps=2),
            BmsMode.storm_watch,
        ),
    ],
    ids=["time_of_use", "demand_response", "storm_watch"],
)
def test_bms_factories_accept_positive_min_duration(
    with_duration: Callable[[], BmsMode], without_duration: Callable[[], BmsMode]
) -> None:
    assert with_duration() != without_duration()


def test_bms_scheduled_empty_rejects() -> None:
    with pytest.raises(ValueError, match="empty"):
        BmsMode.scheduled(windows=[])


def test_assign_bms_to_battery_config() -> None:
    mode = BmsMode.time_of_use_optimization(
        reserve_soc=0.2,
        charge_threshold_percentile=25.0,
        discharge_threshold_percentile=75.0,
        solar_only_charging=True,
    )
    r = repr(mode)
    assert "time_of_use_optimization" in r
    assert "reserve_soc=0.2" in r
    assert "charge_threshold_percentile=25" in r
    assert "discharge_threshold_percentile=75" in r
    assert "solar_only_charging=True" in r

    mode2 = BmsMode.self_consumption(min_soc=0.1, max_soc=0.95)
    r2 = repr(mode2)
    assert "self_consumption" in r2
    assert mode != mode2


def test_battery_accepts_bare_and_typed_bms_mode_spellings() -> None:
    """A hybrid battery's `bms_mode` accepts the bare variant identifier and
    the typed mode object, and the getter returns the spelling it was built
    from."""
    from hares import Battery

    manual = Battery(
        "b",
        capacity_j=18000000,
        dc_pv={"capacity_w": 4000.0},
        inverter_ac_limit_w=5000.0,
        bms_mode="Manual",
    )
    assert manual.bms_mode == "Manual"

    legacy = Battery(
        "b",
        capacity_j=18000000,
        dc_pv={"capacity_w": 4000.0},
        inverter_ac_limit_w=5000.0,
        bms_mode='"Manual"',
    )
    assert legacy.bms_mode == "Manual"

    typed = {
        "SelfConsumption": {
            "min_soc": 0.1,
            "max_soc": 0.95,
            "solar_only_charging": False,
        }
    }
    self_consumption = Battery(
        "b",
        capacity_j=18000000,
        dc_pv={"capacity_w": 4000.0},
        inverter_ac_limit_w=5000.0,
        bms_mode=typed,
    )
    assert self_consumption.bms_mode == typed


def test_battery_rejects_a_non_control_bms_mode_type() -> None:
    from hares import Battery

    with pytest.raises(ValueError, match="bms_mode"):
        Battery(
            "b",
            capacity_j=18000000,
            dc_pv={"capacity_w": 4000.0},
            inverter_ac_limit_w=5000.0,
            bms_mode=5,  # pyright: ignore[reportArgumentType]  # verify the runtime rejection
        )


def test_replace_battery_takes_over_bms_state_only_with_transfer_state() -> None:
    from conftest import make_dwelling

    from hares import Battery

    mode = {
        "SelfConsumption": {
            "min_soc": 0.1,
            "max_soc": 0.95,
            "solar_only_charging": False,
        }
    }

    def built() -> Dwelling:
        dwelling = make_dwelling(
            duration_s=7200, time_res_s=900, metrics=False, verbosity=-1
        )
        dwelling.add_battery(
            Battery(
                "Bat",
                capacity_j=36_000_000,
                max_charge_w=5000.0,
                max_discharge_w=5000.0,
                bms_mode=mode,
            )
        )
        for _ in range(3):
            dwelling.step()
        return dwelling

    bms = "BatteryManagementActor:Bat"
    preserved = built()
    fresh = built()
    before_preserved = preserved.telemetry().actors()[bms]
    before_fresh = fresh.telemetry().actors()[bms]
    assert before_preserved == before_fresh

    preserved.replace_equipment(
        "Bat",
        Battery(
            "Bat",
            capacity_j=36_000_000,
            max_charge_w=6000.0,
            max_discharge_w=5000.0,
            bms_mode=mode,
        ),
        transfer_state=True,
    )
    assert preserved.telemetry().actors()[bms] == before_preserved, (
        "Preserve must take over the evicted BMS actor's decision state and telemetry"
    )

    fresh.replace_equipment(
        "Bat",
        Battery(
            "Bat",
            capacity_j=36_000_000,
            max_charge_w=6000.0,
            max_discharge_w=5000.0,
            bms_mode=mode,
        )
    )
    assert fresh.telemetry().actors()[bms] != before_fresh, (
        "Fresh must rebuild the BMS actor without the evicted actor's stale state"
    )
