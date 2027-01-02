"""Type stubs for the HARES Rust extension module."""

from __future__ import annotations

import datetime
from abc import abstractmethod
from collections.abc import Buffer, Callable, Iterator, Mapping, Sequence
from datetime import timedelta
from pathlib import Path
from typing import Any, Literal, Never, overload

import polars as pl

from . import (
    BlueprintEquipmentInput as BlueprintEquipmentInput,
)
from . import (
    EquipmentInput as EquipmentInput,
)
from ._hares_types import (
    ActorTimingSummary as ActorTimingSummary,
)
from ._hares_types import (
    AmpacityStandardName as AmpacityStandardName,
)
from ._hares_types import (
    ArrowArrayExportable as ArrowArrayExportable,
)
from ._hares_types import (
    ArrowStreamExportable as ArrowStreamExportable,
)
from ._hares_types import (
    BranchCircuit as BranchCircuit,
)
from ._hares_types import (
    BusbarRuleName as BusbarRuleName,
)
from ._hares_types import (
    ConditioningName as ConditioningName,
)
from ._hares_types import (
    Der1547CategoryName as Der1547CategoryName,
)
from ._hares_types import (
    Der1547Overrides as Der1547Overrides,
)
from ._hares_types import (
    Der1547Settings as Der1547Settings,
)
from ._hares_types import (
    DroopPowerReferenceName as DroopPowerReferenceName,
)
from ._hares_types import (
    DuctDistributionDict as DuctDistributionDict,
)
from ._hares_types import (
    DuctDistributionModeName as DuctDistributionModeName,
)
from ._hares_types import (
    ElectricalService as ElectricalService,
)
from ._hares_types import (
    ElectricalServiceName as ElectricalServiceName,
)
from ._hares_types import (
    ElectricalStandardName as ElectricalStandardName,
)
from ._hares_types import (
    FleetStepEntry,
    FleetStepError,
    ProfilingSummary,
    SteppableBuildError,
    StepResult,
)
from ._hares_types import (
    GridCodeName as GridCodeName,
)
from ._hares_types import (
    HvacCurveBounds as HvacCurveBounds,
)
from ._hares_types import (
    HvacCurveRatingPoint as HvacCurveRatingPoint,
)
from ._hares_types import (
    HvacCurveSet as HvacCurveSet,
)
from ._hares_types import (
    HvacRating as HvacRating,
)
from ._hares_types import (
    HvacRatingKindName as HvacRatingKindName,
)
from ._hares_types import (
    HvacStageCurveBounds as HvacStageCurveBounds,
)
from ._hares_types import (
    HvacStageCurves as HvacStageCurves,
)
from ._hares_types import (
    HvacStageTable as HvacStageTable,
)
from ._hares_types import (
    LutFilterOutcomeDict as LutFilterOutcomeDict,
)
from ._hares_types import (
    LutRowRefDict as LutRowRefDict,
)
from ._hares_types import (
    MshpCapacityAllocationName as MshpCapacityAllocationName,
)
from ._hares_types import (
    MshpCombinationRatioCurve as MshpCombinationRatioCurve,
)
from ._hares_types import (
    MshpDefrostControlName as MshpDefrostControlName,
)
from ._hares_types import (
    MshpDefrostStrategyName as MshpDefrostStrategyName,
)
from ._hares_types import (
    MshpModePriorityName as MshpModePriorityName,
)
from ._hares_types import (
    MshpMultispeedAxis as MshpMultispeedAxis,
)
from ._hares_types import (
    MshpOutdoorAxis as MshpOutdoorAxis,
)
from ._hares_types import (
    MshpStageTable as MshpStageTable,
)
from ._hares_types import (
    NaturalVentilationModeName as NaturalVentilationModeName,
)
from ._hares_types import (
    NaturalVentilationSchedule as NaturalVentilationSchedule,
)
from ._hares_types import (
    NaturalVentilationScheduleKindName as NaturalVentilationScheduleKindName,
)
from ._hares_types import (
    PhysicsProfileName as PhysicsProfileName,
)
from ._hares_types import (
    ResolvedDer1547Dict as ResolvedDer1547Dict,
)
from ._hares_types import (
    ResolvedElectricalServiceDict as ResolvedElectricalServiceDict,
)
from ._hares_types import (
    ResolvedEquipmentDict as ResolvedEquipmentDict,
)
from ._hares_types import (
    ResolvedHvacControllerDict as ResolvedHvacControllerDict,
)
from ._hares_types import (
    ResolvedLutDict as ResolvedLutDict,
)
from ._hares_types import (
    ResolvedNaturalVentilationDict as ResolvedNaturalVentilationDict,
)
from ._hares_types import (
    ResolvedOpeningDict as ResolvedOpeningDict,
)
from ._hares_types import (
    ResolvedOverhangDict as ResolvedOverhangDict,
)
from ._hares_types import (
    ResolvedParameterDict as ResolvedParameterDict,
)
from ._hares_types import (
    ResolvedPhysicsDict as ResolvedPhysicsDict,
)
from ._hares_types import (
    ResolvedZoneDict as ResolvedZoneDict,
)
from ._hares_types import (
    SecondaryMotorPf as SecondaryMotorPf,
)
from ._hares_types import (
    ServicePhaseName as ServicePhaseName,
)
from ._hares_types import (
    SpaceKindName as SpaceKindName,
)
from ._hares_types import (
    SpeedControlModeName as SpeedControlModeName,
)
from ._hares_types import (
    SteppableStepResult as SteppableStepResult,
)
from ._hares_types import (
    TelemetryEquipmentDict as TelemetryEquipmentDict,
)
from ._hares_types import (
    TelemetryZoneDict as TelemetryZoneDict,
)
from ._hares_types import (
    VoltVarCurveDict as VoltVarCurveDict,
)
from ._hares_types import (
    VoltVarSettings as VoltVarSettings,
)
from ._hares_types import (
    VoltWattCurveDict as VoltWattCurveDict,
)
from ._hares_types import (
    VoltWattSettings as VoltWattSettings,
)
from ._hares_types import (
    ZipOverride as ZipOverride,
)
from ._hares_types import (
    ZoneInfoDict as ZoneInfoDict,
)
from ._hares_types import (
    ZoneManifestDict as ZoneManifestDict,
)
from ._hares_types import (
    ZoneRoleName as ZoneRoleName,
)

# Thermostat switching band bounds [°C]: the sensor-resolution floor of a
# cycling or tank thermostat, and the widest HVAC and tank bands.
MIN_THERMOSTAT_BAND_C: float
MAX_HVAC_THERMOSTAT_BAND_C: float
MAX_TANK_THERMOSTAT_BAND_C: float

# The extension build's version, the build identity's version: the
# pyproject version.
__version__: str

# ---------------------------------------------------------------------------
# Enums
# ---------------------------------------------------------------------------

class EndUse:
    HVAC_HEATING: EndUse
    HVAC_COOLING: EndUse
    WATER_HEATING: EndUse
    LIGHTING: EndUse
    PLUG_LOADS: EndUse
    REFRIGERATION: EndUse
    VENTILATION: EndUse
    BATTERY: EndUse
    PV: EndUse
    EV: EndUse
    GENERATOR: EndUse
    DEHUMIDIFIER: EndUse
    OTHER: EndUse
    COOKING: EndUse
    LAUNDRY: EndUse
    DISHWASHER: EndUse
    POOL_PUMP: EndUse
    POOL_HEATER: EndUse
    SPA_PUMP: EndUse
    SPA_HEATER: EndUse
    CEILING_FAN: EndUse
    @staticmethod
    def custom(name: str) -> EndUse: ...
    def as_str(self) -> str: ...
    def is_standard(self) -> bool: ...
    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class FuelType:
    Electric: FuelType
    Gas: FuelType
    Propane: FuelType
    Oil: FuelType
    Wood: FuelType
    Coal: FuelType
    WoodPellet: FuelType
    NoFuel: FuelType
    @staticmethod
    def electric() -> FuelType: ...
    @staticmethod
    def gas() -> FuelType: ...
    @staticmethod
    def propane() -> FuelType: ...
    @staticmethod
    def oil() -> FuelType: ...
    @staticmethod
    def wood() -> FuelType: ...
    @staticmethod
    def coal() -> FuelType: ...
    @staticmethod
    def wood_pellet() -> FuelType: ...
    @staticmethod
    def no_fuel() -> FuelType: ...
    @staticmethod
    def from_str(name: str) -> FuelType: ...
    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class Mode:
    Off: Mode
    Heating: Mode
    Cooling: Mode
    Standby: Mode
    Defrost: Mode
    Charging: Mode
    Discharging: Mode
    HeatingHP: Mode
    HeatingER: Mode
    HeatingHPAndER: Mode
    HeatPumpWH: Mode
    BackupElement: Mode
    On: Mode
    @staticmethod
    def off() -> Mode: ...
    @staticmethod
    def heating() -> Mode: ...
    @staticmethod
    def cooling() -> Mode: ...
    @staticmethod
    def standby() -> Mode: ...
    @staticmethod
    def defrost() -> Mode: ...
    @staticmethod
    def charging() -> Mode: ...
    @staticmethod
    def discharging() -> Mode: ...
    @staticmethod
    def heating_hp() -> Mode: ...
    @staticmethod
    def heating_er() -> Mode: ...
    @staticmethod
    def heating_hp_and_er() -> Mode: ...
    @staticmethod
    def heat_pump_wh() -> Mode: ...
    @staticmethod
    def backup_element() -> Mode: ...
    @staticmethod
    def on() -> Mode: ...
    @staticmethod
    def from_str(name: str) -> Mode: ...
    @staticmethod
    def from_code(code: int) -> Mode: ...
    @property
    def code(self) -> int: ...
    def __int__(self) -> int: ...
    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

OperatingMode = Mode
PyMode = Mode

class DRLevel:
    Normal: DRLevel
    Moderate: DRLevel
    High: DRLevel
    Critical: DRLevel
    GridEmergency: DRLevel
    @staticmethod
    def normal() -> DRLevel: ...
    @staticmethod
    def moderate() -> DRLevel: ...
    @staticmethod
    def high() -> DRLevel: ...
    @staticmethod
    def critical() -> DRLevel: ...
    @staticmethod
    def grid_emergency() -> DRLevel: ...
    @staticmethod
    def from_str(name: str) -> DRLevel: ...
    @staticmethod
    def from_code(code: int) -> DRLevel: ...
    @property
    def code(self) -> int: ...
    def __int__(self) -> int: ...
    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class ExecutionStage:
    Independent: ExecutionStage
    Electrical: ExecutionStage
    Thermal: ExecutionStage
    EnvelopeResolution: ExecutionStage
    @staticmethod
    def independent() -> ExecutionStage: ...
    @staticmethod
    def electrical() -> ExecutionStage: ...
    @staticmethod
    def thermal() -> ExecutionStage: ...
    @staticmethod
    def envelope_resolution() -> ExecutionStage: ...
    @staticmethod
    def from_str(name: str) -> ExecutionStage: ...
    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class FluidType:
    Water: FluidType
    Glycol: FluidType
    Refrigerant: FluidType
    @staticmethod
    def water() -> FluidType: ...
    @staticmethod
    def glycol() -> FluidType: ...
    @staticmethod
    def refrigerant() -> FluidType: ...
    @staticmethod
    def from_str(name: str) -> FluidType: ...
    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class InverterPriority:
    Watt: InverterPriority
    Var: InverterPriority
    Cpf: InverterPriority
    @staticmethod
    def watt() -> InverterPriority: ...
    @staticmethod
    def var() -> InverterPriority: ...
    @staticmethod
    def cpf() -> InverterPriority: ...
    @staticmethod
    def from_str(name: str) -> InverterPriority: ...
    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class IdealCapacityMode:
    Auto: IdealCapacityMode
    On: IdealCapacityMode
    Off: IdealCapacityMode
    @staticmethod
    def auto() -> IdealCapacityMode: ...
    @staticmethod
    def on() -> IdealCapacityMode: ...
    @staticmethod
    def off() -> IdealCapacityMode: ...
    @staticmethod
    def from_str(name: str) -> IdealCapacityMode: ...
    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class DutyCycleComponent:
    Compressor: DutyCycleComponent
    BackupElement: DutyCycleComponent
    @staticmethod
    def compressor() -> DutyCycleComponent: ...
    @staticmethod
    def backup_element() -> DutyCycleComponent: ...
    @staticmethod
    def from_str(name: str) -> DutyCycleComponent: ...
    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class SimStatus:
    @staticmethod
    def ok() -> SimStatus: ...
    @staticmethod
    def flagged(message: str | None = ...) -> SimStatus: ...
    @staticmethod
    def failed(message: str | None = ...) -> SimStatus: ...
    @staticmethod
    def from_str(name: str) -> SimStatus: ...
    @property
    def message(self) -> str | None: ...
    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class ExtrapolationStrategy:
    CLAMP: ExtrapolationStrategy
    NAN: ExtrapolationStrategy
    LINEAR: ExtrapolationStrategy
    NEAREST_NEIGHBOR: ExtrapolationStrategy
    def __repr__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...

class ResStockVersion:
    V2024_1: ResStockVersion
    V2024_2: ResStockVersion
    V2025_1: ResStockVersion
    @staticmethod
    def v2024_1() -> ResStockVersion: ...
    @staticmethod
    def v2024_2() -> ResStockVersion: ...
    @staticmethod
    def v2025_1() -> ResStockVersion: ...
    @staticmethod
    def from_str(name: str) -> ResStockVersion: ...
    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class ControlCapabilities:
    POWER_SETPOINT: ControlCapabilities
    SOC_TARGET: ControlCapabilities
    THERMAL_SETPOINT: ControlCapabilities
    POWER_LIMIT: ControlCapabilities
    MODE_OVERRIDE: ControlCapabilities
    DUTY_CYCLE: ControlCapabilities
    LOAD_FRACTION: ControlCapabilities
    GRID_CONNECT: ControlCapabilities
    SELF_CONSUMPTION: ControlCapabilities
    DEMAND_RESPONSE: ControlCapabilities
    PROTOCOL_NATIVE: ControlCapabilities
    HUMIDITY_SETPOINT: ControlCapabilities
    CURTAILMENT_PERCENT: ControlCapabilities
    REACTIVE_SETPOINT: ControlCapabilities
    POWER_FACTOR_SETPOINT: ControlCapabilities
    INVERTER_PRIORITY_MODE: ControlCapabilities
    IDEAL_CAPACITY: ControlCapabilities
    IDEAL_CAPACITY_MODE_OVERRIDE: ControlCapabilities
    EV_PLUG_IN: ControlCapabilities
    EV_DRIVE: ControlCapabilities
    EV_AWAY_CHARGE: ControlCapabilities
    EV_SET_READY_BY: ControlCapabilities
    USAGE_MULTIPLIER: ControlCapabilities
    @staticmethod
    def from_list(names: list[str]) -> ControlCapabilities: ...
    def __or__(self, other: ControlCapabilities) -> ControlCapabilities: ...
    def __contains__(self, other: ControlCapabilities) -> bool: ...
    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class CoreCapabilities:
    ELECTRIC: CoreCapabilities
    REACTIVE: CoreCapabilities
    FUEL: CoreCapabilities
    HAS_SOC: CoreCapabilities
    HAS_MODE: CoreCapabilities
    THERMAL: CoreCapabilities
    HAS_SPEED: CoreCapabilities
    HAS_SETPOINT: CoreCapabilities
    HAS_COP: CoreCapabilities
    @staticmethod
    def none() -> CoreCapabilities: ...
    @staticmethod
    def from_list(names: list[str]) -> CoreCapabilities: ...
    def __or__(self, other: CoreCapabilities) -> CoreCapabilities: ...
    def __contains__(self, other: CoreCapabilities) -> bool: ...
    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class PortType:
    Thermal: PortType
    Electrical: PortType
    Fuel: PortType
    Fluid: PortType
    Custom: PortType
    Humidity: PortType
    @staticmethod
    def from_str(name: str) -> PortType: ...
    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class PortDirection:
    Source: PortDirection
    Sink: PortDirection
    @staticmethod
    def from_str(name: str) -> PortDirection: ...
    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class ThermalCategory:
    HvacHeating: ThermalCategory
    HvacCooling: ThermalCategory
    InternalGain: ThermalCategory
    JacketLoss: ThermalCategory
    DuctLoss: ThermalCategory
    HvacDehumidification: ThermalCategory
    ResidualIdealHvac: ThermalCategory
    @staticmethod
    def from_str(name: str) -> ThermalCategory: ...
    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class LutType:
    ChargingCurve: LutType
    Ocv: LutType
    UNeg: LutType
    @staticmethod
    def charging_curve() -> LutType: ...
    @staticmethod
    def ocv() -> LutType: ...
    @staticmethod
    def uneg() -> LutType: ...
    @staticmethod
    def from_str(name: str) -> LutType: ...
    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class BatteryProductId:
    TeslaPw3: BatteryProductId
    TeslaPw2: BatteryProductId
    TeslaPw2Nca: BatteryProductId
    TeslaPw3X2: BatteryProductId
    EnphaseIq5p: BatteryProductId
    EnphaseIq5pX2: BatteryProductId
    EnphaseIq10c: BatteryProductId
    FranklinApower: BatteryProductId
    FranklinApower2: BatteryProductId
    FranklinApower2X2: BatteryProductId
    SolaredgeHome: BatteryProductId
    LgResu10h: BatteryProductId
    @staticmethod
    def tesla_pw3() -> BatteryProductId: ...
    @staticmethod
    def tesla_pw2() -> BatteryProductId: ...
    @staticmethod
    def tesla_pw2_nca() -> BatteryProductId: ...
    @staticmethod
    def tesla_pw3_x2() -> BatteryProductId: ...
    @staticmethod
    def enphase_iq5p() -> BatteryProductId: ...
    @staticmethod
    def enphase_iq5p_x2() -> BatteryProductId: ...
    @staticmethod
    def enphase_iq10c() -> BatteryProductId: ...
    @staticmethod
    def franklin_apower() -> BatteryProductId: ...
    @staticmethod
    def franklin_apower2() -> BatteryProductId: ...
    @staticmethod
    def franklin_apower2_x2() -> BatteryProductId: ...
    @staticmethod
    def solaredge_home() -> BatteryProductId: ...
    @staticmethod
    def lg_resu10h() -> BatteryProductId: ...
    @staticmethod
    def from_str(name: str) -> BatteryProductId: ...
    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class BatteryChemistry:
    Nmc: BatteryChemistry
    Lfp: BatteryChemistry
    Nca: BatteryChemistry
    Lto: BatteryChemistry
    @staticmethod
    def nmc() -> BatteryChemistry: ...
    @staticmethod
    def lfp() -> BatteryChemistry: ...
    @staticmethod
    def nca() -> BatteryChemistry: ...
    @staticmethod
    def lto() -> BatteryChemistry: ...
    @staticmethod
    def from_str(name: str) -> BatteryChemistry: ...
    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class ChargingLevel:
    L1: ChargingLevel
    L2: ChargingLevel
    @staticmethod
    def l1() -> ChargingLevel: ...
    @staticmethod
    def l2() -> ChargingLevel: ...
    @staticmethod
    def from_str(name: str) -> ChargingLevel: ...
    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class VehicleType:
    Bev: VehicleType
    Phev: VehicleType
    @staticmethod
    def bev() -> VehicleType: ...
    @staticmethod
    def phev() -> VehicleType: ...
    @staticmethod
    def from_str(name: str) -> VehicleType: ...
    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class EvDriverMode:
    Auto: EvDriverMode
    Manual: EvDriverMode
    @staticmethod
    def auto() -> EvDriverMode: ...
    @staticmethod
    def manual() -> EvDriverMode: ...
    @staticmethod
    def from_str(name: str) -> EvDriverMode: ...
    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class EvConnectionState:
    HomePluggedIn: EvConnectionState
    AwayPluggedIn: EvConnectionState
    Disconnected: EvConnectionState
    @staticmethod
    def home_plugged_in() -> EvConnectionState: ...
    @staticmethod
    def away_plugged_in() -> EvConnectionState: ...
    @staticmethod
    def disconnected() -> EvConnectionState: ...
    @staticmethod
    def from_str(name: str) -> EvConnectionState: ...
    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class PlugInPolicy:
    @staticmethod
    def always() -> PlugInPolicy: ...
    @staticmethod
    def low_soc(threshold: float) -> PlugInPolicy: ...
    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...

class DepartureConstraint:
    def __init__(
        self,
        day_filter: str = "weekdays",
        departure_minute: int = 480,
        target_soc: float = 0.8,
    ) -> None: ...
    @property
    def day_filter(self) -> str: ...
    @property
    def departure_minute(self) -> int: ...
    @property
    def target_soc(self) -> float: ...
    def __repr__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...

class ChargingStrategy:
    @staticmethod
    def immediate(target_soc: float) -> ChargingStrategy: ...
    @staticmethod
    def nightly(
        off_peak_start_hour: float, off_peak_end_hour: float, target_soc: float
    ) -> ChargingStrategy: ...
    @staticmethod
    def low_soc(threshold: float, target_soc: float) -> ChargingStrategy: ...
    @staticmethod
    def quick_then_wait(partial_soc: float) -> ChargingStrategy: ...
    @staticmethod
    def pre_departure(
        target_soc: float, departure_schedule: list[DepartureConstraint] | None = None
    ) -> ChargingStrategy: ...
    @staticmethod
    def tou_aware(
        target_soc: float,
        departure_schedule: list[DepartureConstraint] | None = None,
        charge_buffer_hours: float = 2.0,
    ) -> ChargingStrategy: ...
    @staticmethod
    def v2h(discharge_threshold_soc: float, min_soc: float) -> ChargingStrategy: ...
    @staticmethod
    def v2g(
        *, min_soc: float, max_export_w: float, price_threshold: float
    ) -> ChargingStrategy: ...
    @staticmethod
    def solar_surplus(
        *, min_charge_rate_w: float, departure_schedule: list[DepartureConstraint] | None = None
    ) -> ChargingStrategy: ...
    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...

class GridExportRule:
    SolarOnly: GridExportRule
    Unrestricted: GridExportRule
    Disabled: GridExportRule
    @staticmethod
    def solar_only() -> GridExportRule: ...
    @staticmethod
    def unrestricted() -> GridExportRule: ...
    @staticmethod
    def disabled() -> GridExportRule: ...
    @staticmethod
    def from_str(name: str) -> GridExportRule: ...
    def __repr__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class IslandTransfer:
    @staticmethod
    def step_lag() -> IslandTransfer: ...
    @staticmethod
    def immediate(switchover_ms: float) -> IslandTransfer: ...
    @property
    def switchover_ms(self) -> float | None: ...
    @property
    def is_immediate(self) -> bool: ...
    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class StormWatchTrigger:
    @staticmethod
    def manual_enable() -> StormWatchTrigger: ...
    @staticmethod
    def weather_signal(
        wind_speed_threshold_m_s: float = ...,
        wind_speed_deactivation_threshold_m_s: float = ...,
    ) -> StormWatchTrigger: ...
    @property
    def is_manual(self) -> bool: ...
    @property
    def wind_speed_threshold_m_s(self) -> float: ...
    @property
    def wind_speed_deactivation_threshold_m_s(self) -> float: ...
    def __repr__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class RoofShape:
    Gable: RoofShape
    Hip: RoofShape
    Flat: RoofShape
    FlatEastWest: RoofShape
    def __repr__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class BmsAction:
    @staticmethod
    def charge(rate_fraction: float = 1.0) -> BmsAction: ...
    @staticmethod
    def discharge(rate_fraction: float = 1.0) -> BmsAction: ...
    @staticmethod
    def idle() -> BmsAction: ...
    @staticmethod
    def hold(target_soc: float = 0.5) -> BmsAction: ...
    def __repr__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...

class BmsScheduleWindow:
    def __init__(
        self,
        day: str,
        start_minute: int,
        end_minute: int,
        action: BmsAction,
    ) -> None: ...
    @property
    def day(self) -> str: ...
    @property
    def start_minute(self) -> int: ...
    @property
    def end_minute(self) -> int: ...
    @property
    def action(self) -> BmsAction: ...
    def __repr__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...

class BmsMode:
    @staticmethod
    def self_consumption(
        *,
        min_soc: float = 0.1,
        max_soc: float = 1.0,
        solar_only_charging: bool = False,
        surplus_deadband_w: float = 0.0,
    ) -> BmsMode: ...
    @staticmethod
    def time_of_use_optimization(
        reserve_soc: float = 0.2,
        charge_threshold_percentile: float = 25.0,
        discharge_threshold_percentile: float = 75.0,
        solar_only_charging: bool = False,
        price_deadband: float = 0.0,
        min_duration_steps: int | None = None,
    ) -> BmsMode:
        """Price percentiles use the published ``[0, 100]`` scale (as
        ``numpy.percentile``); the extension converts them to the internal
        ``[0, 1]`` fraction once at the boundary. ``charge_threshold_percentile``
        must not exceed ``discharge_threshold_percentile``."""
        ...
    @staticmethod
    def backup_reserve(
        target_soc: float = 0.8,
        charge_from_grid: bool = True,
        charge_rate_fraction: float = 1.0,
        soc_deadband: float = 0.0,
    ) -> BmsMode: ...
    @staticmethod
    def demand_response(
        base_mode: BmsMode,
        dr_discharge_rate: float = 1.0,
        min_soc_during_dr: float = 0.1,
        dr_deactivation_multiplier: float = 0.0,
        min_duration_steps: int | None = None,
    ) -> BmsMode: ...
    @staticmethod
    def scheduled(windows: list[BmsScheduleWindow]) -> BmsMode: ...
    @staticmethod
    def storm_watch(
        target_soc: float = 1.0,
        trigger: str = "manual",
        base_mode: BmsMode | None = None,
        wind_speed_threshold_m_s: float = 25.0,
        wind_speed_deactivation_threshold_m_s: float = 0.0,
        min_duration_steps: int | None = None,
    ) -> BmsMode: ...
    @staticmethod
    def manual() -> BmsMode: ...
    def __repr__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...

# ---------------------------------------------------------------------------
# Control signals
# ---------------------------------------------------------------------------

class ControlSignal:
    @staticmethod
    def power_setpoint(
        *,
        active_power_w: float,
        reactive_power_var: float | None = ...,
        min_soc: float | None = ...,
        max_soc: float | None = ...,
    ) -> ControlSignal: ...
    @staticmethod
    def thermal_setpoint(
        heat_c: float | None = ...,
        cool_c: float | None = ...,
        deadband_c: float | None = ...,
    ) -> ControlSignal: ...
    @staticmethod
    def thermal_setpoint_release() -> ControlSignal: ...
    @staticmethod
    def thermal_setpoint_delta(
        heating_delta_c: float | None = ...,
        cooling_delta_c: float | None = ...,
    ) -> ControlSignal: ...
    @staticmethod
    def soc_target(
        target: float,
        min: float | None = ...,
        max: float | None = ...,
    ) -> ControlSignal: ...
    @staticmethod
    def humidity_setpoint(
        target_rh: float,
        min_rh: float | None = ...,
        max_rh: float | None = ...,
    ) -> ControlSignal: ...
    @staticmethod
    def power_limit(
        *,
        max_power_w: float,
        ramp_rate_w_per_s: float | None = ...,
    ) -> ControlSignal: ...
    @staticmethod
    def duty_cycle(
        on_fraction: float,
        period_s: float | None = ...,
        component: DutyCycleComponent | None = ...,
    ) -> ControlSignal: ...
    @staticmethod
    def grid_connect(connected: bool) -> ControlSignal: ...
    @staticmethod
    def self_consumption(enabled: bool, solar_only_charging: bool) -> ControlSignal: ...
    @staticmethod
    def curtailment_percent(percent: float) -> ControlSignal: ...
    @staticmethod
    def reactive_setpoint(*, var: float) -> ControlSignal: ...
    @staticmethod
    def reactive_mode_release() -> ControlSignal: ...
    @staticmethod
    def power_factor_setpoint(power_factor: float) -> ControlSignal: ...
    @staticmethod
    def inverter_priority_mode(priority: InverterPriority) -> ControlSignal: ...
    @staticmethod
    def protocol_native(protocol_id: int, payload: bytes) -> ControlSignal: ...
    @staticmethod
    def ideal_capacity_mode_override(mode: IdealCapacityMode) -> ControlSignal: ...
    @staticmethod
    def ideal_capacity_mode_override_str(mode: str) -> ControlSignal: ...
    @staticmethod
    def ideal_capacity(capacity_w: float) -> ControlSignal: ...
    @staticmethod
    def ideal_capacity_for_zone(
        zone: int, capacity_w: float, degraded: bool = ...
    ) -> ControlSignal: ...
    @staticmethod
    def zone_thermal_setpoint(
        zone: int,
        heat_c: float | None = ...,
        cool_c: float | None = ...,
        deadband_c: float | None = ...,
    ) -> ControlSignal: ...
    @staticmethod
    def zone_thermal_setpoint_delta(
        zone: int,
        heating_delta_c: float | None = ...,
        cooling_delta_c: float | None = ...,
    ) -> ControlSignal: ...
    @staticmethod
    def zone_mode_override(zone: int, mode: Mode | None) -> ControlSignal: ...
    @staticmethod
    def load_fraction(fraction: float) -> ControlSignal: ...
    @staticmethod
    def usage_multiplier(multiplier: float) -> ControlSignal: ...
    @staticmethod
    def mode_override(mode: Mode) -> ControlSignal: ...
    @staticmethod
    def mode_override_str(mode: str) -> ControlSignal: ...
    @staticmethod
    def mode_override_release() -> ControlSignal: ...
    @staticmethod
    def demand_response(
        level: DRLevel, duration_s: float | None = ...
    ) -> ControlSignal: ...
    @staticmethod
    def demand_response_str(
        level: str, duration_s: float | None = ...
    ) -> ControlSignal: ...
    @staticmethod
    def ev_plug_in(state: EvConnectionState) -> ControlSignal: ...
    @staticmethod
    def ev_drive(*, energy_j: float) -> ControlSignal: ...
    @staticmethod
    def ev_away_charge(*, power_w: float) -> ControlSignal: ...
    @staticmethod
    def ev_set_ready_by(departure_hour: float, target_soc: float) -> ControlSignal: ...
    @staticmethod
    def ev_clear_ready_by() -> ControlSignal: ...
    @staticmethod
    def max_capacity_fraction(fraction: float) -> ControlSignal: ...
    @staticmethod
    def event_delay(delay_s: float) -> ControlSignal: ...
    @classmethod
    def from_dict(cls, d: dict[str, Any]) -> ControlSignal: ...
    def to_dict(self) -> dict[str, Any]: ...
    def __repr__(self) -> str: ...

# ---------------------------------------------------------------------------
# Actor system
# ---------------------------------------------------------------------------

class Priority:
    Schedule: Priority
    Grid: Priority
    UserOverride: Priority
    Safety: Priority

    @staticmethod
    def schedule() -> Priority: ...
    @staticmethod
    def user_override() -> Priority: ...
    @staticmethod
    def grid() -> Priority: ...
    @staticmethod
    def safety() -> Priority: ...
    @staticmethod
    def from_str(name: str) -> Priority: ...
    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class Signal:
    """A dispatched control signal, inspectable and pattern-matchable.

    Each variant is a nested class, so ``match signal: case
    Signal.PowerSetpoint(active_power_w=w):`` narrows the subject.
    """

    class ThermalSetpoint(Signal):
        __match_args__: tuple[
            Literal["heating_c"], Literal["cooling_c"], Literal["deadband_c"]
        ]
        heating_c: float | None
        cooling_c: float | None
        deadband_c: float | None

    class ThermalSetpointDelta(Signal):
        __match_args__: tuple[Literal["heating_delta_c"], Literal["cooling_delta_c"]]
        heating_delta_c: float | None
        cooling_delta_c: float | None

    class ModeOverride(Signal):
        __match_args__: tuple[Literal["mode"]]
        mode: Mode

    class ModeOverrideRelease(Signal): ...

    class LoadFraction(Signal):
        __match_args__: tuple[Literal["fraction"]]
        fraction: float

    class UsageMultiplier(Signal):
        __match_args__: tuple[Literal["multiplier"]]
        multiplier: float

    class PowerLimit(Signal):
        __match_args__: tuple[Literal["max_power_w"], Literal["ramp_rate_w_per_s"]]
        max_power_w: float
        ramp_rate_w_per_s: float | None

    class PowerSetpoint(Signal):
        __match_args__: tuple[
            Literal["active_power_w"],
            Literal["reactive_power_var"],
            Literal["min_soc"],
            Literal["max_soc"],
        ]
        active_power_w: float
        reactive_power_var: float | None
        min_soc: float | None
        max_soc: float | None

    class SOCTarget(Signal):
        __match_args__: tuple[Literal["target_soc"], Literal["min_soc"], Literal["max_soc"]]
        target_soc: float
        min_soc: float | None
        max_soc: float | None

    class DutyCycle(Signal):
        __match_args__: tuple[
            Literal["on_fraction"], Literal["period_s"], Literal["component"]
        ]
        on_fraction: float
        period_s: float | None
        component: DutyCycleComponent | None

    class DemandResponse(Signal):
        __match_args__: tuple[Literal["level"], Literal["duration_s"]]
        level: DRLevel
        duration_s: float | None

    class IdealCapacity(Signal):
        __match_args__: tuple[Literal["capacity_w"], Literal["degraded"]]
        capacity_w: float
        degraded: bool

    class EvPlugIn(Signal):
        __match_args__: tuple[Literal["state"]]
        state: EvConnectionState

    class EvDrive(Signal):
        __match_args__: tuple[Literal["energy_j"]]
        energy_j: float

    class EvSetReadyBy(Signal):
        __match_args__: tuple[Literal["departure_hour"], Literal["target_soc"]]
        departure_hour: float
        target_soc: float

    class EvClearReadyBy(Signal): ...

    class EvAwayCharge(Signal):
        __match_args__: tuple[Literal["power_w"]]
        power_w: float

    class EventDelay(Signal):
        __match_args__: tuple[Literal["delay_s"]]
        delay_s: float

    class HumiditySetpoint(Signal):
        __match_args__: tuple[Literal["target_rh"], Literal["min_rh"], Literal["max_rh"]]
        target_rh: float
        min_rh: float | None
        max_rh: float | None

    class GridConnect(Signal):
        __match_args__: tuple[Literal["connected"]]
        connected: bool

    class SelfConsumption(Signal):
        __match_args__: tuple[Literal["enabled"], Literal["solar_only_charging"]]
        enabled: bool
        solar_only_charging: bool

    class ProtocolNative(Signal):
        __match_args__: tuple[Literal["protocol_id"], Literal["payload"]]
        protocol_id: int
        payload: bytes

    class CurtailmentPercent(Signal):
        __match_args__: tuple[Literal["percent"]]
        percent: float

    class ReactiveSetpoint(Signal):
        __match_args__: tuple[Literal["var"]]
        var: float

    class ReactiveModeRelease(Signal): ...

    class PowerFactorSetpoint(Signal):
        __match_args__: tuple[Literal["power_factor"]]
        power_factor: float

    class InverterPriorityMode(Signal):
        __match_args__: tuple[Literal["priority"]]
        priority: InverterPriority

    class IdealCapacityModeOverride(Signal):
        __match_args__: tuple[Literal["mode"]]
        mode: IdealCapacityMode

    class MaxCapacityFraction(Signal):
        __match_args__: tuple[Literal["fraction"]]
        fraction: float

    class ChargePowerLimit(Signal):
        __match_args__: tuple[Literal["max_charge_w"]]
        max_charge_w: float | None

    class NonHvacZoneInput(Signal):
        __match_args__: tuple[Literal["zone"], Literal["watts"]]
        zone: int
        watts: float

    class IdealCapacityForZone(Signal):
        __match_args__: tuple[Literal["zone"], Literal["capacity_w"], Literal["degraded"]]
        zone: int
        capacity_w: float
        degraded: bool

    class ZoneThermalSetpoint(Signal):
        __match_args__: tuple[
            Literal["zone"],
            Literal["heating_c"],
            Literal["cooling_c"],
            Literal["deadband_c"],
        ]
        zone: int
        heating_c: float | None
        cooling_c: float | None
        deadband_c: float | None

    class ZoneThermalSetpointDelta(Signal):
        __match_args__: tuple[
            Literal["zone"], Literal["heating_delta_c"], Literal["cooling_delta_c"]
        ]
        zone: int
        heating_delta_c: float | None
        cooling_delta_c: float | None

    class ZoneModeOverride(Signal):
        __match_args__: tuple[Literal["zone"], Literal["mode"]]
        zone: int
        mode: Mode | None

    @staticmethod
    def thermal_setpoint(
        heating_c: float | None = ...,
        cooling_c: float | None = ...,
        deadband_c: float | None = ...,
    ) -> Signal: ...
    @staticmethod
    def thermal_setpoint_release() -> Signal: ...
    @staticmethod
    def thermal_setpoint_delta(
        heating_delta_c: float | None = ...,
        cooling_delta_c: float | None = ...,
    ) -> Signal: ...
    @staticmethod
    def mode_override(mode: Mode) -> Signal: ...
    @staticmethod
    def mode_override_release() -> Signal: ...
    @staticmethod
    def load_fraction(fraction: float) -> Signal: ...
    @staticmethod
    def usage_multiplier(multiplier: float) -> Signal: ...
    @staticmethod
    def power_limit(
        *,
        max_power_w: float,
        ramp_rate_w_per_s: float | None = ...,
    ) -> Signal: ...
    @staticmethod
    def power_setpoint(
        *,
        active_power_w: float,
        reactive_power_var: float | None = ...,
        min_soc: float | None = ...,
        max_soc: float | None = ...,
    ) -> Signal: ...
    @staticmethod
    def soc_target(
        target_soc: float,
        min_soc: float | None = ...,
        max_soc: float | None = ...,
    ) -> Signal: ...
    @staticmethod
    def duty_cycle(
        on_fraction: float,
        period_s: float | None = ...,
        component: DutyCycleComponent | None = ...,
    ) -> Signal: ...
    @staticmethod
    def demand_response(level: DRLevel, duration_s: float | None = ...) -> Signal: ...
    @staticmethod
    def ideal_capacity(capacity_w: float) -> Signal: ...
    @staticmethod
    def ev_plug_in(state: EvConnectionState) -> Signal: ...
    @staticmethod
    def ev_drive(*, energy_j: float) -> Signal: ...
    @staticmethod
    def ev_set_ready_by(departure_hour: float, target_soc: float) -> Signal: ...
    @staticmethod
    def ev_clear_ready_by() -> Signal: ...
    @staticmethod
    def ev_away_charge(*, power_w: float) -> Signal: ...
    @staticmethod
    def event_delay(delay_s: float) -> Signal: ...
    @staticmethod
    def humidity_setpoint(
        target_rh: float,
        min_rh: float | None = ...,
        max_rh: float | None = ...,
    ) -> Signal: ...
    @staticmethod
    def grid_connect(connected: bool) -> Signal: ...
    @staticmethod
    def self_consumption(enabled: bool, solar_only_charging: bool) -> Signal: ...
    @staticmethod
    def protocol_native(protocol_id: int, payload: bytes) -> Signal: ...
    @staticmethod
    def curtailment_percent(percent: float) -> Signal: ...
    @staticmethod
    def reactive_setpoint(*, var: float) -> Signal: ...
    @staticmethod
    def reactive_mode_release() -> Signal: ...
    @staticmethod
    def power_factor_setpoint(power_factor: float) -> Signal: ...
    @staticmethod
    def inverter_priority_mode(priority: InverterPriority) -> Signal: ...
    @staticmethod
    def ideal_capacity_mode_override(mode: IdealCapacityMode) -> Signal: ...
    @staticmethod
    def max_capacity_fraction(fraction: float) -> Signal: ...
    @staticmethod
    def charge_power_limit(max_charge_w: float | None = ...) -> Signal: ...
    @staticmethod
    def non_hvac_zone_input(zone: int, watts: float) -> Signal: ...
    @staticmethod
    def ideal_capacity_for_zone(zone: int, capacity_w: float, degraded: bool = ...) -> Signal: ...
    @staticmethod
    def zone_thermal_setpoint(
        zone: int,
        heating_c: float | None = ...,
        cooling_c: float | None = ...,
        deadband_c: float | None = ...,
    ) -> Signal: ...
    @staticmethod
    def zone_thermal_setpoint_delta(
        zone: int,
        heating_delta_c: float | None = ...,
        cooling_delta_c: float | None = ...,
    ) -> Signal: ...
    @staticmethod
    def zone_mode_override(zone: int, mode: Mode | None) -> Signal: ...
    def __repr__(self) -> str: ...

class DispatchRequest:
    @property
    def target(self) -> str: ...
    @property
    def signal(self) -> Signal: ...
    @property
    def priority(self) -> Priority: ...
    @staticmethod
    def thermal_setpoint(
        target: str,
        heating_c: float | None = ...,
        cooling_c: float | None = ...,
        deadband_c: float | None = ...,
        priority: Priority | None = ...,
    ) -> DispatchRequest: ...
    @staticmethod
    def thermal_setpoint_delta(
        target: str,
        heating_delta_c: float | None = ...,
        cooling_delta_c: float | None = ...,
        priority: Priority | None = ...,
    ) -> DispatchRequest: ...
    @staticmethod
    def mode_override(
        target: str, mode: Mode, priority: Priority | None = ...
    ) -> DispatchRequest: ...
    @staticmethod
    def load_fraction(
        target: str, fraction: float, priority: Priority | None = ...
    ) -> DispatchRequest: ...
    @staticmethod
    def usage_multiplier(
        target: str, multiplier: float, priority: Priority | None = ...
    ) -> DispatchRequest: ...
    @staticmethod
    def power_limit(
        target: str,
        *,
        max_power_w: float,
        ramp_rate_w_per_s: float | None = ...,
        priority: Priority | None = ...,
    ) -> DispatchRequest: ...
    @staticmethod
    def power_setpoint(
        target: str,
        *,
        active_power_w: float,
        reactive_power_var: float | None = ...,
        min_soc: float | None = ...,
        max_soc: float | None = ...,
        priority: Priority | None = ...,
    ) -> DispatchRequest: ...
    @staticmethod
    def soc_target(
        target: str,
        target_soc: float,
        min_soc: float | None = ...,
        max_soc: float | None = ...,
        priority: Priority | None = ...,
    ) -> DispatchRequest: ...
    @staticmethod
    def duty_cycle(
        target: str,
        on_fraction: float,
        period_s: float | None = ...,
        component: DutyCycleComponent | None = ...,
        priority: Priority | None = ...,
    ) -> DispatchRequest: ...
    @staticmethod
    def demand_response(
        target: str,
        level: DRLevel,
        duration_s: float | None = ...,
        priority: Priority | None = ...,
    ) -> DispatchRequest: ...
    @staticmethod
    def ideal_capacity(
        target: str, capacity_w: float, priority: Priority | None = ...
    ) -> DispatchRequest: ...
    @staticmethod
    def ev_plug_in(
        target: str, state: EvConnectionState, priority: Priority | None = ...
    ) -> DispatchRequest: ...
    @staticmethod
    def ev_drive(
        target: str, *, energy_j: float, priority: Priority | None = ...
    ) -> DispatchRequest: ...
    @staticmethod
    def ev_away_charge(
        target: str, *, power_w: float, priority: Priority | None = ...
    ) -> DispatchRequest: ...
    @staticmethod
    def ev_set_ready_by(
        target: str,
        departure_hour: float,
        target_soc: float,
        priority: Priority | None = ...,
    ) -> DispatchRequest: ...
    @staticmethod
    def ev_clear_ready_by(
        target: str, *, priority: Priority | None = ...
    ) -> DispatchRequest: ...
    @staticmethod
    def event_delay(
        target: str, delay_s: float, priority: Priority | None = ...
    ) -> DispatchRequest: ...
    @staticmethod
    def humidity_setpoint(
        target: str,
        target_rh: float,
        min_rh: float | None = ...,
        max_rh: float | None = ...,
        priority: Priority | None = ...,
    ) -> DispatchRequest: ...
    @staticmethod
    def grid_connect(
        target: str, connected: bool, priority: Priority | None = ...
    ) -> DispatchRequest: ...
    @staticmethod
    def self_consumption(
        target: str,
        enabled: bool,
        solar_only_charging: bool,
        priority: Priority | None = ...,
    ) -> DispatchRequest: ...
    @staticmethod
    def protocol_native(
        target: str,
        protocol_id: int,
        payload: bytes,
        priority: Priority | None = ...,
    ) -> DispatchRequest: ...
    @staticmethod
    def curtailment_percent(
        target: str, percent: float, priority: Priority | None = ...
    ) -> DispatchRequest: ...
    @staticmethod
    def reactive_setpoint(
        target: str, *, var: float, priority: Priority | None = ...
    ) -> DispatchRequest: ...
    @staticmethod
    def reactive_mode_release(
        target: str, priority: Priority | None = ...
    ) -> DispatchRequest: ...
    @staticmethod
    def power_factor_setpoint(
        target: str, power_factor: float, priority: Priority | None = ...
    ) -> DispatchRequest: ...
    @staticmethod
    def inverter_priority_mode(
        target: str,
        priority_enum: InverterPriority,
        priority: Priority | None = ...,
    ) -> DispatchRequest: ...
    @staticmethod
    def ideal_capacity_mode_override(
        target: str, mode: IdealCapacityMode, priority: Priority | None = ...
    ) -> DispatchRequest: ...
    @staticmethod
    def max_capacity_fraction(
        target: str, fraction: float, priority: Priority | None = ...
    ) -> DispatchRequest: ...
    def __repr__(self) -> str: ...

class OutputVariable:
    """One declared output variable of a Python actor.

    Returned from ``Actor.output_variables()``; the declared surface the
    output catalogue and the actor's sealed telemetry are built from.
    ``unit`` must be a ``Unit`` symbol (``"kW"``, ``"C"``, ``"count"``,
    ...). ``aggregation`` defaults to the rule the kind takes and is
    required for ``kind="quantity"`` (``"sum"``, ``"mean"`` or ``"last"``).
    ``across_homes`` (``"sum"`` or ``"mean"``) is required exactly for
    ``kind="quantity"``; ``labels`` (a list of strings decoding the codes)
    exactly for ``kind="enum"``.
    """

    def __init__(
        self,
        name: str,
        unit: str,
        kind: str,
        aggregation: str | None = None,
        across_homes: str | None = None,
        sampling: str = "interval_mean",
        nullable: bool = False,
        labels: list[str] | None = None,
        description: str = "",
    ) -> None: ...
    @property
    def name(self) -> str: ...
    @property
    def unit(self) -> str: ...
    @property
    def kind(self) -> str: ...
    @property
    def aggregation(self) -> str | None: ...
    @property
    def across_homes(self) -> str | None: ...
    @property
    def sampling(self) -> str: ...
    @property
    def nullable(self) -> bool: ...
    @property
    def labels(self) -> list[str] | None: ...
    @property
    def description(self) -> str: ...
    def __repr__(self) -> str: ...


class Actor:
    def __init__(self) -> None: ...
    @property
    def name(self) -> str: ...
    @name.setter
    def name(self, value: str) -> None: ...
    @abstractmethod
    def decide(self, env: dict[str, Any]) -> list[DispatchRequest]: ...
    def output_variables(self) -> list[OutputVariable]:
        """The declared output variables; override to declare. Read once by
        ``Dwelling.add_actor``."""
        ...
    def set_output(self, name: str, value: float) -> None:
        """Publishes one declared output variable's value for this step.

        Raises ``KeyError`` for an undeclared name at once; the attempted
        publication still fails the step naming the actor and the key.
        """
        ...
    def save_state(self) -> bytes:
        """The actor's mutable decision state, serialized. The default
        actor carries none (empty bytes); a stateful actor overrides this
        and ``load_state`` with the matching read."""
        ...
    def load_state(self, state: bytes) -> None:
        """Restores what ``save_state`` serialized. The default accepts
        only an empty blob: a non-empty one is refused, since the actor
        saved state it cannot restore."""
        ...
    def checkpoint_version(self) -> int:
        """The schema version of the blob ``save_state`` returns; bump when
        the serialized shape changes. Read once at registration."""
        ...

# ---------------------------------------------------------------------------
# Telemetry
# ---------------------------------------------------------------------------

class ObservationPlan:
    """The frozen per-step observation layout: every field of an
    environment's field list resolved once, at plan build, to a typed
    source, failing there on an unknown field and naming it. Every step
    reads through the plan into a caller-owned buffer, the values and NaN
    handling ``to_observation_vec`` reports."""

    @property
    def n_fields(self) -> int: ...
    @property
    def fields(self) -> list[str]: ...
    @property
    def field_units(self) -> list[str]: ...

class Telemetry:
    def zone(self) -> TelemetryZoneDict:
        """The per-zone vectors as a ``TelemetryZoneDict``, aligned
        index-for-index in ascending zone-id order: ``names``, ``ids``,
        ``zone_types`` and ``is_conditioned`` describe each zone,
        ``temperature_c``, ``setpoint_heat_c``, ``setpoint_cool_c`` and
        ``energy_balance_residuals`` carry its values, and ``outdoor_temp_c``
        and ``outdoor_humidity_ratio`` are scalars."""
    def equipment(self) -> TelemetryEquipmentDict:
        """The per-equipment vectors as a ``TelemetryEquipmentDict``, aligned
        index-for-index with ``names``: ``modes``, ``soc``, ``power_w``,
        ``der1547_tripped`` and ``remote_dr_addressable`` (1.0 addressable,
        0.0 not addressable, NaN for unspecified HVAC and non-HVAC).
        Non-authoritative diagnostics; use ``Dwelling.equipment()[i].core_output``
        for simulation-critical typed values."""
    def actors(self) -> dict[str, Any]: ...
    @property
    def dr_non_addressable_signals(self) -> float:
        """The transient per-step count of matched HVAC units skipped during
        broadcast active demand-response dispatch because the unit is not
        remote DR addressable. Resets on assembly, warm-up restore, checkpoint
        restore, and each step."""
        ...
    @property
    def timestep_index(self) -> int: ...
    @property
    def initialized(self) -> bool: ...
    @property
    def current_time(self) -> datetime.datetime: ...
    @property
    def schedule_row(self) -> int | None: ...
    @property
    def occupants_present(self) -> float: ...
    @property
    def total_power_w(self) -> float: ...
    @property
    def gas_power_w(self) -> float: ...
    @property
    def reactive_power_var(self) -> float: ...
    @property
    def panel_headroom_w(self) -> float:
        """Instantaneous active-power headroom [W] below the declared panel
        capacity at fixed reactive power: the further unity-power-factor
        import before the apparent-power circle is reached. ``NaN`` before
        the first completed step, without a declared main breaker, or on
        negative or non-finite inputs (even during a utility outage);
        otherwise exactly ``0.0`` during a raw utility outage
        (``voltage_pu == 0.0``), and ``NaN`` when ``|Q|`` exceeds the
        capacity."""
        ...
    @property
    def panel_headroom_va(self) -> float:
        """Instantaneous apparent-power headroom [VA] below the declared
        panel capacity: capacity minus ``hypot(P, Q)``, negative on import,
        export or reactive overload. ``NaN`` before the first completed
        step, without a declared main breaker, or on negative or non-finite
        inputs (even during a utility outage); otherwise exactly ``0.0``
        during a raw utility outage (``voltage_pu == 0.0``)."""
        ...
    @property
    def grid_interchange_w(self) -> float: ...
    @property
    def islanded(self) -> bool: ...
    @property
    def bus_voltage_pu(self) -> float: ...
    @property
    def grid_frequency_hz(self) -> float:
        """The instantaneous grid frequency [Hz] the step ran at: the
        declared service frequency or a runtime ``set_frequency``
        disturbance."""
        ...
    @property
    def nominal_frequency_hz(self) -> float:
        """The declared nominal service frequency [Hz], invariant under
        runtime frequency disturbances."""
        ...
    @property
    def island_unserved_w(self) -> float: ...
    @property
    def island_excess_w(self) -> float: ...
    def __repr__(self) -> str: ...

class CoreOutput:
    """One step's typed equipment output.

    ``electric_w`` is a non-negative magnitude for ``"consumption"`` and
    ``"generation"``, or a signed net for ``"bidirectional"``; the
    ``electric_w`` getter always reports the signed net.
    Non-finite floats and incompatible combinations (``reactive_power_var``
    without ``electric_w``, a ``fuel_w`` without its ``fuel_type``) are
    rejected at construction.
    """

    def __init__(
        self,
        electric_w: float | None = None,
        electric_convention: Literal["consumption", "generation", "bidirectional"] = "consumption",
        reactive_power_var: float | None = None,
        fuel_w: float | None = None,
        fuel_type: FuelType | None = None,
        operating_mode: Mode | None = None,
        soc: float | None = None,
        thermal_output_w: float | None = None,
        sensible_cooling_w: float | None = None,
        latent_cooling_w: float | None = None,
        speed_index: int | None = None,
        setpoint_c: float | None = None,
        cop: float | None = None,
        main_power_w: float | None = None,
    ) -> None: ...
    @property
    def electric_w(self) -> float | None: ...
    @property
    def electric_convention(self) -> str | None: ...
    @property
    def reactive_power_var(self) -> float | None: ...
    @property
    def fuel_w(self) -> float | None: ...
    @property
    def fuel_type(self) -> str | None: ...
    @property
    def operating_mode(self) -> str | None: ...
    @property
    def soc(self) -> float | None: ...
    @property
    def thermal_output_w(self) -> float | None: ...
    @property
    def sensible_cooling_w(self) -> float | None: ...
    @property
    def latent_cooling_w(self) -> float | None: ...
    @property
    def speed_index(self) -> int | None: ...
    @property
    def setpoint_c(self) -> float | None: ...
    @property
    def cop(self) -> float | None: ...
    @property
    def main_power_w(self) -> float | None: ...
    def __repr__(self) -> str: ...

class Equipment:
    @property
    def name(self) -> str: ...
    @property
    def electrical_bus_id(self) -> int: ...
    @property
    def descriptor(self) -> EquipmentDescriptor: ...
    @property
    def core_output(self) -> CoreOutput: ...
    @property
    def resolved_zip(self) -> dict[str, float | bool] | None: ...
    def telemetry(self) -> dict[str, float]: ...
    def __repr__(self) -> str: ...

# ---------------------------------------------------------------------------
# Equipment introspection
# ---------------------------------------------------------------------------

class TelemetryField:
    """One telemetry channel an equipment declares.

    ``unit`` must be a ``Unit`` symbol; ``aggregation`` defaults to the rule
    the kind takes and is required for ``kind="quantity"``.
    ``across_homes`` is required exactly for ``kind="quantity"``;
    ``enum_labels`` (a list of strings decoding the codes) exactly for
    ``kind="enum"``. Validated through the same parser as
    ``OutputVariable``.
    """

    def __init__(
        self,
        name: str,
        unit: str,
        kind: str,
        aggregation: str | None = None,
        across_homes: str | None = None,
        sampling: str = "interval_mean",
        nullable: bool = False,
        enum_labels: list[str] | None = None,
        description: str = "",
    ) -> None: ...
    @property
    def name(self) -> str: ...
    @property
    def unit(self) -> str: ...
    @property
    def kind(self) -> str: ...
    @property
    def aggregation(self) -> str | None: ...
    @property
    def across_homes(self) -> str | None: ...
    @property
    def sampling(self) -> str: ...
    @property
    def nullable(self) -> bool: ...
    @property
    def enum_labels(self) -> list[str] | None: ...
    @property
    def description(self) -> str: ...
    def __repr__(self) -> str: ...

class EquipmentDescriptor:
    """One equipment's static metadata.

    The engine assigns the final id at registration, so a declaration
    carries the unassigned sentinel 0. ``REACTIVE`` requires ``ELECTRIC``
    and ``FUEL`` requires a fuel type other than ``NoFuel``; an incompatible
    combination is rejected at construction.
    """

    def __init__(
        self,
        name: str,
        end_use: EndUse,
        equipment_type: str,
        fuel_type: FuelType | None = None,
        stage: ExecutionStage | None = None,
        zone: int | None = None,
        control_capabilities: ControlCapabilities | None = None,
        core_capabilities: CoreCapabilities | None = None,
        telemetry_fields: list[TelemetryField] | None = None,
        zone_type: str | None = None,
    ) -> None: ...
    @property
    def id(self) -> int: ...
    @property
    def name(self) -> str: ...
    @property
    def end_use(self) -> EndUse: ...
    @property
    def equipment_type(self) -> str: ...
    @property
    def zone(self) -> int | None: ...
    @property
    def fuel_type(self) -> FuelType: ...
    @property
    def stage(self) -> ExecutionStage: ...
    @property
    def control_capabilities(self) -> ControlCapabilities: ...
    @property
    def core_capabilities(self) -> CoreCapabilities: ...
    @property
    def zone_type(self) -> str | None: ...
    @property
    def telemetry_fields(self) -> list[TelemetryField]: ...
    def __repr__(self) -> str: ...

class PortDeclaration:
    """One port a custom equipment declares.

    The constructors only build valid declarations: a thermal or humidity
    port always names its zone, an electrical port its bus (0 is the main
    utility service bus).
    """

    @staticmethod
    def electrical(bus_id: int = 0) -> PortDeclaration: ...
    @staticmethod
    def thermal(zone: int) -> PortDeclaration: ...
    @staticmethod
    def humidity(zone: int) -> PortDeclaration: ...
    @staticmethod
    def fuel() -> PortDeclaration: ...
    @staticmethod
    def fluid(loop_id: int, fluid_type: FluidType, node_id: int = 0) -> PortDeclaration: ...
    @staticmethod
    def custom(domain_id: int) -> PortDeclaration: ...
    @property
    def port_type(self) -> PortType: ...
    @property
    def zone(self) -> int | None: ...
    @property
    def loop_id(self) -> int | None: ...
    @property
    def domain_id(self) -> int | None: ...
    @property
    def fluid_type(self) -> FluidType | None: ...
    @property
    def fluid_node_id(self) -> int | None: ...
    @property
    def electrical_bus_id(self) -> int | None: ...
    def __repr__(self) -> str: ...

# ---------------------------------------------------------------------------
# Python-implemented custom equipment
# ---------------------------------------------------------------------------

class EnvironmentView:
    """The frozen, typed environment a custom equipment's hooks read."""

    @property
    def zones(self) -> tuple[ZoneView, ...]: ...
    def zone(self, zone_id: int) -> ZoneView: ...
    @property
    def weather(self) -> WeatherView: ...
    @property
    def grid(self) -> GridView: ...
    @property
    def electrical(self) -> ElectricalSummaryView: ...
    @property
    def price_signal(self) -> PriceSignalView: ...
    @property
    def current_time(self) -> datetime.datetime: ...
    @property
    def time_res_s(self) -> float: ...

class ZoneView:
    """A frozen view of one zone's state."""

    @property
    def zone_id(self) -> int: ...
    @property
    def temp_c(self) -> float: ...
    @property
    def humidity_ratio(self) -> float: ...
    @property
    def volume_m3(self) -> float: ...
    @property
    def relative_humidity(self) -> float: ...
    @property
    def wet_bulb_c(self) -> float: ...
    def __repr__(self) -> str: ...

class WeatherView:
    """A frozen view of the outdoor weather state."""

    @property
    def outdoor_temp_c(self) -> float: ...
    @property
    def outdoor_humidity_ratio(self) -> float: ...
    @property
    def outdoor_wet_bulb_c(self) -> float: ...
    @property
    def outdoor_enthalpy_j_kg(self) -> float: ...
    @property
    def wind_speed_m_s(self) -> float: ...
    @property
    def wind_dir_deg(self) -> float: ...
    @property
    def ground_temp_c(self) -> float: ...
    @property
    def sky_temp_c(self) -> float: ...
    @property
    def pressure_kpa(self) -> float: ...
    @property
    def ghi_w_m2(self) -> float: ...
    @property
    def dni_w_m2(self) -> float: ...
    @property
    def dhi_w_m2(self) -> float: ...
    @property
    def solar_altitude_deg(self) -> float: ...
    @property
    def solar_azimuth_deg(self) -> float: ...
    @property
    def mains_temp_c(self) -> float: ...

class GridView:
    """A frozen view of the electrical grid state."""

    @property
    def voltage_pu(self) -> float: ...
    @property
    def frequency_hz(self) -> float: ...
    @property
    def nominal_frequency_hz(self) -> float: ...
    @property
    def islanded(self) -> bool: ...
    def bus_voltage_pu(self, bus_id: int = 0) -> float: ...
    def bus_energized(self, bus_id: int = 0) -> bool: ...

class ElectricalSummaryView:
    """A frozen view of the prior step's electrical summary."""

    @property
    def pv_generation_w(self) -> float: ...
    @property
    def base_load_w(self) -> float: ...
    @property
    def net_grid_w(self) -> float: ...
    @property
    def battery_power_w(self) -> float: ...
    @property
    def ev_power_w(self) -> float: ...
    @property
    def actual_pv_w(self) -> float: ...

class PriceSignalView:
    """A frozen view of the tariff and greenhouse-gas signals."""

    @property
    def electricity_price(self) -> float | None: ...
    @property
    def export_price(self) -> float | None: ...
    @property
    def ghg_intensity(self) -> float | None: ...

class EquipmentInitContext:
    """The context a custom equipment's ``init`` hook reads."""

    @property
    def equipment_id(self) -> int: ...
    @property
    def name(self) -> str: ...
    @property
    def zone(self) -> int | None: ...
    @property
    def electrical_bus_id(self) -> int: ...
    @property
    def zone_ids(self) -> list[int]: ...
    @property
    def nominal_voltage_v(self) -> float: ...
    @property
    def nominal_frequency_hz(self) -> float: ...
    @property
    def rng_seed(self) -> bytes | None: ...

class StepPorts:
    """The transactional handle a custom equipment's ``step`` writes
    through. Contributions are staged and committed only when the whole
    hook succeeded; a leaked handle refuses writes after the step returns."""

    def add_electrical(
        self, active_power_w: float, reactive_power_var: float = 0.0, *, bus_id: int = 0
    ) -> None: ...
    def add_thermal(
        self,
        zone: int,
        *,
        sensible_w: float = 0.0,
        radiant_w: float = 0.0,
        latent_w: float = 0.0,
        category: ThermalCategory = ...,
    ) -> None: ...
    def add_shortwave(self, zone: int, shortwave_w: float) -> None: ...
    def add_humidity(self, zone: int, moisture_mass_flow_kg_s: float) -> None: ...
    def add_fuel(self, fuel_type: FuelType, consumption_w: float) -> None: ...
    def bus_load_w(self, bus_id: int = 0) -> float: ...
    def bus_generation_w(self, bus_id: int = 0) -> float: ...
    def bus_net_active_w(self, bus_id: int = 0) -> float: ...
    def bus_reactive_var(self, bus_id: int = 0) -> float: ...

class CustomEquipment:
    """A subclassable base class for a Python-implemented physical
    equipment model. Subclasses override ``descriptor`` and ``step`` and
    optionally the remaining hooks."""

    def __init__(self, *args: object, **kwargs: object) -> None: ...
    @property
    def equipment_id(self) -> int: ...
    @property
    def name(self) -> str: ...
    @property
    def zone(self) -> int | None: ...
    @property
    def electrical_bus_id(self) -> int: ...
    def descriptor(self) -> EquipmentDescriptor: ...
    def step(self, env: EnvironmentView, dt_s: float, ports: StepPorts) -> CoreOutput: ...
    def ports(self) -> Sequence[PortDeclaration]: ...
    def init(self, context: EquipmentInitContext) -> CoreOutput | None: ...
    def prepare_control(self, env: EnvironmentView) -> None: ...
    def update_control(self, env: EnvironmentView) -> Mode: ...
    def apply_control(self, signal: Signal) -> None: ...
    def validate_control(self, signal: Signal) -> None: ...
    def validate_electrical_service(
        self, service: ResolvedElectricalServiceDict
    ) -> None:
        """Read-only pre-flight validation of a candidate electrical
        service. Raise an exception to refuse the candidate; the original
        type, arguments and traceback propagate to the caller and the
        dwelling rolls back atomically. An unoverridden hook accepts every
        service without being called."""
        ...
    def save_state(self) -> bytes: ...
    def load_state(self, state: bytes) -> None: ...
    def checkpoint_version(self) -> int: ...
    def uses_rng_stream(self) -> bool: ...
    def reseed(self, seed: bytes) -> None: ...
    def reset_stochastic_state(self) -> None: ...
    def set_output(self, name: str, value: float) -> None: ...
    def clear_output(self, name: str) -> None: ...
    def set_stored_energy_j(self, joules: float | None) -> None: ...
    def __reduce__(self) -> Never: ...

# ---------------------------------------------------------------------------
# Equipment types
# ---------------------------------------------------------------------------

class Battery:
    @property
    def name(self) -> str: ...
    @property
    def capacity_j(self) -> float: ...
    @property
    def max_charge_w(self) -> float | None: ...
    @property
    def max_discharge_w(self) -> float | None: ...
    @property
    def chemistry(self) -> BatteryChemistry | None: ...
    @property
    def initial_soc(self) -> float | None: ...
    @property
    def min_soc(self) -> float | None: ...
    @property
    def max_soc(self) -> float | None: ...
    @property
    def inverter_efficiency(self) -> float | None: ...
    @property
    def charge_efficiency(self) -> float | None: ...
    @property
    def discharge_efficiency(self) -> float | None: ...
    @property
    def power_factor(self) -> float | None: ...
    @property
    def inverter_capacity_va(self) -> float | None: ...
    @property
    def self_discharge_pct_per_day(self) -> float | None: ...
    @property
    def standby_power_w(self) -> float | None: ...
    @property
    def import_limit_w(self) -> float | None: ...
    @property
    def export_limit_w(self) -> float | None: ...
    @property
    def n_series(self) -> int | None: ...
    @property
    def n_parallel(self) -> int | None: ...
    @property
    def cell_resistance_ohm(self) -> float | None: ...
    @property
    def heater_power_w(self) -> float | None: ...
    @property
    def heater_threshold_c(self) -> float | None: ...
    @property
    def min_charge_temp_c(self) -> float | None: ...
    @property
    def full_power_temp_c(self) -> float | None: ...
    @property
    def cell_thermal_mass_j_per_k(self) -> float | None: ...
    @property
    def cell_ua_w_per_k(self) -> float | None: ...
    @property
    def dc_pv(self) -> dict[str, Any] | None: ...
    @property
    def inverter_ac_limit_w(self) -> float | None: ...
    @property
    def dc_dc_efficiency(self) -> float | None: ...
    @property
    def grid_forming(self) -> bool | None: ...
    @property
    def bms_mode(self) -> str | dict[str, Any] | None: ...
    @property
    def grid_export_rule(self) -> str | None: ...
    @property
    def electrical_bus_id(self) -> int | None: ...
    @property
    def backed_buses(self) -> list[int] | None: ...
    @property
    def bypass_mode(self) -> bool: ...
    @property
    def pass_through_limit_w(self) -> float | None: ...
    @property
    def bypass_efficiency(self) -> float | None: ...
    @property
    def bypass_charge_limit_w(self) -> float | None: ...
    @property
    def island_transfer(self) -> IslandTransfer: ...
    def __init__(
        self,
        name: str,
        *,
        capacity_j: float,
        max_charge_w: float | None = ...,
        max_discharge_w: float | None = ...,
        chemistry: BatteryChemistry | None = ...,
        initial_soc: float | None = ...,
        min_soc: float | None = ...,
        max_soc: float | None = ...,
        inverter_efficiency: float | None = ...,
        charge_efficiency: float | None = ...,
        discharge_efficiency: float | None = ...,
        power_factor: float | None = ...,
        inverter_capacity_va: float | None = ...,
        self_discharge_pct_per_day: float | None = ...,
        standby_power_w: float | None = ...,
        import_limit_w: float | None = ...,
        export_limit_w: float | None = ...,
        n_series: int | None = ...,
        n_parallel: int | None = ...,
        cell_resistance_ohm: float | None = ...,
        heater_power_w: float | None = ...,
        heater_threshold_c: float | None = ...,
        min_charge_temp_c: float | None = ...,
        full_power_temp_c: float | None = ...,
        cell_thermal_mass_j_per_k: float | None = ...,
        cell_ua_w_per_k: float | None = ...,
        charging_curve_lut: str | dict[str, Any] | None = ...,
        ocv_table: list[tuple[float, float]] | dict[str, Any] | None = ...,
        uneg_table: list[tuple[float, float]] | dict[str, Any] | None = ...,
        der_1547: Der1547Settings | None = ...,
        dc_pv: dict[str, Any] | None = ...,
        inverter_ac_limit_w: float | None = ...,
        dc_dc_efficiency: float | None = ...,
        grid_forming: bool | None = ...,
        bms_mode: str | dict[str, Any] | None = ...,
        grid_export_rule: str | None = ...,
        electrical_bus_id: int | None = ...,
        backed_buses: list[int] | None = ...,
        bypass_mode: bool = ...,
        pass_through_limit_w: float | None = ...,
        bypass_efficiency: float | None = ...,
        bypass_charge_limit_w: float | None = ...,
        island_transfer: IslandTransfer | None = ...,
    ) -> None: ...
    @staticmethod
    def from_product(
        product_id: BatteryProductId,
        *,
        electrical_bus_id: int | None = ...,
        backed_buses: list[int] | None = ...,
        bypass_mode: bool = ...,
        pass_through_limit_w: float | None = ...,
        bypass_efficiency: float | None = ...,
        bypass_charge_limit_w: float | None = ...,
        island_transfer: IslandTransfer | None = ...,
    ) -> Battery: ...
    @staticmethod
    def by_product_id(
        id: str,
        *,
        electrical_bus_id: int | None = ...,
        backed_buses: list[int] | None = ...,
        bypass_mode: bool = ...,
        pass_through_limit_w: float | None = ...,
        bypass_efficiency: float | None = ...,
        bypass_charge_limit_w: float | None = ...,
        island_transfer: IslandTransfer | None = ...,
    ) -> Battery: ...
    @staticmethod
    def product_catalog() -> list[BatteryProductId]: ...
    @staticmethod
    def tesla_pw3(
        *,
        electrical_bus_id: int | None = ...,
        backed_buses: list[int] | None = ...,
        bypass_mode: bool = ...,
        pass_through_limit_w: float | None = ...,
        bypass_efficiency: float | None = ...,
        bypass_charge_limit_w: float | None = ...,
        island_transfer: IslandTransfer | None = ...,
    ) -> Battery: ...
    @staticmethod
    def tesla_pw2(
        *,
        electrical_bus_id: int | None = ...,
        backed_buses: list[int] | None = ...,
        bypass_mode: bool = ...,
        pass_through_limit_w: float | None = ...,
        bypass_efficiency: float | None = ...,
        bypass_charge_limit_w: float | None = ...,
        island_transfer: IslandTransfer | None = ...,
    ) -> Battery: ...
    @staticmethod
    def tesla_pw2_nca(
        *,
        electrical_bus_id: int | None = ...,
        backed_buses: list[int] | None = ...,
        bypass_mode: bool = ...,
        pass_through_limit_w: float | None = ...,
        bypass_efficiency: float | None = ...,
        bypass_charge_limit_w: float | None = ...,
        island_transfer: IslandTransfer | None = ...,
    ) -> Battery: ...
    @staticmethod
    def tesla_pw3_x2(
        *,
        electrical_bus_id: int | None = ...,
        backed_buses: list[int] | None = ...,
        bypass_mode: bool = ...,
        pass_through_limit_w: float | None = ...,
        bypass_efficiency: float | None = ...,
        bypass_charge_limit_w: float | None = ...,
        island_transfer: IslandTransfer | None = ...,
    ) -> Battery: ...
    @staticmethod
    def enphase_iq5p(
        *,
        electrical_bus_id: int | None = ...,
        backed_buses: list[int] | None = ...,
        bypass_mode: bool = ...,
        pass_through_limit_w: float | None = ...,
        bypass_efficiency: float | None = ...,
        bypass_charge_limit_w: float | None = ...,
        island_transfer: IslandTransfer | None = ...,
    ) -> Battery: ...
    @staticmethod
    def enphase_iq5p_x2(
        *,
        electrical_bus_id: int | None = ...,
        backed_buses: list[int] | None = ...,
        bypass_mode: bool = ...,
        pass_through_limit_w: float | None = ...,
        bypass_efficiency: float | None = ...,
        bypass_charge_limit_w: float | None = ...,
        island_transfer: IslandTransfer | None = ...,
    ) -> Battery: ...
    @staticmethod
    def enphase_iq10c(
        *,
        electrical_bus_id: int | None = ...,
        backed_buses: list[int] | None = ...,
        bypass_mode: bool = ...,
        pass_through_limit_w: float | None = ...,
        bypass_efficiency: float | None = ...,
        bypass_charge_limit_w: float | None = ...,
        island_transfer: IslandTransfer | None = ...,
    ) -> Battery: ...
    @staticmethod
    def franklin_apower(
        *,
        electrical_bus_id: int | None = ...,
        backed_buses: list[int] | None = ...,
        bypass_mode: bool = ...,
        pass_through_limit_w: float | None = ...,
        bypass_efficiency: float | None = ...,
        bypass_charge_limit_w: float | None = ...,
        island_transfer: IslandTransfer | None = ...,
    ) -> Battery: ...
    @staticmethod
    def franklin_apower2(
        *,
        electrical_bus_id: int | None = ...,
        backed_buses: list[int] | None = ...,
        bypass_mode: bool = ...,
        pass_through_limit_w: float | None = ...,
        bypass_efficiency: float | None = ...,
        bypass_charge_limit_w: float | None = ...,
        island_transfer: IslandTransfer | None = ...,
    ) -> Battery: ...
    @staticmethod
    def franklin_apower2_x2(
        *,
        electrical_bus_id: int | None = ...,
        backed_buses: list[int] | None = ...,
        bypass_mode: bool = ...,
        pass_through_limit_w: float | None = ...,
        bypass_efficiency: float | None = ...,
        bypass_charge_limit_w: float | None = ...,
        island_transfer: IslandTransfer | None = ...,
    ) -> Battery: ...
    @staticmethod
    def solaredge_home(
        *,
        electrical_bus_id: int | None = ...,
        backed_buses: list[int] | None = ...,
        bypass_mode: bool = ...,
        pass_through_limit_w: float | None = ...,
        bypass_efficiency: float | None = ...,
        bypass_charge_limit_w: float | None = ...,
        island_transfer: IslandTransfer | None = ...,
    ) -> Battery: ...
    @staticmethod
    def lg_resu10h(
        *,
        electrical_bus_id: int | None = ...,
        backed_buses: list[int] | None = ...,
        bypass_mode: bool = ...,
        pass_through_limit_w: float | None = ...,
        bypass_efficiency: float | None = ...,
        bypass_charge_limit_w: float | None = ...,
        island_transfer: IslandTransfer | None = ...,
    ) -> Battery: ...
    def __repr__(self) -> str: ...

class PvSoilingConfig:
    @property
    def cleaning_threshold_mm(self) -> float: ...
    @property
    def loss_rate_per_day(self) -> float: ...
    @property
    def grace_period_days(self) -> float: ...
    @property
    def max_loss(self) -> float: ...
    @property
    def initial_loss(self) -> float: ...
    @property
    def rain_accum_hours(self) -> float: ...
    def __init__(
        self,
        cleaning_threshold_mm: float = ...,
        loss_rate_per_day: float = ...,
        grace_period_days: float = ...,
        max_loss: float = ...,
        initial_loss: float = ...,
        rain_accum_hours: float = ...,
    ) -> None: ...
    def __repr__(self) -> str: ...

class PV:
    @property
    def name(self) -> str: ...
    @property
    def capacity_w(self) -> float: ...
    @property
    def tilt(self) -> float: ...
    @property
    def azimuth(self) -> float: ...
    @property
    def sam_lut_path(self) -> str | None: ...
    @property
    def soiling(self) -> PvSoilingConfig | None: ...
    @property
    def inverter_capacity_w(self) -> float | None: ...
    @property
    def inverter_capacity_va(self) -> float | None: ...
    @property
    def shading(self) -> dict[str, Any] | None: ...
    @property
    def iam(self) -> dict[str, Any] | None: ...
    @property
    def inverter_model(self) -> dict[str, Any] | None: ...
    @property
    def export_limit_w(self) -> float | None: ...
    @property
    def bifacial(self) -> dict[str, Any] | None: ...
    def __init__(
        self,
        name: str,
        *,
        capacity_w: float,
        tilt: float,
        azimuth: float,
        sam_lut_path: str | None = ...,
        soiling: PvSoilingConfig | None = ...,
        inverter_capacity_w: float | None = None,
        inverter_capacity_va: float | None = None,
        shading: dict[str, Any] | None = None,
        iam: dict[str, Any] | None = None,
        inverter_model: dict[str, Any] | None = None,
        export_limit_w: float | None = None,
        bifacial: dict[str, Any] | None = None,
        der_1547: Der1547Settings | None = ...,
        electrical_bus_id: int | None = ...,
    ) -> None: ...
    @property
    def electrical_bus_id(self) -> int | None: ...
    def __repr__(self) -> str: ...

class EvArchetypeId:
    DailyCommuterL2: EvArchetypeId
    DailyCommuterL1: EvArchetypeId
    LongCommuterL2: EvArchetypeId
    WfhOccasional: EvArchetypeId
    WfhL1Minimal: EvArchetypeId
    HeavyUseSuv: EvArchetypeId
    ShiftWorker: EvArchetypeId
    WeekendWarrior: EvArchetypeId
    WorkplaceCharger: EvArchetypeId
    RetireeL1: EvArchetypeId
    PhevCommuter: EvArchetypeId
    TouOptimizerCa: EvArchetypeId
    @staticmethod
    def daily_commuter_l2() -> EvArchetypeId: ...
    @staticmethod
    def daily_commuter_l1() -> EvArchetypeId: ...
    @staticmethod
    def long_commuter_l2() -> EvArchetypeId: ...
    @staticmethod
    def wfh_occasional() -> EvArchetypeId: ...
    @staticmethod
    def wfh_l1_minimal() -> EvArchetypeId: ...
    @staticmethod
    def heavy_use_suv() -> EvArchetypeId: ...
    @staticmethod
    def shift_worker() -> EvArchetypeId: ...
    @staticmethod
    def weekend_warrior() -> EvArchetypeId: ...
    @staticmethod
    def workplace_charger() -> EvArchetypeId: ...
    @staticmethod
    def retiree_l1() -> EvArchetypeId: ...
    @staticmethod
    def phev_commuter() -> EvArchetypeId: ...
    @staticmethod
    def tou_optimizer_ca() -> EvArchetypeId: ...
    @staticmethod
    def from_str(name: str) -> EvArchetypeId: ...
    @staticmethod
    def archetype_catalog() -> list[EvArchetypeId]: ...
    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class VehicleId:
    TeslaModelYLr: VehicleId
    TeslaModelYSr: VehicleId
    TeslaModel3Lr: VehicleId
    ChevyBoltEv: VehicleId
    ChevyBoltEuv: VehicleId
    FordMacheSr: VehicleId
    FordMacheEr: VehicleId
    FordLightningEr: VehicleId
    HyundaiIoniq5Lr: VehicleId
    NissanLeaf30: VehicleId
    Jeep4xe: VehicleId
    ToyotaRav4Prime: VehicleId
    ChevyVoltGen1: VehicleId
    @staticmethod
    def tesla_model_y_lr() -> VehicleId: ...
    @staticmethod
    def tesla_model_y_sr() -> VehicleId: ...
    @staticmethod
    def tesla_model_3_lr() -> VehicleId: ...
    @staticmethod
    def chevy_bolt_ev() -> VehicleId: ...
    @staticmethod
    def chevy_bolt_euv() -> VehicleId: ...
    @staticmethod
    def ford_mache_sr() -> VehicleId: ...
    @staticmethod
    def ford_mache_er() -> VehicleId: ...
    @staticmethod
    def ford_lightning_er() -> VehicleId: ...
    @staticmethod
    def hyundai_ioniq5_lr() -> VehicleId: ...
    @staticmethod
    def nissan_leaf30() -> VehicleId: ...
    @staticmethod
    def jeep_4xe() -> VehicleId: ...
    @staticmethod
    def toyota_rav4_prime() -> VehicleId: ...
    @staticmethod
    def chevy_volt_gen1() -> VehicleId: ...
    @staticmethod
    def from_str(name: str) -> VehicleId: ...
    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class EV:
    @property
    def name(self) -> str: ...
    @property
    def capacity_j(self) -> float | None: ...
    @property
    def max_charging_power_w(self) -> float | None: ...
    @property
    def charging_level(self) -> ChargingLevel | None: ...
    @property
    def l1_current_a(self) -> float | None: ...
    @property
    def l1_voltage_v(self) -> float | None: ...
    @property
    def initial_soc(self) -> float | None: ...
    @property
    def initial_connection_state(self) -> EvConnectionState | None: ...
    @property
    def power_factor(self) -> float | None: ...
    @property
    def charger_capacity_va(self) -> float | None: ...
    @property
    def battery_temp_c(self) -> float | None: ...
    @property
    def min_charge_temp_c(self) -> float | None: ...
    @property
    def full_power_temp_c(self) -> float | None: ...
    @property
    def heater_power_w(self) -> float | None: ...
    @property
    def heater_threshold_c(self) -> float | None: ...
    @property
    def thermal_mass_j_per_k(self) -> float | None: ...
    @property
    def ua_w_per_k(self) -> float | None: ...
    @property
    def n_series(self) -> int | None: ...
    @property
    def n_parallel(self) -> int | None: ...
    @property
    def cell_resistance_ohm(self) -> float | None: ...
    @property
    def chemistry(self) -> BatteryChemistry | None: ...
    @property
    def fuel_economy_j_per_m(self) -> float | None: ...
    @property
    def driver_mode(self) -> EvDriverMode | None: ...
    def __init__(
        self,
        name: str,
        *,
        capacity_j: float | None = ...,
        max_charging_power_w: float | None = ...,
        charging_level: ChargingLevel | None = ...,
        l1_current_a: float | None = ...,
        l1_voltage_v: float | None = ...,
        initial_soc: float | None = ...,
        initial_connection_state: EvConnectionState | None = ...,
        power_factor: float | None = ...,
        charger_capacity_va: float | None = ...,
        battery_temp_c: float | None = ...,
        min_charge_temp_c: float | None = ...,
        full_power_temp_c: float | None = ...,
        heater_power_w: float | None = ...,
        heater_threshold_c: float | None = ...,
        thermal_mass_j_per_k: float | None = ...,
        ua_w_per_k: float | None = ...,
        n_series: int | None = ...,
        n_parallel: int | None = ...,
        cell_resistance_ohm: float | None = ...,
        chemistry: BatteryChemistry | None = ...,
        fuel_economy_j_per_m: float | None = ...,
        charging_curve_lut: str | dict[str, Any] | None = ...,
        der_1547: Der1547Settings | None = ...,
        driver_mode: EvDriverMode | None = ...,
        electrical_bus_id: int | None = ...,
    ) -> None: ...
    @property
    def electrical_bus_id(self) -> int | None: ...
    @staticmethod
    def from_vehicle(
        vehicle_id: VehicleId,
        *,
        driver_mode: EvDriverMode | None = ...,
        electrical_bus_id: int | None = ...,
    ) -> EV: ...
    @staticmethod
    def from_vehicle_with_archetype(
        vehicle_id: VehicleId,
        archetype_id: EvArchetypeId,
        *,
        max_charging_power_w: float | None = ...,
        driver_mode: EvDriverMode | None = ...,
        electrical_bus_id: int | None = ...,
    ) -> EV: ...
    @staticmethod
    def by_vehicle_id(
        id: str,
        *,
        driver_mode: EvDriverMode | None = ...,
        electrical_bus_id: int | None = ...,
    ) -> EV: ...
    @staticmethod
    def vehicle_catalog() -> list[VehicleId]: ...
    @staticmethod
    def tesla_model_y_lr(
        *, driver_mode: EvDriverMode | None = ..., electrical_bus_id: int | None = ...
    ) -> EV: ...
    @staticmethod
    def tesla_model_y_sr(
        *, driver_mode: EvDriverMode | None = ..., electrical_bus_id: int | None = ...
    ) -> EV: ...
    @staticmethod
    def tesla_model_3_lr(
        *, driver_mode: EvDriverMode | None = ..., electrical_bus_id: int | None = ...
    ) -> EV: ...
    @staticmethod
    def chevy_bolt_ev(
        *, driver_mode: EvDriverMode | None = ..., electrical_bus_id: int | None = ...
    ) -> EV: ...
    @staticmethod
    def chevy_bolt_euv(
        *, driver_mode: EvDriverMode | None = ..., electrical_bus_id: int | None = ...
    ) -> EV: ...
    @staticmethod
    def ford_mache_sr(
        *, driver_mode: EvDriverMode | None = ..., electrical_bus_id: int | None = ...
    ) -> EV: ...
    @staticmethod
    def ford_mache_er(
        *, driver_mode: EvDriverMode | None = ..., electrical_bus_id: int | None = ...
    ) -> EV: ...
    @staticmethod
    def ford_lightning_er(
        *, driver_mode: EvDriverMode | None = ..., electrical_bus_id: int | None = ...
    ) -> EV: ...
    @staticmethod
    def hyundai_ioniq5_lr(
        *, driver_mode: EvDriverMode | None = ..., electrical_bus_id: int | None = ...
    ) -> EV: ...
    @staticmethod
    def nissan_leaf30(
        *, driver_mode: EvDriverMode | None = ..., electrical_bus_id: int | None = ...
    ) -> EV: ...
    @staticmethod
    def jeep_4xe(
        *, driver_mode: EvDriverMode | None = ..., electrical_bus_id: int | None = ...
    ) -> EV: ...
    @staticmethod
    def toyota_rav4_prime(
        *, driver_mode: EvDriverMode | None = ..., electrical_bus_id: int | None = ...
    ) -> EV: ...
    @staticmethod
    def chevy_volt_gen1(
        *, driver_mode: EvDriverMode | None = ..., electrical_bus_id: int | None = ...
    ) -> EV: ...
    def __repr__(self) -> str: ...

class ProtocolBridge:
    """Protocol-native control signal bridge.

    Receives ``ProtocolNative`` control signals and either records their
    dispatch in telemetry or routes them through configured handlers.
    Registers protocol IDs the bridge should recognise; an empty or omitted
    ``registered_protocols`` means accept-all.

    ``json_handlers`` specifies protocol IDs for which a JSON payload handler
    is configured. Each entry creates a ``JsonHandler`` that parses UTF-8 JSON
    payloads of the form ``[{"target": "...", "signal": {...}}]``. Without at
    least one handler the bridge records dispatch in telemetry but never routes
    commands to target equipment.
    """

    @property
    def name(self) -> str: ...
    @property
    def registered_protocols(self) -> list[int]: ...
    @property
    def json_handlers(self) -> list[int]: ...
    def __init__(
        self,
        name: str,
        registered_protocols: list[int] | None = ...,
        json_handlers: list[int] | None = ...,
    ) -> None: ...

# ---------------------------------------------------------------------------
# HVAC equipment types
# ---------------------------------------------------------------------------

class GasFurnace:
    def __init__(
        self,
        name: str,
        autosize: bool = ...,
        capacity_w: float | None = ...,
        afue: float | None = ...,
        zone_id: int | None = ...,
        fan_power_w: float | None = ...,
        number_of_speeds: int | None = ...,
        heating_setpoint_c: float | None = ...,
        cooling_setpoint_c: float | None = ...,
        oversizing_factor: float | None = ...,
        electrical_bus_id: int | None = ...,
        *,
        fan_power_w_per_m3_s: float | None = ...,
        fuel_type: FuelType | None = ...,
    ) -> None: ...
    @property
    def electrical_bus_id(self) -> int | None: ...
    @property
    def name(self) -> str: ...
    @property
    def autosize(self) -> bool: ...
    @property
    def capacity_w(self) -> float | None: ...
    @property
    def afue(self) -> float | None: ...
    @property
    def fuel_type(self) -> FuelType: ...
    @property
    def zone_id(self) -> int | None: ...
    @property
    def fan_power_w(self) -> float | None: ...
    @property
    def fan_power_w_per_m3_s(self) -> float | None: ...
    @property
    def number_of_speeds(self) -> int | None: ...
    @property
    def heating_setpoint_c(self) -> float | None: ...
    @property
    def cooling_setpoint_c(self) -> float | None: ...
    @property
    def oversizing_factor(self) -> float | None: ...
    def __repr__(self) -> str: ...

class AirConditioner:
    def __init__(
        self,
        name: str,
        autosize: bool = ...,
        capacity_w: float | None = ...,
        eir: float | None = ...,
        seer: float | None = ...,
        zone_id: int | None = ...,
        shr: float | None = ...,
        number_of_speeds: int | None = ...,
        fan_power_w: float | None = ...,
        heating_setpoint_c: float | None = ...,
        cooling_setpoint_c: float | None = ...,
        oversizing_factor: float | None = ...,
        *,
        curves: HvacCurveSet | None = ...,
        rating: HvacRating | None = ...,
        stage_capacities_w: list[float] | None = ...,
        stage_eirs: list[float] | None = ...,
        stage_shrs: list[float] | None = ...,
        speed_control_mode: SpeedControlModeName | None = ...,
        plf_cd: float | None = ...,
        secondary_pf: SecondaryMotorPf | None = ...,
        electrical_bus_id: int | None = ...,
    ) -> None: ...
    @property
    def electrical_bus_id(self) -> int | None: ...
    @property
    def name(self) -> str: ...
    @property
    def autosize(self) -> bool: ...
    @property
    def capacity_w(self) -> float | None: ...
    @property
    def eir(self) -> float | None: ...
    @property
    def seer(self) -> float | None: ...
    @property
    def zone_id(self) -> int | None: ...
    @property
    def shr(self) -> float | None: ...
    @property
    def number_of_speeds(self) -> int | None: ...
    @property
    def fan_power_w(self) -> float | None: ...
    @property
    def heating_setpoint_c(self) -> float | None: ...
    @property
    def cooling_setpoint_c(self) -> float | None: ...
    @property
    def oversizing_factor(self) -> float | None: ...
    @property
    def curves(self) -> HvacCurveSet | None: ...
    @property
    def rating(self) -> HvacRating | None: ...
    @property
    def stage_capacities_w(self) -> list[float] | None: ...
    @property
    def stage_eirs(self) -> list[float] | None: ...
    @property
    def stage_shrs(self) -> list[float] | None: ...
    @property
    def speed_control_mode(self) -> SpeedControlModeName | None: ...
    @property
    def plf_cd(self) -> float | None: ...
    @property
    def secondary_pf(self) -> SecondaryMotorPf | None: ...
    def __repr__(self) -> str: ...

class RoomAC:
    def __init__(
        self,
        name: str,
        autosize: bool = ...,
        capacity_w: float | None = ...,
        eir: float | None = ...,
        eer: float | None = ...,
        zone_id: int | None = ...,
        shr: float | None = ...,
        heating_setpoint_c: float | None = ...,
        cooling_setpoint_c: float | None = ...,
        oversizing_factor: float | None = ...,
        *,
        curves: HvacCurveSet | None = ...,
        rating: HvacRating | None = ...,
        plf_cd: float | None = ...,
        secondary_pf: SecondaryMotorPf | None = ...,
        electrical_bus_id: int | None = ...,
    ) -> None: ...
    @property
    def electrical_bus_id(self) -> int | None: ...
    @property
    def name(self) -> str: ...
    @property
    def autosize(self) -> bool: ...
    @property
    def capacity_w(self) -> float | None: ...
    @property
    def eir(self) -> float | None: ...
    @property
    def eer(self) -> float | None: ...
    @property
    def zone_id(self) -> int | None: ...
    @property
    def shr(self) -> float | None: ...
    @property
    def heating_setpoint_c(self) -> float | None: ...
    @property
    def cooling_setpoint_c(self) -> float | None: ...
    @property
    def oversizing_factor(self) -> float | None: ...
    @property
    def curves(self) -> HvacCurveSet | None: ...
    @property
    def rating(self) -> HvacRating | None: ...
    @property
    def plf_cd(self) -> float | None: ...
    @property
    def secondary_pf(self) -> SecondaryMotorPf | None: ...
    def __repr__(self) -> str: ...

class ASHPHeater:
    def __init__(
        self,
        name: str,
        autosize: bool = ...,
        capacity_w: float | None = ...,
        hspf: float | None = ...,
        zone_id: int | None = ...,
        is_mini_split: bool | None = ...,
        backup_capacity_w: float | None = ...,
        backup_fuel: str | None = ...,
        fan_power_w: float | None = ...,
        heating_setpoint_c: float | None = ...,
        cooling_setpoint_c: float | None = ...,
        oversizing_factor: float | None = ...,
        *,
        curves: HvacCurveSet | None = ...,
        rating: HvacRating | None = ...,
        stage_capacities_w: list[float] | None = ...,
        stage_eirs: list[float] | None = ...,
        speed_control_mode: SpeedControlModeName | None = ...,
        min_compressor_fraction: float | None = ...,
        secondary_pf: SecondaryMotorPf | None = ...,
        electrical_bus_id: int | None = ...,
        cop: float | None = ...,
        hp_lockout_temp_c: float | None = ...,
        er_lockout_temp_c: float | None = ...,
    ) -> None: ...
    @property
    def electrical_bus_id(self) -> int | None: ...
    @property
    def name(self) -> str: ...
    @property
    def autosize(self) -> bool: ...
    @property
    def capacity_w(self) -> float | None: ...
    @property
    def hspf(self) -> float | None: ...
    @property
    def zone_id(self) -> int | None: ...
    @property
    def is_mini_split(self) -> bool | None: ...
    @property
    def backup_capacity_w(self) -> float | None: ...
    @property
    def backup_fuel(self) -> str | None: ...
    @property
    def fan_power_w(self) -> float | None: ...
    @property
    def heating_setpoint_c(self) -> float | None: ...
    @property
    def cooling_setpoint_c(self) -> float | None: ...
    @property
    def oversizing_factor(self) -> float | None: ...
    @property
    def cop(self) -> float | None: ...
    @property
    def hp_lockout_temp_c(self) -> float | None: ...
    @property
    def er_lockout_temp_c(self) -> float | None: ...
    @property
    def curves(self) -> HvacCurveSet | None: ...
    @property
    def rating(self) -> HvacRating | None: ...
    @property
    def stage_capacities_w(self) -> list[float] | None: ...
    @property
    def stage_eirs(self) -> list[float] | None: ...
    @property
    def speed_control_mode(self) -> SpeedControlModeName | None: ...
    @property
    def min_compressor_fraction(self) -> float | None: ...
    @property
    def secondary_pf(self) -> SecondaryMotorPf | None: ...
    def __repr__(self) -> str: ...

class ASHPCooler:
    def __init__(
        self,
        name: str,
        autosize: bool = ...,
        capacity_w: float | None = ...,
        seer: float | None = ...,
        zone_id: int | None = ...,
        is_mini_split: bool | None = ...,
        shr: float | None = ...,
        fan_power_w: float | None = ...,
        heating_setpoint_c: float | None = ...,
        cooling_setpoint_c: float | None = ...,
        oversizing_factor: float | None = ...,
        *,
        curves: HvacCurveSet | None = ...,
        rating: HvacRating | None = ...,
        stage_capacities_w: list[float] | None = ...,
        stage_eirs: list[float] | None = ...,
        stage_shrs: list[float] | None = ...,
        speed_control_mode: SpeedControlModeName | None = ...,
        plf_cd: float | None = ...,
        secondary_pf: SecondaryMotorPf | None = ...,
        electrical_bus_id: int | None = ...,
    ) -> None: ...
    @property
    def electrical_bus_id(self) -> int | None: ...
    @property
    def name(self) -> str: ...
    @property
    def autosize(self) -> bool: ...
    @property
    def capacity_w(self) -> float | None: ...
    @property
    def seer(self) -> float | None: ...
    @property
    def zone_id(self) -> int | None: ...
    @property
    def is_mini_split(self) -> bool | None: ...
    @property
    def shr(self) -> float | None: ...
    @property
    def fan_power_w(self) -> float | None: ...
    @property
    def heating_setpoint_c(self) -> float | None: ...
    @property
    def cooling_setpoint_c(self) -> float | None: ...
    @property
    def oversizing_factor(self) -> float | None: ...
    @property
    def curves(self) -> HvacCurveSet | None: ...
    @property
    def rating(self) -> HvacRating | None: ...
    @property
    def stage_capacities_w(self) -> list[float] | None: ...
    @property
    def stage_eirs(self) -> list[float] | None: ...
    @property
    def stage_shrs(self) -> list[float] | None: ...
    @property
    def speed_control_mode(self) -> SpeedControlModeName | None: ...
    @property
    def plf_cd(self) -> float | None: ...
    @property
    def secondary_pf(self) -> SecondaryMotorPf | None: ...
    def __repr__(self) -> str: ...

class MSHPCooler:
    def __init__(
        self,
        name: str,
        autosize: bool = ...,
        capacity_w: float | None = ...,
        seer: float | None = ...,
        zone_id: int | None = ...,
        shr: float | None = ...,
        fan_power_w: float | None = ...,
        heating_setpoint_c: float | None = ...,
        cooling_setpoint_c: float | None = ...,
        oversizing_factor: float | None = ...,
        *,
        curves: HvacCurveSet | None = ...,
        rating: HvacRating | None = ...,
        stage_capacities_w: list[float] | None = ...,
        stage_eirs: list[float] | None = ...,
        stage_shrs: list[float] | None = ...,
        speed_control_mode: SpeedControlModeName | None = ...,
        plf_cd: float | None = ...,
        secondary_pf: SecondaryMotorPf | None = ...,
        electrical_bus_id: int | None = ...,
    ) -> None: ...
    @property
    def electrical_bus_id(self) -> int | None: ...
    @property
    def name(self) -> str: ...
    @property
    def autosize(self) -> bool: ...
    @property
    def capacity_w(self) -> float | None: ...
    @property
    def seer(self) -> float | None: ...
    @property
    def zone_id(self) -> int | None: ...
    @property
    def shr(self) -> float | None: ...
    @property
    def fan_power_w(self) -> float | None: ...
    @property
    def heating_setpoint_c(self) -> float | None: ...
    @property
    def cooling_setpoint_c(self) -> float | None: ...
    @property
    def oversizing_factor(self) -> float | None: ...
    @property
    def curves(self) -> HvacCurveSet | None: ...
    @property
    def rating(self) -> HvacRating | None: ...
    @property
    def stage_capacities_w(self) -> list[float] | None: ...
    @property
    def stage_eirs(self) -> list[float] | None: ...
    @property
    def stage_shrs(self) -> list[float] | None: ...
    @property
    def speed_control_mode(self) -> SpeedControlModeName | None: ...
    @property
    def plf_cd(self) -> float | None: ...
    @property
    def secondary_pf(self) -> SecondaryMotorPf | None: ...
    def __repr__(self) -> str: ...

class MSHPHeater:
    def __init__(
        self,
        name: str,
        autosize: bool = ...,
        capacity_w: float | None = ...,
        hspf: float | None = ...,
        zone_id: int | None = ...,
        backup_capacity_w: float | None = ...,
        backup_fuel: str | None = ...,
        fan_power_w: float | None = ...,
        heating_setpoint_c: float | None = ...,
        cooling_setpoint_c: float | None = ...,
        oversizing_factor: float | None = ...,
        *,
        curves: HvacCurveSet | None = ...,
        rating: HvacRating | None = ...,
        stage_capacities_w: list[float] | None = ...,
        stage_eirs: list[float] | None = ...,
        speed_control_mode: SpeedControlModeName | None = ...,
        min_compressor_fraction: float | None = ...,
        secondary_pf: SecondaryMotorPf | None = ...,
        electrical_bus_id: int | None = ...,
        cop: float | None = ...,
        hp_lockout_temp_c: float | None = ...,
        er_lockout_temp_c: float | None = ...,
    ) -> None: ...
    @property
    def electrical_bus_id(self) -> int | None: ...
    @property
    def name(self) -> str: ...
    @property
    def autosize(self) -> bool: ...
    @property
    def capacity_w(self) -> float | None: ...
    @property
    def hspf(self) -> float | None: ...
    @property
    def zone_id(self) -> int | None: ...
    @property
    def backup_capacity_w(self) -> float | None: ...
    @property
    def backup_fuel(self) -> str | None: ...
    @property
    def fan_power_w(self) -> float | None: ...
    @property
    def heating_setpoint_c(self) -> float | None: ...
    @property
    def cooling_setpoint_c(self) -> float | None: ...
    @property
    def oversizing_factor(self) -> float | None: ...
    @property
    def cop(self) -> float | None: ...
    @property
    def hp_lockout_temp_c(self) -> float | None: ...
    @property
    def er_lockout_temp_c(self) -> float | None: ...
    @property
    def curves(self) -> HvacCurveSet | None: ...
    @property
    def rating(self) -> HvacRating | None: ...
    @property
    def stage_capacities_w(self) -> list[float] | None: ...
    @property
    def stage_eirs(self) -> list[float] | None: ...
    @property
    def speed_control_mode(self) -> SpeedControlModeName | None: ...
    @property
    def min_compressor_fraction(self) -> float | None: ...
    @property
    def secondary_pf(self) -> SecondaryMotorPf | None: ...
    def __repr__(self) -> str: ...

class MSHPOutdoorUnit:
    """Shared outdoor-unit configuration of a multi-head mini-split.

    Each axis declares exactly one of ``rating`` (optionally beside
    ``rated_capacity_w``), ``vrf_sys_curve``, or ``multispeed_stages``. A
    rating axis resolves through the composition-time defaults bridge; no
    rating conversion happens in Python. ``mode_priority`` is
    ``"load_priority"``, ``"zone_count_priority"``, or ``"master_zone"``
    (which requires ``master_head_id``). ``capacity_allocation`` is
    ``"water_filling"``, ``"pro_rata"``, or ``"priority_order"``.
    ``defrost_power_w`` must be ``0.0`` because the VRF defrost model does
    not use the legacy fixed-power term."""

    def __init__(
        self,
        *,
        cooling: MshpOutdoorAxis,
        heating: MshpOutdoorAxis,
        piping_correction_factor_cooling: float = ...,
        piping_correction_factor_heating: float = ...,
        mode_priority: MshpModePriorityName = ...,
        master_head_id: str | None = ...,
        min_mode_switch_time_s: float = ...,
        capacity_allocation: MshpCapacityAllocationName = ...,
        defrost_control: MshpDefrostControlName = ...,
        defrost_strategy: MshpDefrostStrategyName = ...,
        defrost_time_fraction: float | None = ...,
        defrost_max_oat_c: float | None = ...,
        defrost_capacity_reduction_factor: float = ...,
        defrost_power_w: float = ...,
        defrost_eir_coeffs: list[float] | None = ...,
        defrost_resistive_capacity_w: float = ...,
        defrost_resistive_zone_fraction: float = ...,
        defrost_discrete_cycle: bool = ...,
        crankcase_heater_w: float = ...,
        crankcase_max_temp_c: float = ...,
        crankcase_capacity_curve_coeffs: list[float] | None = ...,
        pan_heater_w: float = ...,
        pan_heater_temp_c: float = ...,
        design_combination_ratio: float = ...,
        cr_curve_cooling: MshpCombinationRatioCurve | None = ...,
        cr_curve_heating: MshpCombinationRatioCurve | None = ...,
        min_oat_compressor_cooling_c: float | None = ...,
        max_oat_heating_c: float | None = ...,
    ) -> None: ...
    @property
    def cooling(self) -> MshpOutdoorAxis: ...
    @property
    def heating(self) -> MshpOutdoorAxis: ...
    @property
    def piping_correction_factor_cooling(self) -> float: ...
    @property
    def piping_correction_factor_heating(self) -> float: ...
    @property
    def mode_priority(self) -> MshpModePriorityName: ...
    @property
    def master_head_id(self) -> str | None: ...
    @property
    def min_mode_switch_time_s(self) -> float: ...
    @property
    def capacity_allocation(self) -> MshpCapacityAllocationName: ...
    @property
    def defrost_control(self) -> MshpDefrostControlName: ...
    @property
    def defrost_strategy(self) -> MshpDefrostStrategyName: ...
    @property
    def defrost_time_fraction(self) -> float: ...
    @property
    def defrost_max_oat_c(self) -> float: ...
    @property
    def defrost_capacity_reduction_factor(self) -> float: ...
    @property
    def defrost_power_w(self) -> float: ...
    @property
    def defrost_eir_coeffs(self) -> list[float] | None: ...
    @property
    def defrost_resistive_capacity_w(self) -> float: ...
    @property
    def defrost_resistive_zone_fraction(self) -> float: ...
    @property
    def defrost_discrete_cycle(self) -> bool: ...
    @property
    def crankcase_heater_w(self) -> float: ...
    @property
    def crankcase_max_temp_c(self) -> float: ...
    @property
    def crankcase_capacity_curve_coeffs(self) -> list[float] | None: ...
    @property
    def pan_heater_w(self) -> float: ...
    @property
    def pan_heater_temp_c(self) -> float: ...
    @property
    def design_combination_ratio(self) -> float: ...
    @property
    def cr_curve_cooling(self) -> MshpCombinationRatioCurve | None: ...
    @property
    def cr_curve_heating(self) -> MshpCombinationRatioCurve | None: ...
    @property
    def min_oat_compressor_cooling_c(self) -> float | None: ...
    @property
    def max_oat_heating_c(self) -> float | None: ...
    def __repr__(self) -> str: ...

class MSHPHead:
    """One indoor head of a multi-head mini-split.

    ``zone`` is a canonical conditioned indoor zone key; ``zone_id``
    optionally pins the resolved zone id. An omitted capacity axis is
    autosized by the dwelling build. Delivery fractions must stay within the
    full-service ``[1.0, 1.01]`` rounding envelope in v1.
    """

    def __init__(
        self,
        head_id: str,
        zone: str,
        *,
        rated_shr: float,
        fan_power_w: float,
        zone_id: int | None = ...,
        heating_capacity_w: float | None = ...,
        cooling_capacity_w: float | None = ...,
        airflow_m3_s: float | None = ...,
        fraction_heat_load_served: float = ...,
        fraction_cool_load_served: float = ...,
        heating_setpoint_c: float | None = ...,
        cooling_setpoint_c: float | None = ...,
        deadband_c: float | None = ...,
        min_cycle_time_s: float | None = ...,
        min_on_time_s: float | None = ...,
        min_off_time_s: float | None = ...,
        priority: int | None = ...,
        latent_degradation_gamma: float = ...,
    ) -> None: ...
    @property
    def head_id(self) -> str: ...
    @property
    def zone(self) -> str: ...
    @property
    def zone_id(self) -> int | None: ...
    @property
    def heating_capacity_w(self) -> float | None: ...
    @property
    def cooling_capacity_w(self) -> float | None: ...
    @property
    def rated_shr(self) -> float: ...
    @property
    def fan_power_w(self) -> float: ...
    @property
    def airflow_m3_s(self) -> float | None: ...
    @property
    def fraction_heat_load_served(self) -> float: ...
    @property
    def fraction_cool_load_served(self) -> float: ...
    @property
    def heating_setpoint_c(self) -> float | None: ...
    @property
    def cooling_setpoint_c(self) -> float | None: ...
    @property
    def deadband_c(self) -> float | None: ...
    @property
    def min_cycle_time_s(self) -> float | None: ...
    @property
    def min_on_time_s(self) -> float | None: ...
    @property
    def min_off_time_s(self) -> float | None: ...
    @property
    def priority(self) -> int | None: ...
    @property
    def latent_degradation_gamma(self) -> float: ...
    def __repr__(self) -> str: ...

class MultiHeadMiniSplit:
    """A complete multi-head mini-split declaration.

    ``name`` is the composite's unique equipment identity and ``heads`` must
    contain at least two heads with unique ids and zones. Blueprint assembly,
    pre-build stage inspection, and removal are supported; live add and
    replace fail closed with ``HaresEquipmentError``.
    """

    def __init__(
        self,
        name: str,
        outdoor: MSHPOutdoorUnit,
        heads: list[MSHPHead],
        *,
        electrical_bus_id: int | None = ...,
    ) -> None: ...
    @property
    def name(self) -> str: ...
    @property
    def outdoor(self) -> MSHPOutdoorUnit: ...
    @property
    def heads(self) -> list[MSHPHead]: ...
    @property
    def electrical_bus_id(self) -> int | None: ...
    def __repr__(self) -> str: ...

class GSHPHeater:
    def __init__(
        self,
        name: str,
        autosize: bool = ...,
        capacity_w: float | None = ...,
        cop: float | None = ...,
        zone_id: int | None = ...,
        backup_capacity_w: float | None = ...,
        backup_fuel: str | None = ...,
        fan_power_w: float | None = ...,
        heating_setpoint_c: float | None = ...,
        cooling_setpoint_c: float | None = ...,
        oversizing_factor: float | None = ...,
        *,
        hp_lockout_temp_c: float | None = ...,
        er_lockout_temp_c: float | None = ...,
        borehole_depth_m: float | None = ...,
        borehole_radius_m: float | None = ...,
        borehole_shank_spacing_m: float | None = ...,
        number_of_boreholes: int | None = ...,
        borehole_soil_conductivity_w_per_m_k: float | None = ...,
        borehole_soil_diffusivity_m2_per_day: float | None = ...,
        borehole_grout_conductivity_w_per_m_k: float | None = ...,
        borehole_pipe_outer_radius_m: float | None = ...,
        borehole_pipe_inner_radius_m: float | None = ...,
        borehole_pipe_conductivity_w_per_m_k: float | None = ...,
        pump_loop_depth_m: float | None = ...,
        pump_pipe_diameter_m: float | None = ...,
        pump_flow_rate_m3_per_s: float | None = ...,
        pump_efficiency: float | None = ...,
        pump_motor_efficiency: float | None = ...,
        pump_system_head_loss_m: float | None = ...,
        secondary_pf: SecondaryMotorPf | None = ...,
        electrical_bus_id: int | None = ...,
    ) -> None: ...
    @property
    def name(self) -> str: ...
    @property
    def electrical_bus_id(self) -> int | None: ...
    @property
    def autosize(self) -> bool: ...
    @property
    def capacity_w(self) -> float | None: ...
    @property
    def cop(self) -> float | None: ...
    @property
    def zone_id(self) -> int | None: ...
    @property
    def backup_capacity_w(self) -> float | None: ...
    @property
    def backup_fuel(self) -> str | None: ...
    @property
    def fan_power_w(self) -> float | None: ...
    @property
    def heating_setpoint_c(self) -> float | None: ...
    @property
    def cooling_setpoint_c(self) -> float | None: ...
    @property
    def oversizing_factor(self) -> float | None: ...
    @property
    def hp_lockout_temp_c(self) -> float | None: ...
    @property
    def er_lockout_temp_c(self) -> float | None: ...
    @property
    def number_of_boreholes(self) -> int | None: ...
    @property
    def borehole_depth_m(self) -> float | None: ...
    @property
    def borehole_radius_m(self) -> float | None: ...
    @property
    def borehole_shank_spacing_m(self) -> float | None: ...
    @property
    def borehole_soil_conductivity_w_per_m_k(self) -> float | None: ...
    @property
    def borehole_soil_diffusivity_m2_per_day(self) -> float | None: ...
    @property
    def borehole_grout_conductivity_w_per_m_k(self) -> float | None: ...
    @property
    def borehole_pipe_outer_radius_m(self) -> float | None: ...
    @property
    def borehole_pipe_inner_radius_m(self) -> float | None: ...
    @property
    def borehole_pipe_conductivity_w_per_m_k(self) -> float | None: ...
    @property
    def pump_loop_depth_m(self) -> float | None: ...
    @property
    def pump_pipe_diameter_m(self) -> float | None: ...
    @property
    def pump_flow_rate_m3_per_s(self) -> float | None: ...
    @property
    def pump_efficiency(self) -> float | None: ...
    @property
    def pump_motor_efficiency(self) -> float | None: ...
    @property
    def pump_system_head_loss_m(self) -> float | None: ...
    @property
    def secondary_pf(self) -> SecondaryMotorPf | None: ...
    def __repr__(self) -> str: ...

class GSHPCooler:
    def __init__(
        self,
        name: str,
        autosize: bool = ...,
        capacity_w: float | None = ...,
        eer: float | None = ...,
        zone_id: int | None = ...,
        shr: float | None = ...,
        fan_power_w: float | None = ...,
        heating_setpoint_c: float | None = ...,
        cooling_setpoint_c: float | None = ...,
        oversizing_factor: float | None = ...,
        *,
        borehole_depth_m: float | None = ...,
        borehole_radius_m: float | None = ...,
        borehole_shank_spacing_m: float | None = ...,
        number_of_boreholes: int | None = ...,
        borehole_soil_conductivity_w_per_m_k: float | None = ...,
        borehole_soil_diffusivity_m2_per_day: float | None = ...,
        borehole_grout_conductivity_w_per_m_k: float | None = ...,
        borehole_pipe_outer_radius_m: float | None = ...,
        borehole_pipe_inner_radius_m: float | None = ...,
        borehole_pipe_conductivity_w_per_m_k: float | None = ...,
        pump_loop_depth_m: float | None = ...,
        pump_pipe_diameter_m: float | None = ...,
        pump_flow_rate_m3_per_s: float | None = ...,
        pump_efficiency: float | None = ...,
        pump_motor_efficiency: float | None = ...,
        pump_system_head_loss_m: float | None = ...,
        secondary_pf: SecondaryMotorPf | None = ...,
        electrical_bus_id: int | None = ...,
    ) -> None: ...
    @property
    def name(self) -> str: ...
    @property
    def electrical_bus_id(self) -> int | None: ...
    @property
    def autosize(self) -> bool: ...
    @property
    def capacity_w(self) -> float | None: ...
    @property
    def eer(self) -> float | None: ...
    @property
    def zone_id(self) -> int | None: ...
    @property
    def shr(self) -> float | None: ...
    @property
    def fan_power_w(self) -> float | None: ...
    @property
    def heating_setpoint_c(self) -> float | None: ...
    @property
    def cooling_setpoint_c(self) -> float | None: ...
    @property
    def oversizing_factor(self) -> float | None: ...
    @property
    def number_of_boreholes(self) -> int | None: ...
    @property
    def borehole_depth_m(self) -> float | None: ...
    @property
    def borehole_radius_m(self) -> float | None: ...
    @property
    def borehole_shank_spacing_m(self) -> float | None: ...
    @property
    def borehole_soil_conductivity_w_per_m_k(self) -> float | None: ...
    @property
    def borehole_soil_diffusivity_m2_per_day(self) -> float | None: ...
    @property
    def borehole_grout_conductivity_w_per_m_k(self) -> float | None: ...
    @property
    def borehole_pipe_outer_radius_m(self) -> float | None: ...
    @property
    def borehole_pipe_inner_radius_m(self) -> float | None: ...
    @property
    def borehole_pipe_conductivity_w_per_m_k(self) -> float | None: ...
    @property
    def pump_loop_depth_m(self) -> float | None: ...
    @property
    def pump_pipe_diameter_m(self) -> float | None: ...
    @property
    def pump_flow_rate_m3_per_s(self) -> float | None: ...
    @property
    def pump_efficiency(self) -> float | None: ...
    @property
    def pump_motor_efficiency(self) -> float | None: ...
    @property
    def pump_system_head_loss_m(self) -> float | None: ...
    @property
    def secondary_pf(self) -> SecondaryMotorPf | None: ...
    def __repr__(self) -> str: ...

class ElectricBaseboard:
    def __init__(
        self,
        name: str,
        autosize: bool = ...,
        capacity_w: float | None = ...,
        eir: float | None = ...,
        zone_id: int | None = ...,
        heating_setpoint_c: float | None = ...,
        cooling_setpoint_c: float | None = ...,
        oversizing_factor: float | None = ...,
        electrical_bus_id: int | None = ...,
    ) -> None: ...
    @property
    def electrical_bus_id(self) -> int | None: ...
    @property
    def name(self) -> str: ...
    @property
    def autosize(self) -> bool: ...
    @property
    def capacity_w(self) -> float | None: ...
    @property
    def eir(self) -> float | None: ...
    @property
    def zone_id(self) -> int | None: ...
    @property
    def heating_setpoint_c(self) -> float | None: ...
    @property
    def cooling_setpoint_c(self) -> float | None: ...
    @property
    def oversizing_factor(self) -> float | None: ...
    def __repr__(self) -> str: ...

class ElectricBoiler:
    def __init__(
        self,
        name: str,
        autosize: bool = ...,
        capacity_w: float | None = ...,
        eir: float | None = ...,
        zone_id: int | None = ...,
        heating_setpoint_c: float | None = ...,
        cooling_setpoint_c: float | None = ...,
        oversizing_factor: float | None = ...,
        *,
        secondary_pf: SecondaryMotorPf | None = ...,
        electrical_bus_id: int | None = ...,
    ) -> None: ...
    @property
    def electrical_bus_id(self) -> int | None: ...
    @property
    def name(self) -> str: ...
    @property
    def autosize(self) -> bool: ...
    @property
    def capacity_w(self) -> float | None: ...
    @property
    def eir(self) -> float | None: ...
    @property
    def zone_id(self) -> int | None: ...
    @property
    def heating_setpoint_c(self) -> float | None: ...
    @property
    def cooling_setpoint_c(self) -> float | None: ...
    @property
    def oversizing_factor(self) -> float | None: ...
    @property
    def secondary_pf(self) -> SecondaryMotorPf | None: ...
    def __repr__(self) -> str: ...

class ElectricFurnace:
    def __init__(
        self,
        name: str,
        autosize: bool = ...,
        capacity_w: float | None = ...,
        eir: float | None = ...,
        zone_id: int | None = ...,
        fan_power_w: float | None = ...,
        heating_setpoint_c: float | None = ...,
        cooling_setpoint_c: float | None = ...,
        oversizing_factor: float | None = ...,
        *,
        secondary_pf: SecondaryMotorPf | None = ...,
        electrical_bus_id: int | None = ...,
        fan_power_w_per_m3_s: float | None = ...,
    ) -> None: ...
    @property
    def electrical_bus_id(self) -> int | None: ...
    @property
    def name(self) -> str: ...
    @property
    def autosize(self) -> bool: ...
    @property
    def capacity_w(self) -> float | None: ...
    @property
    def eir(self) -> float | None: ...
    @property
    def zone_id(self) -> int | None: ...
    @property
    def fan_power_w(self) -> float | None: ...
    @property
    def fan_power_w_per_m3_s(self) -> float | None: ...
    @property
    def heating_setpoint_c(self) -> float | None: ...
    @property
    def cooling_setpoint_c(self) -> float | None: ...
    @property
    def oversizing_factor(self) -> float | None: ...
    @property
    def secondary_pf(self) -> SecondaryMotorPf | None: ...
    def __repr__(self) -> str: ...

class GasBoiler:
    def __init__(
        self,
        name: str,
        autosize: bool = ...,
        capacity_w: float | None = ...,
        afue: float | None = ...,
        zone_id: int | None = ...,
        heating_setpoint_c: float | None = ...,
        cooling_setpoint_c: float | None = ...,
        oversizing_factor: float | None = ...,
        electrical_bus_id: int | None = ...,
        *,
        fuel_type: FuelType | None = ...,
    ) -> None: ...
    @property
    def electrical_bus_id(self) -> int | None: ...
    @property
    def name(self) -> str: ...
    @property
    def autosize(self) -> bool: ...
    @property
    def capacity_w(self) -> float | None: ...
    @property
    def afue(self) -> float | None: ...
    @property
    def fuel_type(self) -> FuelType: ...
    @property
    def zone_id(self) -> int | None: ...
    @property
    def heating_setpoint_c(self) -> float | None: ...
    @property
    def cooling_setpoint_c(self) -> float | None: ...
    @property
    def oversizing_factor(self) -> float | None: ...
    def __repr__(self) -> str: ...

class IdealHVAC:
    def __init__(
        self,
        name: str,
        autosize: bool = ...,
        zone_id: int | None = ...,
        heating_capacity_w: float | None = ...,
        cooling_capacity_w: float | None = ...,
        heating_setpoint_c: float | None = ...,
        cooling_setpoint_c: float | None = ...,
        deadband_c: float | None = ...,
        oversizing_factor: float | None = ...,
        electrical_bus_id: int | None = ...,
    ) -> None: ...
    @property
    def electrical_bus_id(self) -> int | None: ...
    @property
    def name(self) -> str: ...
    @property
    def autosize(self) -> bool: ...
    @property
    def zone_id(self) -> int | None: ...
    @property
    def heating_capacity_w(self) -> float | None: ...
    @property
    def cooling_capacity_w(self) -> float | None: ...
    @property
    def heating_setpoint_c(self) -> float | None: ...
    @property
    def cooling_setpoint_c(self) -> float | None: ...
    @property
    def deadband_c(self) -> float | None: ...
    @property
    def oversizing_factor(self) -> float | None: ...
    def __repr__(self) -> str: ...

class CookingRange:
    def __init__(
        self,
        name: str,
        *,
        fuel_type: FuelType | None = ...,
        is_induction: bool = ...,
        annual_electric_j: float | None = ...,
        annual_gas_j: float | None = ...,
        active_power_w: float | None = ...,
        active_duration_s: float | None = ...,
        cooldown_duration_s: float | None = ...,
        sensible_gain_fraction: float | None = ...,
        latent_gain_fraction: float | None = ...,
        zone_id: int | None = ...,
        usage_multiplier: float | None = ...,
        electrical_bus_id: int | None = ...,
    ) -> None: ...
    @property
    def name(self) -> str: ...
    @property
    def electrical_bus_id(self) -> int | None: ...
    @property
    def fuel_type(self) -> FuelType: ...
    @property
    def is_induction(self) -> bool: ...
    @property
    def annual_electric_j(self) -> float | None: ...
    @property
    def annual_gas_j(self) -> float | None: ...
    @property
    def active_power_w(self) -> float | None: ...
    @property
    def active_duration_s(self) -> float | None: ...
    @property
    def cooldown_duration_s(self) -> float | None: ...
    @property
    def sensible_gain_fraction(self) -> float | None: ...
    @property
    def latent_gain_fraction(self) -> float | None: ...
    @property
    def zone_id(self) -> int | None: ...
    @property
    def usage_multiplier(self) -> float | None: ...
    def __repr__(self) -> str: ...

class ClothesDryer:
    def __init__(
        self,
        name: str,
        *,
        fuel_type: FuelType | None = ...,
        combined_energy_factor: float | None = ...,
        vented: bool = ...,
        annual_electric_j: float | None = ...,
        annual_gas_j: float | None = ...,
        active_power_w: float | None = ...,
        active_duration_s: float | None = ...,
        sensible_gain_fraction: float | None = ...,
        latent_gain_fraction: float | None = ...,
        zone_id: int | None = ...,
        usage_multiplier: float | None = ...,
        electrical_bus_id: int | None = ...,
    ) -> None: ...
    @property
    def name(self) -> str: ...
    @property
    def electrical_bus_id(self) -> int | None: ...
    @property
    def fuel_type(self) -> FuelType: ...
    @property
    def combined_energy_factor(self) -> float | None: ...
    @property
    def vented(self) -> bool: ...
    @property
    def annual_electric_j(self) -> float | None: ...
    @property
    def annual_gas_j(self) -> float | None: ...
    @property
    def active_power_w(self) -> float | None: ...
    @property
    def active_duration_s(self) -> float | None: ...
    @property
    def sensible_gain_fraction(self) -> float | None: ...
    @property
    def latent_gain_fraction(self) -> float | None: ...
    @property
    def zone_id(self) -> int | None: ...
    @property
    def usage_multiplier(self) -> float | None: ...
    def __repr__(self) -> str: ...

class PortableHeater:
    """Plug-in portable resistance space heater modeled as a plug load."""
    def __init__(
        self,
        name: str,
        rated_power_w: float,
        *,
        radiant_fraction: float = ...,
        local_setpoint_c: float | None = ...,
        deadband_c: float = ...,
        initial_on: bool = ...,
        zone_id: int | None = ...,
        electrical_bus_id: int | None = ...,
    ) -> None: ...
    @property
    def name(self) -> str: ...
    @property
    def electrical_bus_id(self) -> int | None: ...
    @property
    def rated_power_w(self) -> float: ...
    @property
    def radiant_fraction(self) -> float: ...
    @property
    def local_setpoint_c(self) -> float | None: ...
    @property
    def deadband_c(self) -> float: ...
    @property
    def initial_on(self) -> bool: ...
    @property
    def zone_id(self) -> int | None: ...
    def __repr__(self) -> str: ...

# ---------------------------------------------------------------------------
# Water heater equipment types
# ---------------------------------------------------------------------------

class GasWaterHeater:
    """Gas-fired storage water heater. `zone_id` (keyword, required) is the
    zone the heater stands in."""
    def __init__(
        self,
        name: str,
        autosize: bool = ...,
        tank_volume_m3: float | None = ...,
        uniform_energy_factor: float | None = ...,
        heating_capacity_w: float | None = ...,
        setpoint_c: float | None = ...,
        *,
        zone_id: int,
        avg_water_draw_l_per_day: float | None = ...,
        oversizing_factor: float | None = ...,
        electrical_bus_id: int | None = ...,
        ua_w_per_k: float | None = ...,
        jacket_r_value_m2_k_w: float | None = ...,
    ) -> None: ...
    @property
    def electrical_bus_id(self) -> int | None: ...
    @property
    def name(self) -> str: ...
    @property
    def autosize(self) -> bool: ...
    @property
    def tank_volume_m3(self) -> float | None: ...
    @property
    def uniform_energy_factor(self) -> float | None: ...
    @property
    def heating_capacity_w(self) -> float | None: ...
    @property
    def setpoint_c(self) -> float | None: ...
    @property
    def zone_id(self) -> int: ...
    @property
    def avg_water_draw_l_per_day(self) -> float | None: ...
    @property
    def oversizing_factor(self) -> float | None: ...
    @property
    def ua_w_per_k(self) -> float | None: ...
    @property
    def jacket_r_value_m2_k_w(self) -> float | None: ...
    def __repr__(self) -> str: ...

class ElectricResistanceWH:
    """Electric resistance storage water heater. `zone_id` (keyword,
    required) is the zone the heater stands in."""
    def __init__(
        self,
        name: str,
        autosize: bool = ...,
        tank_volume_m3: float | None = ...,
        uniform_energy_factor: float | None = ...,
        heating_capacity_w: float | None = ...,
        setpoint_c: float | None = ...,
        *,
        zone_id: int,
        avg_water_draw_l_per_day: float | None = ...,
        oversizing_factor: float | None = ...,
        branch_circuit: BranchCircuit | None = ...,
        electrical_bus_id: int | None = ...,
        ua_w_per_k: float | None = ...,
        jacket_r_value_m2_k_w: float | None = ...,
    ) -> None: ...
    @property
    def electrical_bus_id(self) -> int | None: ...
    @property
    def name(self) -> str: ...
    @property
    def autosize(self) -> bool: ...
    @property
    def tank_volume_m3(self) -> float | None: ...
    @property
    def uniform_energy_factor(self) -> float | None: ...
    @property
    def heating_capacity_w(self) -> float | None: ...
    @property
    def setpoint_c(self) -> float | None: ...
    @property
    def zone_id(self) -> int: ...
    @property
    def avg_water_draw_l_per_day(self) -> float | None: ...
    @property
    def oversizing_factor(self) -> float | None: ...
    @property
    def ua_w_per_k(self) -> float | None: ...
    @property
    def jacket_r_value_m2_k_w(self) -> float | None: ...
    @property
    def branch_circuit(self) -> BranchCircuit | None: ...
    def __repr__(self) -> str: ...

class HeatPumpWH:
    """Heat pump water heater with electric backup. `zone_id` (keyword,
    required) is the zone the heater stands in and draws its evaporator air
    from."""
    def __init__(
        self,
        name: str,
        autosize: bool = ...,
        tank_volume_m3: float | None = ...,
        cop: float | None = ...,
        backup_capacity_w: float | None = ...,
        compressor_power_w: float | None = ...,
        setpoint_c: float | None = ...,
        *,
        zone_id: int,
        avg_water_draw_l_per_day: float | None = ...,
        oversizing_factor: float | None = ...,
        electrical_bus_id: int | None = ...,
        ua_w_per_k: float | None = ...,
        jacket_r_value_m2_k_w: float | None = ...,
    ) -> None: ...
    @property
    def electrical_bus_id(self) -> int | None: ...
    @property
    def name(self) -> str: ...
    @property
    def autosize(self) -> bool: ...
    @property
    def tank_volume_m3(self) -> float | None: ...
    @property
    def cop(self) -> float | None: ...
    @property
    def backup_capacity_w(self) -> float | None: ...
    @property
    def compressor_power_w(self) -> float | None: ...
    @property
    def setpoint_c(self) -> float | None: ...
    @property
    def zone_id(self) -> int: ...
    @property
    def avg_water_draw_l_per_day(self) -> float | None: ...
    @property
    def oversizing_factor(self) -> float | None: ...
    @property
    def ua_w_per_k(self) -> float | None: ...
    @property
    def jacket_r_value_m2_k_w(self) -> float | None: ...
    def __repr__(self) -> str: ...

class TanklessWaterHeater:
    """Tankless (on-demand) gas water heater. `zone_id` (keyword, required)
    is the zone the heater stands in."""
    def __init__(
        self,
        name: str,
        autosize: bool = ...,
        heating_capacity_w: float | None = ...,
        uniform_energy_factor: float | None = ...,
        setpoint_c: float | None = ...,
        *,
        zone_id: int,
        avg_water_draw_l_per_day: float | None = ...,
        oversizing_factor: float | None = ...,
        electrical_bus_id: int | None = ...,
    ) -> None: ...
    @property
    def electrical_bus_id(self) -> int | None: ...
    @property
    def name(self) -> str: ...
    @property
    def autosize(self) -> bool: ...
    @property
    def heating_capacity_w(self) -> float | None: ...
    @property
    def uniform_energy_factor(self) -> float | None: ...
    @property
    def setpoint_c(self) -> float | None: ...
    @property
    def zone_id(self) -> int: ...
    @property
    def avg_water_draw_l_per_day(self) -> float | None: ...
    @property
    def oversizing_factor(self) -> float | None: ...
    def __repr__(self) -> str: ...

class IndirectTank:
    """Indirect storage tank heated by a boiler. `zone_id` (keyword,
    required) is the zone the tank stands in."""
    def __init__(
        self,
        name: str,
        autosize: bool = ...,
        tank_volume_m3: float | None = ...,
        hx_ua_w_per_k: float | None = ...,
        setpoint_c: float | None = ...,
        *,
        zone_id: int,
        boiler_loop_id: int | None = ...,
        avg_water_draw_l_per_day: float | None = ...,
        oversizing_factor: float | None = ...,
    ) -> None: ...
    @property
    def name(self) -> str: ...
    @property
    def autosize(self) -> bool: ...
    @property
    def tank_volume_m3(self) -> float | None: ...
    @property
    def hx_ua_w_per_k(self) -> float | None: ...
    @property
    def setpoint_c(self) -> float | None: ...
    @property
    def zone_id(self) -> int: ...
    @property
    def boiler_loop_id(self) -> int | None: ...
    @property
    def avg_water_draw_l_per_day(self) -> float | None: ...
    @property
    def oversizing_factor(self) -> float | None: ...
    def __repr__(self) -> str: ...

# ---------------------------------------------------------------------------
# Tariff types
# ---------------------------------------------------------------------------

class ElectricTariff:
    @classmethod
    def from_urdb_json(cls, path: str) -> ElectricTariff: ...
    @classmethod
    def from_json(cls, json_str: str) -> ElectricTariff: ...
    @classmethod
    def from_dict(cls, dict: dict[str, Any]) -> ElectricTariff: ...
    @classmethod
    def builder(cls) -> TariffBuilder: ...
    def to_dict(self) -> dict[str, Any]: ...
    @property
    def name(self) -> str | None: ...
    def __repr__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...

class TariffBuilder:
    def set_name(self, name: str) -> TariffBuilder: ...
    def add_tou_period(
        self, name: str, windows: list[dict[str, Any]], season: str
    ) -> TariffBuilder: ...
    def add_energy_rate(
        self, period_name: str, season: str, rate: float
    ) -> TariffBuilder: ...
    def add_demand_rate(
        self,
        rate_per_kw: float,
        season: str,
        period_name: str | None = None,
        ratchet_fraction: float | None = None,
        lookback_months: int | None = None,
    ) -> TariffBuilder: ...
    def set_tiered_rates(
        self, season: str, thresholds_kwh: list[float], rates_per_kwh: list[float]
    ) -> TariffBuilder: ...
    def set_fixed_charges(
        self, monthly_usd: float = 0.0, daily_usd: float = 0.0
    ) -> TariffBuilder: ...
    def set_export_net_metering(self) -> TariffBuilder: ...
    def set_export_net_billing(
        self, tou_credits: list[dict[str, Any]]
    ) -> TariffBuilder: ...
    def set_export_flat_rate(self, rate: float) -> TariffBuilder: ...
    def set_export_hourly_schedule(self, schedule: list[float]) -> TariffBuilder: ...
    def set_minimum_charge(self, amount: float) -> TariffBuilder: ...
    def set_minimum_charge_excludes_export(
        self, excludes_export: bool
    ) -> TariffBuilder: ...
    def add_demand_tou_period(
        self, name: str, windows: list[dict[str, Any]], season: str
    ) -> TariffBuilder: ...
    def set_billing_cycle(self, cycle_days: int | None = ...) -> TariffBuilder: ...
    def set_seasonal_split(
        self, summer_start_month: int, summer_end_month: int,
        shoulder_start_month: int | None = None,
        shoulder_end_month: int | None = None,
    ) -> TariffBuilder: ...
    def set_demand_window_minutes(self, minutes: int = 15) -> TariffBuilder: ...
    def build(self) -> ElectricTariff: ...
    def __repr__(self) -> str: ...

class TariffEvaluator:
    def __init__(
        self,
        tariff: ElectricTariff,
        start: datetime.datetime,
        end: datetime.datetime,
        interval: datetime.timedelta,
    ) -> None: ...
    def step(
        self,
        *,
        net_power_w: float,
        dt_seconds: float,
        current_time: datetime.datetime,
    ) -> BillingPeriodSummary | None: ...
    def finalize(
        self, sim_end: datetime.datetime
    ) -> BillingPeriodSummary | None: ...
    @property
    def current_metrics(self) -> BillingPeriodSummary: ...
    @property
    def tariff_name(self) -> str: ...
    @property
    def start_time(self) -> datetime.datetime: ...
    @property
    def end_time(self) -> datetime.datetime: ...
    def __repr__(self) -> str: ...

class GasTariff:
    @classmethod
    def from_dict(cls, dict: dict[str, Any]) -> GasTariff: ...
    @classmethod
    def from_json(cls, json_str: str) -> GasTariff: ...
    @classmethod
    def builder(cls) -> GasTariffBuilder: ...
    def to_dict(self) -> dict[str, Any]: ...
    @property
    def name(self) -> str | None: ...
    def __repr__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...

class GasTariffBuilder:
    def set_name(self, name: str) -> GasTariffBuilder: ...
    def set_tiered_rates(
        self, season: str, thresholds_therms: list[float], rates_per_therm: list[float]
    ) -> GasTariffBuilder: ...
    def set_fixed_charges(
        self, monthly_usd: float = 0.0, daily_usd: float = 0.0
    ) -> GasTariffBuilder: ...
    def set_billing_cycle(self, cycle_days: int | None = ...) -> GasTariffBuilder: ...
    def set_seasonal_split(
        self, summer_start_month: int, summer_end_month: int,
        shoulder_start_month: int | None = None,
        shoulder_end_month: int | None = None,
    ) -> GasTariffBuilder: ...
    def build(self) -> GasTariff: ...
    def __repr__(self) -> str: ...

class BillingPeriodSummary:
    @property
    def period_start(self) -> datetime.datetime: ...
    @property
    def period_end(self) -> datetime.datetime: ...
    @property
    def energy_charge_usd(self) -> float: ...
    @property
    def demand_charge_usd(self) -> float: ...
    @property
    def fixed_charge_usd(self) -> float: ...
    @property
    def export_credit_usd(self) -> float: ...
    @property
    def net_bill_usd(self) -> float: ...
    @property
    def peak_demand_kw(self) -> float: ...
    @property
    def total_import_kwh(self) -> float: ...
    @property
    def total_export_kwh(self) -> float: ...
    def to_dict(self) -> dict[str, Any]: ...
    def __repr__(self) -> str: ...

class TariffTelemetry:
    @property
    def period_name(self) -> str: ...
    @property
    def current_rate_usd_per_kwh(self) -> float: ...
    @property
    def export_rate_usd_per_kwh(self) -> float: ...
    @property
    def cumulative_import_j(self) -> float: ...
    @property
    def cumulative_export_j(self) -> float: ...
    @property
    def peak_demand_w(self) -> float: ...
    @property
    def cumulative_energy_cost_usd(self) -> float: ...
    def to_dict(self) -> dict[str, Any]: ...
    def __repr__(self) -> str: ...

# ---------------------------------------------------------------------------
# PV sizing
# ---------------------------------------------------------------------------

class RoofPlane:
    def __init__(
        self,
        area_m2: float,
        tilt_deg: float = 0.0,
        azimuth_deg: float | None = None,
        material: str | None = None,
        boundary_index: int | None = None,
        index: int = 0,
    ) -> None: ...
    @property
    def index(self) -> int: ...
    @property
    def area_m2(self) -> float: ...
    @property
    def tilt_deg(self) -> float: ...
    @property
    def azimuth_deg(self) -> float | None: ...
    @property
    def material(self) -> str | None: ...
    @property
    def boundary_index(self) -> int | None: ...

class UsableRoofArea:
    @property
    def best_plane_idx(self) -> int: ...
    @property
    def usable_m2(self) -> float: ...
    @property
    def max_panels(self) -> int: ...
    @property
    def max_capacity_w(self) -> float: ...
    @property
    def roof_shape(self) -> RoofShape: ...
    @property
    def azimuth_deg(self) -> float: ...
    @property
    def tilt_deg(self) -> float: ...

class PvCandidate:
    @property
    def plane_idx(self) -> int: ...
    @property
    def azimuth_deg(self) -> float: ...
    @property
    def tilt_deg(self) -> float: ...
    @property
    def usable_m2(self) -> float: ...
    @property
    def max_panels(self) -> int: ...
    @property
    def max_capacity_w(self) -> float: ...
    @property
    def solar_score(self) -> float: ...
    @property
    def roof_shape(self) -> RoofShape: ...
    @property
    def boundary_index(self) -> int | None: ...

class PvSizingResult:
    @property
    def capacity_w(self) -> float: ...
    @property
    def num_panels(self) -> int: ...
    @property
    def collector_area_m2(self) -> float: ...
    @property
    def array_azimuth_deg(self) -> float: ...
    @property
    def array_tilt_deg(self) -> float: ...
    @property
    def system_losses_fraction(self) -> float: ...
    @property
    def max_roof_capacity_w(self) -> float: ...
    @property
    def panel_watts(self) -> int: ...
    @property
    def electrical_constraint_binding(self) -> bool: ...
    @property
    def max_ac_w(self) -> float | None: ...
    @property
    def max_backfeed_amps(self) -> float | None: ...
    @property
    def main_panel_ampacity_missing(self) -> bool: ...

def compute_annual_diffuse_fraction(ghi: list[float], dhi: list[float]) -> float: ...
def default_diffuse_fraction() -> float: ...
def is_north_facing(azimuth_deg: float) -> bool: ...
def infer_roof_shape(
    roof_planes: list[RoofPlane],
    facility_type: str | None = None,
    latitude: float | None = None,
    wall_azimuths: list[float] | None = None,
) -> RoofShape: ...
def compute_usable_area(
    roof_planes: list[RoofPlane],
    roof_shape: RoofShape,
    *,
    wall_azimuths: list[float] | None = None,
    latitude: float | None = None,
    panel_watts: int | None = None,
    panel_area_m2: float | None = None,
    diffuse_fraction: float | None = None,
    roof_shape_user_override: bool = False,
) -> UsableRoofArea: ...
def enumerate_pv_candidates(
    roof_planes: list[RoofPlane],
    roof_shape: RoofShape,
    *,
    wall_azimuths: list[float] | None = None,
    latitude: float | None = None,
    panel_watts: int | None = None,
    panel_area_m2: float | None = None,
    diffuse_fraction: float | None = None,
    roof_shape_user_override: bool = False,
) -> list[PvCandidate]: ...
def size_pv_system(
    usable: UsableRoofArea,
    *,
    target_w: float,
    min_w: float = 0.0,
    max_w: float = 14000.0,
    system_losses: float | None = None,
    panel_watts: int | None = None,
    panel_area_m2: float | None = None,
    inverter_ac_w: float | None = None,
    max_dc_ac_ratio: float | None = None,
    main_panel_ampacity: int | None = None,
    main_breaker_ampacity: int | None = None,
    service: ElectricalService | ElectricalServiceName | None = None,
) -> PvSizingResult: ...

def required_main_panel_ampacity(
    *,
    target_ac_w: float,
    main_breaker_amps: int | None = None,
) -> int: ...

def required_service_ampacity(
    service: ElectricalService | ElectricalServiceName,
    *,
    target_ac_w: float,
    standard: AmpacityStandardName,
) -> int: ...

# ---------------------------------------------------------------------------
# Configuration
# ---------------------------------------------------------------------------

class Selection:
    @staticmethod
    def verbosity(verbosity: int) -> Selection: ...
    @staticmethod
    def named(names: list[str]) -> Selection: ...
    @staticmethod
    def pattern(pattern: str) -> Selection: ...
    def state_json(self) -> str:
        """The pickling state: the selection's own serde JSON, so a
        selection crosses a process boundary as data."""
        ...
    def __repr__(self) -> str: ...

class Frequency:
    @staticmethod
    def timestep() -> Frequency: ...
    @staticmethod
    def minutes(n: int) -> Frequency: ...
    @staticmethod
    def hourly() -> Frequency: ...
    @staticmethod
    def daily() -> Frequency: ...
    @staticmethod
    def monthly() -> Frequency: ...
    @staticmethod
    def annual() -> Frequency: ...
    @staticmethod
    def run_period() -> Frequency: ...
    def state_json(self) -> str:
        """The pickling state: the frequency's own serde JSON, so a
        frequency crosses a process boundary as data."""
        ...
    def __repr__(self) -> str: ...

class Destination:
    @staticmethod
    def memory() -> Destination: ...
    @staticmethod
    def parquet(path: str, overwrite: bool = False) -> Destination: ...
    @staticmethod
    def csv(path: str, overwrite: bool = False) -> Destination: ...
    @staticmethod
    def callback() -> Destination: ...
    def state_json(self) -> str:
        """The pickling state: the destination's own serde JSON, so a
        destination crosses a process boundary as data."""
        ...
    def __repr__(self) -> str: ...

class ReportSpec:
    def __init__(
        self,
        name: str,
        selection: Selection,
        destination: Destination,
        frequency: Frequency | None = None,
    ) -> None: ...
    @property
    def name(self) -> str: ...
    @property
    def selection(self) -> Selection: ...
    @property
    def destination(self) -> Destination: ...
    @property
    def frequency(self) -> Frequency: ...
    def state_json(self) -> str:
        """The pickling state: the report spec's own serde JSON, so a
        report spec crosses a process boundary as data."""
        ...
    def __repr__(self) -> str: ...

class HealthPolicy:
    """The run's health policy: which counted health events escalate to a
    run failure, and which stay counted. The empty policy (the default)
    keeps every event counted and nothing escalated; ``strict`` rejects an
    evaluation on its first counted event."""

    def __init__(
        self,
        *,
        max_port_rollbacks: int | None = None,
        max_rejected_control_signals: int | None = None,
        max_clamped_actions: int | None = None,
        max_curve_index_clamps: int | None = None,
        require_warmup_convergence: bool = False,
    ) -> None: ...
    @classmethod
    def strict(cls) -> HealthPolicy: ...
    @property
    def max_port_rollbacks(self) -> int | None: ...
    @property
    def max_rejected_control_signals(self) -> int | None: ...
    @property
    def max_clamped_actions(self) -> int | None: ...
    @property
    def max_curve_index_clamps(self) -> int | None: ...
    @property
    def require_warmup_convergence(self) -> bool: ...
    def __eq__(self, other: object) -> bool: ...
    def __repr__(self) -> str: ...

class WarmupConfig:
    """The warm-up convergence criteria, EnergyPlus's tolerances and day
    counts. Every field left unset keeps its EnergyPlus default:
    temperature_tolerance_c 0.4 delta C on the daily maximum and minimum
    zone air temperature, loads_tolerance 0.04 on the daily peak HVAC
    heating and cooling delivered (the 100 W floor applies), at least
    min_days 1 and at most max_days 25 warm-up days."""

    def __init__(
        self,
        *,
        temperature_tolerance_c: float = ...,
        loads_tolerance: float = ...,
        min_days: int = ...,
        max_days: int = ...,
        **unexpected: object,
    ) -> None: ...
    @property
    def temperature_tolerance_c(self) -> float: ...
    @property
    def loads_tolerance(self) -> float: ...
    @property
    def min_days(self) -> int: ...
    @property
    def max_days(self) -> int: ...
    def __eq__(self, other: object) -> bool: ...
    def __repr__(self) -> str: ...

class ScenarioSpec:
    """The declared scenario: the parameters' distributions, units,
    targets and correlation groups, and the deterministic sampler.
    Declared as a dict (the Rust schema's serde shape): each parameter
    carries its ``name``, ``unit``, ``target`` (either
    ``{"override": {"equipment": ..., "field": ...}}``, landing in the
    dwelling's overrides map, or ``{"patch": {"field": ...}}``, landing
    in the HPXML data patches), ``distribution`` (one of ``uniform``,
    ``normal``, ``lognormal``, ``triangular`` or ``discrete``), and an
    optional ``correlation`` (``{"group": ..., "rho": ...}``). An
    ``override`` target's equipment must be one the assembly's override
    path accepts: the ``Occupancy`` spec is handled outside that path and
    its override is refused, so an occupancy count is not a target. The
    same (master seed, scenario id, building id) reproduces the same
    parameter set bitwise; a different scenario, building or master
    seed draws differently.

    A home's scenario is named twice and the two names are one key: the
    spec's ``scenario_id`` and the run's ``SimulationConfig.scenario_seed``
    both fill the scenario bytes of the scenario-mixed per-dwelling key,
    so a sample at ``(master_seed, scenario_id, bldg_id)`` and a dwelling
    built with that ``master_seed``, ``scenario_seed = scenario_id`` and
    ``bldg_id`` belong to one home. Nothing checks the pairing by
    default: the sampler reads no config and the build reads no record.
    The pairing is checked when the study binds them:
    ``sample_record()`` returns the handle carrying the draw key it ran
    under, and the dwelling constructor's ``scenario_sample=`` argument
    refuses a mismatched triple naming both values, before any home runs.

    The application surface: ``sample_overrides()`` returns the form the
    dwelling constructor's ``overrides=`` accepts, so the override
    targets apply on the Python surface (the handle's through
    ``from_hpxml(scenario_sample=...)``). The patch targets' application
    is the Rust surface's (``hares_core::scenario::apply_sample``): the
    Python record carries the sampled patch values (``sample()``'s
    ``values`` and ``targets``) and there is deliberately no Python
    apply binding."""

    def __init__(self, spec: dict[str, Any]) -> None: ...
    @property
    def name(self) -> str: ...
    def sample(self, master_seed: int, scenario_id: int, bldg_id: int) -> dict[str, Any]: ...
    def sample_overrides(
        self, master_seed: int, scenario_id: int, bldg_id: int
    ) -> dict[str, Any]: ...
    def sample_record(
        self, master_seed: int, scenario_id: int, bldg_id: int
    ) -> ScenarioSample:
        """The sampled record as the pairing handle: the draw key it ran
        under beside the values, so the dwelling constructor can refuse a
        mismatched triple before any home runs."""
        ...

class ScenarioSample:
    """One home's sampled scenario and the draw key it ran under: the
    handle ``ScenarioSpec.sample_record`` returns and
    ``Dwelling.from_hpxml(scenario_sample=...)`` accepts."""

    @property
    def master_seed(self) -> int:
        """The master seed the sample's draws ran under: the draw key's
        first component, beside the scenario id and the building id."""
        ...
    @property
    def scenario_id(self) -> int: ...
    @property
    def bldg_id(self) -> int: ...
    def overrides(self) -> dict[str, Any]:
        """The sampled Override targets in the dwelling constructor's
        ``overrides=`` form; the Patch targets apply through the Rust
        ``apply_sample`` surface."""
        ...

class GridServiceConfig:
    """The declared grid service: the nominal service frequency,
    baseline voltage, optional residential electrical service topology,
    and optional site-level export ceiling of the utility the simulation
    is connected to. The two IEC 60038 nominal services (50.0 and
    60.0 Hz) are the accepted frequencies; an off-nominal disturbance is
    a runtime event set with ``Dwelling.set_frequency``. The baseline
    voltage is a finite value in ``[0.5, 1.5]`` pu; an outage is a
    runtime event set with ``Dwelling.set_grid_voltage(0.0)``.

    ``service`` accepts a preset name (``ElectricalServiceName``) or an
    explicit ``ElectricalService`` table; an absent service resolves to the
    North American split-phase default. The getter returns the preset name
    the service matches, else the explicit table, else ``None``.
    ``site_export_limit_w`` is the whole premise's net active-power export
    ceiling [W]: ``None`` leaves it uncapped and ``0.0`` is strict
    zero-export."""

    def __init__(
        self,
        *,
        frequency_hz: float = ...,
        voltage_pu: float = ...,
        service: ElectricalService | ElectricalServiceName | None = ...,
        site_export_limit_w: float | None = ...,
        **unexpected: object,
    ) -> None: ...
    @property
    def frequency_hz(self) -> float: ...
    @property
    def voltage_pu(self) -> float: ...
    @property
    def service(self) -> ElectricalService | ElectricalServiceName | None: ...
    @property
    def site_export_limit_w(self) -> float | None: ...
    def __eq__(self, other: object) -> bool: ...
    def __repr__(self) -> str: ...

class SimulationConfig:
    """The one simulation config. The `warmup` keyword has three cases:
    an omitted keyword warms up by the Rust default (the EnergyPlus
    criteria, `WarmupConfig()`); an explicit `warmup=None` disables the
    warm-up; a `WarmupConfig(...)` sets the criteria. (The getter reads
    `WarmupConfig | None` only: it cannot distinguish the omitted
    keyword's default from an explicit default `WarmupConfig()`.)

    `physics_profile` selects the physics fidelity profile: `"accurate"`
    (the default exact interior exchange) or the explicitly provisional
    `"fast"` opt-in, whose committed measured validation envelope records
    legitimate cases above its pre-registered ceilings with no BESTEST, A3,
    EnergyPlus-parity, or performance claim."""

    def __init__(
        self,
        *,
        start_time: str,
        duration: int | timedelta,
        time_res: int | timedelta = ...,
        reports: list[ReportSpec] | None = ...,
        diagnostics: bool = ...,
        metrics: bool = ...,
        output_chunk_size: int = ...,
        max_memory_rows: int | None = ...,
        setpoint_deadband_c: float | None = ...,
        metrics_min_hvac_runtime_fraction: float = ...,
        metrics_min_hvac_delivered_j: float = ...,
        master_seed: int = ...,
        scenario_seed: int | None = ...,
        schedule_diversity: str = ...,
        civil_timezone: str | None = ...,
        daylight_saving: Literal["hpxml", "off"] = ...,
        site_location: SiteLocationOverride | None = ...,
        max_consecutive_step_failures: int = ...,
        health_policy: HealthPolicy | None = ...,
        warmup: WarmupConfig | None = ...,
        first_hour_interpolation: str = ...,
        weather_year: str = ...,
        grid: GridServiceConfig | None = ...,
        strict_envelope_lut: bool = ...,
        physics_profile: PhysicsProfileName = "accurate",
        **unexpected: object,
    ) -> None: ...
    @property
    def start_time(self) -> str: ...
    @start_time.setter
    def start_time(self, value: str) -> None: ...
    @property
    def duration(self) -> int: ...
    @duration.setter
    def duration(self, value: int | timedelta) -> None: ...
    @property
    def time_res(self) -> int: ...
    @time_res.setter
    def time_res(self, value: int | timedelta) -> None: ...
    @property
    def diagnostics(self) -> bool: ...
    @diagnostics.setter
    def diagnostics(self, value: bool) -> None: ...
    @property
    def metrics(self) -> bool: ...
    @metrics.setter
    def metrics(self, value: bool) -> None: ...
    @property
    def reports(self) -> list[ReportSpec]: ...
    @reports.setter
    def reports(self, value: list[ReportSpec]) -> None: ...
    @property
    def output_chunk_size(self) -> int: ...
    @output_chunk_size.setter
    def output_chunk_size(self, value: int) -> None: ...
    @property
    def max_memory_rows(self) -> int | None: ...
    @max_memory_rows.setter
    def max_memory_rows(self, value: int | None) -> None: ...
    @property
    def setpoint_deadband_c(self) -> float | None: ...
    @setpoint_deadband_c.setter
    def setpoint_deadband_c(self, value: float | None) -> None: ...
    @property
    def metrics_min_hvac_runtime_fraction(self) -> float: ...
    @metrics_min_hvac_runtime_fraction.setter
    def metrics_min_hvac_runtime_fraction(self, value: float) -> None: ...
    @property
    def metrics_min_hvac_delivered_j(self) -> float: ...
    @metrics_min_hvac_delivered_j.setter
    def metrics_min_hvac_delivered_j(self, value: float) -> None: ...
    @property
    def master_seed(self) -> int: ...
    @master_seed.setter
    def master_seed(self, value: int) -> None: ...
    @property
    def scenario_seed(self) -> int | None: ...
    @scenario_seed.setter
    def scenario_seed(self, value: int | None) -> None: ...
    @property
    def schedule_diversity(self) -> str: ...
    @schedule_diversity.setter
    def schedule_diversity(self, value: str) -> None: ...
    @property
    def civil_timezone(self) -> str | None: ...
    @civil_timezone.setter
    def civil_timezone(self, value: str | None) -> None: ...
    @property
    def daylight_saving(self) -> Literal["hpxml", "off"]: ...
    @daylight_saving.setter
    def daylight_saving(self, value: Literal["hpxml", "off"]) -> None: ...
    @property
    def weather_year(self) -> str: ...
    @weather_year.setter
    def weather_year(self, value: str) -> None: ...
    @property
    def grid(self) -> GridServiceConfig: ...
    @grid.setter
    def grid(self, value: GridServiceConfig) -> None: ...
    @property
    def strict_envelope_lut(self) -> bool: ...
    @strict_envelope_lut.setter
    def strict_envelope_lut(self, value: bool) -> None: ...
    @property
    def physics_profile(self) -> PhysicsProfileName:
        """The physics fidelity profile: ``"accurate"`` (default) or the
        provisional, explicitly opted-in ``"fast"`` profile, whose committed
        measured validation envelope records legitimate cases above its
        pre-registered ceilings with no BESTEST, A3, EnergyPlus-parity, or
        performance claim."""
    @physics_profile.setter
    def physics_profile(self, value: PhysicsProfileName) -> None: ...
    @property
    def site_location(self) -> SiteLocationOverride: ...
    @site_location.setter
    def site_location(self, value: SiteLocationOverride) -> None: ...
    @property
    def max_consecutive_step_failures(self) -> int: ...
    @max_consecutive_step_failures.setter
    def max_consecutive_step_failures(self, value: int) -> None: ...
    @property
    def health_policy(self) -> HealthPolicy: ...
    @health_policy.setter
    def health_policy(self, value: HealthPolicy) -> None: ...
    @property
    def warmup(self) -> WarmupConfig | None: ...
    @warmup.setter
    def warmup(self, value: WarmupConfig | None) -> None: ...
    def validate(self) -> None: ...
    def to_toml(self) -> str: ...
    @classmethod
    def from_toml(cls, s: str) -> SimulationConfig: ...
    def __repr__(self) -> str: ...

class SiteLocationOverride:
    """Explicit site-location override; any set field wins over HPXML and
    weather-file metadata. External weather (``ExternalWeatherConfig``) owns
    its explicit site location instead and rejects a non-empty override."""

    def __init__(
        self,
        *,
        latitude_deg: float | None = None,
        longitude_deg: float | None = None,
        elevation_m: float | None = None,
        utc_offset_h: float | None = None,
    ) -> None: ...
    @property
    def latitude_deg(self) -> float | None: ...
    @property
    def longitude_deg(self) -> float | None: ...
    @property
    def elevation_m(self) -> float | None: ...
    @property
    def utc_offset_h(self) -> float | None: ...
    def __repr__(self) -> str: ...

class NaturalVentilationConfig:
    """The operable-window natural-ventilation control policy.

    Frozen and validated at construction: an unknown mode, an unknown
    schedule key, a non-stateless schedule, a constant schedule, an
    out-of-range cutoff, or a mode reading a field it does not support
    raises ``ValueError`` naming the offending field. Mode-dependent
    defaults apply to every omitted keyword. ``max_outdoor_humidity_ratio``
    takes the mode's default when omitted and an explicit ``None`` clears
    it; ``schedule`` is a tagged schedule dict (see
    ``NaturalVentilationSchedule``). The getters are read-only.
    """

    def __init__(
        self,
        *,
        mode: NaturalVentilationModeName = ...,
        open_fraction: float | None = ...,
        schedule: NaturalVentilationSchedule | None = ...,
        close_on_hvac: bool | None = ...,
        t_base_c: float | None = ...,
        min_outdoor_temp_c: float | None = ...,
        max_outdoor_temp_c: float | None = ...,
        max_outdoor_humidity_ratio: float | None = ...,
        max_ach: float | None = ...,
        **unexpected: object,
    ) -> None: ...
    @property
    def mode(self) -> NaturalVentilationModeName: ...
    @property
    def open_fraction(self) -> float: ...
    @property
    def schedule(self) -> NaturalVentilationSchedule | None: ...
    @property
    def close_on_hvac(self) -> bool: ...
    @property
    def t_base_c(self) -> float | None: ...
    @property
    def min_outdoor_temp_c(self) -> float | None: ...
    @property
    def max_outdoor_temp_c(self) -> float | None: ...
    @property
    def max_outdoor_humidity_ratio(self) -> float | None: ...
    @property
    def max_ach(self) -> float: ...
    def __eq__(self, other: object) -> bool: ...
    def __repr__(self) -> str: ...

class DwellingConfig:
    """Record-based dwelling construction inputs.

    A ``ParsedSchedule`` must carry a source the record can retain. A generated
    handle has no source and raises ``ValueError``; pass ``schedule=None`` to
    generate for this config, or use the handle-based ``Dwelling`` or
    ``DwellingBlueprint`` constructor to reuse the generated series.
    ``zone_manifest`` accepts a manifest file path, inline TOML/JSON text, or
    a ``ZoneManifestDict`` mapping validated through the canonical schema.
    """

    def __init__(
        self,
        hpxml: str | ParsedHpxml,
        schedule: str | ParsedSchedule | None,
        weather: str | ParsedWeather | ExternalWeatherConfig,
        config: SimulationConfig,
        *,
        bldg_id: int = ...,
        defaults: str | ParsedDefaults | None = ...,
        overrides: dict[str, Any] | None = ...,
        zone_manifest: str | ZoneManifestDict | None = ...,
        **unexpected: object,
    ) -> None: ...
    @property
    def hpxml(self) -> str: ...
    @property
    def schedule(self) -> str | None: ...
    @property
    def weather(self) -> str: ...
    @property
    def zone_manifest(self) -> str | None: ...
    @property
    def config(self) -> SimulationConfig: ...
    @property
    def defaults(self) -> str: ...
    @property
    def bldg_id(self) -> int: ...
    @property
    def overrides(self) -> dict[str, Any] | None: ...
    def __repr__(self) -> str: ...

# ---------------------------------------------------------------------------
# Metrics (frozen)
# ---------------------------------------------------------------------------

class TotalEnergyKwh:
    @property
    def net_energy_kwh(self) -> float: ...
    @property
    def gross_consumption_kwh(self) -> float: ...
    @property
    def gross_pv_generation_kwh(self) -> float: ...
    @property
    def per_end_use(self) -> dict[str, float]: ...
    @property
    def duration_hours(self) -> float: ...
    def __repr__(self) -> str: ...

class RollingPeakKw:
    @property
    def peak_15min_kw(self) -> float: ...
    @property
    def peak_30min_kw(self) -> float: ...
    @property
    def peak_60min_kw(self) -> float: ...
    def __repr__(self) -> str: ...

class PeakPowerKw:
    @property
    def per_end_use(self) -> dict[str, float]: ...
    @property
    def rolling_15min_kw(self) -> float: ...
    @property
    def rolling_30min_kw(self) -> float: ...
    @property
    def rolling_60min_kw(self) -> float: ...
    def __repr__(self) -> str: ...

class GridInteractionMetrics:
    @property
    def peak_import_kw(self) -> float: ...
    @property
    def peak_export_kw(self) -> float: ...
    def __repr__(self) -> str: ...

class EnvelopeComponentLoadsKwh:
    @property
    def window_solar_kwh(self) -> float: ...
    @property
    def opaque_conduction_kwh(self) -> float: ...
    @property
    def window_conduction_kwh(self) -> float: ...
    @property
    def internal_mass_kwh(self) -> float: ...
    @property
    def interior_lwr_kwh(self) -> float: ...
    @property
    def infiltration_kwh(self) -> float: ...
    @property
    def ventilation_kwh(self) -> float: ...
    @property
    def hvac_heating_kwh(self) -> float: ...
    @property
    def hvac_cooling_kwh(self) -> float: ...
    @property
    def internal_gains_kwh(self) -> float: ...
    @property
    def duct_loss_kwh(self) -> float: ...
    def __repr__(self) -> str: ...

class EfficiencyMetrics:
    @property
    def hvac_heating_cop(self) -> float | None: ...
    @property
    def hvac_cooling_cop(self) -> float | None: ...
    @property
    def hvac_cooling_seasonal_eer(self) -> float | None: ...
    @property
    def hvac_heating_runtime_fraction(self) -> float | None: ...
    @property
    def hvac_cooling_runtime_fraction(self) -> float | None: ...
    @property
    def water_heater_cop(self) -> float | None: ...
    @property
    def battery_round_trip_efficiency(self) -> float | None: ...
    def __repr__(self) -> str: ...

class GasEnergyMetrics:
    @property
    def total_therms(self) -> float: ...
    @property
    def total_kwh_equivalent(self) -> float: ...
    def __repr__(self) -> str: ...

class Catalogue:
    """Every output variable a built model can produce, declared once,
    typed, with its source. Readable from build on (`Dwelling.catalogue()`)
    and on every finished run (`RunResult.catalogue`)."""
    def variables(self) -> list[Variable]: ...
    def __getitem__(self, name: str) -> Variable: ...
    def __len__(self) -> int: ...
    def __iter__(self) -> Iterator[Variable]: ...
    def __eq__(self, other: object) -> bool: ...
    def digest(self) -> str: ...
    def to_json(self) -> str: ...
    @classmethod
    def from_json(cls, json_str: str) -> Catalogue: ...
    def __repr__(self) -> str: ...

class Variable:
    """One catalogue variable: the column's declaration, read only."""
    @property
    def name(self) -> str: ...
    @property
    def unit(self) -> str: ...
    @property
    def kind(self) -> str: ...
    @property
    def aggregation(self) -> str: ...
    @property
    def sampling(self) -> str: ...
    @property
    def nullable(self) -> bool: ...
    @property
    def source(self) -> str: ...
    @property
    def labels(self) -> list[str] | None: ...
    @property
    def across_homes(self) -> str | None: ...
    @property
    def description(self) -> str: ...
    def __repr__(self) -> str: ...

class ZoneEnvelopeLoadsKwh:
    @property
    def window_solar_kwh(self) -> float: ...
    @property
    def window_conduction_kwh(self) -> float: ...
    @property
    def opaque_conduction_kwh(self) -> float: ...
    @property
    def interior_lwr_kwh(self) -> float: ...
    @property
    def infiltration_kwh(self) -> float: ...
    @property
    def ventilation_kwh(self) -> float: ...
    @property
    def hvac_heating_kwh(self) -> float: ...
    @property
    def hvac_cooling_kwh(self) -> float: ...
    @property
    def internal_gains_kwh(self) -> float: ...
    @property
    def internal_mass_kwh(self) -> float: ...
    @property
    def interzone_partition_kwh(self) -> float: ...
    @property
    def interzone_sensible_kwh(self) -> float: ...
    def __repr__(self) -> str: ...

class ZoneMetrics:
    """One zone's metrics on a multi-zone run."""

    @property
    def zone_key(self) -> str: ...
    @property
    def display_name(self) -> str: ...
    @property
    def floor_area_m2(self) -> float: ...
    @property
    def is_conditioned(self) -> bool: ...
    @property
    def served_by_hvac(self) -> bool: ...
    @property
    def mean_temp_c(self) -> float | None: ...
    @property
    def min_temp_c(self) -> float | None: ...
    @property
    def max_temp_c(self) -> float | None: ...
    @property
    def comfort_hours(self) -> float | None: ...
    @property
    def unmet_load_hours(self) -> float | None: ...
    @property
    def unmet_heating_hours(self) -> float | None: ...
    @property
    def unmet_cooling_hours(self) -> float | None: ...
    @property
    def envelope_loads_kwh(self) -> ZoneEnvelopeLoadsKwh | None: ...
    @property
    def hvac_electric_kwh(self) -> float | None: ...
    @property
    def hvac_heating_delivered_kwh(self) -> float | None: ...
    @property
    def hvac_cooling_delivered_kwh(self) -> float | None: ...
    @property
    def unmet_heating_kwh(self) -> float | None: ...
    @property
    def unmet_cooling_kwh(self) -> float | None: ...
    def __eq__(self, other: object) -> bool: ...
    def __repr__(self) -> str: ...

class RunMetrics:
    @property
    def total_energy_kwh(self) -> TotalEnergyKwh: ...
    @property
    def peak_power_kw(self) -> PeakPowerKw: ...
    @property
    def comfort_hours(self) -> float | None: ...
    @property
    def unmet_load_hours(self) -> float | None: ...
    @property
    def renewable_energy_fraction(self) -> float | None: ...
    @property
    def grid_interaction(self) -> GridInteractionMetrics: ...
    @property
    def envelope_loads_kwh(self) -> EnvelopeComponentLoadsKwh | None: ...
    @property
    def efficiency(self) -> EfficiencyMetrics: ...
    # Fraction of rows where at least one scored setpoint chain/axis
    # (building-level or a conditioned zone's setpoint columns) carried
    # valid non-finite telemetry, counted once per row; None when no scored
    # setpoint surface is configured.
    @property
    def rows_with_partial_setpoint_data_fraction(self) -> float | None: ...
    @property
    def simulation_duration_hours(self) -> float: ...
    @property
    def coverage(self) -> str: ...
    @property
    def nan_step_count(self) -> int: ...
    @property
    def metrics_reliability(self) -> str: ...
    @property
    def combined_total_energy_kwh(self) -> float: ...
    @property
    def gas_energy(self) -> GasEnergyMetrics | None: ...
    @property
    def zone_metrics(self) -> dict[str, ZoneMetrics]: ...
    @property
    def worst_zone_unmet_load_hours(self) -> float | None: ...
    def __repr__(self) -> str: ...

# ---------------------------------------------------------------------------
# Results
# ---------------------------------------------------------------------------

class ReportResult:
    """One report's result as the run delivered it."""
    @property
    def name(self) -> str: ...
    def arrow(self, rechunk: bool = True) -> ArrowStreamExportable: ...
    def table(self, rechunk: bool = True) -> pl.DataFrame: ...
    @property
    def path(self) -> str | None: ...
    @property
    def batches_delivered(self) -> int: ...
    @property
    def rows(self) -> int: ...
    @property
    def frequency(self) -> Frequency: ...
    def __repr__(self) -> str: ...

class CapabilityFlags:
    """The model corrections active in one run, each flag derived from the
    run's resolved model configuration (never a build constant).

    ``version`` is the metadata contract version (currently ``1``).
    ``ground_coupling_iso13370_slab`` is true when a slab boundary resolved
    through a corrected ground-coupling model (the 2D Kiva ground domain on
    the live HPXML path or the retained ISO 13370 reduced annual-harmonic
    path); ``ground_coupling_iso13370_foundation_wall`` when a below-grade
    foundation wall resolved through a corrected ground-coupling model (the
    2D Kiva ground domain or the retained ISO 13370 steady-state and
    whole-basement periodic path). ``envelope_rc_split`` is true when at least
    one resolved boundary layer splits into multiple diurnal RC sub-layers;
    ``envelope_band_limited_ladder`` when at least one two-faced material
    boundary layer exceeds the five-sub-node cap and condenses to the fitted
    band-limited ladder. ``hvac_load_to_setpoint`` is true when at least one
    space-conditioning HVAC unit runs the solver-driven load-to-setpoint
    part-load control law (every real HVAC class at every resolution; the
    generic ``Ideal HVAC`` unit when its active ``ideal_capacity_mode`` is
    ``on``, or ``auto`` at a step of at least 300 s or with four or more
    speeds; the generic ``Other`` placeholder only on its thermostat opt-in;
    Rust custom heating/cooling equipment declaring the law through
    ``Equipment::hvac_load_to_setpoint``, whose default reports ``false`` for
    heating/cooling end uses without sampling per-step solver targets).
    """
    @property
    def version(self) -> int: ...
    @property
    def ground_coupling_iso13370_slab(self) -> bool: ...
    @property
    def ground_coupling_iso13370_foundation_wall(self) -> bool: ...
    @property
    def envelope_rc_split(self) -> bool: ...
    @property
    def envelope_band_limited_ladder(self) -> bool: ...
    @property
    def hvac_load_to_setpoint(self) -> bool: ...
    def __repr__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...

class ModelCorrectionValidity:
    """One model correction's applicability to a run.

    ``correction`` is the correction's stable name
    (``"ground_coupling_iso13370_slab"``,
    ``"ground_coupling_iso13370_foundation_wall"``, ``"envelope_rc_split"``,
    ``"envelope_band_limited_ladder"`` or ``"hvac_load_to_setpoint"``);
    ``state`` is ``"active"`` when the run's configuration takes the corrected
    model path, ``"inactive"`` when the correction's model surface is present
    but the configuration does not exercise the corrected path, and
    ``"not_applicable"`` when the run has no model surface the correction
    covers.
    """
    @property
    def correction(
        self,
    ) -> Literal[
        "ground_coupling_iso13370_slab",
        "ground_coupling_iso13370_foundation_wall",
        "envelope_rc_split",
        "envelope_band_limited_ladder",
        "hvac_load_to_setpoint",
    ]: ...
    @property
    def state(self) -> Literal["active", "inactive", "not_applicable"]: ...
    def __repr__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...

class ModelValidity:
    """The run's model validity: each engine model correction's applicability
    to the run's configuration and the overall scope of the corrected model
    the run covers.

    ``version`` is the metadata contract version (currently ``1``).
    ``scope`` is ``"full"`` when every applicable correction is active,
    ``"partial"`` when at least one applicable correction is inactive, and
    ``"not_applicable"`` when no correction applies to the run.
    ``corrections`` carries one ``ModelCorrectionValidity`` per correction in
    deterministic canonical order.
    """
    @property
    def version(self) -> int: ...
    @property
    def scope(self) -> Literal["full", "partial", "not_applicable"]: ...
    @property
    def corrections(self) -> list[ModelCorrectionValidity]: ...
    def __repr__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...

class RunResult:
    """One simulation run's result, from ``simulate()`` or ``finish()``."""
    @property
    def reports(self) -> list[ReportResult]: ...
    @property
    def metrics(self) -> RunMetrics | None: ...
    @property
    def catalogue(self) -> Catalogue: ...
    @property
    def health(self) -> RunHealth: ...
    @property
    def warnings(self) -> list[Warning]: ...
    @property
    def warnings_dropped(self) -> int: ...
    @property
    def capability_flags(self) -> CapabilityFlags: ...
    @property
    def model_validity(self) -> ModelValidity: ...
    @property
    def provenance(self) -> Provenance: ...
    def export_replay(self, dir: str) -> None:
        """Writes the run's resolved configuration, inputs, seeds and
        build identity into ``dir`` for exact replay: a run reconstructed
        with ``hares.replay(dir, defaults=...)`` from the export alone
        reproduces this run's frames bitwise. Fails with
        ``HaresConfigError`` naming every blocker when the dwelling was
        changed in a way a replay cannot rebuild, and nothing is
        written.

        A script-driven run exports when the external input its script
        applied is the only blocker: the export names the script. It is
        not a self-contained replay, so ``hares.replay`` refuses it with
        ``HaresConfigError`` naming the script; re-running the script
        against the export's configuration is its exact replay. A run that
        used any ``WeatherTick``, including a one-step file-backed override,
        is the exception: it is never exported, even with a recorded script,
        because the manifest carries no tick history."""
    def __repr__(self) -> str: ...

class RunHealth:
    """The run's health totals, recorded unconditionally in every build."""
    @property
    def port_rollbacks(self) -> int: ...
    @property
    def rejected_control_signals(self) -> int: ...
    @property
    def clamped_actions(self) -> int: ...
    @property
    def curve_index_clamps(self) -> int: ...
    @property
    def fluid_payload_absences(self) -> int: ...
    @property
    def evicted_actors(self) -> int: ...
    @property
    def warmup(self) -> WarmupOutcome: ...
    @property
    def energy_closure(self) -> EnergyClosureReport: ...
    def __repr__(self) -> str: ...

class EnergyClosureReport:
    """The run's energy-closure report: the thermal first law the
    per-step thermal-balance invariant enforces, integrated over the run's
    production steps and stated in energy instead of watts."""
    @property
    def system(self) -> ClosureRow: ...
    @property
    def zones(self) -> list[ZoneClosureRow]: ...
    @property
    def residual_ppm_of_gross(self) -> float: ...
    def __repr__(self) -> str: ...

class ClosureRow:
    """One closure row's integrated terms, in Wh (0.001 kWh per Wh).

    No gains or conduction column: the solver's two remaining terms are the
    step map's affine decomposition against a 0 C boundary reference, not
    physical quantities; the row carries the stored change, the meters'
    delivered attribution, the tolerance's gross and the residual.
    """
    @property
    def stored_delta_wh(self) -> float: ...
    @property
    def delivered_end_use_wh(self) -> float: ...
    @property
    def tolerance_gross_wh(self) -> float: ...
    @property
    def residual_wh(self) -> float: ...
    @property
    def residual_ppm_of_gross(self) -> float: ...

class ZoneClosureRow:
    """One zone's run-total share of the energy-closure report, in Wh."""
    @property
    def zone(self) -> int: ...
    @property
    def delivered_end_use_wh(self) -> float: ...
    @property
    def zone_air_stored_wh(self) -> float: ...

class WarmupCheck:
    """Which EnergyPlus warm-up convergence check a zone failed."""
    MaxTemperature: WarmupCheck
    MinTemperature: WarmupCheck
    HeatingLoad: WarmupCheck
    CoolingLoad: WarmupCheck
    @staticmethod
    def from_str(name: str) -> WarmupCheck: ...
    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...
    def __hash__(self) -> int: ...

class WarmupOutcome:
    """How the warm-up convergence loop ended."""
    @property
    def outcome(self) -> str: ...
    @property
    def days_run(self) -> int | None: ...
    @property
    def converged(self) -> bool | None: ...
    @property
    def residuals(self) -> WarmupResiduals | None: ...
    def __repr__(self) -> str: ...

class WarmupResiduals:
    """The final warm-up day's day-over-day residuals."""
    @property
    def worst_zone(self) -> int: ...
    @property
    def max_temperature_c(self) -> float: ...
    @property
    def min_temperature_c(self) -> float: ...
    @property
    def heating_load(self) -> float: ...
    @property
    def cooling_load(self) -> float: ...
    @property
    def failing_zones(self) -> list[WarmupZoneResiduals]: ...
    def __repr__(self) -> str: ...

class WarmupZoneResiduals:
    """One zone's final warm-up day residuals and failed checks."""
    @property
    def zone(self) -> int: ...
    @property
    def max_temperature_c(self) -> float: ...
    @property
    def min_temperature_c(self) -> float: ...
    @property
    def heating_load(self) -> float: ...
    @property
    def cooling_load(self) -> float: ...
    @property
    def failed_checks(self) -> list[WarmupCheck]: ...
    def __repr__(self) -> str: ...
    def __eq__(self, other: object) -> bool: ...

class Warning:
    """One warning a run reports."""
    @property
    def step_index(self) -> int | None: ...
    @property
    def source(self) -> str: ...
    @property
    def message(self) -> str: ...
    def __str__(self) -> str: ...
    def __repr__(self) -> str: ...

class BuildInfo:
    """The build's compile-time identity: what built the engine the
    extension wraps, identical to every run's ``Provenance.build``."""
    @property
    def version(self) -> str: ...
    @property
    def commit(self) -> str | None: ...
    @property
    def dirty(self) -> bool | None: ...
    @property
    def profile(self) -> str: ...
    @property
    def features(self) -> list[str]: ...
    @property
    def rustc(self) -> str: ...
    def __repr__(self) -> str: ...

class ProcessMemory:
    """The process's resident memory at the time of a measurement."""
    @property
    def rss_bytes(self) -> int | None: ...
    @property
    def peak_rss_bytes(self) -> int | None: ...
    @property
    def source(self) -> str: ...
    def __repr__(self) -> str: ...

class Provenance:
    """The run's provenance: what produced it."""
    @property
    def build(self) -> BuildInfo: ...
    @property
    def catalogue_digest(self) -> str: ...
    @property
    def config(self) -> SimulationConfig: ...
    @property
    def bldg_id(self) -> int: ...
    @property
    def site_utc_offset_s(self) -> int: ...
    @property
    def equipment(self) -> list[EquipmentProvenance]: ...
    @property
    def inputs(self) -> dict[str, Any] | None: ...
    @property
    def tariff(self) -> dict[str, Any] | None:
        """The electric tariff the run attached: a dict holding the
        tariff's own dict (``tariff``) and the IANA zone it was attached
        in (``zone``), or ``None`` when the run attached none."""
    @property
    def script(self) -> dict[str, Any] | None:
        """The scenario script that drove the run: a dict holding the
        script's declared name (``name``) and the 64 char hex digest
        over its content (``sha256``), or ``None`` for a run no script
        drove."""
    def __repr__(self) -> str: ...

class EquipmentProvenance:
    """One equipment's init-time provenance."""
    @property
    def name(self) -> str: ...
    @property
    def zone(self) -> int | None: ...
    @property
    def zone_type(self) -> str | None: ...
    @property
    def ocv_source(self) -> str | None: ...
    @property
    def notes(self) -> list[str]: ...
    def __repr__(self) -> str: ...

# ---------------------------------------------------------------------------
# Weather
# ---------------------------------------------------------------------------

class SiteLocation:
    """The explicit site location an external-weather site evaluates at."""

    def __init__(
        self,
        latitude_deg: float,
        longitude_deg: float,
        elevation_m: float,
        utc_offset_h: float,
    ) -> None: ...
    @property
    def latitude_deg(self) -> float: ...
    @property
    def longitude_deg(self) -> float: ...
    @property
    def elevation_m(self) -> float: ...
    @property
    def utc_offset_h(self) -> float: ...
    def __repr__(self) -> str: ...

class WeatherTick:
    """One physically validated weather tick at an exact UTC epoch second.

    ``dew_point_c`` is the authoritative moisture input when supplied: the
    humidity ratio derives from it, it is preserved verbatim, and
    ``outdoor_rh_frac`` remains observed without reconciliation. Omitted
    optional fields derive from the site and required observations.
    ``opaque_sky_cover`` is in tenths, ``0..=10``; omitted means clear sky
    (``0``).
    """

    def __init__(
        self,
        timestamp_unix_s: int,
        outdoor_drybulb_c: float,
        outdoor_rh_frac: float,
        ghi_w_m2: float,
        dni_w_m2: float,
        dhi_w_m2: float,
        wind_speed_m_s: float,
        *,
        pressure_kpa: float | None = None,
        dew_point_c: float | None = None,
        sky_temp_c: float | None = None,
        opaque_sky_cover: float | None = None,
    ) -> None: ...
    @property
    def timestamp_unix_s(self) -> int: ...
    @property
    def outdoor_drybulb_c(self) -> float: ...
    @property
    def outdoor_rh_frac(self) -> float: ...
    @property
    def ghi_w_m2(self) -> float: ...
    @property
    def dni_w_m2(self) -> float: ...
    @property
    def dhi_w_m2(self) -> float: ...
    @property
    def wind_speed_m_s(self) -> float: ...
    @property
    def pressure_kpa(self) -> float | None: ...
    @property
    def dew_point_c(self) -> float | None: ...
    @property
    def sky_temp_c(self) -> float | None: ...
    @property
    def opaque_sky_cover(self) -> float | None: ...
    def __eq__(self, other: object) -> bool: ...
    def __repr__(self) -> str: ...

class WeatherBatch:
    """A fleet-wide batch of weather ticks over C-contiguous float64
    buffers: one scalar UTC epoch shared by every premise plus the required
    and optional channels in ``WeatherTick`` field order.
    ``opaque_sky_cover`` is in tenths, ``0..=10``; omitted means clear sky
    (``0``).

    Every channel must be a 1-D aligned C-contiguous native ``float64``
    buffer of the same shape ``[N]``; supplied channels must not overlap
    each other or, in ``step_into_buffers``, any output, voltage, or action
    buffer. Channel values are validated at construction and again when a
    step copies them into the reusable scratch buffer with the GIL held.
    A batch is bound to its one scalar UTC epoch (``timestamp_unix_s`` is
    immutable): build a fresh batch carrying the next step's epoch for each
    successive step, reusing or mutating the same backing arrays to fill it;
    reusing the same batch object with mutated arrays is valid only for a
    same-epoch retry or restore.
    """

    def __init__(
        self,
        timestamp_unix_s: int,
        outdoor_drybulb_c: Buffer,
        outdoor_rh_frac: Buffer,
        ghi_w_m2: Buffer,
        dni_w_m2: Buffer,
        dhi_w_m2: Buffer,
        wind_speed_m_s: Buffer,
        *,
        pressure_kpa: Buffer | None = None,
        dew_point_c: Buffer | None = None,
        sky_temp_c: Buffer | None = None,
        opaque_sky_cover: Buffer | None = None,
    ) -> None: ...
    @property
    def timestamp_unix_s(self) -> int: ...
    def __len__(self) -> int: ...
    def __repr__(self) -> str: ...

class AnnualClimateSummary:
    """The annual climate constants a file-free site supplies for the
    ground, mains, infiltration, and sky-temperature derivations."""

    def __init__(
        self,
        annual_mean_temp_c: float,
        annual_temp_amplitude_c: float,
        annual_mean_wind_speed_m_s: float,
        *,
        ashrae_622_wsf: float | None = None,
        ground_phase_day: float | None = None,
        sky_model: Literal[
            "clark_allen", "berdahl_martin", "brunt", "idso"
        ]
        | None = None,
    ) -> None: ...
    @property
    def annual_mean_temp_c(self) -> float: ...
    @property
    def annual_temp_amplitude_c(self) -> float: ...
    @property
    def annual_mean_wind_speed_m_s(self) -> float: ...
    @property
    def ashrae_622_wsf(self) -> float | None: ...
    @property
    def ground_phase_day(self) -> float | None: ...
    @property
    def sky_model(self) -> str | None: ...
    def __eq__(self, other: object) -> bool: ...
    def __repr__(self) -> str: ...

class ExternalWeatherConfig:
    """File-free external weather: the explicit site, its annual climate
    summary, and an optional assembly-only initial weather tick validated
    against the run's start epoch. The configuration owns its explicit site,
    so combining it with a non-empty ``SimulationConfig.site_location``
    override is rejected."""

    def __init__(
        self,
        site_location: SiteLocation | SiteLocationOverride | dict[str, float],
        climate: AnnualClimateSummary,
        *,
        initial_weather: WeatherTick | None = None,
    ) -> None: ...
    @property
    def site_location(self) -> SiteLocation: ...
    @property
    def climate(self) -> AnnualClimateSummary: ...
    @property
    def initial_weather(self) -> WeatherTick | None: ...
    def __repr__(self) -> str: ...

class WeatherTimeSeries:
    def to_polars(self) -> pl.DataFrame: ...
    def __len__(self) -> int: ...
    def __repr__(self) -> str: ...
    @property
    def location(self) -> str: ...
    @property
    def latitude(self) -> float: ...
    @property
    def longitude(self) -> float: ...
    @property
    def elevation_m(self) -> float: ...
    @property
    def timezone_offset_h(self) -> float: ...
    @property
    def source_step_secs(self) -> int: ...
    @property
    def record_label(self) -> str: ...
    @property
    def surface_albedo(self) -> list[float] | None: ...

def parse_weather(path: str) -> WeatherTimeSeries: ...
def parse_epw(path: str) -> WeatherTimeSeries: ...
def parse_psm3(path: str) -> WeatherTimeSeries: ...
def parse_tmy3(path: str) -> WeatherTimeSeries: ...
def parse_resstock_csv(
    path: str,
    elevation_m: float,
    latitude: float,
    longitude: float,
    timezone_offset_h: float,
) -> WeatherTimeSeries: ...

# ---------------------------------------------------------------------------
# Fleet
# ---------------------------------------------------------------------------

class FleetShardSpec:
    """One shard's identity and its contiguous slice of the fleet's homes."""
    @property
    def shard_index(self) -> int: ...
    @property
    def shard_count(self) -> int: ...
    @property
    def home_range(self) -> range: ...
    def __repr__(self) -> str: ...

class FleetShardPlan:
    """A balanced contiguous partition of a fleet's homes across shards."""
    @classmethod
    def contiguous(cls, home_count: int, shard_count: int) -> FleetShardPlan: ...
    @property
    def home_count(self) -> int: ...
    @property
    def shard_count(self) -> int: ...
    @property
    def ranges(self) -> list[FleetShardSpec]: ...
    def shard_of(self, home_index: int) -> FleetShardSpec | None: ...
    def merge_shards(
        self,
        report: FleetReport,
        fragments: Sequence[str | Path],
        *,
        memory_budget_bytes: int | None = None,
        fixed_reserve_bytes: int = 0,
        raise_on_failure: bool | None = None,
    ) -> FleetMergedResult:
        """Deterministically merge the listed fragment directories into the
        table-level aggregate, covered-weight and homes tables."""
    def __repr__(self) -> str: ...

class Fleet:
    @classmethod
    def from_buildings(
        cls,
        configs: list[DwellingConfig],
        sample_weights: list[float] | None = ...,
        *,
        alignment: Alignment | None = ...,
    ) -> Fleet: ...
    @classmethod
    def from_resstock(
        cls,
        metadata_path: str,
        buildings_dir: str,
        weather_dir: str,
        filter: dict[str, str] | None = ...,
        resstock_version: ResStockVersion | str | None = ...,
        typical_year: int | None = ...,
        duration_s: int | None = ...,
        defaults_path: str | None = ...,
        *,
        alignment: Alignment | None = ...,
        master_seed: int | None = ...,
        physics_profile: PhysicsProfileName = "accurate",
    ) -> Fleet:
        """Build a fleet from ResStock metadata and the unpacked buildings
        directory. ``physics_profile`` names the profile every built home
        runs: ``"accurate"`` (the default exact interior exchange) or the
        explicitly provisional ``"fast"`` opt-in, whose committed measured
        validation envelope records legitimate cases above its pre-registered
        ceilings with no BESTEST, A3, EnergyPlus-parity, or performance
        claim; an unknown token raises ``ValueError`` naming both labels."""
    def simulate(
        self,
        report: FleetReport,
        *,
        n_threads: int | None = ...,
        chunk_size: int = 64,
        raise_on_failure: bool | None = ...,
        progress: Callable[[int, int], None] | None = ...,
        memory_budget_bytes: int | None = None,
        per_dwelling_bytes: int | None = None,
        fixed_reserve_bytes: int = 0,
    ) -> FleetResult:
        """Simulate the fleet through the streaming ordered fold.

        The keyword-only memory budget is opt-in: ``memory_budget_bytes`` sets
        the accounted ceiling, optional ``per_dwelling_bytes`` overrides the
        calibrated per-dwelling charge, and ``fixed_reserve_bytes`` is explicit
        headroom excluded from ``accounted_bytes``. Invalid budget kwargs
        (``bool``, non-int, overflow, non-positive budget or charge, a negative
        reserve, or an advanced keyword without a budget) raise ``ValueError``
        before any Rust work. A budgeted run clamps its chunk size to the
        maximum homes the budget admits and refuses over-budget chunks,
        in-flight outcomes, fold growth, or final tables with
        ``HaresSimulationError`` carrying the structured refusal attributes.
        """
    def shard(self, spec: FleetShardSpec) -> Fleet:
        """Slice the fleet to the shard specification, preserving alignment
        and progress and clearing the full-fleet construction report."""
    def merge_shards(
        self,
        report: FleetReport,
        fragments: Sequence[str | Path],
        *,
        memory_budget_bytes: int | None = None,
        fixed_reserve_bytes: int = 0,
        raise_on_failure: bool | None = None,
    ) -> FleetMergedResult:
        """Build the balanced contiguous plan over this fleet's home count and
        the fragment count, then delegate to ``FleetShardPlan.merge_shards``
        without building or running any dwelling."""
    def simulate_to_fragment(
        self,
        report: FleetReport,
        directory: str | Path,
        *,
        n_threads: int | None = ...,
        chunk_size: int = 64,
        raise_on_failure: bool | None = ...,
        progress: Callable[[int, int], None] | None = ...,
        shard_index: int | None = None,
        shard_count: int | None = None,
        shard: FleetShardSpec | None = None,
        home_index_offset: int | None = None,
        memory_budget_bytes: int | None = None,
        per_dwelling_bytes: int | None = None,
        fixed_reserve_bytes: int = 0,
    ) -> FleetRunSummary:
        """Simulate the fleet and publish one canonical Arrow IPC fragment
        directory: six uncompressed IPC files plus a complete ``manifest.json``
        written last with the canonical schema digest and per-file SHA-256
        hashes. ``shard_index`` and ``shard_count`` must be supplied
        together and cannot be combined with ``shard``; invalid combinations
        raise ``ValueError`` before any Rust work. A pre-sliced ``shard``
        fleet must hold exactly the shard's home count."""
    def __len__(self) -> int: ...
    def __repr__(self) -> str: ...

class Alignment:
    """The fleet's declared time alignment: ``instant(offset)`` buckets
    every home on the offset's period boundaries and labels the rows at
    the offset; at non-``Frequency.run_period()`` frequencies all resolved
    homes must share at least one whole reference period in their
    fleet-wide common window. ``local_clock()`` aligns the rows by the
    naive local period start the homes share."""
    @classmethod
    def instant(cls, offset: str) -> Alignment: ...
    @classmethod
    def local_clock(cls) -> Alignment: ...
    def __repr__(self) -> str: ...

class Coverage:
    @property
    def weight_total(self) -> float: ...
    @property
    def weight_ok(self) -> float: ...
    @property
    def weight_degraded(self) -> float: ...
    @property
    def weight_failed(self) -> float: ...
    def __repr__(self) -> str: ...

class FleetReport:
    def __init__(
        self,
        selection: Selection,
        frequency: Frequency,
        health_policy: HealthPolicy | None = ...,
    ) -> None: ...
    @property
    def selection(self) -> Selection: ...
    @property
    def frequency(self) -> Frequency: ...
    @property
    def health_policy(self) -> HealthPolicy: ...
    def __repr__(self) -> str: ...

class FleetObservationPlan:
    """The frozen fleet observation layout: one ordered field list resolved
    against every dwelling of the fleet at plan build, failing on an unknown
    field or a channel no home carries. Every dwelling writes the same row
    shape; a channel only some homes carry reads ``0.0`` for an absent power
    or flow channel and ``NaN`` for an absent state channel on the homes that
    lack it."""

    @property
    def n_dwellings(self) -> int: ...
    @property
    def n_fields(self) -> int: ...
    @property
    def fields(self) -> list[str]: ...
    @property
    def field_units(self) -> list[str]: ...
    def __repr__(self) -> str: ...

class SteppableFleet:
    @classmethod
    def from_configs(
        cls,
        configs: list[DwellingConfig],
        n_threads: int = 0,
        *,
        memory_budget_bytes: int | None = None,
        per_dwelling_bytes: int | None = None,
        fixed_reserve_bytes: int = 0,
    ) -> SteppableFleet:
        """Build one steppable fleet from dwelling configs.

        The keyword-only memory budget is opt-in: ``memory_budget_bytes``
        sets the accounted ceiling, optional ``per_dwelling_bytes`` overrides
        the calibrated per-dwelling charge, and ``fixed_reserve_bytes`` is
        explicit headroom excluded from ``accounted_bytes``. Invalid budget
        kwargs (``bool``, non-int, overflow, non-positive budget or charge, a
        negative reserve, or an advanced keyword without a budget) raise
        ``ValueError`` before any Rust work. A budget refusal raises
        ``HaresSimulationError`` carrying the structured refusal attributes.
        """
    @classmethod
    def from_hpxml_batch(
        cls,
        hpxml_paths: Sequence[str | ParsedHpxml],
        weather_paths: (
            str
            | ParsedWeather
            | ExternalWeatherConfig
            | Sequence[str | ParsedWeather | ExternalWeatherConfig]
        ),
        *,
        start_time: str | None = None,
        duration: int | timedelta | None = None,
        dt_seconds: float | None = None,
        config: SimulationConfig | None = None,
        enable_zip_voltage: bool = True,
        n_threads: int = 0,
        schedule_paths: (
            str | ParsedSchedule | Sequence[str | ParsedSchedule | None] | None
        ) = None,
        defaults: str | ParsedDefaults | None = None,
        bldg_ids: Sequence[int] | None = None,
        overrides: Sequence[dict[str, object] | None] | None = None,
        memory_budget_bytes: int | None = None,
        per_dwelling_bytes: int | None = None,
        fixed_reserve_bytes: int = 0,
    ) -> SteppableFleet:
        """Build one steppable fleet from a batch of HPXML documents.

        ``hpxml_paths`` holds one path or ``ParsedHpxml`` handle per home.
        ``weather_paths`` is one path, ``ParsedWeather``, or
        ``ExternalWeatherConfig`` broadcast over every home, or one entry per
        home. External weather builds need disabled warm-up, so pass
        ``config=SimulationConfig(..., warmup=None)``.
        ``schedule_paths`` is absent (a
        schedule generated from the default profiles), one path or
        ``ParsedSchedule`` broadcast over every home, or one entry per home
        where an entry may be ``None`` for a generated schedule on that
        home. ``defaults`` supplies the shared defaults directory path or
        ``ParsedDefaults`` handle (the packaged defaults tree when omitted).
        ``bldg_ids`` defaults to each document's zero-based position;
        ``overrides`` is one dict (or ``None``) per home. An already-parsed
        handle is used as parsed: the file it came from is never read again,
        so a handle whose source has moved or been removed still builds.

        Without ``config``, both ``start_time`` and ``duration`` are
        required and ``dt_seconds`` (default ``900.0``) sets the timestep,
        which must be a finite, positive whole number of seconds. A
        ``config`` supplies the whole span verbatim and is mutually
        exclusive with ``start_time``, ``duration`` and ``dt_seconds``.

        ``enable_zip_voltage=True`` runs the defaults tree's voltage-
        dependent ZIP table (conservation voltage reduction response);
        ``False`` rewrites every defaults-carried primary equipment row to
        constant active and reactive power (including custom rows,
        gas-furnace blower rows, and gas-boiler pump rows), while hard-coded
        secondary motor rows (``FAN_MOTOR_ZIP``/``LOOP_PUMP_ZIP`` on
        electric HVAC, AC, and heat pumps) and direct resistive
        ``P = V^2/R`` deep-sag physics remain outside the defaults table.

        An empty ``hpxml_paths``, a per-home sequence whose length differs
        from the batch, an invalid simulation span, a negative
        ``n_threads`` and invalid memory-budget kwargs raise ``ValueError``.
        """
    def memory_usage(self) -> FleetMemoryUsage:
        """The fleet's current accounted memory usage beside a fresh
        diagnostic ``ProcessMemory`` reading. The resident fleet reports
        ``live_home_count = homes``, its full-run ``Destination::Memory``
        recorder projection in ``result_bytes``, and zero fold/checkpoint
        bytes outside active codec work.
        """
    def observation_plan(self, fields: Sequence[str]) -> FleetObservationPlan:
        """Compile the fleet's shared observation layout for ``fields``: one
        plan per dwelling filling the same ordered row. A field no dwelling
        carries, or a field the resolver rejects, raises ``ValueError``
        naming it; an actor telemetry channel must resolve on every dwelling.
        """
    def step(
        self,
        weather: WeatherTick | Sequence[WeatherTick] | WeatherBatch | None = None,
    ) -> list[FleetStepEntry]:
        """Step the fleet once. ``weather`` is a one-shot tick broadcast to
        every active premise, a sequence of per-premise ticks, a
        ``WeatherBatch`` whose C-contiguous ``float64`` channels are copied
        with the GIL held, or ``None`` for file-backed weather. Every
        supplied tick is validated for the whole fleet before any premise
        mutates: one invalid tick rejects the call with zero partial state
        mutation and no latched ``terminal_error``."""
    @property
    def build_errors(self) -> list[SteppableBuildError]: ...
    def set_grid_voltage(self, dwelling_index: int, voltage_pu: float) -> None: ...
    def set_grid_voltages(self, voltages_pu: Buffer) -> None:
        """Set one grid voltage per dwelling from a C-contiguous float64
        buffer of shape ``[n_dwellings]``. Every value is validated before
        any dwelling changes, so a refused vector leaves the fleet untouched.
        The buffer is read with the GIL released; no other Python thread may
        access it or an alias until the call returns.
        """
    def step_into_buffers(
        self,
        outputs: Sequence[tuple[FleetObservationPlan, Buffer]],
        *,
        actions: Buffer | None = None,
        action_plan: ActionPlan | None = None,
        voltages_pu: Buffer | None = None,
        weather: WeatherTick | Sequence[WeatherTick] | WeatherBatch | None = None,
    ) -> list[FleetStepError]:
        """Step the fleet once and write each dwelling's observation row into
        every ``(FleetObservationPlan, buffer)`` output, reading the optional
        ``actions`` and ``voltages_pu`` buffers in place with the GIL
        released.

        Every supplied buffer is validated before anything changes: native
        float64, C-contiguity, alignment when non-empty, writable outputs,
        exact 1-D/2-D shapes, matching ``actions``/``action_plan`` pairing,
        and pairwise non-overlap across all input and output buffers (a
        ``WeatherBatch`` channel must also not overlap any output,
        ``voltages_pu``, or ``actions`` buffer). Action rows targeting
        missing equipment, deadband-band violations, and fleets whose health
        policy sets ``max_clamped_actions`` are also rejected atomically with
        ``ValueError`` before any dwelling mutates. The caller contract: no
        other Python thread may access any supplied buffer or an alias until
        the call returns.

        ``weather`` is the optional one-shot weather argument: a broadcast
        ``WeatherTick``, per-premise ticks, a ``WeatherBatch`` whose current
        channel values are copied into a reusable Rust scratch buffer with
        the GIL held, or ``None``. Every active external-weather premise
        requires a tick and every supplied tick must match its premise's
        exact UTC epoch; inactive (failed or ended) premises are skipped
        without blocking active premises, while a supplied tick for an
        inactive premise still undergoes physical validation. One invalid
        tick rejects the whole call atomically with no latched
        ``terminal_error``.

        Returns one ``FleetStepError`` per failed dwelling or observation
        (failed rows are filled with NaN) and ``[]`` on a healthy step.
        """
    def set_grid_voltage_all(self, voltage_pu: float) -> None: ...
    def set_frequency(self, dwelling_index: int, frequency_hz: float) -> None: ...
    def set_frequency_all(self, frequency_hz: float) -> None: ...
    def set_price_signal_all(
        self,
        electricity_price: float,
        export_price: float | None = ...,
        ghg_intensity: float | None = ...,
    ) -> None:
        """The fleet-wide per-field price update: the named fields apply
        to every dwelling, the omitted fields preserve each dwelling's
        stored value. Non-finite values are refused."""
    def update_price_signal_all(self, signal: dict[str, float | None]) -> None:
        """The dict form of the fleet-wide per-field price update: the
        named fields apply to every dwelling, the absent fields preserve
        them. Accepts the same keys as the dwelling's
        ``set_price_signal``: an unknown key and a dict naming no field
        are refused."""
    def apply_control(
        self,
        dwelling_index: int,
        name: str,
        signal: ControlSignal,
    ) -> None: ...
    def snapshot_state(self, indices: Sequence[int] | None = None) -> bytes:
        """Capture the selected dwellings as a ``HARESFS`` frame, or the
        whole fleet when ``indices`` is ``None``. A ``Sequence`` of
        non-negative indices selects those dwellings, canonicalized into
        ascending order, so an unsorted selection restores the same
        dwellings either way. A negative or out-of-range index raises
        ``IndexError``; an empty or duplicate selection raises
        ``ValueError``. Restoring a full-fleet frame rewinds the fleet
        clock; restoring a subset frame restores in place only at the step
        at which it was captured."""
    def restore_state(self, state: bytes, seed: int | None = None) -> None:
        """Restore a frame captured by ``snapshot_state``. A full-fleet
        frame rewinds the fleet clock to the snapshot's step; a subset frame
        restores in place only at the step at which it was captured. A
        ``seed`` re-derives every restored dwelling's random streams for
        that seed, so equal seeds resume identical trajectories. A malformed
        or mismatched frame, or a cleanly rejected corrupt payload, raises
        ``ValueError``. Validation and ordinary restore failures leave the
        fleet unchanged; a panic or failed rollback poisons it and later
        mutations fail closed. Every configured report must use a memory
        destination."""
    def telemetry(self, dwelling_index: int) -> Telemetry: ...
    def equipment_descriptors(self, dwelling_index: int) -> list[EquipmentDescriptor]:
        """Each equipment's descriptor for the dwelling, in equipment
        order: the typed surface the per-DER folds group on (the
        descriptor's ``equipment_type`` and ``end_use``, the engine's own
        kind, never a name heuristic)."""
    def is_finished(self) -> bool: ...
    def time_res_s(self) -> float: ...
    def total_steps(self) -> int: ...
    def current_step(self) -> int: ...
    def current_timestamp_unix_s(
        self, dwelling_index: int | None = None
    ) -> int:
        """One dwelling's current step-start UTC epoch second, or the common
        instant of every active (non-failed, non-ended) premise when
        ``dwelling_index`` is omitted (the timestamp a broadcast
        ``WeatherTick`` must carry)."""
    def aligned_current_timestamp_unix_s(self) -> int:
        """The common exact UTC epoch second of the fleet's active
        (non-failed, non-ended) dwellings: the instant a broadcast
        ``WeatherTick`` must carry."""
    def __len__(self) -> int: ...
    def __repr__(self) -> str: ...

class FleetTable:
    """One fleet result table: the aggregate, the covered weight behind it
    or the homes table, as the run delivered it."""
    def arrow(self, rechunk: bool = True) -> ArrowStreamExportable: ...
    def table(self, rechunk: bool = True) -> pl.DataFrame: ...

class FleetResult:
    @property
    def aggregate(self) -> FleetTable: ...
    @property
    def covered_weight(self) -> FleetTable: ...
    @property
    def homes(self) -> FleetTable: ...
    @property
    def coverage(self) -> Coverage: ...
    @property
    def n_succeeded(self) -> int: ...
    @property
    def n_failed(self) -> int: ...
    @property
    def peak_live_home_results(self) -> int: ...
    @property
    def memory_usage(self) -> FleetMemoryUsage:
        """The finished result's accounted memory usage beside a fresh
        diagnostic ``ProcessMemory`` reading, evaluated on demand.

        ``live_home_count`` and the shared, live, fold and checkpoint
        components are zero; ``result_bytes`` is the actual retained result.
        """
    @property
    def zone_metrics(self) -> dict[int, dict[str, ZoneMetrics]]: ...
    def __repr__(self) -> str: ...

class FleetRunSummary:
    """The summary of one ``simulate_to_fragment`` run."""
    @property
    def homes(self) -> int: ...
    @property
    def coverage(self) -> Coverage: ...
    @property
    def n_succeeded(self) -> int: ...
    @property
    def n_degraded(self) -> int: ...
    @property
    def n_failed(self) -> int: ...
    @property
    def effective_chunk_size(self) -> int: ...
    @property
    def peak_live_home_results(self) -> int: ...
    @property
    def memory_usage(self) -> FleetMemoryUsage:
        """The finished run's accounted memory usage, captured once at run
        end: ``live_home_count`` and shared/live/fold/checkpoint components
        are zero, ``result_bytes`` is the sink's final retained bytes."""
    def __repr__(self) -> str: ...

class FleetMergedResult:
    """The table-level outcome of a deterministic coordinator merge."""
    @property
    def aggregate(self) -> FleetTable: ...
    @property
    def covered_weight(self) -> FleetTable: ...
    @property
    def homes(self) -> FleetTable: ...
    @property
    def coverage(self) -> Coverage: ...
    @property
    def n_succeeded(self) -> int: ...
    @property
    def n_degraded(self) -> int: ...
    @property
    def n_failed(self) -> int: ...
    def __repr__(self) -> str: ...

class FleetMemoryUsage:
    """Accounted memory usage for a resident fleet or finished batch result,
    beside a diagnostic ``ProcessMemory`` reading.

    ``accounted_bytes`` is the saturating sum of ``shared_input_bytes``,
    ``live_home_bytes``, ``fold_bytes``, ``result_bytes`` and
    ``checkpoint_bytes`` and excludes ``fixed_reserve_bytes``. Every
    admission test compares ``accounted_bytes + fixed_reserve_bytes`` with
    ``budget_bytes``. The per-dwelling charge is a calibrated planning
    ceiling, not a live RSS reading; ``process_memory`` is diagnostic only
    and never participates in admission.
    """

    @property
    def homes(self) -> int: ...
    @property
    def live_home_count(self) -> int: ...
    @property
    def per_dwelling_charge_bytes(self) -> int: ...
    @property
    def shared_input_bytes(self) -> int: ...
    @property
    def live_home_bytes(self) -> int: ...
    @property
    def fold_bytes(self) -> int: ...
    @property
    def result_bytes(self) -> int: ...
    @property
    def checkpoint_bytes(self) -> int: ...
    @property
    def accounted_bytes(self) -> int: ...
    @property
    def fixed_reserve_bytes(self) -> int: ...
    @property
    def budget_bytes(self) -> int | None: ...
    @property
    def has_unestimated_shared(self) -> bool: ...
    @property
    def process_memory(self) -> ProcessMemory: ...
    def __repr__(self) -> str: ...

# ---------------------------------------------------------------------------
# Exceptions
# ---------------------------------------------------------------------------

class FatalDwellingError(RuntimeError):
    """Raised when a Dwelling is fatally poisoned (irrecoverable internal state)."""

class HaresConfigError(ValueError):
    """Raised when a configuration value is invalid or referenced but missing."""

class HaresEquipmentError(ValueError):
    """Raised when an equipment operation is invalid."""

class HaresSimulationError(RuntimeError):
    """Raised when a simulation cannot proceed.

    Variant-specific attributes are attached dynamically and are present only
    on the corresponding failure; each is mutable on the raised instance:

    * A fleet memory-budget refusal carries ``component``
      (``"shared_inputs"``, ``"live_homes"``, ``"fold_cells"``, ``"results"``,
      or ``"checkpoint"``), ``budget_bytes``, ``accounted_bytes``,
      ``attempted_bytes`` (``18446744073709551615`` when unestimable shared
      input memory refuses), ``fixed_reserve_bytes``, ``home_index``,
      ``bldg_id``, and ``homes_admitted``.
    * ``NoCoveredWeightStream`` carries ``ok``, ``degraded``, and ``failed``.
    * ``FleetRunFailures`` carries ``failures`` (``list[str]``).
    * The legacy ``NoCoveredWeight`` fleet-simulation error carries the
      diagnostic ``homes`` polars ``DataFrame``.
    """

    component: str | None
    budget_bytes: int | None
    accounted_bytes: int | None
    attempted_bytes: int | None
    fixed_reserve_bytes: int | None
    home_index: int | None
    bldg_id: int | None
    homes_admitted: int | None
    ok: int | None
    degraded: int | None
    failed: int | None
    failures: list[str] | None
    homes: pl.DataFrame | None

class HaresHealthPolicyError(HaresSimulationError):
    """Raised when a counted health event crosses the run's health policy
    limit for it. The attributes carry the violation's fields: ``event``
    (the event's name), ``step_index`` (the step it crossed at, or ``None``
    for an event during warm-up or for the convergence check at its end),
    ``source`` (the equipment or actor that produced the event), ``count``
    (the run-total count at the crossing) and ``limit`` (the policy limit
    it crossed)."""

class HaresCallbackError(HaresSimulationError):
    """Raised when a run's batch callback fails it: an exception from the
    attached callable (chained as ``__cause__``), a callback re-entering
    the dwelling, or a callback report whose run recorded with none
    attached."""

# ---------------------------------------------------------------------------
# Parsed-input handles: parse once, share across dwellings
# ---------------------------------------------------------------------------

class ParsedHpxml:
    @classmethod
    def from_path(cls, path: str) -> ParsedHpxml: ...
    @classmethod
    def from_text(cls, text: str) -> ParsedHpxml: ...

class ParsedWeather:
    @classmethod
    def from_path(cls, path: str) -> ParsedWeather: ...
    @classmethod
    def from_text(cls, text: str, format: str) -> ParsedWeather: ...
    @classmethod
    def from_external(cls, config: ExternalWeatherConfig) -> ParsedWeather: ...
    @property
    def is_external(self) -> bool: ...
    @property
    def elevation_m(self) -> float: ...
    @property
    def latitude(self) -> float: ...
    @property
    def longitude(self) -> float: ...
    @property
    def timezone_offset_h(self) -> float: ...

class ParsedSchedule:
    @classmethod
    def from_path(cls, path: str, weather_meta: ParsedWeather | None = ...) -> ParsedSchedule: ...
    @classmethod
    def from_text(cls, text: str, weather_meta: ParsedWeather | None = ...) -> ParsedSchedule: ...

class ParsedDefaults:
    def __init__(
        self,
        base: str,
        files: dict[str, str] | None = ...,
        zip_class_overrides: dict[str, ZipOverride] | None = ...,
    ) -> None: ...
    def read_files(self) -> list[str]: ...
    def with_file(self, relative_path: str, content: str) -> ParsedDefaults: ...
    def with_zip_overrides(
        self, overrides: dict[str, ZipOverride]
    ) -> ParsedDefaults: ...
    def with_zip_for_class(
        self, class_name: str, **coefficients: float
    ) -> ParsedDefaults: ...

class ParsedInputs:
    """The parsed-input handles one blueprint is built from."""
    @property
    def hpxml(self) -> ParsedHpxml: ...
    @property
    def weather(self) -> ParsedWeather: ...
    @property
    def schedule(self) -> ParsedSchedule: ...
    @property
    def defaults(self) -> ParsedDefaults: ...

class DwellingBlueprintRef:
    """The frozen blueprint a dwelling was built from."""
    def parsed_inputs(self) -> ParsedInputs: ...
    def hvac_stage_table(self, name: str) -> HvacStageTable | None:
        """The frozen blueprint's composition-resolved stage table for the
        named DX equipment, or ``None`` when no matching DX equipment exists.
        Capacities are still deferred to autosizing; the ratios are populated."""
    def multi_head_stage_table(self, name: str) -> MshpStageTable | None:
        """The frozen blueprint's composition-resolved multi-head stage
        summary for the named ``Multi Head Mini Split``, or ``None`` for any
        other class."""

# ---------------------------------------------------------------------------
# DwellingBlueprint
# ---------------------------------------------------------------------------

class DwellingBlueprint:
    @classmethod
    def from_hpxml(
        cls,
        hpxml: str | ParsedHpxml,
        schedule: str | ParsedSchedule | None,
        weather: str | ParsedWeather | ExternalWeatherConfig,
        config: SimulationConfig,
        *,
        bldg_id: int = ...,
        defaults: str | ParsedDefaults | None = ...,
        overrides: dict[str, Any] | None = ...,
        zone_manifest: str | ZoneManifestDict | None = ...,
        natural_ventilation: NaturalVentilationConfig | None = ...,
        **unexpected: object,
    ) -> DwellingBlueprint:
        """Build a blueprint from HPXML inputs and settings.

        ``overrides["envelope"]["soil_volumetric_heat_capacity_j_m3_k"]``
        overrides the Kiva foundation soil volumetric heat capacity
        [J/(m^3*K)]; absent, the physical HPXML soil conductivity divided by
        diffusivity (``k / alpha``) governs. Non-finite, non-positive, or
        non-numeric values fail closed at assembly.
        ``overrides["envelope"]["soil_capacity_mode"]`` selects
        ``"physical_hpxml"`` (the default physical ``k / alpha`` capacity) or
        ``"energyplus_parity"``, which resolves only the capacity to the
        pinned OpenStudio-HPXML ``BaseMaterial.Soil`` values written into
        ResStock/EnergyPlus ``Foundation:Kiva:Settings`` inputs
        (``1842.3 * 418.7 = 771,371.01 J/(m^3*K)``, not the EnergyPlus IDD
        object defaults) while retaining the HPXML conductivity. Combining
        ``"energyplus_parity"`` with
        ``soil_volumetric_heat_capacity_j_m3_k`` fails closed naming both
        fields, and unknown tokens fail closed at assembly. ``zone_manifest``
        accepts a manifest file path, inline TOML/JSON text, or a
        ``ZoneManifestDict`` mapping."""
        ...
    def equipment_names(self) -> list[str]: ...
    def hvac_stage_table(self, name: str) -> HvacStageTable | None:
        """The composition-resolved stage table for the named DX equipment,
        or ``None`` when no matching DX equipment exists. ``stage_capacities_w``
        is ``None`` while the capacity is deferred to autosizing."""
    def multi_head_stage_table(self, name: str) -> MshpStageTable | None:
        """The composition-resolved multi-head stage summary for the named
        ``Multi Head Mini Split``, or ``None`` for any other class. An outdoor
        capacity pending autosize reports empty ``stage_capacities_w`` and
        ``autosize = True``; head-only autosizing retains explicit outdoor stages."""
    def remove_equipment(self, name: str) -> None: ...
    def remove_equipment_by_end_use(self, end_uses: EndUse | list[EndUse]) -> int: ...
    def set_natural_ventilation(
        self, config: NaturalVentilationConfig | None
    ) -> None:
        """Set (or clear, with ``None``) the operable-window
        natural-ventilation policy before ``build()``. The override travels
        in ``overrides.json``, so it does not mark the blueprint edited and a
        replay reproduces it cleanly."""
    def add_equipment(self, obj: BlueprintEquipmentInput) -> None: ...
    def add_custom_equipment(self, factory: Callable[[], CustomEquipment]) -> None: ...
    def validate(self) -> dict[str, Any]:
        """Run the assembly alone and read the resolved model back as a
        dict, with no warm-up and no step: the same read-back
        ``Dwelling.resolved_model()`` returns, including ``electrical_service``
        (the uniform seven-key ``ResolvedElectricalServiceDict``), each
        equipment's live metadata (``inverter_capacity_va``, ``der_1547`` and
        ``hvac_controller``, one ``ResolvedEquipmentDict`` per equipment),
        ``physics`` (the built solver's effective profile and
        interior-exchange models as a ``ResolvedPhysicsDict``), and the
        assembly's construction-time ``warnings``."""
    def catalogue(self) -> Catalogue: ...
    def build(self) -> Dwelling: ...
    def __repr__(self) -> str: ...

# ---------------------------------------------------------------------------
# Dwelling
# ---------------------------------------------------------------------------

class TimestepsIter:
    def __iter__(self) -> Iterator[Any]: ...
    def __next__(self) -> Any: ...
    def __repr__(self) -> str: ...

class BatchInfo:
    """What a batch callback learns about the batch it receives."""

    @property
    def report(self) -> str: ...
    @property
    def bldg_id(self) -> int: ...
    @property
    def batch_index(self) -> int: ...

class Dwelling:
    @classmethod
    def from_hpxml(
        cls,
        hpxml: str | ParsedHpxml,
        schedule: str | ParsedSchedule | None,
        weather: str | ParsedWeather | ExternalWeatherConfig,
        config: SimulationConfig,
        *,
        bldg_id: int = ...,
        defaults: str | ParsedDefaults | None = ...,
        overrides: dict[str, Any] | None = ...,
        zone_manifest: str | ZoneManifestDict | None = ...,
        natural_ventilation: NaturalVentilationConfig | None = ...,
        scenario_sample: ScenarioSample | None = ...,
        **unexpected: object,
    ) -> Dwelling: ...
    # ``overrides`` retypes equipment parameters at assembly. A key targets
    # an equipment by class or instance name, applied in ascending
    # precedence: the wildcard (``"all"`` or ``"*"``), the class name
    # (``"PV"``), then the instance name (``"PV #2"``), each later layer
    # winning field by field, and an instance key reuses its class's
    # schema. ``Dwelling.equipment_names()`` lists the assembled instance
    # names (beside the separately accepted class names): a multi-instance
    # class is canonically numbered (``"PV #1"``, ``"PV #2"``, ...) and a
    # single-instance blueprint spec may carry a custom instance name (the
    # equipment object's ``name`` argument). Keys never match a
    # ``SystemIdentifier``; an unknown, reserved-colliding, or ambiguous key
    # raises ``HaresEquipmentError`` naming it. The reserved ``"envelope"``
    # override also accepts ``soil_volumetric_heat_capacity_j_m3_k``
    # [J/(m^3*K)]; absent, the physical HPXML soil ``k / alpha`` capacity
    # governs, and non-finite, non-positive, or non-numeric values fail
    # closed at assembly. Its ``soil_capacity_mode`` accepts
    # ``"physical_hpxml"`` (default) or ``"energyplus_parity"`` (the pinned
    # OpenStudio-HPXML ``BaseMaterial.Soil`` values written into
    # ResStock/EnergyPlus ``Foundation:Kiva:Settings`` inputs,
    # ``1842.3 * 418.7 = 771,371.01 J/(m^3*K)``, not the EnergyPlus IDD
    # object defaults, with the HPXML conductivity); combining the parity mode
    # with the numeric capacity fails closed naming both fields.
    # ``zone_manifest`` accepts a multi-zone manifest file path, inline
    # TOML/JSON text, or a ``ZoneManifestDict`` mapping, validated through the
    # canonical ``ZoneManifest`` schema before the dwelling builds.
    # ``scenario_sample`` is the pairing handle ``ScenarioSpec.sample_record``
    # returns: its overrides apply after the draw-key check, and a
    # mismatched (master seed, scenario id, building id) is refused before
    # any home runs.
    def blueprint(self) -> DwellingBlueprintRef: ...
    @property
    def zones(self) -> list[ZoneInfoDict]: ...
    def initialize(self) -> None: ...
    def timesteps(self) -> TimestepsIter: ...
    def catalogue(self) -> Catalogue: ...
    def resolved_model(self) -> dict[str, Any]:
        """The resolved-parameter read-back: the parameters the physics
        actually uses, computed at assembly, after defaults, autosizing and
        overrides and before warm-up, and kept current for live roster and
        DER changes. SI floats and strings throughout: ``equipment`` (each
        entry's ``parameters`` as ``name``/``value``/``unit`` dicts, the
        active ``heating_setpoint``/``cooling_setpoint`` provenance labels,
        and its live DER metadata ``inverter_capacity_va`` and
        ``der_1547`` as a ``ResolvedDer1547Dict`` or ``None``, and its live
        controller metadata ``hvac_controller`` as a
        ``ResolvedHvacControllerDict`` or ``None``, refreshed by controller
        mutation, replacement, and checkpoint restore),
        ``boundaries`` (the RC network's effective R, films, C and layers,
        and each boundary's ``lut`` LUT provenance as a ``ResolvedLutDict``
        or ``None``), ``zones`` (one ``ResolvedZoneDict`` per thermal zone,
        sorted by ascending zone id), ``electrical_service`` (the live
        uniform seven-key ``ResolvedElectricalServiceDict``, refreshed by
        ``upgrade_panel`` and ``set_electrical_service``), ``windows``
        (each entry's ``overhang`` as a ``ResolvedOverhangDict`` or
        ``None``), ``infiltration``, ``doorways`` (each configured doorway's
        ``connection_id``, modelled endpoint zone ids and resolved design-day
        ``sizing_open_fraction``),
        ``natural_ventilation``
        (the resolved AFN configuration and per-aperture geometry/provenance
        as a ``ResolvedNaturalVentilationDict``, or ``None`` when the dwelling
        has no operable windows and no explicit ``no_vent`` override),
        ``physics`` (the built solver's effective profile and
        interior-exchange models as a ``ResolvedPhysicsDict``, with no
        duplicate top-level ``physics_profile`` key), ``site``,
        ``clock`` (the run's
        first step's local wall clock, the site offset, the step and the
        simulated step count of the configured horizon), ``setpoints`` (the
        active heating and cooling setpoint sources) and ``warnings``
        (the assembly's construction-time warnings, one
        ``"{source}: {message}"`` string each, as ``take_warnings()``
        returns them). Same read-back as ``DwellingBlueprint.validate()``."""
    def simulate(self) -> RunResult: ...
    def finish(self) -> RunResult: ...
    def health(self) -> RunHealth: ...
    def step(self, weather: WeatherTick | WeatherBatch | None = None) -> StepResult:
        """Execute one timestep. ``weather`` is a one-shot ``WeatherTick``
        (or a ``WeatherBatch`` holding exactly one tick), required on an
        external-weather dwelling and an exact one-step override on a
        file-backed one. An invalid, mistimed, or missing external tick
        fails closed before any state changes and leaves the next call
        retryable."""
    def current_timestamp_unix_s(self) -> int:
        """The current step-start UTC epoch second, independent of any
        civil daylight-saving display offset."""
    def apply_control(
        self, name: str, signal: ControlSignal, priority: Priority | None = ...
    ) -> None: ...
    def queue_end_use_control(
        self, end_use: EndUse, signal: ControlSignal
    ) -> None:
        """Queue a control signal for every equipment with ``end_use`` (the
        broadcast path): a statically supported, numerically valid active
        demand-response broadcast skips explicitly not-addressable HVAC units
        as expected non-delivery, counts them in
        ``Telemetry.dr_non_addressable_signals``, and records
        neither a rejection nor a warning."""
    def add_actor(self, actor: Actor) -> None: ...
    def add_actor_by_name(
        self,
        actor_type: str,
        name: str,
        params: dict[str, Any] | None = ...,
    ) -> None: ...
    def set_price_signal(self, signal: dict[str, float | None]) -> None:
        """The per-field price update: the dict's named fields
        (``electricity_price``, ``export_price``, ``ghg_intensity``)
        overwrite the stored ones and the absent fields preserve them, so
        a partial dict wipes nothing. An unknown key and a dict naming no
        field are refused, as are non-finite values."""
    def record_script(self, name: str, sha256: str) -> None:
        """Records the scenario script driving the run for its provenance:
        the script's declared name and the 64 char lowercase hex SHA-256
        digest over its content (the form ``Provenance.script`` renders).
        The scenario engine calls this once, at the first applied event;
        the script's content stays the caller's to hold."""
    def set_grid_voltage(self, voltage_pu: float) -> None: ...
    def set_frequency(self, frequency_hz: float) -> None: ...
    def upgrade_panel(
        self, main_breaker_a: int, *, busbar_rating_a: int | None = ...
    ) -> None:
        """Upgrade the service panel's main breaker, optionally setting its
        busbar rating. ``busbar_rating_a=None`` leaves an existing busbar
        untouched, so a smaller existing busbar fails closed instead of
        fabricating a larger one. The candidate is pre-flighted read-only
        against every installed equipment, including a custom equipment's
        ``validate_electrical_service`` hook: an invalid candidate, a hook
        exception or a branch-circuit refusal leaves the dwelling, its
        resolved model and every installed equipment untouched; a custom
        hook's exception propagates verbatim and a built-in refusal raises
        ``HaresEquipmentError``. A no-op upgrade records no replay blocker.
        Python ``bool`` arguments are rejected with ``TypeError``."""
        ...
    def set_electrical_service(
        self,
        service: ElectricalService | ResolvedElectricalServiceDict | ElectricalServiceName,
    ) -> None:
        """Replace the dwelling's electrical service mid-run with a preset
        name, an explicit ``ElectricalService`` table, or the uniform
        ``ResolvedElectricalServiceDict`` read-back. The candidate is
        validated in full and pre-flighted read-only against every installed
        equipment, including a custom equipment's
        ``validate_electrical_service`` hook, before any state changes: an
        invalid service, a hook exception or a branch-circuit refusal leaves
        the dwelling, its resolved model and every installed equipment
        untouched. A custom hook's exception propagates verbatim and a
        built-in refusal raises ``HaresEquipmentError``. A candidate equal to
        the live service is a no-op and records no replay blocker."""
        ...
    @property
    def occupancy_multiplier(self) -> float:
        """The runtime occupancy multiplier applied to the scheduled occupant
        count and the occupancy-driven gains. Starts at ``1.0``, survives
        steps and checkpoint round-trips, and resets to ``1.0`` on a full
        reset."""
        ...
    def set_occupancy_multiplier(self, multiplier: float) -> None:
        """Replace the runtime occupancy multiplier. The value must be finite
        and ``>= 0.0``; ``-0.0`` canonicalizes to ``+0.0``. An invalid value
        raises ``ValueError`` and leaves the previous multiplier unchanged."""
        ...
    @property
    def natural_ventilation_open_fraction_override(self) -> float | None:
        """The runtime operable-window open-fraction override, or ``None``
        when the configured natural-ventilation policy governs."""
        ...
    def set_natural_ventilation_open_fraction_override(
        self, fraction: float | None
    ) -> None:
        """Set the operable-window open-fraction override (``None`` releases
        it back to the configured policy). A non-``None`` value must be finite
        and in ``[0.0, 1.0]``; ``-0.0`` canonicalizes to ``+0.0``. An invalid
        value raises ``ValueError`` and leaves the previous override
        unchanged."""
        ...
    def usage_group_targets(self, target: str) -> list[str]:
        """The sorted equipment names a reserved equipment-group action target
        addresses on the live roster (``@plug_loads``, ``@appliances`` or
        ``@water_heaters``), using the engine's typed usage-group
        classification. A target outside those groups raises ``ValueError``;
        an empty group returns an empty list."""
        ...
    def take_warnings(self) -> list[str]: ...
    def push_warning(self, message: str) -> None: ...
    def actor_count(self) -> int: ...
    def attach_callback(
        self,
        report: str,
        fn: Callable[[BatchInfo, ArrowArrayExportable], None],
    ) -> None: ...
    def clear_equipment(self) -> None: ...
    def remove_equipment_by_end_use(self, end_uses: list[EndUse]) -> int: ...
    def check_control(self, equipment: str, signal: ControlSignal) -> None:
        """Refuses, changing nothing, a control signal the dwelling's
        equipment would refuse when it is applied: the queue-time
        acceptance check the batch step runs before any action applies."""
        ...
    def latest_env(self) -> dict[str, Any]: ...
    def setpoints_reconciled(self) -> dict[str, Any]: ...
    # Available only when compiled with the "observe" feature.
    def enable_observer(self, capacity: int) -> None: ...
    def drain_observations(self) -> list[dict[str, Any]]:
        """The buffered step snapshots, oldest first, emptying the buffer.

        Each snapshot holds ``step_index``, ``timestamp`` and, per phase it
        observed, ``post_environment``, ``post_nonthermal_equipment``,
        ``post_thermal_equipment`` and ``post_solvers``. An equipment
        phase's ``ports["thermal"]`` lists one tuple per zone,
        ``(zone_id, convective_w, radiant_w, shortwave_w, latent_w)``: the
        heat on that zone's port by path, convective to the air, long-wave
        radiant and short-wave (visible) to the surfaces, and latent.
        ``post_solvers`` carries the envelope's component gains, among them
        ``port_convective_w``, ``port_radiant_w`` and ``port_shortwave_w``.
        """
    # Available only when compiled with the "profiling" feature.
    def profiling_summary(self) -> ProfilingSummary:
        """Per-phase wall-clock split of the work done so far.

        Raises ``NotImplementedError`` unless the extension is built with the
        ``profiling`` feature (``maturin develop --release --features profiling``).
        """
    def telemetry(self) -> Telemetry: ...
    def equipment_descriptors(self) -> list[EquipmentDescriptor]: ...
    def equipment(self) -> list[Equipment]: ...
    def equipment_names(self) -> list[str]: ...
    def hvac_stage_table(self, name: str) -> HvacStageTable | None:
        """The post-autosize stage table for the named DX equipment, or
        ``None`` when no matching DX equipment exists. ``stage_capacities_w``
        is populated even when the unit was autosized."""
    def multi_head_stage_table(self, name: str) -> MshpStageTable | None:
        """The post-autosize multi-head stage summary for the named
        ``Multi Head Mini Split``, or ``None`` for any other class."""
    def equipment_zip(self, name: str) -> dict[str, float | bool] | None: ...
    def thermostat_band_range(self, name: str) -> tuple[float, float] | None: ...
    def thermostat_axes(self, name: str) -> list[str] | None: ...
    def premise_zip(self) -> dict[str, Any] | None: ...
    def add_equipment(self, equipment: EquipmentInput) -> None: ...
    def add_battery(self, battery: Battery) -> None: ...
    def add_pv(self, pv: PV) -> None: ...
    def add_ev(self, ev: EV) -> None: ...
    def add_protocol_bridge(self, bridge: ProtocolBridge) -> None: ...
    def add_custom_equipment(self, equipment: CustomEquipment) -> None: ...
    def add_ev_with_driver(
        self,
        vehicle_id: VehicleId,
        archetype_id: EvArchetypeId,
        seed: int,
    ) -> None: ...
    def remove_equipment(self, name: str) -> None:
        """Remove the named equipment. An actor bound to it by name, such as
        an IdealThermostat targeting it, is removed with it, and the removal
        is reported in `take_warnings()`: its control no longer applies."""
        ...
    def replace_equipment(
        self,
        name: str,
        equipment: EquipmentInput,
        *,
        transfer_state: bool = False,
    ) -> None:
        """Replace the named equipment.

        ``transfer_state=False`` (the default) initializes the replacement
        fresh from its own configuration. ``transfer_state=True`` transfers
        supported first-law continuity state from the evicted equipment before
        the roster commits: a storage water heater carries its volume-weighted
        mean tank temperature and draw-schedule position, a battery carries
        its stored energy and pack state, an EV carries its pack and DER
        state while adopting the replacement charger hardware, and an HVAC
        unit carries its live thermostat setpoints and setpoint schedules
        while resetting its equipment-local cycle, defrost,
        startup, and lockout timers and preserving the replacement's
        configured ``min_on_time_s`` and ``min_off_time_s`` without
        perturbing thermal or humidity solver state, and a cooking range or
        clothes dryer carries its active cycle clock proportionally onto the
        replacement's phase duration along with its random stream position
        and event-schedule cursors. An unsupported, cross-domain, or
        cross-appliance replacement, a chemistry change, infeasible SOC
        bounds, removing a latched DER 1547 trip, an HVAC
        ``runtime_setpoints`` value incompatible with the replacement
        thermostat class or setpoint gap, or any other invalid state raises
        and leaves the dwelling unchanged."""
        ...
    def hvac_controller(self, name: str) -> ResolvedHvacControllerDict | None:
        """The live HVAC controller metadata and configured switching band of
        the named equipment, or ``None`` when the equipment is not a
        thermostat-owning HVAC unit. Raises ``HaresEquipmentError`` for an
        unknown equipment name."""
        ...
    def update_hvac_controller(
        self,
        name: str,
        *,
        smart_thermostat: bool | None = None,
        line_voltage_controller: bool | None = None,
        deadband_precision_c: float | None = None,
        remote_dr_addressable: bool | None = None,
    ) -> bool:
        """Update the named thermostat-owning HVAC unit's controller
        capabilities atomically, returning whether the controller state
        changed. Omitted keywords leave the corresponding capability
        unchanged; an empty update, unknown name, non-HVAC target, invalid
        connectivity transition, setpoint-gap violation, or bool
        ``deadband_precision_c`` raises without mutating the dwelling."""
        ...
    def update_all_hvac_controllers(
        self,
        *,
        smart_thermostat: bool | None = None,
        line_voltage_controller: bool | None = None,
        deadband_precision_c: float | None = None,
        remote_dr_addressable: bool | None = None,
    ) -> int:
        """Update every thermostat-owning HVAC unit's controller capabilities
        atomically, returning how many changed. Every target is validated
        read-only before any unit mutates, so a rejection leaves all units
        untouched."""
        ...
    def duct_distribution(self, name: str) -> DuctDistributionDict | None:
        """The full resolved duct distribution of the named HVAC unit, or
        ``None`` when the equipment is not an HVAC unit with a duct
        distribution. Raises ``HaresEquipmentError`` for an unknown equipment
        name."""
        ...
    def update_duct_sealing(
        self,
        name: str,
        *,
        supply_leakage_frac: float | None = None,
        return_leakage_frac: float | None = None,
        supply_r_m2_k_w: float | None = None,
        return_r_m2_k_w: float | None = None,
        dse: float | None = None,
    ) -> float:
        """Update the named ducted HVAC unit's live duct distribution
        atomically, returning its effective distribution system efficiency
        after the update. Omitted keywords leave the corresponding field
        unchanged; an empty update, a non-finite or out-of-range value, an
        unknown name, a non-ducted or non-HVAC target, or a bool numeric
        argument raises without mutating the dwelling."""
        ...
    def seal_all_ducts(
        self,
        *,
        supply_leakage_frac: float | None = None,
        return_leakage_frac: float | None = None,
        supply_r_m2_k_w: float | None = None,
        return_r_m2_k_w: float | None = None,
        dse: float | None = None,
    ) -> int:
        """Update every ducted HVAC unit's live duct distribution atomically,
        returning how many changed. Every target is validated read-only before
        any unit mutates, so a rejection leaves all units and the port-slot
        layout untouched. A bool numeric argument raises ``TypeError``."""
        ...
    @overload
    def update_der(self, name: str, *, inverter_capacity_va: float) -> bool:
        """Update the named DER's live apparent-power rating only."""
        ...
    @overload
    def update_der(self, name: str, *, der_1547: Der1547Settings | None) -> bool:
        """Replace (or remove, with ``None``) the named DER's grid-code layer."""
        ...
    @overload
    def update_der(
        self,
        name: str,
        *,
        inverter_capacity_va: float,
        der_1547: Der1547Settings | None,
    ) -> bool:
        """Update the named DER's live apparent-power rating and grid-code layer."""
        ...
    def update_equipment(
        self,
        name: str,
        *,
        charging_curve: str | dict[str, Any] | None = ...,
        ocv_table: list[tuple[float, float]]
        | dict[str, Any]
        | pl.DataFrame
        | None = ...,
        uneg_table: list[tuple[float, float]]
        | dict[str, Any]
        | pl.DataFrame
        | None = ...,
    ) -> None: ...
    def set_equipment_lut(self, name: str, lut_type: LutType, data: Any) -> None: ...
    def clear_equipment_lut(self, name: str, lut_type: LutType) -> None: ...
    def has_equipment_lut(self, name: str, lut_type: LutType) -> bool: ...
    def validate_control(self, name: str, signal: ControlSignal) -> bool: ...
    def reset_with_seed(self, seed: int) -> None: ...
    def reseed(self, seed: int) -> None: ...
    def observation_plan(self, fields: list[str]) -> ObservationPlan: ...
    def observe_into(self, plan: ObservationPlan, out: Buffer) -> None: ...
    def save_state(
        self, *, format: Literal["json", "binary"] = "json"
    ) -> bytes: ...
    def load_state(self, state: bytes) -> None: ...
    def save_runtime_state(self) -> bytes: ...
    def load_state_with_runtime(self, state: bytes, runtime_state: bytes) -> None: ...
    def snapshot_state(
        self, *, format: Literal["json", "binary"] = "json"
    ) -> bytes: ...
    def restore_state(self, state: bytes, seed: int | None = None) -> None: ...
    def save_checkpoint(
        self, *, format: Literal["json", "binary"] = "json"
    ) -> bytes: ...
    def restore_building_state(self, state: bytes) -> None: ...
    def set_solar_override(
        self,
        data: str
        | pl.DataFrame
        | dict[int, dict[str, Any]]
        | list[list[dict[str, Any]]],
    ) -> None: ...
    def clear_solar_override(self) -> None: ...
    def has_solar_override(self) -> bool: ...
    def surface_ids(self) -> list[int]: ...
    def roof_planes(self) -> list[RoofPlane]: ...
    def pv_candidates(self) -> list[PvCandidate]: ...
    def estimate_pv_capacity(
        self,
        *,
        target_w: float,
        min_w: float = 0.0,
        max_w: float = ...,
        diffuse_fraction: float | None = ...,
        panel_watts: int | None = ...,
        panel_area_m2: float | None = ...,
        system_losses: float | None = ...,
        inverter_ac_w: float | None = ...,
        max_dc_ac_ratio: float | None = ...,
        main_panel_ampacity: int | None = ...,
        main_breaker_ampacity: int | None = ...,
        service: ElectricalService | ElectricalServiceName | None = ...,
        roof_shape: RoofShape | None = ...,
    ) -> PvSizingResult: ...
    def set_electric_tariff(
        self,
        tariff: ElectricTariff,
        timezone: str | None = ...,
    ) -> None: ...
    def set_gas_tariff(self, tariff: GasTariff) -> None: ...
    def billing_summaries(self) -> list[BillingPeriodSummary]: ...
    def tariff_telemetry(self) -> TariffTelemetry | None: ...
    @property
    def dwelling_fatal(self) -> bool: ...
    def config(self) -> SimulationConfig: ...
    def __repr__(self) -> str: ...

# ---------------------------------------------------------------------------
# Calibration
# ---------------------------------------------------------------------------

class CalibrationDwelling:
    """The immutable calibration evaluation surface over a dwelling's
    configuration.

    Wraps the configuration the source dwelling was built from (its
    inputs, settings, reports and warm-up policy) and evaluates it: each
    ``evaluate`` call builds a fresh immutable dwelling blueprint with
    the call's overrides and seed, freezes ONE observation plan, runs the
    requested independent periods and returns the observations as Arrow
    IPC. The source dwelling is never acquired: an evaluation cannot
    touch its state, and its runtime state (registered actors, applied
    controls, an attached tariff, stepped history) is not part of what
    an evaluation runs.

    An unknown override or observation field fails with 0 run steps
    simulated (the observation plan freezes against a no-warm-up build,
    before any build that simulates); an evaluate with zero periods is
    refused, never substituted with empty output; every failure is the
    engine's own typed exception class, carrying the failing ``stage``
    and the ``steps_simulated`` as attributes. The same seed, overrides
    and periods reproduce byte-identical IPC."""
    @classmethod
    def from_dwelling(cls, dwelling: Dwelling) -> CalibrationDwelling: ...
    def attach_callback(
        self, report: str, fn: Callable[[BatchInfo, ArrowArrayExportable], None]
    ) -> None:
        """Attaches the callable as the runs' batch callback, applied to
        every period's dwelling before its steps: the same attachment
        ``Dwelling.attach_callback`` performs. The report must be the
        configuration's own and deliver to the callback destination."""
    def evaluate(
        self,
        overrides: dict[str, Any] | None,
        observation_fields: list[str],
        periods: list[tuple[str, int]],
        seed: int,
    ) -> CalibrationRun:
        """Runs the whole override-build-plan-run-return transaction.

        ``overrides`` merges over the configuration's own per equipment
        key, the caller's entries winning; ``observation_fields`` freeze
        one plan, one column per field in this order; ``periods`` are
        independent ``(start, duration_seconds)`` runs, each built from
        a fresh immutable blueprint carrying the overrides and the seed
        (period 0 reuses the no-warm-up plan-freeze build when period 0
        also disables warm-up, producing results bit-identical to a
        fresh build); ``seed`` is the master seed the periods' random
        streams derive from. The periods run sequentially, one dwelling
        resident at a time.
        """
    def __repr__(self) -> str: ...

class CalibrationRun:
    """One calibration evaluation's result: the observations of every
    period as one Arrow table, the warm-up outcomes and the provenance
    in the schema's metadata."""
    @property
    def fields(self) -> list[str]:
        """The observation fields, in column order (the caller's order)."""
    @property
    def seed(self) -> int: ...
    @property
    def n_periods(self) -> int: ...
    @property
    def rows(self) -> int:
        """Observation rows over all periods: one per step."""
    @property
    def steps_simulated(self) -> int:
        """The run steps the evaluation simulated, all periods together."""
    def warmup_residuals(self) -> list[WarmupOutcome]:
        """The periods' warm-up outcomes, in period order: the engine's
        own ``RunHealth.warmup`` values, read off the finished runs. A
        disabled warm-up reads ``disabled`` with no residuals; a one-day
        warm-up reads ``ran`` with no residuals (no predecessor to diff
        against)."""
    def arrow(self) -> ArrowStreamExportable:
        """The observations as an Arrow stream; the schema's metadata
        carries the surface, the seed, the periods, the fields and
        units, the warm-up outcomes and the provenance."""
    def ipc_bytes(self) -> bytes:
        """The observations as the Arrow IPC stream's bytes: the schema
        message, then every row, then the end. The same inputs and seed
        produce byte-identical bytes."""
    @property
    def results(self) -> list[RunResult]:
        """The finished runs' results, one per period in period order:
        the reports the configuration declared ride every period's run."""
    def __repr__(self) -> str: ...

# ---------------------------------------------------------------------------
# Gym / RL
# ---------------------------------------------------------------------------

class ActionPlan:
    """The frozen RL action plan: the action layout, the per-equipment signal
    types and the per-column clip bounds compiled once into a sorted, typed
    mapping from a flat action row to control signals and dwelling-level
    setters. Five reserved ``@``-prefixed targets address whole equipment
    groups (``@plug_loads``, ``@appliances``, ``@water_heaters``; signal type
    ``UsageMultiplier`` with field ``multiplier`` or ``usage_multiplier``) or
    dwelling state (``@occupancy`` with ``occupancy_multiplier`` or
    ``multiplier``, signal type ``OccupancyMultiplier``; ``@natural_ventilation``
    with ``open_fraction`` or ``natural_ventilation_open_fraction``, signal
    type ``NaturalVentilationOpenFraction``), expanding groups deterministically
    against each dwelling's live roster in Phase 1 and applying the dwelling
    targets symmetrically. Compilation validates everything decidable without
    a dwelling (duplicate and case-variant duplicate fields, removed action
    keys, unknown signal types and unknown reserved targets, a ``deadband_c``
    column with no setpoint, an unknown ``ReactiveSetpoint`` field, a
    ``release`` column on any signal kind other than ``ReactiveSetpoint``, a
    ``ReactiveSetpoint`` without its ``var`` column, a missing required column
    for any of the fifteen signal kinds, duplicate aliases of one canonical
    slot, an unknown field on any signal kind, a ``duration_s_present``
    without a ``duration_s``, malformed bounds, continuous bounds outside the
    field's numeric domain, and discrete bounds outside the canonical code
    range or containing no valid code, including operable-window bounds inside
    ``[0, 1]`` or release-enabled ``low == -1.0`` with ``0.0 <= high <= 1.0``)
    and raises ``ValueError`` on the first fault. A compiled plan is immutable
    and can be reused for every step of an episode."""

    MODE_RELEASE: float
    """The action value (``-1.0``) that releases a stored mode override."""

    NAT_VENT_RELEASE: float
    """The action value (``-1.0``) that releases a stored operable-window
    override back to the configured natural-ventilation policy. Accepted only
    by release-enabled ``@natural_ventilation`` columns; every other negative
    value fails closed."""

    def __init__(
        self,
        action_layout: list[tuple[str, str]],
        signal_type_by_equipment: dict[str, str],
        action_bounds: list[tuple[float, float]],
    ) -> None: ...
    @property
    def n_actions(self) -> int:
        """The number of action dimensions the plan holds."""
    @property
    def layout(self) -> list[tuple[str, str]]:
        """The ``(equipment, field)`` columns, in layout order."""
    def __repr__(self) -> str: ...

# batch_step: the actions are a C-contiguous (n_dwellings, action_layout
# length) float64 buffer protocol view (a numpy array among them), read in
# place, one row per dwelling, or None to step every dwelling with no
# actions. Read-only action buffers are accepted without copying, and an
# action buffer whose bytes overlap obs_out raises ValueError before any
# dwelling is touched. A multi-dimensional buffer whose declared shape is not
# (n_dwellings, action_layout length) raises ValueError naming the
# expected and the received shape, no coercion: the buffer is read in flat
# row-major order, so a transposed or reshaped view would land its floats
# on the wrong dwellings. A 1-D buffer of the exact item count is the flat
# form. No other thread may access obs_out or an alias until the call returns.
# action_bounds: one finite (low, high), low <= high, per
# action_layout column, shared by every dwelling of the call. batch_step
# compiles its layout via ActionPlan for deterministic sorted target order,
# so case-variant duplicate fields (for example heat_c and HEAT_C on the
# same equipment) and malformed layouts with actions=None raise ValueError.
# A bad pair, a dwelling whose deadband target holds a narrower band, or a
# dwelling whose equipment is missing or would reject its signal raises
# ValueError before any signal reaches any dwelling. include_step_dict
# (default False) builds each row's "step" dict, the same dict
# Dwelling.step() returns; the default builds none: the observation buffer
# is the fast channel.
#
# A step whose observation read fails ends that environment with its
# error: terminated=True, info["error_msg"] holding the error, and its
# row of the buffer set to NaN; no substitute vector is produced.
#
# A failed row (a step failure or an observation failure) carries the
# exception under info["step_exception"]: the exact original exception
# object, __traceback__ included, that a custom equipment raised, or the
# mapped engine exception the single-dwelling path raises for a native
# failure. Sibling environments are unaffected.
def batch_step(
    dwellings: list[Dwelling],
    actions: Buffer | None,
    plans: list[ObservationPlan],
    action_layout: list[tuple[str, str]],
    signal_type_by_equipment: dict[str, str],
    action_bounds: list[tuple[float, float]],
    obs_out: Buffer,
    include_step_dict: bool = False,
) -> list[dict[str, Any]]: ...

# batch_step_with_plan: the precompiled action-plan path for the same result
# contract as batch_step (the same rows, observations and info), with the
# action layout, signal mapping and bounds compiled once into an ActionPlan.
# Precompiling eliminates per-step Python action-layout and bounds marshaling
# and plan compilation, reducing calling-thread allocations 2-3x on eligible
# batches, while total wall-clock latency remains governed by Rayon step
# execution on small single-column layouts. The step runs detached with two
# lock acquisitions per environment (a read-only validation pass, then one
# execution lock per environment on the Rayon pool), and dispatches targets
# in deterministic BTreeMap order.
#
# Precompiled action-plan preconditions: every dwelling handle is unique (a
# repeated handle would be stepped twice); no dwelling configures
# health_policy.max_clamped_actions (the parallel execution cannot report the
# health-policy violation atomically); and the caller guarantees no other
# thread mutates a dwelling, and no other thread accesses actions or an alias,
# for the duration of the call. The first two are
# checked under the GIL and refused with ValueError. Legacy batch_step is the
# compatibility path outside the unique-handle, health-policy, and
# dwelling-mutation preconditions; both paths require buffer exclusivity.
#
# actions, plans and obs_out follow batch_step exactly; plan must be an
# ActionPlan compiled from the same layout the caller steps.
def batch_step_with_plan(
    dwellings: list[Dwelling],
    actions: Buffer | None,
    plans: list[ObservationPlan],
    plan: ActionPlan,
    obs_out: Buffer,
    include_step_dict: bool = False,
) -> list[dict[str, Any]]: ...

def clip_action(
    dwelling: Dwelling,
    action: list[float],
    action_layout: list[tuple[str, str]],
) -> list[float]: ...
# clip_action refuses a non-finite action, or a negative value on a
# @natural_ventilation column other than the exact ActionPlan.NAT_VENT_RELEASE
# sentinel (-1.0) on release-enabled bounds, with a ValueError naming the
# layout column and the value, before anything is clamped or counted.

def field_bounds(field: str) -> tuple[float, float]: ...

# field_bounds_table: the engine's whole declared action-field bounds
# table, one (low, high) pair per named non-dynamic field, exposed through
# the same canonical table as field_bounds.
def field_bounds_table() -> dict[str, tuple[float, float]]: ...

# infer_signal_type: infer one signal kind from a layout's field set and
# validate that field set's required/unknown/alias schema, raising ValueError
# on the first fault.
def infer_signal_type(fields: Sequence[str]) -> str: ...

# validate_discrete_action: validate a raw discrete action column as an exact
# integer code in its canonical vocabulary before continuous clipping, raising
# ValueError when it is fractional or out of range. Optional low/high bounds
# must be supplied together and are validated against the canonical code domain
# before the value is held to the declared column interval.
def validate_discrete_action(
    signal_type: str,
    field: str,
    value: float,
    *,
    low: float | None = ...,
    high: float | None = ...,
) -> None: ...

# build_control_signal: build a typed ControlSignal from a signal type name and
# field values through the engine's shared builder and strict schema, raising
# ValueError on a missing, unknown, duplicate, or out-of-domain field.
def build_control_signal(
    signal_type: str, values: Mapping[str, float]
) -> ControlSignal: ...

# ---------------------------------------------------------------------------
# Catalogue / metrics from a table
# ---------------------------------------------------------------------------

# metrics_from_table: score a Timestep results table through the catalogue
# with the run's own accumulator: `table` is any object with
# __arrow_c_stream__ (a report's arrow() export, a polars frame, a pyarrow
# table), `time_res` the step resolution in whole seconds. A table whose
# consecutive Time values are not exactly time_res apart, or that carries
# a Step Count column, raises HaresSimulationError naming the mismatch,
# never wrong metrics. Invalid COP guard kwargs
# (`metrics_min_hvac_runtime_fraction`, `metrics_min_hvac_delivered_j`)
# raise ValueError, while an invalid `setpoint_deadband_c` raises
# HaresSimulationError. Per-batch schema drift below the stream schema
# (Float32 under Float64) is reinterpreted by the Arrow C stream interface
# itself (pyarrow's pa.table behaves identically); the guarantee covers
# schema-level mismatches (verified caught).
# Multi-zone scoring requires `Total Electric Power (kW)`, every modelled
# zone's `Temperature - {label} (C)` column (emitted from report verbosity
# 2), and, for each conditioned zone with a declared setpoint axis, at
# least one scheduled or runtime setpoint column for that axis (all
# per-zone setpoint columns are emitted from verbosity 7). Missing required
# columns raise HaresSimulationError naming the zone, label, and minimum
# verbosity; a verbosity-7 report carries every required column and scores
# bit-identically to `RunResult.metrics`.
def metrics_from_table(
    table: ArrowStreamExportable,
    catalogue: Catalogue,
    time_res: int | timedelta,
    setpoint_deadband_c: float | None = None,
    *,
    metrics_min_hvac_runtime_fraction: float = ...,
    metrics_min_hvac_delivered_j: float = ...,
) -> RunMetrics: ...

# Build identity
# ---------------------------------------------------------------------------

# build_info: the extension build's compile-time identity, the record
# every run's Provenance.build carries.
def build_info() -> BuildInfo: ...

# process_memory_usage: a diagnostic snapshot of the current process's
# resident memory (VmRSS/VmHWM on Linux, unavailable elsewhere). Never part of
# admission, budgets, or per-step accounting.
def process_memory_usage() -> ProcessMemory: ...

# defaults_dir: the packaged defaults directory, the `defaults` tree the
# installed `hares` package carries, resolved from the installed package's
# own location. A dwelling built with no `defaults` keyword reads it; an
# explicit `defaults` path overrides it.
def defaults_dir() -> Path: ...

# ---------------------------------------------------------------------------
# ---------------------------------------------------------------------------
# Input schema
# ---------------------------------------------------------------------------

# input_schema: the machine-readable schema of every input the engine
# reads, as a dict of its sections (config_fields, dwelling_fields,
# settings_fields, override_classes, removed_keys, schedule_columns,
# unused_schedule_columns, defaults_files, hpxml_elements,
# rejected_hpxml_elements). Every section derives from the engine's own
# typed definitions; the JSON of the dict is the schema's serialisation.
def input_schema() -> dict[str, Any]: ...

# ---------------------------------------------------------------------------
# Per-step weather channels
# ---------------------------------------------------------------------------

# resample_weather: the engine's own per-step weather channels for one
# weather input, site and config: one row per step of the configured
# horizon, the Time column and the weather channels the run's own state
# carries, in the catalogue's names. The evaluation is the environment
# update's own, so the channels match the run's internal series bitwise.
# `weather` is a path, a (text, format) pair, a ParsedWeather, or an
# ExternalWeatherConfig. External weather is refused fail-closed because it
# is stepped per tick, not resampled. `site`
# is the resolved site dict (latitude_deg, longitude_deg, elevation_m,
# utc_offset_h; a missing coordinate is a KeyError naming it); `config`
# is the run's SimulationConfig. Returns a polars DataFrame.
def resample_weather(
    weather: str | tuple[str, str] | ParsedWeather | ExternalWeatherConfig,
    site: dict[str, float],
    config: SimulationConfig,
) -> pl.DataFrame: ...

# ---------------------------------------------------------------------------
# Replay
# ---------------------------------------------------------------------------

# replay: rebuilds a run from its replay export (RunResult.export_replay's
# directory): load, the build, then simulate(), returning the replayed
# run's RunResult, its frames bitwise the original's. `defaults` is the
# defaults directory the replay reads the exported run's tree from (the
# export verifies its digest); None reads the packaged defaults. A
# script-driven export whose events applied external inputs is refused
# with HaresConfigError naming the script: those inputs are not stored,
# so re-run the script against the export's configuration for the exact
# replay (a script that applied none leaves a replayable export).
def replay(dir: str, defaults: str | None = None) -> RunResult: ...
