"""Tests for the EV vehicle catalog."""

import pytest
from conftest import make_dwelling

from hares import EV, ChargingLevel, EvArchetypeId, VehicleId

VEHICLE_IDS = EV.vehicle_catalog()


class TestVehicleId:
    def test_catalog_has_13_vehicles(self):
        assert len(VEHICLE_IDS) == 13

    def test_from_str_round_trips(self):
        for vid in VEHICLE_IDS:
            assert VehicleId.from_str(str(vid)) == vid

    def test_from_str_case_insensitive(self):
        assert VehicleId.from_str("tesla_model_y_lr") == VehicleId.tesla_model_y_lr()
        assert VehicleId.from_str("TESLA_MODEL_Y_LR") == VehicleId.tesla_model_y_lr()

    def test_repr(self):
        assert "TeslaModelYLr" in repr(VehicleId.tesla_model_y_lr())


class TestEvCatalogFactories:
    @pytest.mark.parametrize("vehicle_id", VEHICLE_IDS)
    def test_from_vehicle_creates_valid_ev(self, vehicle_id):
        ev = EV.from_vehicle(vehicle_id)
        assert ev.capacity_j is not None and ev.capacity_j > 0
        assert ev.max_charging_power_w is not None and ev.max_charging_power_w > 0

    def test_tesla_model_y_lr_specs(self):
        ev = EV.tesla_model_y_lr()
        assert ev.capacity_j == 277200000
        assert ev.max_charging_power_w == 11500

    def test_by_vehicle_id_string_lookup(self):
        ev = EV.by_vehicle_id("tesla_model_y_lr")
        assert ev.capacity_j == 277200000

    def test_by_vehicle_id_invalid_raises(self):
        with pytest.raises(ValueError):
            EV.by_vehicle_id("nonexistent_vehicle")

    def test_all_shorthands(self):
        shorthands = [
            EV.tesla_model_y_lr,
            EV.tesla_model_y_sr,
            EV.tesla_model_3_lr,
            EV.chevy_bolt_ev,
            EV.chevy_bolt_euv,
            EV.ford_mache_sr,
            EV.ford_mache_er,
            EV.ford_lightning_er,
            EV.hyundai_ioniq5_lr,
            EV.nissan_leaf30,
            EV.jeep_4xe,
            EV.toyota_rav4_prime,
            EV.chevy_volt_gen1,
        ]
        assert len(shorthands) == 13
        for factory in shorthands:
            ev = factory()
            assert ev.capacity_j is not None and ev.capacity_j > 0
            assert ev.charging_level == ChargingLevel.L2

    def test_from_vehicle_exposes_l2_charging_level(self):
        ev = EV.from_vehicle(VehicleId.tesla_model_y_lr())
        assert ev.charging_level == ChargingLevel.L2

    def test_custom_ev_still_works(self):
        ev = EV("Custom", capacity_j=720000000)
        assert ev.name == "Custom"
        assert ev.capacity_j == 720000000


class TestEvCatalogPhysicsPreservation:
    """Catalog vehicle factories preserve catalog fuel economy and cell
    chemistry through Dwelling.add_ev and Dwelling.add_ev_with_driver."""

    @pytest.mark.parametrize(
        ("factory", "expected_kwh_per_mi", "expected_chemistry"),
        [
            (EV.jeep_4xe, 0.680, "NMC"),
            (lambda: EV.from_vehicle(VehicleId.tesla_model_y_lr()), 0.280, "NCA"),
            (lambda: EV.by_vehicle_id("ford_mache_sr"), 0.330, "LFP"),
            (
                lambda: EV.from_vehicle_with_archetype(
                    VehicleId.tesla_model_y_sr(),
                    EvArchetypeId.daily_commuter_l2(),
                ),
                0.274,
                "LFP",
            ),
        ],
        ids=[
            "jeep-4xe-shorthand",
            "model-y-lr-from-vehicle",
            "mache-sr-by-id",
            "model-y-sr-archetype",
        ],
    )
    def test_add_ev_preserves_catalog_fuel_economy_and_chemistry(
        self, factory, expected_kwh_per_mi, expected_chemistry
    ):
        dw = make_dwelling(duration_s=60, time_res_s=60)
        ev = factory()
        dw.add_ev(ev)
        result = dw.simulate()

        ev_eq = next(eq for eq in dw.equipment() if eq.name == ev.name)
        assert ev_eq.telemetry()["fuel_economy_kwh_per_mi"] == pytest.approx(
            expected_kwh_per_mi, rel=1e-6
        )

        prov = next(p for p in result.provenance.equipment if p.name == ev.name)
        assert prov.ocv_source is not None and expected_chemistry in prov.ocv_source

    def test_add_ev_with_driver_preserves_catalog_fuel_economy_and_chemistry(self):
        dw = make_dwelling(duration_s=60, time_res_s=60)
        dw.add_ev_with_driver(
            VehicleId.ford_mache_sr(),
            EvArchetypeId.daily_commuter_l2(),
            seed=1,
        )
        result = dw.simulate()

        ev_name = EV.ford_mache_sr().name
        ev_eq = next(eq for eq in dw.equipment() if eq.name == ev_name)
        assert ev_eq.telemetry()["fuel_economy_kwh_per_mi"] == pytest.approx(0.330, rel=1e-6)

        prov = next(p for p in result.provenance.equipment if p.name == ev_name)
        assert prov.ocv_source is not None and "LFP" in prov.ocv_source
