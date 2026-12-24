"""Tests for the EV vehicle catalog."""

import inspect

import pytest
from conftest import make_dwelling

import hares
from hares import EV, ChargingLevel, EvArchetypeId, EvDriverMode, VehicleId

VEHICLE_IDS = EV.vehicle_catalog()

# The 13 catalog shorthands, paired with their names for test ids. Storing the
# callables keeps the shorthand set type-checked rather than reached through
# stringly-typed attribute lookup.
CATALOG_SHORTHANDS = [
    ("tesla_model_y_lr", EV.tesla_model_y_lr),
    ("tesla_model_y_sr", EV.tesla_model_y_sr),
    ("tesla_model_3_lr", EV.tesla_model_3_lr),
    ("chevy_bolt_ev", EV.chevy_bolt_ev),
    ("chevy_bolt_euv", EV.chevy_bolt_euv),
    ("ford_mache_sr", EV.ford_mache_sr),
    ("ford_mache_er", EV.ford_mache_er),
    ("ford_lightning_er", EV.ford_lightning_er),
    ("hyundai_ioniq5_lr", EV.hyundai_ioniq5_lr),
    ("nissan_leaf30", EV.nissan_leaf30),
    ("jeep_4xe", EV.jeep_4xe),
    ("toyota_rav4_prime", EV.toyota_rav4_prime),
    ("chevy_volt_gen1", EV.chevy_volt_gen1),
]


def _construct(mode: EvDriverMode | None) -> EV:
    return EV("DriverMode EV", capacity_j=216000000, driver_mode=mode)


def _from_vehicle(mode: EvDriverMode | None) -> EV:
    return EV.from_vehicle(VehicleId.tesla_model_y_lr(), driver_mode=mode)


def _from_vehicle_with_archetype(mode: EvDriverMode | None) -> EV:
    return EV.from_vehicle_with_archetype(
        VehicleId.tesla_model_y_lr(),
        EvArchetypeId.daily_commuter_l2(),
        driver_mode=mode,
    )


def _by_vehicle_id(mode: EvDriverMode | None) -> EV:
    return EV.by_vehicle_id("tesla_model_y_lr", driver_mode=mode)


# Every public EV construction path, so `driver_mode` acceptance and
# preservation is proven across the constructor, the three catalog lookups and
# all 13 shorthands rather than a representative sample.
DRIVER_MODE_FACTORIES = [
    pytest.param(_construct, id="constructor"),
    pytest.param(_from_vehicle, id="from-vehicle"),
    pytest.param(_from_vehicle_with_archetype, id="from-vehicle-with-archetype"),
    pytest.param(_by_vehicle_id, id="by-vehicle-id"),
    *[
        pytest.param(
            lambda mode, factory=factory: factory(driver_mode=mode),
            id=f"shorthand-{name}",
        )
        for name, factory in CATALOG_SHORTHANDS
    ],
]

# The same complete construction surface for strict optional bus-ID handling.
# Valid integer forwarding is pinned in test_py_public_api.py.
ELECTRICAL_BUS_FACTORIES = [
    pytest.param(
        lambda bus_id: EV("Bus EV", electrical_bus_id=bus_id),
        id="constructor",
    ),
    pytest.param(
        lambda bus_id: EV.from_vehicle(
            VehicleId.tesla_model_y_lr(), electrical_bus_id=bus_id
        ),
        id="from-vehicle",
    ),
    pytest.param(
        lambda bus_id: EV.from_vehicle_with_archetype(
            VehicleId.tesla_model_y_lr(),
            EvArchetypeId.daily_commuter_l2(),
            electrical_bus_id=bus_id,
        ),
        id="from-vehicle-with-archetype",
    ),
    pytest.param(
        lambda bus_id: EV.by_vehicle_id(
            "tesla_model_y_lr", electrical_bus_id=bus_id
        ),
        id="by-vehicle-id",
    ),
    *[
        pytest.param(
            lambda bus_id, factory=factory: factory(electrical_bus_id=bus_id),
            id=f"shorthand-{name}",
        )
        for name, factory in CATALOG_SHORTHANDS
    ],
]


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
        shorthands = [factory for _, factory in CATALOG_SHORTHANDS]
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

    @pytest.mark.parametrize("factory", ELECTRICAL_BUS_FACTORIES)
    def test_electrical_bus_id_rejects_bool_and_preserves_none(self, factory):
        for flag in (True, False):
            with pytest.raises(
                TypeError, match="electrical_bus_id must be an integer, not bool"
            ):
                factory(flag)

        assert factory(None).electrical_bus_id is None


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


class TestEvDriverMode:
    """The `EvDriverMode` enum's public contract."""

    def test_is_exported_from_the_package(self):
        assert hares.EvDriverMode is EvDriverMode
        assert "EvDriverMode" in hares.__all__

    def test_static_constructors_match_the_variants(self):
        assert EvDriverMode.auto() == EvDriverMode.Auto
        assert EvDriverMode.manual() == EvDriverMode.Manual

    @pytest.mark.parametrize(
        ("name", "expected"),
        [
            ("auto", EvDriverMode.Auto),
            ("AUTO", EvDriverMode.Auto),
            ("Auto", EvDriverMode.Auto),
            ("manual", EvDriverMode.Manual),
            ("MANUAL", EvDriverMode.Manual),
            ("Manual", EvDriverMode.Manual),
        ],
    )
    def test_from_str_parses_case_insensitively(self, name, expected):
        assert EvDriverMode.from_str(name) == expected

    @pytest.mark.parametrize("name", ["automatic", "on", "manual_driver", ""])
    def test_from_str_rejects_unknown_names(self, name):
        with pytest.raises(ValueError):
            EvDriverMode.from_str(name)

    def test_repr_and_str_name_the_variant(self):
        assert repr(EvDriverMode.Auto) == "EvDriverMode.Auto"
        assert repr(EvDriverMode.Manual) == "EvDriverMode.Manual"
        assert str(EvDriverMode.Auto) == "Auto"
        assert str(EvDriverMode.Manual) == "Manual"

    def test_equality_and_hashing_are_variant_based(self):
        assert EvDriverMode.Auto == EvDriverMode.auto()
        assert EvDriverMode.Manual == EvDriverMode.manual()
        assert EvDriverMode.Auto != EvDriverMode.Manual
        assert hash(EvDriverMode.Manual) == hash(EvDriverMode.manual())
        assert len({EvDriverMode.Auto, EvDriverMode.auto()}) == 1
        assert len({EvDriverMode.Auto, EvDriverMode.Manual}) == 2


class TestEvDriverModeFactories:
    """Every `EV` construction path accepts and preserves `driver_mode`."""

    def test_driver_mode_is_keyword_only_and_defaults_to_none_on_every_constructor(self):
        factories = [
            EV,
            EV.from_vehicle,
            EV.from_vehicle_with_archetype,
            EV.by_vehicle_id,
            *(factory for _, factory in CATALOG_SHORTHANDS),
        ]
        for factory in factories:
            parameter = inspect.signature(factory).parameters["driver_mode"]
            assert parameter.kind is inspect.Parameter.KEYWORD_ONLY
            assert parameter.default is None

    @pytest.mark.parametrize("factory", DRIVER_MODE_FACTORIES)
    def test_preserves_explicit_none(self, factory):
        assert factory(None).driver_mode is None

    @pytest.mark.parametrize("factory", DRIVER_MODE_FACTORIES)
    def test_preserves_manual(self, factory):
        assert factory(EvDriverMode.Manual).driver_mode == EvDriverMode.Manual

    @pytest.mark.parametrize("factory", DRIVER_MODE_FACTORIES)
    def test_preserves_auto(self, factory):
        assert factory(EvDriverMode.Auto).driver_mode == EvDriverMode.Auto

    def test_driver_mode_is_read_only(self):
        ev = _construct(EvDriverMode.Manual)
        with pytest.raises(AttributeError):
            ev.driver_mode = EvDriverMode.Auto  # pyright: ignore[reportAttributeAccessIssue]  # verify read-only runtime contract


class TestEvDriverModeRegistration:
    """`driver_mode` reaches the dwelling and gates the built-in driver."""

    def test_manual_ev_registers_no_built_in_driver(self):
        dw = make_dwelling(duration_s=300, time_res_s=60)
        ev = EV(
            "EV1",
            capacity_j=216000000,
            max_charging_power_w=7200,
            initial_soc=0.3,
            driver_mode=EvDriverMode.Manual,
        )
        dw.add_ev(ev)
        dw.step()
        assert f"EvDriver:{ev.name}" not in dw.telemetry().actors()

    @pytest.mark.parametrize(
        "driver_mode_kwargs",
        [{}, {"driver_mode": EvDriverMode.Auto}],
        ids=["omitted", "explicit-auto"],
    )
    def test_auto_ev_registers_the_built_in_driver(self, driver_mode_kwargs):
        dw = make_dwelling(duration_s=300, time_res_s=60)
        ev = EV(
            "EV1",
            capacity_j=216000000,
            max_charging_power_w=7200,
            initial_soc=0.3,
            **driver_mode_kwargs,
        )
        dw.add_ev(ev)
        dw.step()
        assert f"EvDriver:{ev.name}" in dw.telemetry().actors()
