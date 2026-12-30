"""Tests for Python enum and bitflag bindings."""

import pytest

from hares import (
    BatteryChemistry,
    ChargingLevel,
    ChargingStrategy,
    ControlCapabilities,
    CoreCapabilities,
    DutyCycleComponent,
    EndUse,
    EvConnectionState,
    ExecutionStage,
    FluidType,
    FuelType,
    InverterPriority,
    IslandTransfer,
    LutType,
    Mode,
    OperatingMode,
    PlugInPolicy,
    PortDirection,
    PortType,
    ResStockVersion,
    SimStatus,
    ThermalCategory,
    VehicleType,
    WarmupCheck,
)


class TestEndUse:
    def test_standard_constants_accessible(self):
        assert EndUse.HVAC_HEATING.as_str() == "hvac_heating"
        assert EndUse.HVAC_COOLING.as_str() == "hvac_cooling"
        assert EndUse.WATER_HEATING.as_str() == "water_heating"
        assert EndUse.LIGHTING.as_str() == "lighting"
        assert EndUse.PLUG_LOADS.as_str() == "plug_loads"
        assert EndUse.REFRIGERATION.as_str() == "refrigeration"
        assert EndUse.VENTILATION.as_str() == "ventilation"
        assert EndUse.BATTERY.as_str() == "battery"
        assert EndUse.PV.as_str() == "pv"
        assert EndUse.EV.as_str() == "ev"
        assert EndUse.GENERATOR.as_str() == "generator"
        assert EndUse.DEHUMIDIFIER.as_str() == "dehumidifier"
        assert EndUse.OTHER.as_str() == "other"

    def test_custom_end_use(self):
        custom = EndUse.custom("my_load")
        assert custom.as_str() == "my_load"

    def test_is_standard_true_for_constants(self):
        assert EndUse.HVAC_HEATING.is_standard() is True
        assert EndUse.BATTERY.is_standard() is True
        assert EndUse.OTHER.is_standard() is True

    def test_is_standard_false_for_custom(self):
        custom = EndUse.custom("my_load")
        assert custom.is_standard() is False

    def test_equality_and_hash(self):
        assert EndUse.HVAC_HEATING == EndUse.HVAC_HEATING
        assert EndUse.HVAC_HEATING != EndUse.HVAC_COOLING
        assert hash(EndUse.HVAC_HEATING) == hash(EndUse.HVAC_HEATING)

    def test_repr(self):
        assert repr(EndUse.HVAC_HEATING) == "EndUse('hvac_heating')"

    def test_str(self):
        assert str(EndUse.HVAC_HEATING) == "hvac_heating"


class TestFuelType:
    def test_variants_accessible(self):
        assert FuelType.Electric is not None
        assert FuelType.Gas is not None
        assert FuelType.Propane is not None
        assert FuelType.Oil is not None
        assert FuelType.NoFuel is not None

    def test_static_constructors(self):
        assert FuelType.electric() == FuelType.Electric
        assert FuelType.gas() == FuelType.Gas
        assert FuelType.propane() == FuelType.Propane
        assert FuelType.oil() == FuelType.Oil
        assert FuelType.no_fuel() == FuelType.NoFuel

    def test_from_str_dotted_form(self):
        assert FuelType.from_str("None") == FuelType.NoFuel
        assert FuelType.from_str("NoFuel") == FuelType.NoFuel
        assert FuelType.from_str("Electric") == FuelType.Electric

    def test_from_str_invalid_raises(self):
        with pytest.raises(ValueError):
            FuelType.from_str("Invalid")

    def test_str_returns_no_fuel(self):
        assert str(FuelType.NoFuel) == "NoFuel"

    def test_repr(self):
        assert "NoFuel" in repr(FuelType.NoFuel)


class TestOperatingMode:
    def test_all_12_variants_accessible(self):
        assert OperatingMode.Off is not None
        assert OperatingMode.Heating is not None
        assert OperatingMode.Cooling is not None
        assert OperatingMode.Standby is not None
        assert OperatingMode.Defrost is not None
        assert OperatingMode.Charging is not None
        assert OperatingMode.Discharging is not None
        assert OperatingMode.HeatingHP is not None
        assert OperatingMode.HeatingER is not None
        assert OperatingMode.HeatingHPAndER is not None
        assert OperatingMode.HeatPumpWH is not None
        assert OperatingMode.BackupElement is not None

    def test_static_constructors(self):
        assert OperatingMode.off() == OperatingMode.Off
        assert OperatingMode.heating() == OperatingMode.Heating
        assert OperatingMode.cooling() == OperatingMode.Cooling
        assert OperatingMode.standby() == OperatingMode.Standby
        assert OperatingMode.defrost() == OperatingMode.Defrost
        assert OperatingMode.charging() == OperatingMode.Charging
        assert OperatingMode.discharging() == OperatingMode.Discharging
        assert OperatingMode.heating_hp() == OperatingMode.HeatingHP
        assert OperatingMode.heating_er() == OperatingMode.HeatingER
        assert OperatingMode.heating_hp_and_er() == OperatingMode.HeatingHPAndER
        assert OperatingMode.heat_pump_wh() == OperatingMode.HeatPumpWH
        assert OperatingMode.backup_element() == OperatingMode.BackupElement

    def test_from_str_round_trip(self):
        for mode in [
            OperatingMode.Off,
            OperatingMode.Heating,
            OperatingMode.Cooling,
            OperatingMode.Standby,
            OperatingMode.Defrost,
            OperatingMode.Charging,
            OperatingMode.Discharging,
            OperatingMode.HeatingHP,
            OperatingMode.HeatingER,
            OperatingMode.HeatingHPAndER,
            OperatingMode.HeatPumpWH,
            OperatingMode.BackupElement,
        ]:
            assert OperatingMode.from_str(str(mode)) == mode

    def test_from_str_invalid_raises(self):
        with pytest.raises(ValueError):
            OperatingMode.from_str("Invalid")

    def test_mode_alias_points_to_operating_mode(self):
        assert Mode is OperatingMode

    def test_equality_and_hash(self):
        assert OperatingMode.Off == OperatingMode.Off
        assert OperatingMode.Off != OperatingMode.Heating
        assert hash(OperatingMode.Off) == hash(OperatingMode.Off)


class TestExecutionStage:
    def test_variants_accessible(self):
        assert ExecutionStage.Independent is not None
        assert ExecutionStage.Electrical is not None
        assert ExecutionStage.Thermal is not None
        assert ExecutionStage.EnvelopeResolution is not None

    def test_from_str_round_trip(self):
        for stage in [
            ExecutionStage.Independent,
            ExecutionStage.Electrical,
            ExecutionStage.Thermal,
            ExecutionStage.EnvelopeResolution,
        ]:
            assert ExecutionStage.from_str(str(stage)) == stage


class TestFluidType:
    def test_variants_accessible(self):
        assert FluidType.Water is not None
        assert FluidType.Glycol is not None
        assert FluidType.Refrigerant is not None

    def test_from_str_round_trip(self):
        for fluid in [FluidType.Water, FluidType.Glycol, FluidType.Refrigerant]:
            assert FluidType.from_str(str(fluid)) == fluid


class TestInverterPriority:
    def test_variants_accessible(self):
        assert InverterPriority.Watt is not None
        assert InverterPriority.Var is not None
        assert InverterPriority.Cpf is not None

    def test_from_str_round_trip(self):
        for priority in [
            InverterPriority.Watt,
            InverterPriority.Var,
            InverterPriority.Cpf,
        ]:
            assert InverterPriority.from_str(str(priority)) == priority


class TestDutyCycleComponent:
    def test_variants_accessible(self):
        assert DutyCycleComponent.Compressor is not None
        assert DutyCycleComponent.BackupElement is not None

    def test_from_str_round_trip(self):
        for comp in [DutyCycleComponent.Compressor, DutyCycleComponent.BackupElement]:
            assert DutyCycleComponent.from_str(str(comp)) == comp


class TestSimStatus:
    def test_ok_variant(self):
        status = SimStatus.ok()
        assert status.message is None
        assert "Ok" in repr(status)
        assert str(status) == "Ok"

    def test_flagged_variant(self):
        status = SimStatus.flagged("warning message")
        assert status.message == "warning message"
        assert "Flagged" in repr(status)

    def test_flagged_no_message(self):
        status = SimStatus.flagged(None)
        assert status.message is None

    def test_failed_variant(self):
        status = SimStatus.failed("error message")
        assert status.message == "error message"
        assert "Failed" in repr(status)

    def test_from_str_round_trip(self):
        assert SimStatus.from_str("ok") == SimStatus.ok()
        assert SimStatus.from_str("flagged") == SimStatus.flagged(None)
        assert SimStatus.from_str("failed") == SimStatus.failed(None)

    def test_from_str_invalid_raises(self):
        with pytest.raises(ValueError):
            SimStatus.from_str("Invalid")


class TestResStockVersion:
    def test_variants_accessible(self):
        assert ResStockVersion.V2024_1 is not None
        assert ResStockVersion.V2024_2 is not None
        assert ResStockVersion.V2025_1 is not None

    def test_from_str_dotted_form(self):
        assert ResStockVersion.from_str("2024.1") == ResStockVersion.V2024_1
        assert ResStockVersion.from_str("2024.2") == ResStockVersion.V2024_2
        assert ResStockVersion.from_str("2025.1") == ResStockVersion.V2025_1

    def test_from_str_underscore_form(self):
        assert ResStockVersion.from_str("V2024_1") == ResStockVersion.V2024_1
        assert ResStockVersion.from_str("V2024_2") == ResStockVersion.V2024_2
        assert ResStockVersion.from_str("V2025_1") == ResStockVersion.V2025_1


class TestControlCapabilities:
    def test_class_attributes_exist(self):
        assert ControlCapabilities.POWER_SETPOINT is not None
        assert ControlCapabilities.SOC_TARGET is not None
        assert ControlCapabilities.THERMAL_SETPOINT is not None
        assert ControlCapabilities.POWER_LIMIT is not None
        assert ControlCapabilities.MODE_OVERRIDE is not None
        assert ControlCapabilities.DUTY_CYCLE is not None
        assert ControlCapabilities.LOAD_FRACTION is not None
        assert ControlCapabilities.GRID_CONNECT is not None
        assert ControlCapabilities.SELF_CONSUMPTION is not None
        assert ControlCapabilities.DEMAND_RESPONSE is not None
        assert ControlCapabilities.PROTOCOL_NATIVE is not None
        assert ControlCapabilities.HUMIDITY_SETPOINT is not None
        assert ControlCapabilities.CURTAILMENT_PERCENT is not None
        assert ControlCapabilities.REACTIVE_SETPOINT is not None
        assert ControlCapabilities.POWER_FACTOR_SETPOINT is not None
        assert ControlCapabilities.INVERTER_PRIORITY_MODE is not None
        assert ControlCapabilities.USAGE_MULTIPLIER is not None

    def test_or_combine_flags(self):
        caps = ControlCapabilities.POWER_SETPOINT | ControlCapabilities.SOC_TARGET
        assert ControlCapabilities.POWER_SETPOINT in caps
        assert ControlCapabilities.SOC_TARGET in caps

    def test_contains_check(self):
        caps = ControlCapabilities.POWER_SETPOINT | ControlCapabilities.SOC_TARGET
        assert ControlCapabilities.POWER_SETPOINT in caps
        assert ControlCapabilities.THERMAL_SETPOINT not in caps

    def test_from_list_valid(self):
        caps = ControlCapabilities.from_list(["POWER_SETPOINT", "SOC_TARGET"])
        assert ControlCapabilities.POWER_SETPOINT in caps
        assert ControlCapabilities.SOC_TARGET in caps
        usage = ControlCapabilities.from_list(["USAGE_MULTIPLIER"])
        assert ControlCapabilities.USAGE_MULTIPLIER in usage
        assert "USAGE_MULTIPLIER" in repr(usage)

    def test_from_list_invalid_raises(self):
        with pytest.raises(ValueError):
            ControlCapabilities.from_list(["INVALID"])

    def test_repr_shows_flags(self):
        caps = ControlCapabilities.POWER_SETPOINT | ControlCapabilities.SOC_TARGET
        r = repr(caps)
        assert "POWER_SETPOINT" in r
        assert "SOC_TARGET" in r


class TestCoreCapabilities:
    def test_class_attributes_exist(self):
        assert CoreCapabilities.ELECTRIC is not None
        assert CoreCapabilities.REACTIVE is not None
        assert CoreCapabilities.FUEL is not None
        assert CoreCapabilities.HAS_SOC is not None
        assert CoreCapabilities.HAS_MODE is not None
        assert CoreCapabilities.THERMAL is not None
        assert CoreCapabilities.HAS_SPEED is not None
        assert CoreCapabilities.HAS_SETPOINT is not None
        assert CoreCapabilities.HAS_COP is not None

    def test_none_is_the_empty_set(self):
        caps = CoreCapabilities.none()
        assert CoreCapabilities.ELECTRIC not in caps
        assert CoreCapabilities.HAS_MODE not in caps
        assert repr(caps) == "CoreCapabilities(0)"

    def test_or_combine_flags(self):
        caps = CoreCapabilities.ELECTRIC | CoreCapabilities.HAS_MODE
        assert CoreCapabilities.ELECTRIC in caps
        assert CoreCapabilities.HAS_MODE in caps
        assert CoreCapabilities.FUEL not in caps

    def test_from_list_valid(self):
        caps = CoreCapabilities.from_list(["ELECTRIC", "HAS_SOC"])
        assert CoreCapabilities.ELECTRIC in caps
        assert CoreCapabilities.HAS_SOC in caps

    def test_from_list_invalid_raises(self):
        with pytest.raises(ValueError):
            CoreCapabilities.from_list(["NOT_A_FLAG"])

    def test_repr_shows_flags(self):
        caps = CoreCapabilities.ELECTRIC | CoreCapabilities.HAS_COP
        r = repr(caps)
        assert "ELECTRIC" in r
        assert "HAS_COP" in r

    def test_equal_flag_sets_have_equal_value_semantics(self):
        left = CoreCapabilities.from_list(["ELECTRIC", "HAS_SOC"])
        right = CoreCapabilities.ELECTRIC | CoreCapabilities.HAS_SOC

        assert left == right
        assert hash(left) == hash(right)


class TestPortType:
    def test_variants_accessible(self):
        for variant in [
            PortType.Thermal,
            PortType.Electrical,
            PortType.Fuel,
            PortType.Fluid,
            PortType.Custom,
            PortType.Humidity,
        ]:
            assert variant is not None

    def test_from_str_round_trip(self):
        for variant in [PortType.Thermal, PortType.Humidity, PortType.Fluid]:
            assert PortType.from_str(str(variant)) == variant

    def test_from_str_unknown_raises(self):
        with pytest.raises(ValueError):
            PortType.from_str("steam")


class TestPortDirection:
    def test_variants_accessible(self):
        assert PortDirection.Source is not None
        assert PortDirection.Sink is not None

    def test_from_str_round_trip(self):
        assert PortDirection.from_str("source") == PortDirection.Source
        assert PortDirection.from_str("sink") == PortDirection.Sink

    def test_from_str_unknown_raises(self):
        with pytest.raises(ValueError):
            PortDirection.from_str("sideways")


class TestThermalCategory:
    def test_all_seven_variants_accessible(self):
        for variant in [
            ThermalCategory.HvacHeating,
            ThermalCategory.HvacCooling,
            ThermalCategory.InternalGain,
            ThermalCategory.JacketLoss,
            ThermalCategory.DuctLoss,
            ThermalCategory.HvacDehumidification,
            ThermalCategory.ResidualIdealHvac,
        ]:
            assert variant is not None

    def test_from_str_round_trip(self):
        for variant in [
            ThermalCategory.HvacHeating,
            ThermalCategory.InternalGain,
            ThermalCategory.HvacDehumidification,
            ThermalCategory.ResidualIdealHvac,
        ]:
            assert ThermalCategory.from_str(str(variant)) == variant

    def test_from_str_accepts_snake_case(self):
        assert ThermalCategory.from_str("duct_loss") == ThermalCategory.DuctLoss
        assert ThermalCategory.from_str("jacket_loss") == ThermalCategory.JacketLoss
        assert (
            ThermalCategory.from_str("residual_ideal_hvac")
            == ThermalCategory.ResidualIdealHvac
        )

    def test_from_str_unknown_raises(self):
        with pytest.raises(ValueError):
            ThermalCategory.from_str("solar_gain")


class TestWarmupCheck:
    def test_all_four_variants_accessible(self):
        for variant in [
            WarmupCheck.MaxTemperature,
            WarmupCheck.MinTemperature,
            WarmupCheck.HeatingLoad,
            WarmupCheck.CoolingLoad,
        ]:
            assert variant is not None

    def test_from_str_round_trip(self):
        for variant in [
            WarmupCheck.MaxTemperature,
            WarmupCheck.MinTemperature,
            WarmupCheck.HeatingLoad,
            WarmupCheck.CoolingLoad,
        ]:
            assert WarmupCheck.from_str(str(variant)) == variant

    def test_from_str_accepts_snake_case(self):
        assert WarmupCheck.from_str("max_temperature") == WarmupCheck.MaxTemperature
        assert WarmupCheck.from_str("min_temperature") == WarmupCheck.MinTemperature
        assert WarmupCheck.from_str("heating_load") == WarmupCheck.HeatingLoad
        assert WarmupCheck.from_str("cooling_load") == WarmupCheck.CoolingLoad

    def test_from_str_unknown_raises(self):
        with pytest.raises(ValueError):
            WarmupCheck.from_str("humidity")


@pytest.mark.parametrize(
    ("enum_type", "variant"),
    [
        (PortType, PortType.Thermal),
        (PortDirection, PortDirection.Source),
        (ThermalCategory, ThermalCategory.InternalGain),
        (WarmupCheck, WarmupCheck.CoolingLoad),
    ],
    ids=["port-type", "port-direction", "thermal-category", "warmup-check"],
)
def test_declaration_enum_hash_matches_an_equal_variant(enum_type, variant):
    assert variant == enum_type.from_str(str(variant))
    assert hash(variant) == hash(enum_type.from_str(str(variant)))


class TestLutType:
    def test_variants_accessible(self):
        assert LutType.ChargingCurve is not None
        assert LutType.Ocv is not None
        assert LutType.UNeg is not None

    def test_from_str_round_trip(self):
        for lut in [LutType.ChargingCurve, LutType.Ocv, LutType.UNeg]:
            assert LutType.from_str(str(lut)) == lut


class TestBatteryChemistry:
    def test_variants_accessible(self):
        assert BatteryChemistry.Nmc is not None
        assert BatteryChemistry.Lfp is not None
        assert BatteryChemistry.Nca is not None
        assert BatteryChemistry.Lto is not None

    def test_from_str_round_trip(self):
        for chem in [
            BatteryChemistry.Nmc,
            BatteryChemistry.Lfp,
            BatteryChemistry.Nca,
            BatteryChemistry.Lto,
        ]:
            assert BatteryChemistry.from_str(str(chem)) == chem

    def test_from_str_invalid_raises(self):
        with pytest.raises(ValueError):
            BatteryChemistry.from_str("lithium_polymer")


class TestChargingLevel:
    def test_variants_accessible(self):
        assert ChargingLevel.L1 is not None
        assert ChargingLevel.L2 is not None

    def test_from_str_round_trip(self):
        for level in [ChargingLevel.L1, ChargingLevel.L2]:
            assert ChargingLevel.from_str(str(level)) == level


class TestVehicleType:
    def test_variants_accessible(self):
        assert VehicleType.Bev is not None
        assert VehicleType.Phev is not None

    def test_from_str_round_trip(self):
        for vt in [VehicleType.Bev, VehicleType.Phev]:
            assert VehicleType.from_str(str(vt)) == vt

    def test_from_str_invalid_raises(self):
        with pytest.raises(ValueError):
            VehicleType.from_str("invalid")


class TestEvConnectionState:
    def test_variants_are_distinct(self):
        states = [
            EvConnectionState.HomePluggedIn,
            EvConnectionState.AwayPluggedIn,
            EvConnectionState.Disconnected,
        ]
        for i, a in enumerate(states):
            for j, b in enumerate(states):
                assert (a == b) == (i == j)

    def test_from_str_round_trip(self):
        for state in [
            EvConnectionState.HomePluggedIn,
            EvConnectionState.AwayPluggedIn,
            EvConnectionState.Disconnected,
        ]:
            assert EvConnectionState.from_str(str(state)) == state

    def test_from_str_invalid_raises(self):
        with pytest.raises(ValueError):
            EvConnectionState.from_str("invalid")

    def test_hashable(self):
        s = {EvConnectionState.HomePluggedIn, EvConnectionState.Disconnected}
        assert len(s) == 2


class TestPlugInPolicy:
    def test_variants_are_distinct(self):
        assert PlugInPolicy.always() != PlugInPolicy.low_soc(0.2)

    def test_low_soc_threshold_matters(self):
        assert PlugInPolicy.low_soc(0.2) != PlugInPolicy.low_soc(0.3)
        assert PlugInPolicy.low_soc(0.2) == PlugInPolicy.low_soc(0.2)

    def test_str_contains_variant_name(self):
        assert "Always" in str(PlugInPolicy.always())
        assert "LowSoc" in str(PlugInPolicy.low_soc(0.2))

    def test_low_soc_rejects_invalid_threshold(self):
        with pytest.raises(ValueError):
            PlugInPolicy.low_soc(-0.1)
        with pytest.raises(ValueError):
            PlugInPolicy.low_soc(1.1)
        with pytest.raises(ValueError):
            PlugInPolicy.low_soc(float("nan"))


class TestChargingStrategy:
    def test_all_variants_are_distinct(self):
        strategies = [
            ChargingStrategy.immediate(0.9),
            ChargingStrategy.nightly(22.0, 6.0, 0.9),
            ChargingStrategy.low_soc(0.2, 0.8),
            ChargingStrategy.quick_then_wait(0.5),
            ChargingStrategy.pre_departure(0.95),
            ChargingStrategy.tou_aware(0.85),
            ChargingStrategy.v2h(0.8, 0.2),
            ChargingStrategy.v2g(min_soc=0.2, max_export_w=7600.0, price_threshold=0.15),
            ChargingStrategy.solar_surplus(min_charge_rate_w=1400.0),
        ]
        for i, a in enumerate(strategies):
            for j, b in enumerate(strategies):
                if i != j:
                    assert a != b, f"strategies[{i}] should != strategies[{j}]"

    def test_same_params_are_equal(self):
        assert ChargingStrategy.nightly(22.0, 6.0, 0.9) == ChargingStrategy.nightly(22.0, 6.0, 0.9)

    def test_different_params_are_not_equal(self):
        assert ChargingStrategy.immediate(0.8) != ChargingStrategy.immediate(0.9)

    def test_str_contains_variant_and_params(self):
        s = str(ChargingStrategy.nightly(22.0, 6.0, 0.9))
        assert "Nightly" in s
        assert "22" in s
        assert "0.9" in s

    def test_rejects_invalid_soc(self):
        with pytest.raises(ValueError):
            ChargingStrategy.immediate(1.5)
        with pytest.raises(ValueError):
            ChargingStrategy.immediate(-0.1)

    def test_rejects_invalid_hours(self):
        with pytest.raises(ValueError):
            ChargingStrategy.nightly(25.0, 6.0, 0.9)
        with pytest.raises(ValueError):
            ChargingStrategy.nightly(22.0, -1.0, 0.9)

    def test_v2h_construction(self):
        s = ChargingStrategy.v2h(0.8, 0.2)
        assert "V2H" in str(s)

    def test_v2h_rejects_inverted_soc(self):
        with pytest.raises(ValueError):
            ChargingStrategy.v2h(0.2, 0.8)

    def test_v2g_construction(self):
        s = ChargingStrategy.v2g(min_soc=0.2, max_export_w=7600.0, price_threshold=0.15)
        assert "V2G" in str(s)

    def test_v2g_accepts_negative_price(self):
        s = ChargingStrategy.v2g(min_soc=0.2, max_export_w=7000.0, price_threshold=-0.05)
        assert "V2G" in str(s)

    def test_v2g_rejects_invalid_kw(self):
        with pytest.raises(ValueError):
            ChargingStrategy.v2g(min_soc=0.2, max_export_w=-1000.0, price_threshold=0.15)
        with pytest.raises(ValueError):
            ChargingStrategy.v2g(min_soc=0.2, max_export_w=float("nan"), price_threshold=0.15)

    def test_v2g_rejects_nan_price(self):
        with pytest.raises(ValueError):
            ChargingStrategy.v2g(min_soc=0.2, max_export_w=7000.0, price_threshold=float("nan"))

    def test_solar_surplus_construction(self):
        s = ChargingStrategy.solar_surplus(min_charge_rate_w=1400.0)
        assert "SolarSurplus" in str(s)

    def test_solar_surplus_rejects_invalid_kw(self):
        with pytest.raises(ValueError):
            ChargingStrategy.solar_surplus(min_charge_rate_w=-1000.0)
        with pytest.raises(ValueError):
            ChargingStrategy.solar_surplus(min_charge_rate_w=float("nan"))


class TestIslandTransfer:
    def test_step_lag_is_the_default_lag(self):
        transfer = IslandTransfer.step_lag()
        assert transfer.switchover_ms is None
        assert transfer.is_immediate is False
        assert str(transfer) == "StepLag"
        assert repr(transfer) == "IslandTransfer.StepLag"

    def test_immediate_carries_the_declared_delay(self):
        transfer = IslandTransfer.immediate(20.0)
        assert transfer.switchover_ms == 20.0
        assert transfer.is_immediate is True
        assert "20" in repr(transfer)

    def test_immediate_accepts_zero_delay(self):
        assert IslandTransfer.immediate(0.0).switchover_ms == 0.0

    @pytest.mark.parametrize(
        "switchover_ms",
        [-1.0, float("nan"), float("inf"), float("-inf")],
        ids=["negative", "nan", "infinite", "negative-infinite"],
    )
    def test_immediate_rejects_an_invalid_delay(self, switchover_ms):
        with pytest.raises(ValueError, match="switchover_ms"):
            IslandTransfer.immediate(switchover_ms)

    def test_equality_and_hash_follow_the_delay(self):
        assert IslandTransfer.step_lag() == IslandTransfer.step_lag()
        assert IslandTransfer.immediate(20.0) == IslandTransfer.immediate(20.0)
        assert IslandTransfer.immediate(20.0) != IslandTransfer.immediate(30.0)
        assert IslandTransfer.immediate(20.0) != IslandTransfer.step_lag()
        assert hash(IslandTransfer.immediate(20.0)) == hash(
            IslandTransfer.immediate(20.0)
        )
        assert len({IslandTransfer.step_lag(), IslandTransfer.immediate(20.0)}) == 2

    def test_signed_zero_delays_have_equal_hashes(self):
        positive_zero = IslandTransfer.immediate(0.0)
        negative_zero = IslandTransfer.immediate(-0.0)

        assert positive_zero == negative_zero
        assert hash(positive_zero) == hash(negative_zero)
        assert len({positive_zero, negative_zero}) == 1

    def test_instances_are_immutable(self):
        transfer = IslandTransfer.immediate(20.0)
        # A dynamic name keeps the read-only contract the point of the test
        # rather than the literal assignment the type checker would flag.
        attribute = "switchover_ms"
        with pytest.raises(AttributeError):
            setattr(transfer, attribute, 30.0)
