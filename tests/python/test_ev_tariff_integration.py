"""Integration tests: EV archetypes x tariff configurations.

These tests verify BEHAVIOR, not just structure. Each test asserts something
that would fail if the underlying physics or actor logic were broken.
"""

import polars as pl
import pytest
from conftest import as_float, make_dwelling

from hares import Dwelling, ReportSpec, SimulationConfig


def _frame_report(verbosity: int) -> list[ReportSpec]:
    """One verbosity memory report: the frame ``simulate()`` returns."""
    from hares import Destination, ReportSpec, Selection

    return [ReportSpec("frame", Selection.verbosity(verbosity), Destination.memory())]


# Tests that consume simulate() DataFrame columns read the verbosity memory
# report's frame: make_dwelling's ``verbosity`` builds it.


def _build_flat_tariff(rate: float = 0.15):
    from hares import ElectricTariff

    return (
        ElectricTariff.builder()
        .set_name("Flat Test")
        .add_tou_period(
            "all",
            [{"day": "any", "start_hour": 0, "end_hour": 24}],
            "all",
        )
        .add_energy_rate("all", "all", rate)
        .set_fixed_charges(0.0, 0.0)
        .build()
    )


def _ev_power_col(df, vehicle_label: str) -> str:
    col = f"{vehicle_label} Electric Power (kW)"
    if col in df.columns:
        return col
    matches = [c for c in df.columns if vehicle_label in c and "Power" in c]
    if matches:
        return matches[0]
    pytest.fail(f"No power column for '{vehicle_label}' in {df.columns}")


def _hpxml_with_ev(
    tmp_path,
    name: str,
    *,
    max_charging_power_w: float,
    capacity_kwh: float,
):
    """The committed base sample with one Level 2 ``ElectricVehicleCharger`` injected."""
    from conftest import HPXML

    with open(HPXML) as base:
        xml = base.read().replace(
            "</Systems>",
            "<Vehicles>"
            "<Vehicle>"
            "<SystemIdentifier id='ev1-vehicle'/>"
            "<VehicleType>"
            "<BatteryElectricVehicle>"
            "<Battery><NominalCapacity><Units>kWh</Units>"
            f"<Value>{capacity_kwh}</Value></NominalCapacity></Battery>"
            "<ConnectedCharger idref='ev1'/>"
            "</BatteryElectricVehicle>"
            "</VehicleType>"
            "</Vehicle>"
            "</Vehicles>"
            "<ElectricVehicleChargers>"
            "<ElectricVehicleCharger>"
            "<SystemIdentifier id='ev1'/>"
            "<ChargingLevel>2</ChargingLevel>"
            f"<ChargingPower>{max_charging_power_w}</ChargingPower>"
            "</ElectricVehicleCharger>"
            "</ElectricVehicleChargers>"
            "</Systems>",
        )
    assert "ElectricVehicleCharger" in xml, "injection point </Systems> not found"
    path = tmp_path / f"{name}.xml"
    path.write_text(xml)
    return path


class TestArchetypeTariffIntegration:

    def test_ev_with_tariff_produces_nonempty_billing(self):
        """Flat tariff over 35 days must produce at least 1 billing summary
        with positive import kWh (house always draws power)."""
        from hares import EvArchetypeId, VehicleId

        tariff = _build_flat_tariff()
        dw = make_dwelling(duration_s=35 * 86400, time_res_s=900, seed=42)
        dw.initialize()
        dw.set_electric_tariff(tariff)
        dw.add_ev_with_driver(
            VehicleId.tesla_model_y_lr(),
            EvArchetypeId.daily_commuter_l2(),
            seed=42,
        )
        dw.simulate()
        summaries = dw.billing_summaries()
        assert len(summaries) >= 1, "35-day sim with monthly billing must produce >=1 summary"
        s = summaries[0]
        assert s.total_import_kwh > 0, "House always draws power -- import must be positive"
        assert s.energy_charge_usd > 0, "Positive import at $0.15/kWh must produce a charge"
        assert s.net_bill_usd > 0, "Net bill must be positive with no export"

    def test_ev_soc_varies_over_week(self):
        """EV SOC must drop (driving) and recover (charging) during a week."""
        from hares import EvArchetypeId, VehicleId

        dw = make_dwelling(duration_s=7 * 86400, time_res_s=900, seed=42)
        dw.initialize()
        dw.add_ev_with_driver(
            VehicleId.chevy_bolt_ev(),
            EvArchetypeId.daily_commuter_l2(),
            seed=42,
        )

        # Track SOC via telemetry at each step
        soc_values = []
        ev_name = "Chevy Bolt EV"
        for _ in range(96 * 7):  # 7 days at 15-min resolution
            dw.step()
            tel = dw.telemetry().equipment()
            if ev_name in tel["names"]:
                idx = tel["names"].index(ev_name)
                soc_values.append(tel["soc"][idx])

        assert len(soc_values) > 0, "No SOC readings from telemetry"
        soc_min = min(soc_values)
        soc_max = max(soc_values)
        soc_range = soc_max - soc_min
        assert soc_range > 0.05, (
            f"SOC should vary by at least 5% over a week "
            f"(got range {soc_range:.3f}, min={soc_min:.3f}, max={soc_max:.3f})"
        )

    def test_different_archetypes_produce_different_loads(self):
        """DailyCommuterL2 drives ~38mi/day, WfhOccasional ~12mi.
        Their EV energy consumption must differ significantly."""
        from hares import EvArchetypeId, VehicleId

        def total_ev_kwh(archetype_id):
            dw = make_dwelling(
                duration_s=7 * 86400, time_res_s=900, seed=42, verbosity=1
            )
            dw.initialize()
            dw.add_ev_with_driver(
                VehicleId.tesla_model_y_lr(), archetype_id, seed=42
            )
            df = dw.simulate().reports[0].table()
            col = _ev_power_col(df, "Tesla Model Y LR AWD")
            # Sum of positive values = total charging energy
            return as_float(df[col].filter(df[col] > 0).sum(), "total EV charging energy")

        commuter_kwh = total_ev_kwh(EvArchetypeId.daily_commuter_l2())
        wfh_kwh = total_ev_kwh(EvArchetypeId.wfh_occasional())
        # Both must be positive (EV actually charged)
        assert commuter_kwh > 0, "Commuter EV must charge during the week"
        # Commuter should charge more than WFH
        assert commuter_kwh > wfh_kwh, (
            f"Commuter ({commuter_kwh:.1f} kWh) should charge more than "
            f"WFH ({wfh_kwh:.1f} kWh)"
        )

    def test_deterministic_replay_same_seed(self):
        """Same vehicle + archetype + seed must produce bit-identical results."""
        from hares import EvArchetypeId, VehicleId

        def run():
            dw = make_dwelling(duration_s=3 * 86400, time_res_s=900, seed=42)
            dw.initialize()
            dw.add_ev_with_driver(
                VehicleId.tesla_model_3_lr(),
                EvArchetypeId.daily_commuter_l2(),
                seed=99,
            )
            df = dw.simulate().reports[0].table()
            return df["Total Electric Power (kW)"].to_list()

        run1 = run()
        run2 = run()
        assert len(run1) > 0, "Simulation must produce output"
        # Compare with tolerance -- f64 repr may differ at the last digit
        assert len(run1) == len(run2), "Different number of steps"
        for i, (a, b) in enumerate(zip(run1, run2, strict=True)):
            assert abs(a - b) < 1e-12, f"Step {i}: {a} != {b}"

    def test_phev_archetype_produces_ev_power(self):
        """PHEV vehicle charges from grid -- must show positive EV power."""
        from hares import EvArchetypeId, VehicleId

        dw = make_dwelling(
            duration_s=3 * 86400, time_res_s=900, seed=42, verbosity=1
        )
        dw.initialize()
        dw.add_ev_with_driver(
            VehicleId.toyota_rav4_prime(),
            EvArchetypeId.phev_commuter(),
            seed=42,
        )
        df = dw.simulate().reports[0].table()
        col = _ev_power_col(df, "Toyota RAV4 Prime")
        max_power = df[col].max()
        assert isinstance(max_power, (int, float)) and max_power > 0, (
            f"PHEV must charge from grid at some point (max power={max_power})"
        )

    def test_l1_archetype_charges_slower(self):
        """L1 max charge power must be strictly less than L2 for same vehicle."""
        from hares import EvArchetypeId, VehicleId

        def max_ev_power(archetype_id):
            dw = make_dwelling(
                duration_s=3 * 86400, time_res_s=900, seed=42, verbosity=1
            )
            dw.initialize()
            dw.add_ev_with_driver(
                VehicleId.nissan_leaf30(), archetype_id, seed=42
            )
            df = dw.simulate().reports[0].table()
            col = _ev_power_col(df, "Nissan Leaf S 30kWh")
            return as_float(df[col].max(), "max EV power")

        l1_max = max_ev_power(EvArchetypeId.daily_commuter_l1())
        l2_max = max_ev_power(EvArchetypeId.daily_commuter_l2())
        assert isinstance(l1_max, (int, float)) and l1_max > 0, f"L1 must charge (got max={l1_max})"
        assert isinstance(l2_max, (int, float)) and l2_max > 0, f"L2 must charge (got max={l2_max})"
        assert l1_max < l2_max, (
            f"L1 max ({l1_max:.2f} kW) must be < L2 max ({l2_max:.2f} kW)"
        )


class TestChargingLoadProfile:
    """Verify that charging happens at the right times and power levels."""

    def test_charging_happens_after_arrival(self):
        """EV charging must occur after the driver arrives home (~18:00),
        not before departure or while driving."""
        from hares import EvArchetypeId, VehicleId

        dw = make_dwelling(
            duration_s=7 * 86400, time_res_s=900, seed=42, verbosity=3
        )
        dw.initialize()
        dw.add_ev_with_driver(
            VehicleId.tesla_model_y_lr(),
            EvArchetypeId.daily_commuter_l2(),
            seed=42,
        )
        df = dw.simulate().reports[0].table()
        col = _ev_power_col(df, "Tesla Model Y LR AWD")

        df = df.with_columns(pl.col("Time").dt.hour().cast(pl.Int32).alias("hour"))
        charging = df.filter(pl.col(col) > 0.5)

        assert charging.height > 0, "A daily commuter must charge within a week"

        # Commuter departs ~08:00, arrives ~18:00. Charging should be
        # concentrated in the evening/night (after arrival), not during
        # working hours (09:00-17:00 when the car is away).
        during_work = charging.filter(
            (pl.col("hour") >= 9) & (pl.col("hour") < 16)
        )
        work_fraction = during_work.height / charging.height

        assert work_fraction < 0.1, (
            f"Charging during work hours (09-16h) should be rare (car is away), "
            f"but {work_fraction:.0%} of charging happened then "
            f"({during_work.height}/{charging.height} steps)"
        )

    def test_ev_charge_power_within_hardware_limits(self):
        """EV charge power must never exceed the vehicle's L2 rated power."""
        from hares import EvArchetypeId, VehicleId

        dw = make_dwelling(
            duration_s=7 * 86400, time_res_s=900, seed=42, verbosity=1
        )
        dw.initialize()
        dw.add_ev_with_driver(
            VehicleId.tesla_model_y_lr(),  # max_l2_power_kw = 11.5
            EvArchetypeId.daily_commuter_l2(),
            seed=42,
        )
        df = dw.simulate().reports[0].table()
        col = _ev_power_col(df, "Tesla Model Y LR AWD")
        max_power = as_float(df[col].max(), "max EV power")

        # Tesla Model Y LR has max_l2_power_kw = 11.5
        assert max_power <= 11.5 + 0.1, (
            f"EV power {max_power:.2f} kW exceeds hardware limit of 11.5 kW"
        )

    def test_ev_not_charging_while_soc_dropping(self):
        """When SOC is dropping (driving), residential EV power must be zero."""
        from hares import EvArchetypeId, VehicleId

        dw = make_dwelling(duration_s=3 * 86400, time_res_s=900, seed=42)
        dw.initialize()
        dw.add_ev_with_driver(
            VehicleId.chevy_bolt_ev(),
            EvArchetypeId.daily_commuter_l2(),
            seed=42,
        )

        ev_name = "Chevy Bolt EV"
        prev_soc = None
        violations = 0
        total_driving_steps = 0

        for _ in range(96 * 3):
            dw.step()
            tel = dw.telemetry().equipment()
            if ev_name not in tel["names"]:
                continue
            idx = tel["names"].index(ev_name)
            soc = tel["soc"][idx]
            power = tel["power_w"][idx]

            if prev_soc is not None and soc < prev_soc - 0.005:
                total_driving_steps += 1
                if power > 0.1:
                    violations += 1
            prev_soc = soc

        assert total_driving_steps > 0, "A daily commuter must drive within three days"

        assert violations == 0, (
            f"EV drew residential power during {violations}/{total_driving_steps} "
            f"driving steps (SOC dropping)"
        )

    def test_l1_charge_power_realistic(self):
        """An L1 archetype charges within its preset's 1.8 kW EVSE limit."""
        from hares import EvArchetypeId, VehicleId

        dw = make_dwelling(
            duration_s=3 * 86400, time_res_s=900, seed=42, verbosity=1
        )
        dw.initialize()
        dw.add_ev_with_driver(
            VehicleId.nissan_leaf30(),
            EvArchetypeId.daily_commuter_l1(),
            seed=42,
        )
        df = dw.simulate().reports[0].table()
        col = _ev_power_col(df, "Nissan Leaf S 30kWh")
        charging = df.filter(pl.col(col) > 0.1)

        assert charging.height > 0, "A daily L1 commuter must charge within three days"

        median_power = charging[col].median()
        max_power = charging[col].max()

        assert isinstance(max_power, (int, float)) and max_power <= 1.9, (
            f"L1 max power {max_power:.2f} kW exceeds the archetype's 1.8 kW EVSE limit"
        )
        assert isinstance(median_power, (int, float)) and median_power >= 0.5, (
            f"L1 median power {median_power:.2f} kW too low -- the archetype's "
            "EVSE limit is 1.8 kW"
        )

    @pytest.mark.parametrize(
        ("max_charging_power_w", "expected_kw"),
        [(None, 1.8), (3680.0, 3.68)],
        ids=["default-1800w", "override-3680w"],
    )
    def test_l1_archetype_add_ev_charges_at_exact_evse_limit(
        self, max_charging_power_w, expected_kw
    ):
        """An L1 archetype EV attached through add_ev charges at exactly the
        archetype's EVSE ceiling (its 1,800 W default, or an explicit
        override) and never above it."""
        from hares import EV, EvArchetypeId, VehicleId

        dw = make_dwelling(
            duration_s=3 * 86400, time_res_s=900, seed=42, verbosity=1
        )
        dw.initialize()
        dw.add_ev(
            EV.from_vehicle_with_archetype(
                VehicleId.tesla_model_y_lr(),
                EvArchetypeId.daily_commuter_l1(),
                max_charging_power_w=max_charging_power_w,
            )
        )
        df = dw.simulate().reports[0].table()
        col = _ev_power_col(df, "Tesla Model Y LR AWD")
        charging = df.filter(pl.col(col) > 0.1)

        assert charging.height > 0, "the L1 commuter must charge within three days"
        max_power = as_float(charging[col].max(), "max L1 EV power")
        assert max_power == pytest.approx(expected_kw, rel=1e-9), (
            f"L1 EV power {max_power:.4f} kW must equal the {expected_kw} kW ceiling"
        )


class TestHpxmlDeclaredEv:
    """An EV declared in the HPXML document itself (no charging_strategy
    element, no override) must be driven and must charge.

    This is the reported surface: construction-time actor registration must
    attach an EvDriverActor for the default `Immediate` strategy, or the EV
    sits parked at full SOC for the whole run and its power column is flat.
    """

    def test_hpxml_declared_ev_default_strategy_charges(self, tmp_path):
        from conftest import HARES_DEFAULTS, SCHEDULE, WEATHER

        from hares import Dwelling

        hpxml_path = _hpxml_with_ev(
            tmp_path, "with_ev", max_charging_power_w=7200.0, capacity_kwh=60
        )

        dw = Dwelling.from_hpxml(
            str(hpxml_path),
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=42,
            config=SimulationConfig(
                start_time="2019-01-01T00:00:00",
                duration=3 * 86400,
                time_res=900,
                master_seed=42,
                reports=_frame_report(1),
            ),
        )
        dw.initialize()
        df = dw.simulate().reports[0].table()

        col = _ev_power_col(df, "EV")
        charge_kwh = as_float(df[col].filter(df[col] > 0).sum(), "total charging energy")
        assert charge_kwh > 10.0, (
            f"HPXML-declared default-strategy EV must charge over 3 days "
            f"(got {charge_kwh:.1f} kWh); a flat column means no driver actor "
            "was attached at construction to simulate driving"
        )

    def test_hpxml_22kw_ev_charges_at_declared_rating(self, tmp_path):
        """A 22 kW HPXML ElectricVehicleCharger reaches the physics unclamped.

        The unified AC contract honors every valid rating within the
        43,650 W envelope; the retired contract clamped L2 to 11.5 kW, so
        a 22.0 kW peak through the Python entry point proves the HPXML
        resolver, the assembly, and the charging physics share one
        envelope with no silent rewriting in between.
        """
        from conftest import HARES_DEFAULTS, SCHEDULE, WEATHER

        from hares import Dwelling

        hpxml_path = _hpxml_with_ev(
            tmp_path, "with_ev_22kw", max_charging_power_w=22000.0, capacity_kwh=75
        )

        dw = Dwelling.from_hpxml(
            str(hpxml_path),
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=42,
            # A summer start keeps the pack above the plating cutoff, so
            # the peak draw is the EVSE rating itself, not a heater leg.
            config=SimulationConfig(
                start_time="2019-07-01T00:00:00",
                duration=3 * 86400,
                time_res=900,
                master_seed=42,
                reports=_frame_report(1),
            ),
        )
        dw.initialize()
        df = dw.simulate().reports[0].table()

        col = _ev_power_col(df, "EV")
        peak_kw = as_float(df[col].max(), "peak EV power")
        assert peak_kw == pytest.approx(22.0, rel=1e-9), (
            f"the 22 kW HPXML EV must charge at its declared rating "
            f"(peak {peak_kw:.2f} kW); a lower peak means the rating was "
            "rewritten between the resolver and the physics"
        )


class TestDefaultStrategyEv:
    """An EV with no charging_strategy override (the default `Immediate`)
    must still get vehicle-use simulation and charge.

    The charging strategy selects when/how to charge, never whether the
    vehicle is driven: the auto-registered driver actor is what simulates
    trips and depletes SOC. An EV that is never driven never charges, so a
    permanently flat power column here means the driver was never attached.
    """

    def test_add_ev_default_strategy_charges_with_tariff(self):
        """add_ev (no override) + tariff set afterwards must charge.

        set_electric_tariff re-runs actor auto-registration, which consumes
        the EV's actor seed. Over 3 days of driving the EV must draw a
        substantial, non-zero amount of energy.
        """
        from hares import EV

        tariff = _build_flat_tariff()
        dw = make_dwelling(
            duration_s=3 * 86400, time_res_s=900, seed=42, verbosity=1
        )
        dw.initialize()
        dw.add_ev(EV("EV1", capacity_j=270000000, max_charging_power_w=7680))
        dw.set_electric_tariff(tariff)
        df = dw.simulate().reports[0].table()

        col = _ev_power_col(df, "EV1")
        charge_kwh = as_float(df[col].filter(df[col] > 0).sum(), "total charging energy")
        assert charge_kwh > 10.0, (
            f"Default-strategy EV must charge over 3 days (got {charge_kwh:.1f} kWh); "
            "a flat column means no driver actor was attached to simulate driving"
        )

    def test_add_ev_default_strategy_charges_without_tariff(self):
        """add_ev (no override, no tariff) must charge.

        Equipment added after dwelling construction never sees the
        construction-time actor registration; add_ev re-runs registration
        itself so the EV is driven whether or not a tariff is ever set.
        """
        from hares import EV

        dw = make_dwelling(
            duration_s=3 * 86400, time_res_s=900, seed=42, verbosity=1
        )
        dw.initialize()
        dw.add_ev(EV("EV1", capacity_j=270000000, max_charging_power_w=7680))
        df = dw.simulate().reports[0].table()

        col = _ev_power_col(df, "EV1")
        charge_kwh = as_float(df[col].filter(df[col] > 0).sum(), "total charging energy")
        assert charge_kwh > 10.0, (
            f"Default-strategy EV must charge over 3 days without a tariff "
            f"(got {charge_kwh:.1f} kWh); a flat column means no driver actor "
            "was attached to simulate driving"
        )

    def test_add_ev_with_driver_set_tariff_after_does_not_duplicate_driver(self):
        """set_electric_tariff after add_ev_with_driver must not attach a
        second, competing driver to the same EV.

        Setting a tariff re-runs actor auto-registration, which consumes the
        EV equipment's actor seed (every charging strategy produces one). The
        manually attached driver claims the canonical "EvDriver:<equipment>"
        name, so the re-run must recognize it and skip — two drivers would
        double the vehicle's driving schedule.
        """
        from hares import EvArchetypeId, VehicleId

        tariff = _build_flat_tariff()
        dw = make_dwelling(duration_s=2 * 86400, time_res_s=900, seed=42)
        dw.initialize()
        dw.add_ev_with_driver(
            VehicleId.tesla_model_y_lr(),
            EvArchetypeId.daily_commuter_l2(),
            seed=42,
        )
        dw.set_electric_tariff(tariff)
        dw.step()

        actors = dw.telemetry().actors()
        drivers = [n for n in actors if "Tesla Model Y LR AWD" in n]
        assert drivers == ["EvDriver:Tesla Model Y LR AWD"], (
            f"expected exactly one driver actor, got {drivers}; "
            f"all actors: {sorted(actors)}"
        )

    def test_two_add_ev_vehicles_each_get_exactly_one_driver(self):
        """A second add_ev re-runs actor auto-registration: the eviction of
        the first EV's auto-registered driver and the rebuild for both EVs
        must leave exactly one driver per vehicle, and both EVs must charge.

        A rebuild that failed to evict, or a dedup keyed coarser than the
        equipment name, would leave a duplicated or missing driver here.
        """
        from hares import EV

        dw = make_dwelling(
            duration_s=3 * 86400, time_res_s=900, seed=42, verbosity=1
        )
        dw.initialize()
        dw.add_ev(EV("EV1", capacity_j=270000000, max_charging_power_w=7680))
        dw.add_ev(EV("EV2", capacity_j=216000000, max_charging_power_w=7200))
        dw.step()

        actors = dw.telemetry().actors()
        drivers = sorted(n for n in actors if n.startswith("EvDriver:"))
        assert drivers == ["EvDriver:EV1", "EvDriver:EV2"], (
            f"expected exactly one driver per EV, got {drivers}; "
            f"all actors: {sorted(actors)}"
        )

        df = dw.simulate().reports[0].table()
        for name in ("EV1", "EV2"):
            col = _ev_power_col(df, name)
            charge_kwh = as_float(df[col].filter(df[col] > 0).sum(), f"{name} charging energy")
            assert charge_kwh > 10.0, (
                f"{name} must charge over 3 days (got {charge_kwh:.1f} kWh); "
                "a flat column means its driver was lost on re-registration"
            )

    def test_add_ev_after_add_ev_with_driver_keeps_one_driver_per_vehicle(self):
        """add_ev's auto-registration must coexist with a manually attached
        driver for a different vehicle.

        The manual driver (add_ev_with_driver) is not auto-registered, so
        the eviction step must not remove it, and the dedup must skip its
        vehicle's seed while still building the add_ev vehicle's driver —
        then set_electric_tariff re-runs the whole dance again.
        """
        from hares import EV, EvArchetypeId, VehicleId

        tariff = _build_flat_tariff()
        dw = make_dwelling(
            duration_s=3 * 86400, time_res_s=900, seed=42, verbosity=1
        )
        dw.initialize()
        # The manual driver's own seed, not the run's master seed: a
        # driver keyed on the master seed in the dwelling whose building
        # id it carries keys its day roll on the dwelling key itself
        # (driver_key_material is byte-identical to dwelling_seed there),
        # and the built-in driver the add_ev below builds rides the same
        # reserved stream - the key collision the dwelling's guard
        # rejects. This test is about one driver per vehicle, so the
        # manual driver keys on its own seed.
        dw.add_ev_with_driver(
            VehicleId.tesla_model_y_lr(),
            EvArchetypeId.daily_commuter_l2(),
            seed=99,
        )
        dw.add_ev(EV("EV1", capacity_j=270000000, max_charging_power_w=7680))
        dw.set_electric_tariff(tariff)
        dw.step()

        actors = dw.telemetry().actors()
        drivers = sorted(n for n in actors if n.startswith("EvDriver:"))
        assert drivers == ["EvDriver:EV1", "EvDriver:Tesla Model Y LR AWD"], (
            f"expected exactly one driver per vehicle, got {drivers}; "
            f"all actors: {sorted(actors)}"
        )

        df = dw.simulate().reports[0].table()
        for label in ("EV1", "Tesla Model Y LR AWD"):
            col = _ev_power_col(df, label)
            charge_kwh = as_float(df[col].filter(df[col] > 0).sum(), f"{label} charging energy")
            assert charge_kwh > 10.0, (
                f"{label} must charge over 3 days (got {charge_kwh:.1f} kWh)"
            )

    def test_add_ev_mid_simulation_attaches_driver_and_ev_soc_moves(self):
        """add_ev after the simulation has started must still attach the
        driver and produce a living EV, not a parked one.

        Stepping first means actor auto-registration now runs mid-simulation
        (evicting/rebuilding/prepending actors and rebuilding the schedule
        while the run is in progress) — the EV must still get its driver,
        and its SOC must actually move over the following day.
        """
        from hares import EV

        dw = make_dwelling(
            duration_s=3 * 86400, time_res_s=900, seed=42, verbosity=1
        )
        dw.initialize()
        dw.step()  # simulation is now in progress
        dw.add_ev(EV("EV1", capacity_j=270000000, max_charging_power_w=7680))

        soc_values = []
        for _ in range(2 * 96):  # two days of 15-min steps
            dw.step()
            tel = dw.telemetry().equipment()
            if "EV1" in tel["names"]:
                idx = tel["names"].index("EV1")
                soc_values.append(tel["soc"][idx])

        actors = dw.telemetry().actors()
        drivers = [n for n in actors if n.startswith("EvDriver:")]
        assert drivers == ["EvDriver:EV1"], (
            f"expected exactly one driver for the mid-run EV, got {drivers}; "
            f"all actors: {sorted(actors)}"
        )
        assert len(soc_values) > 0, "no SOC readings for the mid-run EV"
        soc_range = max(soc_values) - min(soc_values)
        assert soc_range > 0.05, (
            f"mid-run EV SOC must move over two days (range {soc_range:.3f}); "
            "a flat SOC means the driver was never attached or never acted"
        )

    def test_set_tariff_mid_trip_rebuilt_driver_keeps_ev_living(self):
        """set_electric_tariff called mid-run, while the EV is away on its
        trip, evicts the auto-registered driver and rebuilds a fresh one.

        The rebuilt driver must take over the prior driver's decision and RNG
        state while the equipment is Disconnected mid-depletion. This pins the
        survival invariants after the rebuild: exactly one driver, the vehicle
        keeps driving (SOC moves), and it actually recharges (SOC gains > 2%
        within some 24h window). A frozen SOC or a never-charging EV is the
        stranded-vehicle failure shape.
        """
        from hares import EV

        tariff = _build_flat_tariff()
        dw = make_dwelling(
            duration_s=3 * 86400, time_res_s=900, seed=42, verbosity=1
        )
        dw.initialize()
        dw.add_ev(EV("EV1", capacity_j=270000000, max_charging_power_w=7680))

        total_steps = 3 * 96  # quarter-hour steps in 3 days

        def ev_soc():
            tel = dw.telemetry().equipment()
            assert "EV1" in tel["names"], (
                f"EV1 missing from equipment telemetry: {tel['names']}"
            )
            return tel["soc"][tel["names"].index("EV1")]

        # Step until the EV is mid-trip: the auto-attached driver departs
        # daily and depletes SOC over its driving steps. Fire the tariff
        # after two consecutive dropping steps so the trip is in progress
        # (equipment Disconnected, drive energy remaining) when actor
        # auto-registration re-runs.
        prev = None
        drops = 0
        steps_done = 0
        while steps_done < total_steps and drops < 2:
            dw.step()
            steps_done += 1
            soc = ev_soc()
            if prev is not None:
                drops = drops + 1 if soc < prev - 0.005 else 0
            prev = soc

        assert drops >= 2, (
            "setup failed: never caught the EV mid-trip (two consecutive "
            f"SOC drops) within {total_steps} steps; the check is vacuous"
        )

        # Mid-trip: rebuild EvDriver:EV1 while the equipment is disconnected.
        dw.set_electric_tariff(tariff)

        dw.step()
        steps_done += 1
        actors = dw.telemetry().actors()
        drivers = sorted(n for n in actors if n.startswith("EvDriver:"))
        assert drivers == ["EvDriver:EV1"], (
            f"expected exactly one rebuilt driver, got {drivers}; "
            f"all actors: {sorted(actors)}"
        )

        post_soc = [ev_soc()]
        while steps_done < total_steps:
            dw.step()
            steps_done += 1
            post_soc.append(ev_soc())

        assert len(post_soc) >= 2, "no post-tariff SOC readings"
        post_range = max(post_soc) - min(post_soc)
        assert post_range > 0.05, (
            f"EV SOC must keep moving after the mid-trip rebuild "
            f"(range {post_range:.3f} over {len(post_soc)} steps); a flat "
            "SOC means the rebuilt driver stranded the vehicle (it never "
            "drives again, or never re-plugs to charge)"
        )

        # Charging still occurs: some 24h window post-tariff gains > 2%.
        window = 96  # steps per 24h at 15-min resolution
        best_gain = max(
            post_soc[j] - post_soc[i]
            for i in range(len(post_soc))
            for j in range(i + 1, min(i + window + 1, len(post_soc)))
        )
        assert best_gain > 0.02, (
            f"EV must recharge after the mid-trip rebuild (best 24h-window "
            f"SOC gain {best_gain:.3f}); no gain means the rebuilt driver "
            "failed to take over the trip or never re-plugged the vehicle "
            "on a later arrival"
        )

    def test_set_tariff_mid_trip_does_not_amputate_in_flight_trip(self):
        """Setting a tariff mid-trip must not silently cancel the rest of
        the in-flight trip.

        The actor rebuild must take over the prior driver's decision and
        RNG state so the remaining drive energy is still dispatched. With
        an Immediate strategy a flat tariff changes no charging decision,
        so an identical control dwelling that never sets the tariff must
        follow the *same* SOC trajectory: any divergence after the tariff
        call is the amputated trip, not tariff effects. Both runs share one
        seed, so the schedules are identical and the trajectories are
        comparable step-for-step.
        """
        from hares import EV

        def run(set_tariff_mid_trip: bool):
            tariff = _build_flat_tariff()
            dw = make_dwelling(
                duration_s=3 * 86400, time_res_s=900, seed=42, verbosity=1
            )
            dw.initialize()
            dw.add_ev(EV("EV1", capacity_j=270000000, max_charging_power_w=7680))

            socs = []
            prev = None
            drops = 0
            tariff_pending = set_tariff_mid_trip
            for _ in range(3 * 96):
                if tariff_pending and drops >= 2:
                    dw.set_electric_tariff(tariff)
                    tariff_pending = False
                dw.step()
                tel = dw.telemetry().equipment()
                idx = tel["names"].index("EV1")
                socs.append(tel["soc"][idx])
                soc = socs[-1]
                if prev is not None:
                    drops = drops + 1 if soc < prev - 0.005 else 0
                prev = soc
            assert not tariff_pending, "the tariff run must attach its tariff mid-trip"
            return socs

        control = run(set_tariff_mid_trip=False)
        with_tariff = run(set_tariff_mid_trip=True)
        assert len(control) == len(with_tariff) == 3 * 96, (
            f"both runs must record every step (got {len(control)} vs "
            f"{len(with_tariff)}); the comparison is meaningless otherwise"
        )

        worst = max(abs(a - c) for a, c in zip(with_tariff, control, strict=True))
        assert worst == 0.0, (
            f"mid-trip tariff diverged the EV's SOC trajectory from the "
            f"no-tariff control by {worst:.3f} SOC; an Immediate strategy "
            "ignores prices, so the divergence is the in-flight trip being "
            "silently amputated by the actor rebuild"
        )

    def test_add_ev_removed_then_re_added_gets_exactly_one_living_driver(self):
        """remove_equipment after add_ev leaves the auto-attached driver
        orphaned; re-adding an EV with the same name must end with exactly
        one *living* driver for the new equipment.

        The orphan is only reachable because add_ev now attaches actors.
        Re-registration must evict it (it is auto-registered) and build a
        fresh driver for the new equipment. A driver name alone cannot
        distinguish the orphan from a fresh driver (telemetry is
        name-keyed), so the load-bearing assertion is that the re-added
        EV's SOC actually moves: an orphan surviving eviction keeps its
        stale equipment id, the dedup then suppresses the new EV's seed,
        and the re-added EV is never driven.
        """
        from hares import EV

        dw = make_dwelling(
            duration_s=3 * 86400, time_res_s=900, seed=42, verbosity=1
        )
        dw.initialize()
        dw.add_ev(EV("EV1", capacity_j=270000000, max_charging_power_w=7680))
        dw.remove_equipment("EV1")
        dw.add_ev(EV("EV1", capacity_j=270000000, max_charging_power_w=7680))

        soc_values = []
        for _ in range(2 * 96):  # two days of 15-min steps
            dw.step()
            tel = dw.telemetry().equipment()
            if "EV1" in tel["names"]:
                idx = tel["names"].index("EV1")
                soc_values.append(tel["soc"][idx])

        actors = dw.telemetry().actors()
        drivers = [n for n in actors if n.startswith("EvDriver:")]
        assert drivers == ["EvDriver:EV1"], (
            f"expected exactly one driver for the re-added EV, got {drivers}; "
            f"all actors: {sorted(actors)}"
        )
        assert len(soc_values) > 0, "no SOC readings for the re-added EV"
        soc_range = max(soc_values) - min(soc_values)
        assert soc_range > 0.05, (
            f"re-added EV SOC must move over two days (range {soc_range:.3f}); "
            "a flat SOC means the orphaned driver survived eviction and the "
            "new EV was left undriven"
        )

    def test_add_ev_with_driver_removed_then_re_added_drives_exactly_once(self):
        """Re-adding the same vehicle after remove_equipment must not
        double-drive it.

        Re-registration must leave exactly one driver bound to the new
        equipment. Telemetry is name-keyed and cannot distinguish one driver
        from two, so the observable is energy: the re-added vehicle's charging
        over 3 days must be comparable to a single-add control dwelling.
        Roughly twice the control means two drivers are depleting (and
        recharging) one vehicle, and near zero means the re-added vehicle lost
        its driver.
        """
        from hares import EvArchetypeId, VehicleId

        def charging_kwh(readd: bool) -> float:
            dw = make_dwelling(
                duration_s=3 * 86400, time_res_s=900, seed=42, verbosity=1
            )
            dw.initialize()
            dw.add_ev_with_driver(
                VehicleId.tesla_model_y_lr(),
                EvArchetypeId.daily_commuter_l2(),
                seed=42,
            )
            if readd:
                dw.remove_equipment("Tesla Model Y LR AWD")
                dw.add_ev_with_driver(
                    VehicleId.tesla_model_y_lr(),
                    EvArchetypeId.daily_commuter_l2(),
                    seed=42,
                )
            df = dw.simulate().reports[0].table()
            col = _ev_power_col(df, "Tesla Model Y LR AWD")
            return as_float(df[col].filter(df[col] > 0).sum(), "total charging energy")

        control = charging_kwh(readd=False)
        readded = charging_kwh(readd=True)
        assert control > 10.0, (
            f"control dwelling must charge its vehicle (got {control:.1f} kWh); "
            "the comparison is meaningless otherwise"
        )
        assert readded < 1.5 * control, (
            f"re-added vehicle draws {readded:.1f} kWh vs control {control:.1f} kWh; "
            "a second same-named driver is double-driving it"
        )
        assert readded > 0.5 * control, (
            f"re-added vehicle draws {readded:.1f} kWh vs control {control:.1f} kWh; "
            "the re-added vehicle lost its driver entirely"
        )


class TestManualEvTariffAndRoster:
    """A Manual EV keeps its single-writer contract across tariff updates
    and roster replacement: no built-in driver is attached, and replacing
    the EV toggles the driver with its ``driver_mode``."""

    def test_set_electric_tariff_does_not_resurrect_a_manual_ev_driver(self):
        from hares import EV, EvDriverMode

        tariff = _build_flat_tariff()
        dw = make_dwelling(duration_s=2 * 86400, time_res_s=900, seed=42)
        dw.initialize()
        dw.add_ev(
            EV(
                "EV1",
                capacity_j=270000000,
                max_charging_power_w=7680,
                driver_mode=EvDriverMode.Manual,
            )
        )
        assert not [n for n in dw.telemetry().actors() if n.startswith("EvDriver:")]

        # set_electric_tariff re-runs actor auto-registration: a Manual EV
        # must still register no driver.
        dw.set_electric_tariff(tariff)
        dw.step()
        assert not [n for n in dw.telemetry().actors() if n.startswith("EvDriver:")]
        assert dw.health().rejected_control_signals == 0

    def test_replace_equipment_toggles_between_auto_and_manual(self):
        from hares import EV, EvDriverMode

        dw = make_dwelling(duration_s=2 * 86400, time_res_s=900, seed=42)
        dw.initialize()
        dw.add_ev(
            EV(
                "EV1",
                capacity_j=270000000,
                max_charging_power_w=7680,
                driver_mode=EvDriverMode.Manual,
            )
        )
        assert not [n for n in dw.telemetry().actors() if n.startswith("EvDriver:")]

        # Manual -> Auto attaches the built-in driver.
        dw.replace_equipment(
            "EV1",
            EV(
                "EV1",
                capacity_j=270000000,
                max_charging_power_w=7680,
                driver_mode=EvDriverMode.Auto,
            ),
        )
        dw.step()
        assert [n for n in dw.telemetry().actors() if n.startswith("EvDriver:")] == [
            "EvDriver:EV1"
        ]

        # Auto -> Manual evicts it again.
        dw.replace_equipment(
            "EV1",
            EV(
                "EV1",
                capacity_j=270000000,
                max_charging_power_w=7680,
                driver_mode=EvDriverMode.Manual,
            ),
        )
        dw.step()
        assert not [n for n in dw.telemetry().actors() if n.startswith("EvDriver:")]
        assert dw.health().rejected_control_signals == 0


class TestEvContinuityAndMidRunInitialization:
    def test_replace_ev_l1_to_l2_takes_over_driver_only_with_transfer_state(self):
        from hares import EV, EvDriverMode

        def built() -> Dwelling:
            dw = make_dwelling(
                duration_s=2 * 86400, time_res_s=900, seed=42, verbosity=0, metrics=False
            )
            dw.initialize()
            dw.add_ev(
                EV(
                    "EV1",
                    capacity_j=270_000_000,
                    max_charging_power_w=1800,
                    driver_mode=EvDriverMode.Auto,
                )
            )
            for _ in range(20):
                dw.step()
            return dw

        driver = "EvDriver:EV1"
        preserved = built()
        fresh = built()
        before_preserved = preserved.telemetry().actors()[driver]
        before_fresh = fresh.telemetry().actors()[driver]
        assert before_preserved == before_fresh

        preserved.replace_equipment(
            "EV1",
            EV(
                "EV1",
                capacity_j=270_000_000,
                max_charging_power_w=7200,
                driver_mode=EvDriverMode.Auto,
            ),
            transfer_state=True,
        )
        assert preserved.telemetry().actors()[driver] == before_preserved, (
            "Preserve must carry the evicted EvDriver's phase, SOC belief, and RNG state"
        )

        fresh.replace_equipment(
            "EV1",
            EV(
                "EV1",
                capacity_j=270_000_000,
                max_charging_power_w=7200,
                driver_mode=EvDriverMode.Auto,
            )
        )
        assert fresh.telemetry().actors()[driver] != before_fresh, (
            "Fresh must start a new driver rather than carrying the evicted actor's state"
        )

    def test_add_ev_with_driver_mid_day_suppresses_addition_day_commute(self):
        from hares import EvArchetypeId, VehicleId

        dw = make_dwelling(
            duration_s=2 * 86400, time_res_s=900, seed=42, verbosity=0, metrics=False
        )
        dw.initialize()
        for _ in range(31):
            dw.step()
        dw.add_ev_with_driver(
            VehicleId.tesla_model_y_lr(),
            EvArchetypeId.daily_commuter_l1(),
            seed=42,
        )

        addition_day_phase = []
        for _ in range(65):
            dw.step()
            addition_day_phase.append(
                dw.telemetry().actors()["EvDriver:Tesla Model Y LR AWD"]["phase"]
            )
        assert all(phase not in (1.0, 2.0) for phase in addition_day_phase), (
            "an explicitly supplied fresh driver must not roll an addition-day commute, "
            f"phases {addition_day_phase}"
        )

        next_day_phase = []
        for _ in range(96):
            dw.step()
            next_day_phase.append(
                dw.telemetry().actors()["EvDriver:Tesla Model Y LR AWD"]["phase"]
            )
        assert any(phase in (1.0, 2.0) for phase in next_day_phase), (
            "the explicitly supplied driver must still schedule future-day commutes, "
            f"phases {next_day_phase}"
        )

    def test_registry_driver_added_mid_day_suppresses_addition_day_commute(self):
        from hares import EV, EvDriverMode

        dw = make_dwelling(
            duration_s=2 * 86400, time_res_s=900, seed=42, verbosity=0, metrics=False
        )
        dw.initialize()
        for _ in range(31):
            dw.step()
        dw.add_ev(
            EV(
                "EV1",
                capacity_j=270_000_000,
                max_charging_power_w=7680,
                initial_soc=0.4,
                battery_temp_c=20.0,
                heater_power_w=0.0,
                driver_mode=EvDriverMode.Manual,
            )
        )
        dw.add_actor_by_name(
            "EvDriver", "RegistryDriver", {"target": "EV1", "seed": 42}
        )

        addition_day_phase = []
        for _ in range(65):
            dw.step()
            addition_day_phase.append(dw.telemetry().actors()["RegistryDriver"]["phase"])
        assert all(phase not in (1.0, 2.0) for phase in addition_day_phase), (
            "a registry-built fresh driver must not roll an addition-day commute, "
            f"phases {addition_day_phase}"
        )

        next_day_phase = []
        for _ in range(96):
            dw.step()
            next_day_phase.append(dw.telemetry().actors()["RegistryDriver"]["phase"])
        assert any(phase in (1.0, 2.0) for phase in next_day_phase), (
            "the registry-built driver must still schedule future-day commutes, "
            f"phases {next_day_phase}"
        )

    def test_add_ev_mid_day_seeds_configured_soc_without_a_phantom_commute(self):
        from hares import EV

        dw = make_dwelling(
            duration_s=2 * 86400,
            time_res_s=900,
            seed=42,
            verbosity=0,
            metrics=False,
        )
        dw.initialize()
        for _ in range(48):  # noon of the first day
            dw.step()
        dw.add_ev(
            EV(
                "EV1",
                capacity_j=270_000_000,
                max_charging_power_w=7680,
                initial_soc=0.1,
                battery_temp_c=20.0,
                heater_power_w=0.0,
            )
        )
        added = next(eq for eq in dw.equipment() if eq.name == "EV1").telemetry()
        assert added["soc"] == pytest.approx(
            0.1, abs=1e-9
        ), "a mid-day added EV must seed its actual configured SOC"

        addition_day_soc: list[float] = []
        addition_day_phase: list[float] = []
        dw.step()
        tel = dw.telemetry().equipment()
        addition_day_soc.append(tel["soc"][tel["names"].index("EV1")])
        addition_day_phase.append(dw.telemetry().actors()["EvDriver:EV1"]["phase"])
        assert dw.telemetry().actors()["EvDriver:EV1"]["range_anxiety_active"] == 1.0, (
            "the driver must adopt the EV's low configured SOC instead of its constructor's "
            "full-charge default"
        )
        for _ in range(47):  # rest of the addition day
            dw.step()
            tel = dw.telemetry().equipment()
            addition_day_soc.append(tel["soc"][tel["names"].index("EV1")])
            addition_day_phase.append(
                dw.telemetry().actors()["EvDriver:EV1"]["phase"]
            )
        assert min(addition_day_soc) >= 0.1 - 1e-6, (
            "no phantom same-day departure may drive the newly added EV down, got "
            f"{min(addition_day_soc)}"
        )
        assert all(phase not in (1.0, 2.0) for phase in addition_day_phase), (
            "the newly added EV must stay home on its addition day, never Driving/Away; "
            f"phases {addition_day_phase}"
        )

        next_day_phase = []
        for _ in range(96):
            dw.step()
            next_day_phase.append(dw.telemetry().actors()["EvDriver:EV1"]["phase"])
        assert any(phase in (1.0, 2.0) for phase in next_day_phase), (
            "the next day's commute still runs, phases "
            f"{next_day_phase}"
        )
