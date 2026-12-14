"""The equipment override channel reaches the typed configs equipment
initialises from, through the Python surface.

A dwelling-level override of a typed field must change the equipment's
behaviour, an unknown field must raise naming the equipment and field, and
a value the typed schema rejects must raise at the build. The heat pump's
backup-fuel override must flip the FUEL capability declaration with the
flow: the declaration and the flow read the same merged config generation.
"""

from __future__ import annotations

from datetime import timedelta

import pytest
from conftest import HARES_DEFAULTS, ROOT, WEATHER

from hares import (
    ASHPHeater,
    Dwelling,
    DwellingBlueprint,
    ElectricResistanceWH,
    GasWaterHeater,
    GridServiceConfig,
    SimulationConfig,
    TanklessWaterHeater,
)
from hares._hares import HaresEquipmentError

SAMPLES = ROOT / "vendors/OCHRE/test/OS-HPXML Sample Files"
BASE_PV_SAMPLE = str(ROOT / "tests/fixtures/hpxml/ochre_samples/base-pv.xml")
# A single shared PV array: one instance keeps the bare class name, so the
# numbered "PV #1" is an unknown override key here.
SINGLE_PV_SAMPLE = str(SAMPLES / "base-bldgtype-multifamily-shared-pv.xml")
GAS_BACKUP_SAMPLE = str(
    SAMPLES
    / "base-hvac-autosize-dual-fuel-air-to-air-heat-pump-1-speed-"
    "sizing-methodology-acca.xml"
)
ELECTRIC_BACKUP_SAMPLE = str(SAMPLES / "base-hvac-air-to-air-heat-pump-1-speed.xml")

START = "2023-01-15T10:00:00-07:00"


def make_sample_dwelling(hpxml: str, start: str = START, **kw):
    dw = Dwelling.from_hpxml(
        hpxml,
        None,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=1,
        config=SimulationConfig(
            start_time=start,
            duration=timedelta(hours=24),
            time_res=900,
        ),
        **kw,
    )
    dw.initialize()
    return dw


def step_a_day(dw) -> None:
    steps = 24 * 3600 // 900
    for _ in range(steps):
        dw.step()


class TestHeatPumpBackupFuelOverride:
    def test_flip_to_electric_steps_a_day_with_the_contract(self):
        dw = make_sample_dwelling(
            GAS_BACKUP_SAMPLE,
            overrides={"ASHP Heater": {"backup_fuel": "Electric"}},
        )
        step_a_day(dw)

    def test_flip_to_gas_steps_a_day_with_the_contract(self):
        dw = make_sample_dwelling(
            ELECTRIC_BACKUP_SAMPLE,
            overrides={"ASHP Heater": {"backup_fuel": "Gas"}},
        )
        step_a_day(dw)

    def test_unknown_override_field_raises(self):
        with pytest.raises(HaresEquipmentError, match="backup_fuell"):
            make_sample_dwelling(
                ELECTRIC_BACKUP_SAMPLE,
                overrides={"ASHP Heater": {"backup_fuell": 1.0}},
            )


class TestPvOpticsOverrides:
    """The typed override channel reaches the PV optics, part-load inverter,
    export cap and bifacial model on the assembled dwelling."""

    HPXML = BASE_PV_SAMPLE

    def test_active_optics_override_drives_every_assembled_array(self):
        dw = make_sample_dwelling(
            self.HPXML,
            start="2023-06-01T12:00:00-07:00",
            overrides={
                "PV": {
                    "iam": {"model": "martin_ruiz"},
                    "bifacial": {
                        "model": "opposite_surface",
                        "bifaciality_factor": 0.8,
                    },
                    "inverter_efficiency": None,
                    "inverter_model": {
                        "model": "sandia",
                        "p_dc0_w": 4200.0,
                        "p_s0_w": 50.0,
                        "c0_per_w": -2e-6,
                    },
                    "inverter_capacity_w": 4000.0,
                    "export_limit_w": 1000.0,
                }
            },
        )
        for _ in range(4):
            dw.step()

        arrays = [
            eq for eq in dw.equipment() if eq.descriptor.name.startswith("PV")
        ]
        assert arrays, "the sample dwelling carries its PV arrays"
        for array in arrays:
            telemetry = array.telemetry()
            # The device export cap binds through real assembly.
            assert telemetry["ac_power_kw"] == pytest.approx(1000.0)
            assert 0.0 < telemetry["iam_factor"] < 1.0
            assert telemetry["rear_irradiance_w_m2"] > 0.0
            assert 0.0 < telemetry["inverter_efficiency"] <= 1.0


class TestKnownFieldOverrides:
    def test_unknown_pv_override_field_raises(self):
        with pytest.raises(HaresEquipmentError, match="totally_unknown"):
            make_sample_dwelling(
                BASE_PV_SAMPLE,
                overrides={"PV": {"totally_unknown": 1.0}},
            )

    def test_pv_class_and_instance_overrides_layer_on_named_arrays(self):
        """The class layer lands on every array and the ``PV #2`` instance
        layer replaces the capacity and export cap of that array alone: the
        read-back nameplates and the midday outputs differ per instance.
        The sample's two arrays carry 4,000 W and 1,500 W nameplates."""
        dw = make_sample_dwelling(
            BASE_PV_SAMPLE,
            start="2023-06-01T12:00:00-07:00",
            overrides={
                "PV": {"capacity_w": 6000.0, "export_limit_w": 2000.0},
                "PV #2": {"capacity_w": 4000.0, "export_limit_w": 500.0},
            },
        )
        assert "PV #1" in dw.equipment_names()
        assert "PV #2" in dw.equipment_names()

        nameplates = {
            e["name"]: next(
                p["value"] for p in e["parameters"] if p["name"] == "nameplate_w"
            )
            for e in dw.resolved_model()["equipment"]
            if e["name"].startswith("PV")
        }
        # The class capacity reaches the first array; the instance layer
        # replaces it on the second.
        assert nameplates == {"PV #1": 6000.0, "PV #2": 4000.0}

        for _ in range(4):
            dw.step()
        outputs = {
            eq.descriptor.name: eq.telemetry()["ac_power_kw"]
            for eq in dw.equipment()
            if eq.descriptor.name.startswith("PV")
        }
        # Midday generation exceeds each array's export cap, so each steps
        # at its own layer's cap.
        assert outputs == {"PV #1": 2000.0, "PV #2": 500.0}

    def test_raw_instance_override_layers_on_named_scheduled_loads(self):
        dw = make_sample_dwelling(
            str(ROOT / "tests/fixtures/hpxml/ochre_samples/base-misc-loads-large-uncommon.xml"),
            overrides={
                "Refrigerator": {"usage_multiplier": 2.0},
                "Refrigerator #2": {"usage_multiplier": 3.0},
            },
        )

        multipliers = {
            equipment["name"]: next(
                parameter["value"]
                for parameter in equipment["parameters"]
                if parameter["name"] == "usage_multiplier"
            )
            for equipment in dw.resolved_model()["equipment"]
            if equipment["name"].startswith("Refrigerator #")
        }
        assert multipliers == {
            "Refrigerator #1": 2.0,
            "Refrigerator #2": 3.0,
            "Refrigerator #3": 2.0,
        }

    @pytest.mark.parametrize(
        ("hpxml", "key"),
        [
            (BASE_PV_SAMPLE, "PV #3"),
            (SINGLE_PV_SAMPLE, "PV #1"),
        ],
        ids=["two-pv-home-unknown-ordinal", "single-pv-home-numbered-key"],
    )
    def test_unknown_instance_override_raises_hares_equipment_error(
        self, hpxml, key
    ):
        with pytest.raises(HaresEquipmentError, match=f"unknown equipment override key '{key}'"):
            make_sample_dwelling(hpxml, overrides={key: {"capacity_w": 1.0}})

    def test_pv_capacity_override_changes_generation(self):
        baseline = make_sample_dwelling(BASE_PV_SAMPLE)
        baseline.step()
        enlarged = make_sample_dwelling(
            BASE_PV_SAMPLE,
            overrides={"PV": {"capacity_w": 9000}},
        )
        enlarged.step()

        def pv_generation_magnitude_kw(dw) -> float:
            gens = [
                eq.core_output.electric_w
                for eq in dw.equipment()
                if eq.descriptor.name.startswith("PV")
            ]
            assert gens, "the dwelling must contain the PV arrays"
            return sum(abs(g or 0.0) for g in gens)

        assert (
            pv_generation_magnitude_kw(enlarged) > pv_generation_magnitude_kw(baseline)
        ), (
            "a PV capacity override of 9 kW must generate more than the 5 kW baseline"
        )

    def test_water_heater_setpoint_override_builds_and_applies(self):
        dw = make_sample_dwelling(
            str(ROOT / "tests/fixtures/hpxml/ochre_samples/base.xml"),
            overrides={"Electric Resistance Water Heater": {"setpoint_c": 60.0}},
        )
        step_a_day(dw)


class TestResistanceWHBranchCircuit:
    """The resistance water heater's branch circuit travels from the Python
    constructor through the autosize rebuild and fails closed against the
    dwelling's resolved service, and its overload warning surfaces through
    ``Dwelling.take_warnings()``."""

    BASE_SAMPLE = str(ROOT / "tests/fixtures/hpxml/ochre_samples/base.xml")

    def make_blueprint(self):
        return DwellingBlueprint.from_hpxml(
            self.BASE_SAMPLE,
            None,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=1,
            config=SimulationConfig(
                start_time=START,
                duration=timedelta(hours=24),
                time_res=900,
            ),
        )

    def test_branch_circuit_round_trips_through_the_constructor(self):
        wh = ElectricResistanceWH(
            name="wh",
            autosize=False,
            tank_volume_m3=0.2,
            heating_capacity_w=4500.0,
            zone_id=1,
            branch_circuit={
                "breaker_a": 30,
                "voltage_v": 240.0,
                "phase_count": 1,
                "continuous_derate": 0.8,
            },
        )
        assert wh.branch_circuit == {
            "breaker_a": 30,
            "voltage_v": 240.0,
            "phase_count": 1,
            "continuous_derate": 0.8,
        }
        assert (
            ElectricResistanceWH(
                name="wh",
                autosize=False,
                tank_volume_m3=0.2,
                heating_capacity_w=4500.0,
                zone_id=1,
            ).branch_circuit
            is None
        )

    @pytest.mark.parametrize(
        ("branch_circuit", "match"),
        [
            ({"breaker_a": 30, "nope": 1.0}, "nope"),
            ({"voltage_v": 240.0}, "breaker_a"),
            ({"breaker_a": "thirty"}, "invalid type"),
            ({"breaker_a": 0}, "breaker_a"),
            ({"breaker_a": 30, "phase_count": 2}, "phase_count"),
        ],
        ids=["unknown-key", "missing-breaker", "wrong-type", "zero-breaker", "bad-phase"],
    )
    def test_invalid_branch_circuit_raises_at_construction(self, branch_circuit, match):
        with pytest.raises(ValueError, match=match):
            ElectricResistanceWH(
                name="wh",
                autosize=False,
                tank_volume_m3=0.2,
                heating_capacity_w=4500.0,
                zone_id=1,
                branch_circuit=branch_circuit,
            )

    def test_autosized_branch_circuit_survives_the_rebuild_and_fails_closed(self):
        # The out-of-tolerance voltage is only reachable if the branch circuit
        # travels from ``spec.parameters`` through the autosize rebuild into
        # the typed config the equipment initializes from.
        bp = self.make_blueprint()
        bp.remove_equipment("Electric Resistance Water Heater")
        bp.add_equipment(
            ElectricResistanceWH(
                name="Electric Resistance Water Heater",
                autosize=True,
                zone_id=1,
                avg_water_draw_l_per_day=200.0,
                branch_circuit={"breaker_a": 30, "voltage_v": 600.0},
            )
        )
        with pytest.raises(HaresEquipmentError, match="voltage_v"):
            dw = bp.build()
            dw.initialize()

    def test_non_autosized_branch_circuit_reaches_the_typed_config(self):
        # The non-autosized constructor supplies a typed config directly rather
        # than rebuilding it from parameters. Its branch circuit must reach that
        # payload too, where init checks it against the service.
        bp = self.make_blueprint()
        bp.remove_equipment("Electric Resistance Water Heater")
        bp.add_equipment(
            ElectricResistanceWH(
                name="Electric Resistance Water Heater",
                autosize=False,
                tank_volume_m3=0.2,
                heating_capacity_w=4500.0,
                zone_id=1,
                avg_water_draw_l_per_day=200.0,
                branch_circuit={"breaker_a": 30, "voltage_v": 600.0},
            )
        )
        with pytest.raises(HaresEquipmentError, match="voltage_v"):
            dw = bp.build()
            dw.initialize()

    def test_branch_overload_warning_surfaces_through_take_warnings(self):
        # 2 x 1,100 W = 2,200 W exceeds a 10 A / 240 V branch at the
        # default NEC 80% derate (1,920 W), but not at 100% (2,400 W).
        dw = make_sample_dwelling(
            self.BASE_SAMPLE,
            overrides={
                "Electric Resistance Water Heater": {
                    "element_priority_mode": "Simultaneous",
                    "heating_capacity_w": 1100.0,
                    "branch_circuit": {"breaker_a": 10},
                }
            },
        )
        warnings = dw.take_warnings()
        assert any(
            "branch-circuit" in warning and "1920" in warning for warning in warnings
        ), warnings
        # The warning is drained once: a second read is empty.
        assert dw.take_warnings() == []

    def test_absent_branch_circuit_on_iec_service_warns_unverified(self):
        dw = Dwelling.from_hpxml(
            self.BASE_SAMPLE,
            None,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=1,
            config=SimulationConfig(
                start_time=START,
                duration=timedelta(hours=24),
                time_res=900,
                grid=GridServiceConfig(service="iec_single_phase_230v"),
            ),
            overrides={
                "Electric Resistance Water Heater": {
                    "element_priority_mode": "Simultaneous",
                    "heating_capacity_w": 4500.0,
                }
            },
        )
        dw.initialize()
        warnings = dw.take_warnings()
        assert any("unverified" in warning for warning in warnings), warnings

    def test_branch_circuit_type_is_public(self):
        import hares

        assert "BranchCircuit" in hares.__all__
        assert hares.BranchCircuit is not None


class TestTypedSpecBuilderConstructions:
    """The typed Python builders' specs must land their own parameter bag
    on the typed payload: the bag keeps the human fuel spelling ("natural
    gas") while the typed payload carries the canonical serde form ("Gas"),
    and the landing normalizes the one into the other instead of rejecting
    the construction."""

    BASE_SAMPLE = str(ROOT / "tests/fixtures/hpxml/ochre_samples/base.xml")

    def make_blueprint(self, hpxml: str, overrides=None):
        bp = DwellingBlueprint.from_hpxml(
            hpxml,
            None,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=1,
            config=SimulationConfig(
                start_time=START,
                duration=timedelta(hours=24),
                time_res=900,
            ),
            overrides=overrides,
        )
        return bp

    def build_and_step(self, hpxml: str, equipment, replace: str | None = None) -> None:
        bp = self.make_blueprint(hpxml)
        if replace is not None:
            bp.remove_equipment(replace)
        bp.add_equipment(equipment)
        dw = bp.build()
        dw.initialize()
        dw.step()

    def test_gas_water_heater_typed_construction_builds(self):
        self.build_and_step(
            self.BASE_SAMPLE,
            GasWaterHeater(
                name="Gas Water Heater",
                autosize=False,
                tank_volume_m3=0.3,
                # Required at init (no efficiency default may stand in for
                # the burner).
                uniform_energy_factor=0.9,
                heating_capacity_w=4000.0,
                avg_water_draw_l_per_day=200.0,
                zone_id=1,
            ),
        )

    def test_tankless_water_heater_typed_construction_builds(self):
        self.build_and_step(
            self.BASE_SAMPLE,
            TanklessWaterHeater(
                name="Tankless Water Heater",
                autosize=False,
                heating_capacity_w=4000.0,
                avg_water_draw_l_per_day=200.0,
                zone_id=1,
            ),
        )

    @pytest.mark.parametrize("autosize", [False, True], ids=["typed", "autosized"])
    def test_tankless_fixture_delivery_override_reaches_typed_construction(
        self, autosize
    ):
        name = "Tankless Water Heater"

        def build(overrides):
            bp = self.make_blueprint(self.BASE_SAMPLE, overrides=overrides)
            bp.add_equipment(
                TanklessWaterHeater(
                    name=name,
                    autosize=autosize,
                    heating_capacity_w=30_000.0,
                    setpoint_c=50.0,
                    avg_water_draw_l_per_day=200.0,
                    zone_id=1,
                )
            )
            dw = bp.build()
            dw.initialize()
            return dw

        tempered = build(None)
        untempered = build({name: {"fixture_delivery_temp_c": 50.0}})
        for _ in range(96):
            tempered.step()
            untempered.step()
            tempered_w = next(
                eq.telemetry()["thermal_output_w"]
                for eq in tempered.equipment()
                if eq.descriptor.name == name
            )
            untempered_w = next(
                eq.telemetry()["thermal_output_w"]
                for eq in untempered.equipment()
                if eq.descriptor.name == name
            )
            if tempered_w > 0.0:
                break
        else:
            pytest.fail("the typed tankless unit must fire during the test day")

        assert untempered_w > tempered_w, (
            "the direct Python constructor's fixture target override must change "
            f"thermal output: tempered {tempered_w} W, untempered {untempered_w} W"
        )

    @pytest.mark.parametrize("spelling", ["gas", "Natural Gas", "electric"])
    def test_ashp_backup_fuel_spellings_build(self, spelling):
        self.build_and_step(
            ELECTRIC_BACKUP_SAMPLE,
            ASHPHeater(
                name="ASHP Heater",
                autosize=False,
                capacity_w=10000.0,
                backup_fuel=spelling,
                backup_capacity_w=3000.0,
                zone_id=1,
            ),
            replace="ASHP Heater",
        )

    def test_invalid_backup_fuel_spelling_raises_naming_field_and_value(self):
        with pytest.raises(ValueError, match=r"backup_fuel.*banana"):
            ASHPHeater(
                name="ASHP Heater",
                autosize=False,
                capacity_w=10000.0,
                backup_fuel="banana",
            )


class TestTanklessWaterHeaterOverrides:
    """The override channel reaches the tankless water heater's tempered
    fixture delivery and standby parasitic through the compiled extension:
    the untempered delivery burns measurably more fuel than the default
    40.6 C delivery, the parasitic override lands on the assembled unit, and
    a negative delivery temperature fails closed at init."""

    SAMPLE = str(SAMPLES / "base-dhw-tankless-gas.xml")
    NAME = "Gas Tankless Water Heater"
    # The sample's 125 F setpoint.
    SETPOINT_C = 51.666666666666664
    # OCHRE's bedroom-indexed standby parasitic for the sample's three
    # bedrooms: 5.0 + 60.0 * 0.0397.
    OCHRE_STANDBY_PARASITIC_W = 7.382
    STEP_S = 900.0

    def dhw_fuel_joules(self, overrides) -> float:
        dw = make_sample_dwelling(self.SAMPLE, overrides=overrides)
        total = 0.0
        for _ in range(24 * 3600 // int(self.STEP_S)):
            dw.step()
            for eq in dw.equipment():
                if eq.descriptor.equipment_type == "Tankless Water Heater":
                    total += eq.telemetry()["fuel_input_w"] * self.STEP_S
        return total

    def standby_parasitic_w(self, overrides) -> float:
        dw = make_sample_dwelling(self.SAMPLE, overrides=overrides)
        dw.step()
        return next(
            eq.telemetry()["parasitic_electric_w"]
            for eq in dw.equipment()
            if eq.descriptor.equipment_type == "Tankless Water Heater"
        )

    def test_untempered_delivery_burns_more_fuel_than_the_default(self):
        tempered = self.dhw_fuel_joules(None)
        untempered = self.dhw_fuel_joules(
            {self.NAME: {"fixture_delivery_temp_c": self.SETPOINT_C}}
        )
        ratio = untempered / tempered
        # The fixture-only ratio at ~9 C January mains is ~1.35; the wet
        # appliances draw untempered in both runs and pull the observed ratio
        # toward 1, landing near 1.31. The band confirms a material reduction
        # without pinning the appliance split.
        assert 1.2 < ratio < 1.45, (
            f"an untempered {self.SETPOINT_C} C delivery must burn materially more "
            f"fuel than the 40.6 C default; tempered {tempered} J, untempered "
            f"{untempered} J, ratio {ratio}"
        )

    def test_standby_parasitic_override_reaches_the_unit(self):
        assert self.standby_parasitic_w(None) == pytest.approx(
            self.OCHRE_STANDBY_PARASITIC_W
        )
        assert (
            self.standby_parasitic_w(
                {self.NAME: {"parasitic_power_w": 0.0}}
            )
            == 0.0
        )

    def test_negative_fixture_delivery_temp_raises(self):
        with pytest.raises(HaresEquipmentError, match="fixture_delivery_temp_c"):
            make_sample_dwelling(
                self.SAMPLE,
                overrides={self.NAME: {"fixture_delivery_temp_c": -1.0}},
            )
