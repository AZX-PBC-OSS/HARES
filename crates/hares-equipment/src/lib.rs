//! Equipment trait, registry, and built-in equipment modules.

// The unit-test binary installs the counting allocator so the per-site
// allocation witnesses inside this crate's step bodies read real
// per-thread counts; it applies to this crate's test build alone.
#[cfg(test)]
#[global_allocator]
static TEST_ALLOCATOR: hares_types::alloc_count::CountingAllocator =
    hares_types::alloc_count::CountingAllocator;

#[cfg(test)]
#[path = "../../../tests/support/tracing_capture.rs"]
mod tracing_capture;

#[macro_use]
mod macros;

pub mod battery;
pub mod combustion;
pub mod config;
pub mod continuity;
pub mod der1547;
pub mod der1547_voltage;
pub mod describe_fields;
pub mod ev;
pub mod event_load;
pub(crate) mod gain_fractions;
pub mod generator;
pub mod hvac;
pub mod inverter_limit;
pub(crate) mod load_zone;
pub mod ndinterp;
pub(crate) mod pack_electrical;
pub mod portable_heater;
pub mod protocol_bridge;
pub mod pv;
pub mod raw_params;
pub mod registry;
pub mod sample_config;
pub(crate) mod schedule_helpers;
pub mod scheduled_load;
pub mod serial;
pub mod ventilation;
pub mod water_heater;

use std::time::Duration;

use hares_types::{
    BmsMode, BusId, ChargingStrategy, ControlSignal, CoreCapabilities, DRLevel, ElectricalService,
    EndUse, EnvironmentState, EquipmentDescriptor, EquipmentHealthCounts, EquipmentId,
    EvConnectionState, GridExportRule, HaresError, OperatingMode, PlugInPolicy, PortDeclaration,
    PortSlots, UsageGroup, Warning, demand_response_command, ensure_signal_supported,
};

/// Nameplate pack-preconditioning capability an EV publishes so its driver
/// can bound a cold-charge estimate by the supply-aware time to warm the
/// pack and hold it at the chargeable threshold, instead of the
/// `1/derate` singularity that reads a temporarily zero charge capability
/// as an infinite wait.
///
/// All fields are SI: heater and loss powers in W, thermal mass in J/K,
/// temperatures in degrees Celsius, and the efficiency is a dimensionless
/// (0, 1] factor. The capability is immutable nameplate data read from the
/// equipment's [`Equipment::pack_preconditioning`] on every assembly, never
/// persisted in an actor checkpoint.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PackPreconditioning {
    /// Pack-heater nameplate power \[W\]. Zero when the vehicle has no heater.
    pub heater_power_w: f64,
    /// Pack thermal mass `[J/K]`: the energy to raise the pack one kelvin.
    pub pack_thermal_mass_j_per_k: f64,
    /// Pack-to-ambient loss coefficient `[W/K]`.
    pub pack_ua_w_per_k: f64,
    /// Temperature `[°C]` the heater holds the pack at (the chargeable
    /// threshold the preconditioning estimate warms to).
    pub heater_threshold_c: f64,
    /// Charge derate factor at `heater_threshold_c`, from the equipment's
    /// own `min_charge_temp_c`/`full_power_temp_c` ramp. Zero when the
    /// heater threshold sits at or below the plating cutoff, in which case
    /// preconditioning cannot make the pack chargeable.
    pub charge_derate_at_threshold: f64,
    /// Onboard charger AC-to-DC efficiency (0, 1], the same figure the
    /// equipment's own charge leg applies.
    pub charging_efficiency: f64,
}

/// Configuration seed for auto-registering an actor for this equipment.
/// Equipment that wants a built-in actor overrides `actor_seed()`.
#[derive(Clone, Debug, PartialEq)]
pub enum ActorSeed {
    Battery {
        bms_mode: BmsMode,
        grid_export_rule: GridExportRule,
        max_charge_w: f64,
        max_discharge_w: f64,
        min_dwell_steps: usize,
    },
    Ev {
        strategy: ChargingStrategy,
        plug_in_policy: PlugInPolicy,
        capacity_j: f64,
        max_charge_w: f64,
        fuel_economy_j_per_m: f64,
        /// The vehicle's nameplate preconditioning capability, `Some` when
        /// the equipment publishes one. `None` leaves the driver's
        /// cold-charge estimate on its instantaneous bound.
        pack_preconditioning: Option<PackPreconditioning>,
    },
}

pub use battery::{BatteryConfig, BatteryLutType, OcvTable, UNegTable};
pub use config::{
    ConfigPayload, EquipmentConfig, EquipmentTypedConfig, RejectUnknownKeys,
    SetpointReconciliation, TypedPayloadError, constructor_equipment_id, constructor_zone_id,
    equipment_id_from_config, normalize_enum_text, parse_zone_id_key, resolve_zip,
    typed_payload_reads, validate_typed_payload, validate_typed_payload_detailed,
};
pub use continuity::{
    ApplianceContinuityState, BatteryContinuityState, EquipmentContinuityState, EvContinuityState,
    EventBasedLoadContinuityState, EventBasedLoadPhase, HvacContinuityState, StateTransferPolicy,
    WaterHeaterContinuityState, WetApplianceContinuityState,
};
pub use der1547::{
    Der1547Category, Der1547Controller, Der1547ControllerSnapshot, Der1547Overrides,
    Der1547Settings, Der1547SettingsSnapshot, Der1547State, Der1547Tables, Der1547Technology,
    DerRating, DerUpdate, DroopPowerReference, FrequencyResponseKind, GridCode, ResolvedDer1547,
    trip_reason,
};
pub use der1547_voltage::{
    PowerWindow, ReactiveControlMode, VoltVarCurve, VoltVarSettings, VoltWattCurve,
    VoltWattSettings, VoltageResponseState, compose_power_reference_w, open_loop_alpha,
};
pub use ev::ChargingCurveLut;
pub use ev::EV_AC_MAX_CHARGING_POWER_W;
pub use ev::EV_L1_DEFAULT_CHARGING_POWER_W;
pub use ev::EvConfig;
pub use gain_fractions::{
    GAIN_KEY_ALIASES, GAIN_KEYS, canonical_gain_key, canonicalize_gain_params,
    check_one_gain_spelling,
};
pub use generator::GeneratorConfig;
pub use generator::GeneratorEfficiencyCurvePoint;
pub use hares_types::Telemetry;
pub use hares_types::{CoreFlows, CoreOutput, CorePerformance, CoreState};
pub use hares_types::{
    DuctDistributionMode, DuctSealingUpdate, HvacControllerConnectivity, HvacControllerMetadata,
    HvacControllerSnapshot, HvacControllerUpdate, HvacControllerWiring, RemoteDrAddressability,
    ResolvedDuctDistribution, ResolvedHvacController,
};
pub use hvac::cooling_config::{
    CentralAirConditionerConfig, DehumidifierConfig, DehumidifierType, RoomAcConfig,
};
pub use hvac::curve_config::{
    HvacCurveBoundsConfig, HvacCurveRatingPointConfig, HvacCurveSetConfig,
    HvacStageCurveBoundsConfig, HvacStageCurvesConfig,
};
pub use hvac::heat_pump_config::{
    HeatPumpCommonConfig, HeatPumpConfig, HeatPumpCoolerConfig, HeatPumpHeaterConfig,
};
pub use hvac::heating_config::{
    DuctConfig, ElectricBaseboardConfig, ElectricBoilerConfig, ElectricFurnaceConfig,
    GasBoilerConfig, GasFurnaceConfig, HvacSetpointConfig, IdealHvacConfig,
};
pub use hvac::multi_head::{
    CapacityAllocationPolicy, CombinationRatioCurveConfig, CondenserType, HeadConfig,
    MULTI_HEAD_MSHP_CHECKPOINT_VERSION, ModePriority, MultiHeadHeadSummary, MultiHeadMiniSplit,
    MultiHeadMiniSplitConfig, MultiHeadOutdoorAxisSummary, MultiHeadOutdoorModelKind,
    MultiHeadStageTable, MultiHeadVrfCurveSummary, MultispeedOutdoorAxisConfig,
    OutdoorPerformanceModel, VrfSysCurveAxisConfig, axis_summary, defrost_default_vrf,
};
pub use hvac::{
    AIRFLOW_CENTRAL_AC_M3_S_PER_W, AIRFLOW_HEATING_M3_S_PER_W, AIRFLOW_MSHP_COOLING_M3_S_PER_W,
    AIRFLOW_ROOM_AC_M3_S_PER_W, EquivalentBatteryModel, HvacConfig, HvacControlState,
    HvacEquipment, HvacEquipmentType, HvacRuntimeState, MAX_SPEEDS, RuntimeSetpointOverride,
    SecondaryMotorPfConfig, ThermostatSetpointState,
};
pub use hvac::{DefrostConfig, DefrostControl, DefrostStrategy};
pub use ndinterp::RegularGridInterpolator;
pub use protocol_bridge::{
    JsonHandler, ProtocolBridgeConfig, config::HandlerConfig, handler::EquipmentCommand,
};
pub use pv::{
    DcPvConfig, HarvestOutput, PV_DC_AC_RATIO_MAX, PV_DC_AC_RATIO_MIN, PV_DC_AC_RATIO_WARN_HIGH,
    PV_DC_AC_RATIO_WARN_LOW, PVWATTS_DEFAULT_DC_AC_RATIO, PVWATTS_DEFAULT_NOMINAL_EFFICIENCY,
    PVWATTS_MAX_NOMINAL_EFFICIENCY, PvBifacialConfig, PvConfig, PvHarvestModel, PvHarvestSpec,
    PvIamConfig, PvInverterModelConfig, PvMountLocation, PvOrientation, PvShadingConfig,
};
pub use raw_params::{IndexCount, ParamForm, ParamKind, RawParam, RawParams, raw_params_for_class};
pub use registry::{
    CANONICAL_EQUIPMENT_NAMES, ClassDeclaredSurface, EquipmentFactory, EquipmentRegistry,
    UnavailablePeriodMask, UnavailableRow, class_declared_surface, config_type_for_class,
    unavailable_period_gated_classes, unavailable_period_rows,
    unavailable_period_rows_for_equipment,
};
pub use ventilation::{VentilationConfig, VentilationRosterPhysics};
pub use water_heater::wh_config::{
    BranchCircuitConfig, ElectricResistanceWaterHeaterConfig, GasWaterHeaterConfig,
    HeatPumpWaterHeaterConfig, IndirectTankConfig, TanklessWaterHeaterConfig,
};
pub use water_heater::{
    DEFAULT_HPWH_RATED_COP, DHW_DEMAND_LOOP, HPWH_COMPRESSOR_ELECTRICAL_INPUT_W,
};

/// Equipment-layer result type.
pub type Result<T> = std::result::Result<T, HaresError>;

/// Guard-checked identity write shared by every [`Equipment::set_equipment_id`]
/// implementation: rejects the write once the equipment has been registered
/// with a dwelling (the post-registration mutation guard, the same contract
/// the LUT setters enforce), then stamps the descriptor's id.
///
/// `initialized` is the implementor's [`Equipment::is_initialized`] flag —
/// passed explicitly because `descriptor()` returns a shared reference, so
/// the write itself must reach the concrete descriptor field in the impl
/// body. One home for the guard-and-write so the contract cannot drift
/// across the fifty-odd implementations.
pub fn apply_identity_write(
    initialized: bool,
    descriptor: &mut EquipmentDescriptor,
    id: EquipmentId,
) -> Result<()> {
    if initialized {
        return Err(HaresError::InvalidState(format!(
            "equipment '{}' is already initialized; its id cannot change",
            descriptor.name
        )));
    }
    descriptor.id = id;
    Ok(())
}

/// Piecewise-linear temperature derate: returns 0.0 at or below `temp_min`,
/// 1.0 at or above `temp_max`, and linearly interpolates between.
#[inline]
pub(crate) fn linear_temp_derate(temp_c: f64, temp_min: f64, temp_max: f64) -> f64 {
    if temp_c >= temp_max {
        1.0
    } else if temp_c <= temp_min {
        0.0
    } else {
        let span = temp_max - temp_min;
        if span <= 1e-12 {
            0.0
        } else {
            (temp_c - temp_min) / span
        }
    }
}

/// How an equipment's expected mean real power can be determined for
/// premise-level ZIP aggregation. See
/// [`Equipment::expected_mean_power_w`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ExpectedMeanPower {
    /// Known expected mean draw (W, SI) from the equipment's own configuration.
    W(f64),
    /// The draw follows a column of the dwelling's schedule data (index
    /// into the loaded schedule's columns), scaled by `scale`; the caller
    /// computes the column mean and multiplies it by `scale`, rejecting a
    /// non-finite product.
    ScheduleColumn {
        /// Index into the loaded schedule's columns.
        col_idx: usize,
        /// Linear factor the equipment applies to every column draw: its
        /// usage multiplier and any uniform runtime month multiplier.
        scale: f64,
    },
}

/// Apply a runtime usage multiplier to a published expected mean draw.
///
/// `1.0` returns the base expectation untouched, `0.0` resolves to a known
/// zero draw even when the base is not computable, and a non-finite
/// multiplier or overflowing product resolves to `None` rather than
/// publishing an invalid weight.
pub(crate) fn scale_expected_mean_power(
    base: Option<ExpectedMeanPower>,
    multiplier: f64,
) -> Option<ExpectedMeanPower> {
    if !multiplier.is_finite() {
        return None;
    }
    if multiplier == 0.0 {
        return Some(ExpectedMeanPower::W(0.0));
    }
    if multiplier == 1.0 {
        return base;
    }
    Some(match base? {
        ExpectedMeanPower::W(mean) => {
            let scaled = mean * multiplier;
            if !scaled.is_finite() {
                return None;
            }
            ExpectedMeanPower::W(scaled)
        }
        ExpectedMeanPower::ScheduleColumn { col_idx, scale } => {
            let scaled = scale * multiplier;
            if !scaled.is_finite() {
                return None;
            }
            ExpectedMeanPower::ScheduleColumn {
                col_idx,
                scale: scaled,
            }
        }
    })
}

/// The hybrid battery's net power attribution for one step.
///
/// The balanced internal DC-PV-to-battery transfer lets the end-use ledger
/// keep utilized solar visible without distorting the premise total:
/// `primary_ac_w - dc_pv_ac_generation_w` equals the equipment's net electric
/// consumption, and the `dc_pv_to_battery_w` term cancels when it is booked to
/// both the battery and the PV end-use columns.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct EquipmentPowerAttribution {
    /// The grid-facing AC battery and auxiliary flow, excluding the PV legs, W
    /// (positive = consuming).
    pub primary_ac_w: f64,
    /// PV DC inverted to the AC bus this step, W.
    pub dc_pv_ac_generation_w: f64,
    /// Internal DC-bus PV-to-battery transfer before the DC/DC efficiency, W.
    pub dc_pv_to_battery_w: f64,
}

/// The transitive downstream load an inline bypass UPS carries this step,
/// computed by the site coordinator over the UPS's precomputed downstream
/// bus subtree. Grouping the three sums keeps a half-populated payload
/// unrepresentable: the rating check, the conversion loss, and the
/// interrupted-transfer sideband must all describe the same bus set.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BypassDownstreamLoad {
    /// The raw gross downstream load (W) at the backed buses' ports.
    pub raw_w: f64,
    /// The downstream load at each backed bus's own ZIP scale (W).
    pub adjusted_w: f64,
    /// The raw downstream load interrupted by an immediate transfer (W).
    pub unserved_w: f64,
}

/// The site coordinator's ephemeral per-step dispatch payload: the export
/// allowances it allocates to each leg plus the ZIP-adjusted local net the
/// storage and source devices balance. Positive infinity leaves a leg
/// uncapped; zero blocks its export. These values are runtime scratch and
/// must never enter an equipment checkpoint.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EquipmentSiteExportAllowances {
    /// AC-source allowance, W. Batteries, V2G and standalone PV apply this to
    /// their AC export leg; a generator applies it to its remaining total output.
    pub max_ac_export_w: f64,
    /// Hybrid DC-PV export allowance, W.
    pub max_dc_pv_export_w: f64,
    /// Hybrid battery-discharge export allowance, W.
    pub max_batt_discharge_export_w: f64,
    /// The ZIP-adjusted local net the device balances this step, W
    /// (`load * z + generation` at the current bus voltage), or `None` to
    /// read the live port net. The coordinated pipeline supplies the coupled
    /// premise net while utility is up and the device's live island-component
    /// net during an outage, keeping service and site export exact under a
    /// non-unity ZIP scale without cross-island cancellation. Before the
    /// source phase, the value also includes prepared PV in the same
    /// component so self-consumption sees its surplus.
    pub local_net_w: Option<f64>,
    /// The transitive downstream load on an inline bypass UPS's backed buses
    /// this step, excluding its own input-side auxiliary and conversion
    /// draws. The coordinator computes it over the UPS's precomputed
    /// downstream subtree at each backed bus's voltage so the pass-through
    /// rating is checked against the load actually carried, including a
    /// nested bypass chain. `None` on non-bypass equipment and on a direct
    /// equipment step, where the battery falls back to its raw port load.
    pub bypass_downstream: Option<BypassDownstreamLoad>,
    /// The upstream island's surplus power available to a downstream inline
    /// bypass UPS this step (W, positive = headroom), or `None` when the
    /// coordinator does not bound it. A bypass UPS caps its outage recharge
    /// here so it yields to the upstream source's actual capability instead
    /// of the pre-source component net, which does not yet contain the
    /// upstream discharge. Other equipment ignores it.
    pub upstream_island_surplus_w: Option<f64>,
}

impl Default for EquipmentSiteExportAllowances {
    fn default() -> Self {
        Self {
            max_ac_export_w: f64::INFINITY,
            max_dc_pv_export_w: f64::INFINITY,
            max_batt_discharge_export_w: f64::INFINITY,
            local_net_w: None,
            bypass_downstream: None,
            upstream_island_surplus_w: None,
        }
    }
}

/// Structured `tracing` payload carried by an [`ElectricalServiceWarning`] so
/// initialization and live electrical-service commit emit identical structured
/// events with numeric fields instead of prose-only summaries.
#[derive(Clone, Debug, PartialEq)]
enum ServiceWarningTracing {
    BranchOverload {
        combined_w: f64,
        branch_limit_w: f64,
        branch_voltage_v: f64,
        branch_breaker_a: u32,
    },
    IecBranchUnverified {
        combined_w: f64,
    },
}

/// A warning staged during [`Equipment::validate_electrical_service`] (or
/// branch-circuit initialization) together with any structured `tracing`
/// payload to emit once the change commits.
#[derive(Clone, Debug, PartialEq)]
pub struct ElectricalServiceWarning {
    warning: Warning,
    tracing: Option<ServiceWarningTracing>,
}

impl ElectricalServiceWarning {
    /// Stage a caller-visible warning without extra structured numeric fields.
    #[must_use]
    pub fn new(warning: Warning) -> Self {
        Self {
            warning,
            tracing: None,
        }
    }

    pub(crate) fn branch_overload(
        warning: Warning,
        combined_w: f64,
        branch_limit_w: f64,
        branch_voltage_v: f64,
        branch_breaker_a: u32,
    ) -> Self {
        Self {
            warning,
            tracing: Some(ServiceWarningTracing::BranchOverload {
                combined_w,
                branch_limit_w,
                branch_voltage_v,
                branch_breaker_a,
            }),
        }
    }

    pub(crate) fn iec_branch_unverified(warning: Warning, combined_w: f64) -> Self {
        Self {
            warning,
            tracing: Some(ServiceWarningTracing::IecBranchUnverified { combined_w }),
        }
    }

    /// The caller-visible warning recorded into the dwelling's warning log.
    #[must_use]
    pub fn warning(&self) -> &Warning {
        &self.warning
    }

    /// Unwrap the caller-visible warning for insertion into the warning log.
    #[must_use]
    pub fn into_warning(self) -> Warning {
        self.warning
    }

    /// Emit the structured `tracing::warn!` event for this warning once the
    /// initialization or live electrical-service change commits.
    pub fn emit_tracing(&self, equipment_id: EquipmentId, equipment_name: &str) {
        match self.tracing {
            Some(ServiceWarningTracing::BranchOverload {
                combined_w,
                branch_limit_w,
                branch_voltage_v,
                branch_breaker_a,
            }) => {
                water_heater::resistance::emit_branch_overload_tracing(
                    equipment_id.0,
                    equipment_name,
                    combined_w,
                    branch_limit_w,
                    branch_voltage_v,
                    branch_breaker_a,
                );
            }
            Some(ServiceWarningTracing::IecBranchUnverified { combined_w }) => {
                water_heater::resistance::emit_iec_branch_unverified_tracing(
                    equipment_id.0,
                    equipment_name,
                    combined_w,
                );
            }
            None => {
                tracing::warn!(
                    equipment_id = equipment_id.0,
                    equipment_name = %equipment_name,
                    warning = %self.warning.message,
                    "electrical service change raised an equipment warning"
                );
            }
        }
    }
}

impl From<Warning> for ElectricalServiceWarning {
    fn from(warning: Warning) -> Self {
        Self::new(warning)
    }
}

/// Outcome of rolling a component back to its pre-restore state after a
/// checkpoint or snapshot restore fails.
#[must_use = "rollback outcome must be inspected to detect component corruption"]
#[derive(Debug)]
pub enum ComponentRollback {
    /// Component returned to its exact pre-restore state.
    Restored,
    /// A user hook raised during rollback, but the host adapter restored its
    /// detached pre-restore snapshot so component state remains intact.
    RestoredWithHookError(HaresError),
    /// Rollback failed and left live component state inconsistent; the
    /// dwelling must fail closed with [`HaresError::DwellingCorrupted`].
    Corrupted(HaresError),
}

/// Whether a control signal commands an active demand-response event after
/// the zero-length boundary is resolved.
///
/// A `DemandResponse` whose level resolves through
/// [`hares_types::demand_response_command`] to [`DRLevel::Normal`] is a
/// release, not an active curtailment, so it is accepted even by units that
/// are not remote DR addressable. Every non-DR signal is inactive.
#[must_use]
pub fn is_active_demand_response(signal: &ControlSignal) -> bool {
    match signal {
        ControlSignal::DemandResponse { level, duration_s } => {
            demand_response_command(*level, *duration_s).0 != DRLevel::Normal
        }
        _ => false,
    }
}

/// Result of running the central equipment control-signal gate for one
/// `(equipment, signal)` pair: static capability check, central numeric bounds,
/// and remote DR addressability, in that fixed order.
#[must_use = "control gate outcome must be inspected before dispatching"]
#[derive(Debug)]
pub enum ControlGateOutcome {
    /// Passed every central gate; ready for [`Equipment::apply_signal`].
    Allowed,
    /// Passed static capability and central numeric bounds, and was blocked
    /// only because the unit is an explicitly not-addressable HVAC controller
    /// receiving an active demand-response event.
    NotRemoteDrAddressable,
    /// Rejected by an earlier central gate (missing static capability or
    /// invalid numeric bounds).
    Rejected(HaresError),
}

/// Precomputed signal-invariant checks for the central equipment control gate.
///
/// Evaluates `ControlSignal::validate_numeric_bounds` and
/// [`is_active_demand_response`] once per request so broadcast dispatch across
/// multiple matched units avoids repeating signal-invariant validation per unit
/// while sharing the single central gate order: static capability, central
/// numeric bounds, then remote DR addressability.
#[derive(Clone, Copy, Debug)]
pub struct PreparedControlSignal<'a> {
    signal: &'a ControlSignal,
    numeric_bounds_ok: bool,
    active_dr: bool,
}

impl<'a> PreparedControlSignal<'a> {
    /// Prepares `signal` for central gate evaluation across one or more units.
    #[must_use]
    pub fn new(signal: &'a ControlSignal) -> Self {
        Self {
            signal,
            numeric_bounds_ok: signal.validate_numeric_bounds().is_ok(),
            active_dr: is_active_demand_response(signal),
        }
    }

    /// Evaluates the central control gate against `equipment` in canonical
    /// order: static capability, central numeric bounds, then remote DR
    /// addressability.
    pub fn evaluate<E: Equipment + ?Sized>(&self, equipment: &E) -> ControlGateOutcome {
        if let Err(err) =
            ensure_signal_supported(equipment.descriptor().control_capabilities, self.signal)
        {
            return ControlGateOutcome::Rejected(err);
        }
        if !self.numeric_bounds_ok {
            let err = self
                .signal
                .validate_numeric_bounds()
                .expect_err("numeric_bounds_ok was false");
            return ControlGateOutcome::Rejected(err);
        }
        if self.active_dr
            && equipment
                .hvac_controller()
                .is_some_and(|controller| !controller.accepts_remote_dr())
        {
            return ControlGateOutcome::NotRemoteDrAddressable;
        }
        ControlGateOutcome::Allowed
    }

    /// Evaluates the central control gate and maps
    /// [`ControlGateOutcome::NotRemoteDrAddressable`] to the standard
    /// remote-DR addressability rejection error.
    pub fn validate<E: Equipment + ?Sized>(&self, equipment: &E) -> Result<()> {
        match self.evaluate(equipment) {
            ControlGateOutcome::Allowed => Ok(()),
            ControlGateOutcome::NotRemoteDrAddressable => Err(HaresError::Control(format!(
                "{}: the unit is not remote demand-response addressable and cannot accept \
                     an active demand-response event",
                equipment.descriptor().name
            ))),
            ControlGateOutcome::Rejected(err) => Err(err),
        }
    }
}

/// The shared read-only control-signal validation: static capability check,
/// central numeric bounds, then the remote DR addressability gate.
fn validate_equipment_signal<E: Equipment + ?Sized>(
    equipment: &E,
    signal: &ControlSignal,
) -> Result<()> {
    PreparedControlSignal::new(signal).validate(equipment)
}

/// Equipment-owned forced-air metadata used to resolve shared blower design
/// airflow across a live roster without a retained equipment spec.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SharedAirflowInfo {
    /// The unit's own maximum primary-stage airflow `[m^3/s]`, before any
    /// shared-pair override.
    pub own_max_airflow_m3_s: Option<f64>,
    /// The explicit `design_airflow_m3_s` the unit was configured with,
    /// when present.
    pub configured_design_airflow_m3_s: Option<f64>,
    /// HPXML source-system identity, the heat-pump pair-key fallback.
    pub source_system_id: Option<String>,
    /// HPXML distribution-system identity pairing a furnace and central AC.
    pub distribution_system_idref: Option<String>,
}

/// One zone target published by equipment that requests ideal capacity.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IdealTarget {
    /// Zone the target applies to.
    pub zone: hares_types::ZoneId,
    /// Target temperature `[C]` the solver solves toward.
    pub target_c: f64,
    /// Thermostat axis the target belongs to.
    pub axis: hares_types::ThermostatAxis,
}

/// One zone's entry in the joint ideal-capacity solve handed to a
/// multi-zone delivery preview.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IdealZonePreview {
    /// Zone the solved capacity applies to.
    pub zone: hares_types::ZoneId,
    /// Target temperature the solve was sized against.
    pub target_c: f64,
    /// Solved capacity `[W]` after any sequential scaling.
    pub solved_capacity_w: f64,
}

/// Zones an equipment unit binds to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EquipmentZoneBindings<'a> {
    /// Equipment that serves no zone (for example a battery or PV array).
    None,
    /// A single-zone equipment unit bound to one zone.
    Single(hares_types::ZoneId),
    /// A multi-zone equipment unit bound to its canonical zone list.
    Many(&'a [hares_types::ZoneId]),
}

/// Common interface implemented by all equipment models.
pub trait Equipment: Send + Sync {
    fn descriptor(&self) -> &EquipmentDescriptor;
    fn ports(&self) -> &[PortDeclaration];

    /// Whether every port write this equipment's [`Self::step`] can perform
    /// lands in a slot resolved from its own [`Self::ports`] declarations,
    /// its descriptor capabilities, and its [`Self::zone_bindings`].
    ///
    /// The default is `false`, which keeps the dwelling's exact full-table
    /// pre-step snapshot, swap rollback, and full-table thermal validation
    /// around the step: the fail-safe boundary for external, host, Python,
    /// and arbitrary custom equipment that may write to any pre-existing
    /// shared slot. Returning `true` opts into declared-port-scoped
    /// snapshots, restores, and thermal validation, and is only correct for
    /// an equipment that can never write outside the scope resolved by
    /// [`hares_types::PortSlotScope::resolve`].
    ///
    /// That resolver takes the live [`hares_types::PortSlots`] layout, this
    /// equipment's [`Self::ports`] declarations, the descriptor's
    /// `core_capabilities` and `end_use`, and its `zone_bindings()` zones.
    /// Each declaration must resolve to an existing slot: `Thermal` and
    /// `Humidity` by zone, `Fluid` by loop, fluid type, and node
    /// (`FluidNodeId(0)` when no node is declared), `Custom` by domain, and
    /// non-main `Electrical` by bus id; `Electrical` defaults to the main
    /// bus and `Fuel` selects the shared fuel accumulator.
    /// `CoreCapabilities::ELECTRIC` or `CoreCapabilities::REACTIVE` adds the
    /// main electrical bus when no electrical port is declared,
    /// `CoreCapabilities::FUEL` adds the fuel accumulator, and
    /// `EndUse::HVAC_HEATING` or `EndUse::HVAC_COOLING` adds every bound
    /// zone's thermal slot. A declaration with a missing required zone,
    /// loop id, domain, or fluid type, a bound zone absent from the layout, or
    /// any required slot absent from the layout makes the resolver return
    /// `None`. A `false` answer to this method and a `None` resolution both
    /// select the full-table snapshot, rollback, and thermal validation.
    ///
    /// The answer is read whenever the dwelling rebuilds its per-equipment
    /// step cache: roster re-planning, duct-sealing refresh, and checkpoint
    /// restore. An implementation must keep it stable for the registered
    /// lifetime.
    fn writes_only_declared_ports(&self) -> bool {
        false
    }

    /// The reserved action-group this equipment belongs to, if any.
    ///
    /// Used to expand reserved group targets into concrete equipment
    /// instances without matching on names. Equipment that belongs to no
    /// group (including `ProtocolBridge`) returns `None`.
    fn usage_group(&self) -> Option<UsageGroup> {
        None
    }

    /// The electrical input bus this equipment is wired to, read from its
    /// first electrical [`PortDeclaration`]. [`BusId::MAIN`] when the
    /// equipment declares no bus. Reading the first declaration rather than
    /// the first non-main id preserves MAIN (`None`) when a scoped source
    /// also declares non-main output ports.
    fn electrical_bus_id(&self) -> BusId {
        self.ports()
            .iter()
            .find(|decl| decl.port_type == hares_types::PortType::Electrical)
            .and_then(|decl| decl.electrical_bus_id)
            .unwrap_or(BusId::MAIN)
    }

    fn init(&mut self, config: &EquipmentConfig, env: &EnvironmentState) -> Result<()>;

    /// Receives the dwelling's electrical service immediately before
    /// [`Equipment::init`] and again after each live service mutation, so an
    /// equipment whose initialization or runtime behaviour depends on the
    /// service (a water heater checking its branch circuit against the panel)
    /// reads the current value without the service ever touching shared grid
    /// state. Implementations update their service-dependent state without
    /// resetting dynamic simulation state. The default is a no-op for
    /// equipment that does not model the service.
    ///
    /// During live mutations and checkpoint restores, this is the infallible
    /// Phase-2 commit setter: the caller has already validated the candidate
    /// through [`Equipment::validate_electrical_service`], so implementations
    /// stay silent and allocation-free on that commit path.
    fn set_electrical_service(&mut self, _service: ElectricalService) {}

    /// Receive the thermal solver's live per-step duct airflow context.
    ///
    /// Called by the dwelling pipeline with each required prepared or
    /// re-prepared context before ideal-capacity evaluation, including idle
    /// steps, and with the lightweight preview context before a
    /// natural-ventilation call preview. Ducted HVAC equipment stores the
    /// `Copy` context on its shared HVAC state; the default is a no-op for
    /// equipment that does not model ducts. The context is transient: it is
    /// not checkpointed and is recomputed by the next prepared or lightweight
    /// preview context.
    fn set_duct_step_context(&mut self, _ctx: hares_physics::duct_model::DuctStepContext) {}

    /// Read-only pre-flight for a candidate electrical service, run before the
    /// Phase-2 [`Equipment::set_electrical_service`] commit on both live
    /// mutations and checkpoint restores.
    ///
    /// An equipment whose branch circuit or restored state conflicts with the
    /// candidate returns an error, aborting the whole mutation with no state
    /// change. Returned warnings describe adequacy consequences of an accepted
    /// change and are staged by the caller: live mutations surface them
    /// through the dwelling's warning log, while restores discard them in
    /// favour of the checkpoint's saved warning log. The default accepts every
    /// valid service and warns about nothing, for equipment that does not
    /// model the service.
    fn validate_electrical_service(
        &self,
        _service: ElectricalService,
    ) -> Result<Vec<ElectricalServiceWarning>> {
        Ok(Vec::new())
    }

    /// Pre-solver preparation for the current timestep.
    ///
    /// Called once before thermal solver input preparation and actor execution
    /// for `ExecutionStage::Thermal` equipment. HVAC implementations are
    /// idempotent: they resolve current-step schedule setpoints and populate any
    /// solver target or dynamic end-use routing needed prior to actor dispatch,
    /// without committing thermostat mode transitions, cycle timestamps,
    /// deadband counters/warnings, ER lockout clocks, speed staging history, or
    /// humidistat latches.
    ///
    /// The default delegates to [`Self::update_control`] to preserve existing
    /// behaviour for non-HVAC thermal equipment and custom implementations, so
    /// it need not be idempotent or non-committing.
    fn prepare_control(&mut self, env: &EnvironmentState) {
        let _ = self.update_control(env);
    }

    /// The single authoritative control transition per timestep.
    ///
    /// For `ExecutionStage::Thermal` equipment the dwelling calls this in
    /// Step 2a, after control dispatch, so the step's control signals take
    /// effect on the current timestep. HVAC implementations make this the sole
    /// committing call through their non-committing [`Self::prepare_control`]
    /// (Step 1c). Non-HVAC thermal equipment and custom implementations that
    /// retain the default preparation hook also call this in Step 1c, preserving
    /// their legacy two-call behavior. Non-thermal equipment calls this pre-step.
    /// A direct caller that invokes `update_control` without `prepare_control`
    /// still resolves schedules and commits the FSM in a single call.
    fn update_control(&mut self, env: &EnvironmentState) -> OperatingMode;
    fn step(
        &mut self,
        env: &EnvironmentState,
        dt: Duration,
        ports: &mut PortSlots,
    ) -> std::result::Result<(), HaresError>;
    fn telemetry(&self) -> &Telemetry;
    fn core_output(&self) -> &CoreOutput;

    fn save_state(&self) -> crate::Result<Vec<u8>>;
    fn load_state(&mut self, state: &[u8]) -> Result<()>;

    /// Captures a lossless pre-restore backup that [`Self::rollback_state`]
    /// reloads if a checkpoint or snapshot restore fails.
    ///
    /// The default delegates to [`Self::save_state`] and wraps the raw bytes
    /// in [`EquipmentRollback::from_bytes`]. Equipment whose checkpoint format
    /// normalizes or zeroes step-published outputs on save or load overrides
    /// both this method and [`Self::rollback_state`] so a rolled-back restore
    /// leaves live telemetry, core output, and operating mode bit-for-bit
    /// identical to before the restore attempt.
    fn save_rollback_state(&self) -> crate::Result<EquipmentRollback> {
        self.save_state().map(EquipmentRollback::from_bytes)
    }

    /// Rolls the equipment back to a pre-restore backup captured by
    /// [`Self::save_rollback_state`] after a checkpoint or snapshot restore
    /// fails.
    ///
    /// The default delegates to [`Self::load_state`] when
    /// [`EquipmentRollback::as_bytes`] yields raw bytes, failing closed with
    /// [`ComponentRollback::Corrupted`] on snapshot kind mismatch or any load
    /// error. Host-backed adapters that restore a detached pre-restore snapshot
    /// even when a user hook raises override this to return
    /// [`ComponentRollback::RestoredWithHookError`] so the dwelling does not
    /// falsely poison itself when component state is intact.
    fn rollback_state(&mut self, state: &EquipmentRollback) -> ComponentRollback {
        let Some(bytes) = state.as_bytes() else {
            return ComponentRollback::Corrupted(HaresError::Equipment(format!(
                "{} rollback snapshot kind mismatch for equipment {:?}: expected raw bytes",
                self.descriptor().equipment_type,
                self.descriptor().id
            )));
        };
        match self.load_state(bytes) {
            Ok(()) => ComponentRollback::Restored,
            Err(err) => ComponentRollback::Corrupted(err),
        }
    }

    /// The energy the equipment's internal state carries (J), when that
    /// state holds energy the port snapshot cannot see: the water a tank
    /// has heated, the charge a pack holds. `None` when the state carries
    /// no measurable energy (the default).
    ///
    /// Read by the dwelling before every equipment step and again when
    /// the step fails: the rollback restores the port contributions but
    /// keeps the committed internal state (the documented design), so the
    /// state's energy delta across the failed step is energy the step's
    /// accounts no longer explain. The difference is counted in
    /// `RunHealth::discarded_state_energy_wh` and the run's first event
    /// is warned naming the equipment and the energy.
    fn stored_energy_j(&self) -> Option<f64> {
        None
    }

    /// Captures this equipment's validated first-law continuity state for a
    /// live replacement that opted into [`StateTransferPolicy::Preserve`].
    ///
    /// `None` (the default) declares that this equipment class has no
    /// continuity contract; a preserve replacement from it fails closed
    /// before the roster commits.
    fn capture_continuity_state(&self) -> Option<EquipmentContinuityState> {
        None
    }

    /// Applies a captured continuity state to this initialized replacement.
    ///
    /// Implementations validate the whole candidate state before mutating any
    /// live state, so a rejection leaves the replacement untouched. The
    /// default fails closed for equipment classes without a continuity
    /// contract, naming the class and the state domain.
    fn apply_continuity_state(&mut self, state: &EquipmentContinuityState) -> Result<()> {
        Err(continuity::continuity_mismatch_error(
            self.descriptor(),
            state,
        ))
    }

    /// Rename this equipment instance by updating its descriptor `name`.
    ///
    /// Called by `Dwelling::add_equipment` when auto-numbering colliding
    /// names. Equipment types that store `EquipmentDescriptor` as a field
    /// should set `self.descriptor.name = name`.
    fn rename(&mut self, name: String);

    /// Assign this equipment's dwelling-issued identity by updating its
    /// descriptor `id`.
    ///
    /// Called by `Dwelling::add_equipment` / `Dwelling::replace_equipment`
    /// before registration: unassigned equipment (descriptor id `0`, the
    /// unassigned sentinel) receives the dwelling's next never-reused id,
    /// and an explicitly-set id is collision-checked against the equipment
    /// already in the dwelling. The write happens before
    /// [`Self::mark_initialized`], so a correct implementation never sees
    /// the post-registration guard fire from this path.
    ///
    /// Implementations should be one line delegating to
    /// [`crate::apply_identity_write`]: it enforces the initialization
    /// guard (rejecting post-registration identity mutation, the same
    /// T-0534 contract as the LUT setters) and stamps the descriptor.
    /// `Dwelling` verifies the write landed with an equality check on
    /// `descriptor().id`, so a body that writes nothing, the wrong field,
    /// or a value other than the one handed to it fails registration with
    /// a typed error.
    fn set_equipment_id(&mut self, id: EquipmentId) -> Result<()>;

    /// Version of this equipment's postcard checkpoint format.
    /// Override when the checkpoint struct for this equipment changes shape.
    fn checkpoint_version() -> u32
    where
        Self: Sized,
    {
        1
    }

    /// Equipment-specific control arm: state-dependent validation and state
    /// mutation for one signal.
    ///
    /// Implementors: override this method with equipment-specific logic. Do
    /// NOT override `apply_control` or `apply_control_unchecked` — both gate
    /// this method and delegate here. The central numeric bounds are enforced
    /// before this method runs on every path, so the arm never sees a value
    /// [`ControlSignal::validate_numeric_bounds`] rejects; keep only
    /// state-dependent checks (e.g. "EV must be Disconnected to drive") and
    /// equipment-specific physics bounds here.
    fn apply_signal(&mut self, signal: &ControlSignal) -> Result<()>;

    /// Replay entry for signals already validated at intake: skips the
    /// capability gate and rejection accounting of [`Self::apply_control`],
    /// but still enforces the central numeric bounds — whatever path
    /// delivers a signal, the arm must never receive a value the central
    /// validator rejects. One rule for every equipment; equipment-specific
    /// state checks run inside [`Self::apply_signal`] as usual.
    fn apply_control_unchecked(&mut self, signal: &ControlSignal) -> Result<()> {
        signal.validate_numeric_bounds()?;
        self.apply_signal(signal)
    }

    /// Capability-gated control dispatch boundary.
    ///
    /// Validates capability flags, numeric bounds, and remote DR addressability
    /// in that order before dispatching to the equipment's [`Self::apply_signal`]
    /// arm. Signals that fail validation are rejected with a typed error, never
    /// silently clamped.
    fn apply_control(&mut self, signal: &ControlSignal) -> Result<()> {
        validate_equipment_signal(self, signal)?;
        self.apply_signal(signal)
    }

    /// Read-only pre-flight check: validates capability flags, central numeric
    /// bounds, and any equipment-specific state preconditions without applying
    /// side effects.
    ///
    /// The default enforces the capability gate, the central numeric bounds,
    /// and the shared remote DR addressability gate in that order. Equipment
    /// with additional state-dependent preconditions (e.g. EV connection
    /// state) must override this method.
    fn validate_signal(&self, signal: &ControlSignal) -> Result<()> {
        validate_equipment_signal(self, signal)
    }

    /// Drains pending `(target_name, ControlSignal)` pairs that this
    /// equipment generated during the most recent `apply_control` call.
    ///
    /// Equipment that translates one control signal into others (e.g.
    /// `ProtocolBridge` converting a `ProtocolNative` payload into standard
    /// `ControlSignal` variants) accumulates the derived signals and returns
    /// them here. The dwelling dispatch loop collects them at the end of each
    /// dispatch pass and routes them immediately — no timestep delay.
    ///
    /// The default implementation returns an empty vec. Override only in
    /// equipment that produces derived signals.
    fn drain_command_signals(&mut self) -> Vec<(String, ControlSignal)> {
        Vec::new()
    }

    /// Read once per step, after stepping: returns and resets this
    /// equipment's health counters.
    ///
    /// Health events are recorded unconditionally in every build profile and
    /// returned with the run's result: this take is the pipe that carries a
    /// step's worth of events (e.g. curve-index clamps) to the caller that
    /// accumulates them into run totals. The default implementation reports
    /// no counters; equipment with health counters overrides it.
    fn take_health_counts(&mut self) -> EquipmentHealthCounts {
        EquipmentHealthCounts::default()
    }

    /// Moves this equipment's pending [`Warning`]s into `out`.
    ///
    /// An equipment that raises one keeps it in a `Vec<Warning>` field and
    /// moves it here; the default implementation raises no warnings. The
    /// dwelling drains each equipment after its `init` at assembly, after
    /// `add_equipment` and `replace_equipment`, and in the per-step equipment
    /// loop beside [`Self::take_health_counts`], so a warning raised through
    /// this channel reaches the run's log instead of living only as a
    /// `tracing` line.
    fn drain_warnings(&mut self, out: &mut Vec<Warning>) {
        let _ = out;
    }

    /// The HPXML location with no modeled zone this equipment sits in, if
    /// any. The dwelling asks the environment to compute that location's
    /// ambient air each step while such equipment is present.
    fn ambient_location(&self) -> Option<hares_types::AmbientLocation> {
        None
    }

    /// Declares the core output capabilities this equipment type supports.
    ///
    /// Used to populate `EquipmentDescriptor::core_capabilities` at
    /// construction time. The default returns an empty set; equipment types
    /// that populate `CoreOutput` fields override this.
    fn core_capabilities() -> CoreCapabilities
    where
        Self: Sized,
    {
        CoreCapabilities::empty()
    }

    /// Returns the zone and ideal heating/cooling capacity (watts) this
    /// equipment wants the thermal solver to back-calculate.
    fn ideal_target(&self) -> Option<(hares_types::ZoneId, f64)> {
        None
    }

    /// Returns the zone and both bounds `(heating_c, cooling_c)` of a
    /// non-degenerate comfort band whose ideal capacity is solver-driven on
    /// either side. The solver resolves the heating bound first and the
    /// cooling bound when the step would otherwise cross it, so a zone inside
    /// the band can be heated or cooled in the same step. The default is
    /// `None`: single-bound equipment keeps using [`Self::ideal_target`].
    fn ideal_band_targets(&self) -> Option<(hares_types::ZoneId, f64, f64)> {
        None
    }

    /// Whether this unit publishes more than one ideal-capacity target per
    /// step (one per conditioned zone it serves).
    ///
    /// The default is `false`: single-target equipment keeps the existing
    /// scalar ideal-capacity path.
    fn has_multiple_ideal_targets(&self) -> bool {
        false
    }

    /// Appends this unit's ideal-capacity targets for the current step.
    ///
    /// The default forwards [`Self::ideal_target`] as one target whose axis
    /// comes from the equipment's thermostat axes or its descriptor's end use.
    /// Multi-target equipment overrides this to publish one target per
    /// calling zone in canonical order.
    fn ideal_targets(&self, out: &mut Vec<IdealTarget>) {
        let Some((zone, target_c)) = self.ideal_target() else {
            return;
        };
        let axis = match self.thermostat_axes() {
            Some(hares_types::ThermostatAxes::One(axis)) => axis,
            _ => hares_types::ThermostatAxis::of_end_use(&self.descriptor().end_use)
                .unwrap_or(hares_types::ThermostatAxis::Heating),
        };
        out.push(IdealTarget {
            zone,
            target_c,
            axis,
        });
    }

    /// Pure preview of this HVAC unit's direct space-conditioning call under
    /// the step's prepared or committed control state.
    ///
    /// Returns `true` iff the unit currently has a direct call (thermostat
    /// call, humidistat call, or forced-On override). Evaluation applies the
    /// same eligibility gates the committing Step 2a [`Self::update_control`]
    /// applies without mutating any FSM, deadband, lockout, economizer, or
    /// humidistat state.
    /// Step 1c reads the prepared state; the interlock's post-commit
    /// reconciliation reads the committed state. Heating units whose
    /// committing delivery an arrived ideal-capacity request can suppress
    /// (the simple heating units and the heat-pump heater) also hold the
    /// preview off on such a request; the cooling units and ideal HVAC
    /// preview the call alone and leave an arrived request's hold-off to
    /// the committing pass. A non-HVAC unit returns `false`. Multi-target
    /// equipment also returns `false` here:
    /// its per-head delivery is evaluated after the joint solve through
    /// [`Self::ideal_capacity_has_delivery_for_zone`], not through this
    /// scalar direct-call preview.
    fn preview_hvac_call(&self, _env: &EnvironmentState) -> bool {
        false
    }

    /// Whether applying `solved_capacity_w` for `target_c` under this unit's
    /// current control and override state will produce nonzero
    /// space-conditioning delivery during [`Self::step`] (a magnitude above
    /// 1.0 W in the unit's active heating/cooling sign). Forced calls on
    /// single-zone heat-pump heaters instead evaluate every positive request
    /// against their delivery gates and follow their full-duty fallback for a
    /// zero or wrong-sign request.
    ///
    /// The window interlock reads this to distinguish a solver request the
    /// unit will actually deliver from one suppressed by a forced-off,
    /// outage, unavailable period, demand-response, lockout, load-fraction,
    /// or capacity-fraction gate. A unit that is not ideal-capable returns
    /// `false`.
    fn ideal_capacity_has_delivery(
        &self,
        _env: &EnvironmentState,
        _target_c: f64,
        _solved_capacity_w: f64,
    ) -> bool {
        false
    }

    /// Zone-scoped twin of [`Self::ideal_capacity_has_delivery`] for units
    /// serving multiple zones, evaluated against the joint solve's full
    /// per-zone capacity slice so mode arbitration sees every head's demand.
    ///
    /// The default looks the requested zone up in `solved`; a zone absent
    /// from the joint solve cannot deliver and returns `false`. Otherwise it
    /// delegates to [`Self::ideal_capacity_has_delivery`], which is exactly
    /// the single-zone contract.
    fn ideal_capacity_has_delivery_for_zone(
        &self,
        env: &EnvironmentState,
        zone: hares_types::ZoneId,
        solved: &[IdealZonePreview],
    ) -> bool {
        let Some(entry) = solved.iter().find(|entry| entry.zone == zone) else {
            return false;
        };
        self.ideal_capacity_has_delivery(env, entry.target_c, entry.solved_capacity_w)
    }

    /// Whether any zone in the joint ideal-capacity solve will produce
    /// nonzero space-conditioning delivery during [`Self::step`].
    ///
    /// The default checks each solved zone through
    /// [`Self::ideal_capacity_has_delivery_for_zone`] so single-zone units and
    /// multi-zone composite units share one preview contract.
    fn ideal_capacities_have_delivery(
        &self,
        env: &EnvironmentState,
        solved: &[IdealZonePreview],
    ) -> bool {
        solved
            .iter()
            .any(|entry| self.ideal_capacity_has_delivery_for_zone(env, entry.zone, solved))
    }

    /// The zones this equipment unit serves.
    ///
    /// The default reports the descriptor's single zone, preserving the
    /// single-zone roster contract; multi-zone equipment returns [`Many`].
    ///
    /// [`Many`]: EquipmentZoneBindings::Many
    fn zone_bindings(&self) -> EquipmentZoneBindings<'_> {
        match self.descriptor().zone {
            Some(zone) => EquipmentZoneBindings::Single(zone),
            None => EquipmentZoneBindings::None,
        }
    }

    /// Whether this unit provides HVAC conditioning to `zone`.
    ///
    /// The default matches single-zone HVAC equipment whose descriptor names
    /// the zone; multi-zone equipment returns true for every configured head
    /// zone.
    fn serves_hvac_zone(&self, zone: hares_types::ZoneId) -> bool {
        let descriptor = self.descriptor();
        descriptor.zone == Some(zone) && descriptor.end_use.is_hvac()
    }

    /// The equipment's net thermal output delivered to `zone` `[W]`, when it
    /// serves that zone.
    ///
    /// The default reads the unit's [`CoreOutput::flows`] thermal output when
    /// its descriptor names `zone`; multi-zone equipment reports the zone's
    /// share.
    fn per_zone_thermal_output_w(&self, zone: hares_types::ZoneId) -> Option<f64> {
        if self.descriptor().zone == Some(zone) {
            self.core_output().flows.thermal_output_w
        } else {
            None
        }
    }

    /// The equipment's metered electric draw attributed to `zone` `[W]`, when
    /// it serves that zone.
    ///
    /// The default reports the unit's net electrical consumption when its
    /// descriptor names `zone`; multi-zone equipment reports the zone head's
    /// attributed draw.
    fn per_zone_hvac_electric_w(&self, zone: hares_types::ZoneId) -> Option<f64> {
        if self.descriptor().zone == Some(zone) {
            Some(
                self.core_output()
                    .flows
                    .electric_w
                    .map_or(0.0, |electric| electric.net_consumption_w()),
            )
        } else {
            None
        }
    }

    /// Unmet sensible heating and cooling demand `[W]` for `zone`, when the
    /// equipment reports per-zone residuals.
    ///
    /// The default reports `None`: single-zone equipment keeps its existing
    /// unmet-demand path.
    fn per_zone_unmet_sensible_w(&self, _zone: hares_types::ZoneId) -> Option<(f64, f64)> {
        None
    }

    /// Effective heating and cooling setpoints `(heating_c, cooling_c)` `[C]`
    /// for `zone`, when the equipment reports per-zone setpoints.
    ///
    /// The default reports `None`: single-zone telemetry keeps reading
    /// [`CoreOutput::state`] setpoint fields.
    fn per_zone_setpoints_c(&self, _zone: hares_types::ZoneId) -> Option<(f64, f64)> {
        None
    }

    /// Whether this is a dual-mode HVAC unit that serves both heating and
    /// cooling end uses.
    fn is_dual_mode_hvac(&self) -> bool {
        false
    }

    /// The end uses this equipment declares and may attribute power to.
    ///
    /// The default declares only its descriptor's end use, so every legacy
    /// single-end-use equipment keeps one aggregate channel.
    fn declared_end_uses(&self) -> &[EndUse] {
        std::slice::from_ref(&self.descriptor().end_use)
    }

    /// The equipment's metered active electric power attributable to
    /// `end_use` `[W]`.
    ///
    /// The default reports the unit's net electrical consumption only when
    /// `end_use` matches its descriptor's end use; dual-mode equipment splits
    /// the meter across both channels.
    fn electric_power_for_end_use(&self, end_use: &EndUse) -> f64 {
        if *end_use == self.descriptor().end_use {
            self.core_output()
                .flows
                .electric_w
                .map_or(0.0, |electric| electric.net_consumption_w())
        } else {
            0.0
        }
    }

    /// Refresh ideal-capacity-dependent staging (a heat pump's variable-speed
    /// bracket and supplemental-resistance demand) after a rare post-Step-2a
    /// actor-override reconciliation, without advancing per-step lockout
    /// timers, deadband counters, or economizer state. The default is a
    /// no-op: only equipment whose step reads staging resolved from
    /// `ideal_capacity_w` overrides it.
    fn refresh_ideal_capacity_staging(&mut self, _env: &EnvironmentState) {}

    /// The static declared fraction of its axis load this unit serves
    /// (`0.0..=1.0`), read from config. `None` for equipment that is not a
    /// space-conditioning unit. The sequential-allocation planner reads it to
    /// order a multi-system group and precompute each member's share; a value
    /// `<= 0.0` means the unit is configured off and stays in `Standby`.
    fn hvac_load_fraction(&self) -> Option<f64> {
        None
    }

    /// Whether this unit's configured control law is the solver-driven
    /// load-to-setpoint part-load law for a step of `time_res_s` seconds.
    ///
    /// `Some(true)` for a space-conditioning HVAC unit explicitly configured
    /// to run load-to-setpoint, `Some(false)` for one whose configuration
    /// takes another part-load path (the generic `Ideal HVAC` unit's `off`
    /// mode or `auto` mode at a fine timestep on a fixed-speed unit, the
    /// generic thermostat opt-out, or a custom unit that has not declared the
    /// law), and `None` for equipment that is not a space-conditioning HVAC
    /// unit. This is a configuration-level contract: it must not consult
    /// transient per-step solver state or cached ideal targets, because the
    /// run's capability metadata calls it at finalisation after the last step
    /// may have been forced off or idle. For `EndUse::HVAC_HEATING` and
    /// `EndUse::HVAC_COOLING` the default reports `Some(false)`; a custom
    /// implementation whose configured law is load-to-setpoint overrides
    /// this method to return `Some(true)` (or its configured answer). The
    /// run's capability metadata reads this method so its
    /// `hvac_load_to_setpoint` flag reflects the same control-law selection
    /// the step runs.
    fn hvac_load_to_setpoint(&self, _time_res_s: i64) -> Option<bool> {
        let end_use = &self.descriptor().end_use;
        if *end_use != EndUse::HVAC_HEATING && *end_use != EndUse::HVAC_COOLING {
            return None;
        }
        Some(false)
    }

    /// The HPXML per-axis source-sequence rank this unit was resolved with,
    /// or `None` for programmatic equipment that preserves roster order. The
    /// sequential-allocation planner orders a group's members by it.
    fn hvac_sequence_rank(&self) -> Option<u32> {
        None
    }

    /// The HPXML source-sequence rank on `axis`, or `None` for programmatic
    /// equipment that preserves roster order. Single-axis units use their sole
    /// [`Self::hvac_sequence_rank`]; dual-axis units (`Ideal HVAC`) override
    /// this to return their cooling-axis rank on
    /// [`hares_types::ThermostatAxis::Cooling`].
    fn hvac_sequence_rank_for(&self, _axis: hares_types::ThermostatAxis) -> Option<u32> {
        self.hvac_sequence_rank()
    }

    /// Whether this heating unit is a heat pump's separate HPXML backup
    /// (`<BackupSystem idref=...>`). A backup serves the primary's load only
    /// as a fallback, so the sequential-allocation planner excludes it from
    /// its zone's non-backup aggregate instead of summing its declared
    /// fraction. The default is `false` for programmatic equipment.
    fn hvac_is_backup(&self) -> bool {
        false
    }

    /// Enables or disables sequential-allocation mode: when enabled the unit
    /// uses ideal-capacity control regardless of timestep length, so a
    /// multi-system group has one timestep-invariant contract. The default is
    /// a no-op for equipment with no ideal-capacity path. The mode is
    /// transient (never checkpointed) and is re-applied by the dwelling at
    /// roster freeze after a restore.
    fn set_sequential_allocation_mode(&mut self, _enabled: bool) {}

    /// The explicit physical compressor-pair identifier shared by a heat
    /// pump's paired heater and cooler, when the unit belongs to one.
    fn compressor_pair_id(&self) -> Option<&str> {
        None
    }

    /// The most recent step's delivered compressor runtime fraction, after
    /// duty, demand-response, and power-limit scaling.
    fn last_compressor_rtf(&self) -> f64 {
        0.0
    }

    /// Minimum outdoor temperature for compressor cooling when this unit is
    /// a heat-pump cooler; `None` for standalone air conditioners and other
    /// equipment that cannot be a heater's compressor companion.
    fn cooling_min_oat_c(&self) -> Option<f64> {
        None
    }

    /// The crankcase heater's outdoor activation threshold when this unit is
    /// the companion-interlock heater classifier, else `None`. Standalone
    /// air conditioners and cooling-only heat-pump coolers return `None`.
    fn crankcase_threshold_c(&self) -> Option<f64> {
        None
    }

    /// The shared indoor-blower design airflow `[m^3/s]` this unit currently
    /// uses, or `None` when the equipment has no shared forced-air blower.
    /// A live roster change reads it to detect when re-pairing changes the
    /// blower's cubic fan-power reference.
    fn shared_design_airflow_m3_s(&self) -> Option<f64> {
        None
    }

    /// Updates the shared indoor-blower design airflow `[m^3/s]` in place after
    /// a live roster change re-paired this unit, preserving its dynamic
    /// simulation state. The airflow has already been validated as finite,
    /// positive, and at or above the unit's own maximum primary-stage airflow;
    /// implementations update only the blower reference (and any cached
    /// derived fan power), never resetting runtime state. The default is a
    /// no-op for equipment with no shared forced-air blower.
    fn set_shared_design_airflow_m3_s(&mut self, _airflow_m3_s: f64) {}

    /// The unit's own forced-air blower metadata, when it participates in
    /// shared design-airflow resolution. The default is `None` for equipment
    /// without a shared forced-air blower.
    fn shared_airflow_info(&self) -> Option<SharedAirflowInfo> {
        None
    }

    /// Supplies the paired cooling compressor's delivered runtime fraction
    /// for the current step's crankcase interlock. The heater clears this
    /// transient input when it computes its step.
    fn set_companion_compressor_rtf(&mut self, _rtf: f64) {}

    /// The resolved parameters the physics uses, read back: the values
    /// this equipment steps with, after defaults, autosizing and
    /// overrides, each SI, under the name the resolved model reports it
    /// by. No default: every implementor states its own, so a class the
    /// registry knows cannot skip the read-back.
    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter>;

    /// Applies a live DER reconfiguration atomically: the inverter's
    /// apparent-power rating and its grid-code block are validated in full
    /// before anything mutates, and a rejected request leaves the
    /// equipment's live state, energy accounts and controller untouched.
    /// Returns whether the request changed the configuration.
    ///
    /// The default fails closed: equipment that does not model a DER cannot
    /// accept a DER update, and silently ignoring one would report a
    /// reconfiguration that never happened.
    ///
    /// # Errors
    ///
    /// `HaresError::Equipment` when the equipment does not expose live DER
    /// reconfiguration, and whatever the equipment's own validation rejects.
    fn update_der(&mut self, _update: &DerUpdate) -> crate::Result<bool> {
        Err(hares_types::HaresError::Equipment(format!(
            "{}: this equipment has no live DER configuration to update",
            self.descriptor().name
        )))
    }

    /// The DER's live grid-code configuration, read back for the resolved
    /// model. `None` for equipment that models no DER, and for a DER whose
    /// grid-code layer is not configured.
    fn resolved_der(&self) -> Option<ResolvedDer1547> {
        None
    }

    /// The live HVAC controller metadata and configured switching band, read
    /// back for the resolved model. `None` for equipment that is not a
    /// thermostat-owning HVAC unit.
    fn hvac_controller(&self) -> Option<ResolvedHvacController> {
        None
    }

    /// Validates an HVAC controller update against this unit's static
    /// capabilities, thermostat band constraints, and current setpoints
    /// without mutating any state, returning the resolved controller the
    /// update produces.
    ///
    /// The default fails closed: equipment that is not a thermostat-owning
    /// HVAC unit has no controller to update.
    ///
    /// # Errors
    ///
    /// `HaresError::Control` when the equipment has no HVAC controller, when
    /// the update is empty, when the connectivity/addressability transition is
    /// unrepresentable or needs demand-response capability the unit lacks, or
    /// when the candidate band violates the current setpoint gap;
    /// `HaresError::ThermostatBand` when the candidate band is outside the
    /// thermostat class range.
    fn prepare_hvac_controller_update(
        &self,
        _update: HvacControllerUpdate,
    ) -> Result<ResolvedHvacController> {
        Err(hares_types::HaresError::Control(format!(
            "{}: this equipment has no HVAC controller to update",
            self.descriptor().name
        )))
    }

    /// Commits a previously validated HVAC controller update and returns
    /// whether the controller state changed.
    ///
    /// The update is revalidated in full before anything mutates, so a direct
    /// caller that skips [`Self::prepare_hvac_controller_update`] still fails
    /// atomically. The configured band is applied to the active thermostat
    /// band only when no explicit event band is in force.
    ///
    /// # Errors
    ///
    /// The same errors as [`Self::prepare_hvac_controller_update`].
    fn apply_hvac_controller(&mut self, _update: HvacControllerUpdate) -> Result<bool> {
        Err(hares_types::HaresError::Control(format!(
            "{}: this equipment has no HVAC controller to update",
            self.descriptor().name
        )))
    }

    /// Whether a validated controller `update` would change this unit's
    /// controller state, i.e. whether `apply_hvac_controller` is not a no-op.
    ///
    /// Single-thermostat units inherit the default comparison of the resolved
    /// controller; units that fan one controller out across several
    /// thermostats override it so a per-head band difference is not missed.
    fn hvac_controller_update_changes(
        &self,
        _update: HvacControllerUpdate,
        candidate: ResolvedHvacController,
    ) -> bool {
        self.hvac_controller()
            .is_some_and(|current| candidate != current)
    }

    /// Whether this equipment accepts live duct-sealing updates.
    ///
    /// The default is `false` for equipment that models no duct distribution.
    fn supports_duct_sealing(&self) -> bool {
        false
    }

    /// The full resolved duct distribution read back for this HVAC unit, or
    /// `None` for equipment that models no duct distribution.
    fn duct_distribution(&self) -> Option<ResolvedDuctDistribution> {
        None
    }

    /// Validates a live duct-sealing update without mutating any state,
    /// returning the resolved distribution the update produces.
    ///
    /// The default fails closed for equipment that has no duct distribution to
    /// update.
    fn prepare_duct_sealing_update(
        &self,
        _update: DuctSealingUpdate,
    ) -> Result<ResolvedDuctDistribution> {
        Err(hares_types::HaresError::Equipment(format!(
            "{}: this equipment has no duct distribution to update",
            self.descriptor().name
        )))
    }

    /// Commits a previously validated live duct-sealing update and returns
    /// whether the duct distribution state changed.
    ///
    /// Implementations rebuild this unit's thermal and humidity port
    /// declarations when the resolved distribution changes so the dwelling can
    /// extend its port-slot layout monotonically.
    fn apply_duct_sealing(&mut self, _update: DuctSealingUpdate) -> Result<bool> {
        Err(hares_types::HaresError::Equipment(format!(
            "{}: this equipment has no duct distribution to update",
            self.descriptor().name
        )))
    }

    /// The inverter or EVSE's live apparent-power rating, in VA, read back
    /// for the resolved model. Returns `Some(va)` for PV, battery, and EV
    /// equipment (including unidirectional EVs, whose EVSE apparent-power
    /// rating is `charger_capacity_va` and may be updated via
    /// [`Self::update_der`]) and `None` for all other equipment. This field
    /// reports the apparent-power rating rather than DER export capability;
    /// check [`Self::resolved_der`] for whether a grid-code layer is active.
    fn inverter_capacity_va(&self) -> Option<f64> {
        None
    }

    /// Whether this equipment can currently hold a bus energized during a
    /// utility outage.
    ///
    /// At the start of each timestep the dwelling reads this through the
    /// roster-frozen topology: a main bus forms when any of its sources is
    /// available, and a non-main bus forms when its backing source is
    /// available. Formation retains the documented one-step lag.
    ///
    /// Default `false` (loads are never island sources). Overridden by:
    /// - Battery: grid-forming, grid-connected, and dischargeable.
    /// - Generator: grid-forming and enabled (self-consumption on, or a
    ///   positive setpoint).
    /// - EV: plugged in at home and actively discharging (V2L/V2G); a
    ///   plugged-in EV that is not discharging cannot form a bus.
    fn island_source_available(&self) -> bool {
        false
    }

    /// The explicit buses this equipment backs as an island source during a
    /// utility outage, or `None` when it declares no explicit scope. For an
    /// island-source-capable equipment, `None` means every declared bus
    /// (whole-home backup); other equipment backs no buses. `Some(list)`
    /// names one output component. Read by the roster-frozen `BusTopology`.
    /// The default is `None`; overridden by `Battery` (its `backed_buses`
    /// config).
    fn backed_buses(&self) -> Option<&[BusId]> {
        None
    }

    /// Whether this equipment can hold a bus energized during a utility
    /// outage: a grid-forming battery, a generator, or a bidirectional
    /// (V2L/V2G) EV. Read by `BusTopology` to decide which buses an
    /// equipment backs. Distinct from [`Self::supports_bidirectional_power`],
    /// which marks the V2G export capability the sub-bus placement rule
    /// rejects. The default is `false`; overridden by `Battery` (its
    /// `grid_forming`), `Generator`, and `Ev` (its V2L/V2G legs).
    fn is_island_source_capable(&self) -> bool {
        false
    }

    /// The AC power this equipment can still deliver to its island component
    /// this step if called on to serve island load (W, positive =
    /// deliverable), or `None` when it cannot serve as an island source or
    /// its dispatch does not follow the island net. Read by the coordinator
    /// to bound a downstream inline bypass UPS's outage recharge so the UPS
    /// yields to the upstream source's actual capability rather than the
    /// pre-source component net. `env` is the resolved environment for the
    /// step (an inline bypass source returns `None` while actively passing
    /// through, see `bypass_active`). `dt` is the step duration, used to
    /// convert stored-energy headroom into a power bound. The default is
    /// `None`; overridden by `Battery` and `Generator` (load-following
    /// island sources). A commanded source such as a V2L/V2G EV reports
    /// `None`: it does not increase its output to cover a downstream
    /// recharge.
    fn available_island_discharge_w(
        &self,
        env: &EnvironmentState,
        dt: std::time::Duration,
    ) -> Option<f64> {
        let _ = (env, dt);
        None
    }

    /// Whether this equipment can export stored energy to its bus (a
    /// bidirectional source), independent of its current dispatch. Read by
    /// `BusTopology` to reject a bidirectional EV placed on a non-main
    /// sub-bus (a plain charging load on a sub-bus is allowed). The default
    /// is `false`; overridden by `Ev`.
    fn supports_bidirectional_power(&self) -> bool {
        false
    }

    /// Whether this equipment is an inline UPS operating in bypass mode:
    /// while its AC input bus is energized it passes its downstream load
    /// through with no pack discharge, and it islands its backed buses on
    /// input loss. Read by `BusTopology` to permit an upstream source to
    /// overlap the bypass UPS's output scope and by the coordinated pipeline
    /// trigger. The default is `false`; overridden by `Battery` (its
    /// `bypass_mode` config).
    fn bypass_mode(&self) -> bool {
        false
    }

    /// How this source transfers onto an island when the utility drops.
    /// Read by the coordinated pipeline to resolve the outage's first step:
    /// an `Immediate` source energizes its backed buses for
    /// `1 - switchover_ms / dt` of that step. The default is
    /// [`hares_types::IslandTransfer::StepLag`] (the documented one-step
    /// lag); overridden by `Battery` (its `island_transfer` config).
    fn island_transfer(&self) -> hares_types::IslandTransfer {
        hares_types::IslandTransfer::StepLag
    }

    /// Returns an actor seed if this equipment wants a built-in actor
    /// auto-registered during dwelling initialization.
    fn actor_seed(&self) -> Option<ActorSeed> {
        None
    }

    /// The nameplate pack-preconditioning capability this equipment publishes
    /// to any driver actor that targets it, `None` when it has none.
    ///
    /// Read on its own, independent of [`Self::actor_seed`]: an EV configured
    /// with no built-in driver still publishes its capability so a driver a
    /// caller registers itself receives the same supply-aware cold-charge
    /// estimate. Default `None` (only the EV has pack preconditioning).
    fn pack_preconditioning(&self) -> Option<PackPreconditioning> {
        None
    }

    /// Whether `init` draws from `EquipmentConfig::rng_stream`. The dwelling
    /// assigns a stream only to equipment that returns `true`.
    fn uses_rng_stream(&self) -> bool {
        false
    }

    /// Re-derives this equipment's random stream from the dwelling's
    /// generator key `seed`: the stream nonce construction assigned is
    /// kept, the generator starts at its start (word position zero). The
    /// dwelling calls it on every equipment that answers
    /// [`Self::uses_rng_stream`]; the default refuses, so a seeded
    /// equipment that does not implement it fails the reseed naming the
    /// component instead of silently keeping its old stream.
    fn reseed(&mut self, seed: [u8; 32]) -> Result<()> {
        let _ = seed;
        Err(HaresError::Control(
            "this equipment holds no reseedable random stream (the default \
             Equipment::reseed)"
                .to_string(),
        ))
    }

    /// Rewinds every stochastic schedule source this equipment holds to
    /// its construction position: the generators at their seeds, the draw
    /// counters and shared cursors at zero, any event phase back at idle.
    /// The warm-up path calls it on every equipment once warm-up ends, so
    /// the production phase starts each source where a no-warm-up run
    /// would, whatever the warm-up drew; the equipment's thermal state is
    /// warm-up's product and is never touched. The default does nothing:
    /// equipment without schedule sources has nothing to rewind.
    fn reset_stochastic_state(&mut self) {}

    /// The equipment's current random-stream state (the generator key,
    /// the stream nonce, the word position), read back for the
    /// reproducibility checks. `None` for equipment the dwelling seeded
    /// no stream into.
    fn rng_stream_state(&self) -> Option<hares_types::rng::RngStreamState> {
        None
    }

    /// The configured balance, mechanical direction, and rated recovery
    /// efficiencies this ventilation device contributes to the solver-wide
    /// multi-zone ventilation roster, or `None` for non-ventilation
    /// equipment. Live roster validation compares this profile against the
    /// assembled fans' shared invariant.
    fn ventilation_roster_physics(&self) -> Option<VentilationRosterPhysics> {
        None
    }

    /// Returns the per-timestep effective ventilation recovery efficiencies
    /// `(sensible, latent)` if this equipment is a ventilation device.
    ///
    /// These values account for bypass and defrost derating and must be
    /// propagated to `ThermalSolverConfig.ventilation` before each thermal
    /// solver integration step.  Returns `None` for non-ventilation equipment.
    fn effective_ventilation_effectiveness(&self) -> Option<(f64, f64)> {
        None
    }

    /// Returns the ventilation device's effective forced flow this step
    /// (m³/s): the rated flow times the schedule fraction, zero on the off
    /// and zero-flow branches. The envelope's forced ventilation integrates
    /// this value, so one source of truth governs the fan energy, the
    /// reported flow and the ventilation load. `None` for non-ventilation
    /// equipment.
    fn effective_ventilation_flow_m3_s(&self) -> Option<f64> {
        None
    }

    /// Returns the ventilation device's declared rated forced flow (m^3/s),
    /// independent of schedule fraction, bypass, and defrost derating.
    /// Equipment families without a separate rated declaration fall back to
    /// [`Self::effective_ventilation_flow_m3_s`]. `None` for non-ventilation
    /// equipment.
    fn declared_ventilation_flow_m3_s(&self) -> Option<f64> {
        self.effective_ventilation_flow_m3_s()
    }

    /// Read-only preview of the ventilation device's effective forced flow
    /// for `env` under its current control state. The dwelling reads this
    /// before preparing ideal HVAC capacity so the duct airflow context uses
    /// this step's fan state rather than the prior step's committed value.
    /// `None` identifies non-ventilation equipment.
    fn preview_effective_ventilation_flow_m3_s(
        &self,
        _env: &EnvironmentState,
    ) -> Option<Result<f64>> {
        None
    }

    /// The primary resolved ZIP/power-factor model this equipment applies to
    /// its (primary-component) real power for reactive purposes, together
    /// with the regime it was resolved under
    /// ([`hares_physics::zip::ResolvedZip::real_power_zip_applies`]).
    ///
    /// Semantics per equipment family:
    /// - **Typed equipment** (HVAC, water heaters, ventilation, scheduled and
    ///   event loads): the ZIP resolved at init through the config sidecar →
    ///   class-defaults → constant-power precedence chain
    ///   ([`crate::config::resolve_zip`], with Rule R1 projection where it
    ///   applies). For HVAC with per-component reactive splitting this is the
    ///   *primary* component's ZIP — the one a user `"zip"` override retargets
    ///   (compressor for DX equipment, blower for gas furnace, pump for gas
    ///   boiler, element for electric furnace/boiler/baseboard). Secondary
    ///   component ZIPs (`hvac::reactive`) are not exposed here.
    /// - **DER with live var control** (battery, EV, PV): a constant-power
    ///   reactive-only ZIP synthesized from the *current* effective power
    ///   factor (config baseline, later mutated by `PowerFactorSetpoint`),
    ///   mirroring exactly how their baseline Q is computed. A pending
    ///   `q_setpoint_var` absolute override is runtime control state, not
    ///   part of the ZIP model, and is not reflected here.
    /// - **`None`** (the default): the equipment has no electrical ZIP
    ///   concept (e.g. generator with Q ≡ 0 by design, protocol bridge,
    ///   indirect tank with no electric draw).
    ///
    /// `real_power_zip_applies` distinguishes the two regimes a bare
    /// coefficient set cannot: `true` (scheduled and event loads, and the
    /// typed physics equipment) means the real-power polynomial genuinely
    /// governs real power at the bus voltage: for a typed physics
    /// equipment it scales the physics-computed draw through the recorded
    /// deep-sag form; `false` (DER) means the real draw is
    /// controller-driven and never ZIP-scaled, and only the reactive side
    /// of the ZIP applies. Anything computing voltage sensitivity from the
    /// published real coefficients must consult the flag first.
    ///
    /// `pf = 0.0` in the returned ZIP is the "reactive disabled" sentinel
    /// (see [`hares_physics::zip::ZipLoad`]). This is a pure inspection
    /// surface: it never influences stepping or Q computation.
    fn resolved_zip(&self) -> Option<hares_physics::zip::ResolvedZip> {
        None
    }

    /// The thermostat class a `ThermalSetpoint` deadband sent to this
    /// equipment is held to, or `None` when it takes no band (it has no
    /// thermostat, or, like a tankless heater, no switching band).
    fn thermostat_band_class(&self) -> Option<hares_types::ThermostatBandClass> {
        None
    }

    /// The setpoints this equipment's HVAC thermostat serves, the axes a
    /// `ThermalSetpointDelta` moves, or `None` when it has none. A water
    /// heater declares none: its tank setpoint is moved by an absolute
    /// `ThermalSetpoint`, never by a delta.
    fn thermostat_axes(&self) -> Option<hares_types::ThermostatAxes> {
        None
    }

    /// The setpoint tiers this equipment's HVAC thermostat currently holds:
    /// the scheduled tier (static with the schedule override), the runtime
    /// tier (an active control-signal override or demand-response offset),
    /// and the effective pair derived from them. `None` when the equipment
    /// has no HVAC thermostat (water heaters, dehumidifiers, DERs,
    /// ventilation, generators, and loads keep the default), so a caller
    /// reading a dwelling's setpoints never mistakes a tank for a space
    /// conditioner.
    ///
    /// An unserved axis is `None` in every tier. A disabled axis keeps its
    /// `-999.0`/`+999.0` sentinel in the scheduled and runtime tiers, and
    /// [`ThermostatSetpointState::effective_heating_c`] /
    /// [`ThermostatSetpointState::effective_cooling_c`] map those sentinels
    /// to `None`. A pure inspection surface: it never influences stepping.
    fn thermostat_setpoint_state(&self) -> Option<ThermostatSetpointState> {
        None
    }

    /// Per-zone twin of [`Self::thermostat_setpoint_state`] for equipment
    /// serving multiple zones.
    ///
    /// The default forwards the scalar state when the descriptor's zone
    /// matches the requested zone, preserving the single-zone contract;
    /// multi-zone equipment overrides it to read each head's thermostat.
    fn thermostat_setpoint_state_for_zone(
        &self,
        zone: hares_types::ZoneId,
    ) -> Option<ThermostatSetpointState> {
        (self.descriptor().zone == Some(zone))
            .then(|| self.thermostat_setpoint_state())
            .flatten()
    }

    /// How this equipment's expected mean real power (W, SI) over the loaded
    /// schedule horizon can be determined, for premise-level ZIP
    /// aggregation ([`hares_physics::zip::ResolvedZip`] mixes weighted by
    /// expected draw).
    ///
    /// - `Some(ExpectedMeanPower::W(mean))`: the equipment's own
    ///   configuration determines its expected draw (constant, daily
    ///   profile, stochastic, or a pre-extracted event power series).
    /// - `Some(ExpectedMeanPower::ScheduleColumn { col_idx, scale })`: the
    ///   draw follows column `col_idx` of the dwelling's schedule data; the
    ///   caller computes the mean from that data and multiplies it by
    ///   `scale`, rejecting a non-finite product.
    /// - `None` (the default) — no schedule-expressible expectation exists.
    ///   Physics-modeled equipment (HVAC, water heaters, ventilation) and
    ///   DER draw according to weather, occupancy and control, knowable
    ///   only by simulation; event-scheduled equipment without a kW series
    ///   has no static expectation either.
    ///
    /// This is a pure inspection surface for aggregation; it never
    /// influences stepping.
    fn expected_mean_power_w(&self) -> Option<ExpectedMeanPower> {
        None
    }

    /// The moment's nominal electric draw (W): the component draw the
    /// equipment would take at the reference voltage in the operating state
    /// the last step stepped, with that step's control composition applied
    /// and before the deep-sag scaling. `None` when the equipment has not
    /// stepped a positive draw or reports no assembled composition.
    ///
    /// The state includes the control composition: duty cycle, load
    /// fraction, a commanded flat power and an active power limit. The base
    /// is what the same controls draw at the reference voltage, whichever
    /// side of the voltage multiplier an implementation applies them: a
    /// limit belongs to the base, not to the voltage response, and a unit
    /// that caps its scaled draw reports the same limited state's reference
    /// draw (a cap that binds at every voltage reports the identity
    /// response). A unit's space fraction is part of the base too, because
    /// the metered draw it must divide carries it.
    ///
    /// For an equipment whose draw is scaled through a single resolved row
    /// the premise aggregate needs no answer here: un-scaling the stepped
    /// draw through that row recovers the reference draw to within the
    /// rounding of one division (it is not bit-exact for every pair). A
    /// unit whose step the row does not scale reports one anyway: a
    /// scheduled load does so when a `PowerSetpoint` override commands real
    /// power, because the override is not row-scaled and the moment's
    /// reference draw is the commanded draw. A
    /// multi-component unit (a compressor with its own blower and crankcase
    /// elements, a heat-pump water heater's compressor and backup element, a
    /// dehumidifier's on-cycle draw and off-cycle parasitic) evaluates each
    /// component through its own response, so no single published row
    /// un-scales the blend; this surface reports the components' nominal
    /// draws and the aggregate's `deep_sag_scale` becomes the assembled
    /// response: the components' actual evaluated draws over the
    /// components' nominal draws. The default returns `None` (the single-row
    /// un-scale route).
    ///
    /// A report must be finite and positive: the aggregate accepts no other
    /// value as a base. The base is checkpoint state wherever the checkpoint
    /// publishes the moment's draw, so a restored read divides the restored
    /// draw by the same composition; a unit whose restore publishes no draw
    /// (a zero-flow restore instant) carries no base either. Pure inspection
    /// surface for the premise aggregate ([`crate::ExpectedMeanPower`]'s
    /// sibling); never influences stepping.
    fn nominal_electric_draw_w(&self) -> Option<f64> {
        None
    }

    // -----------------------------------------------------------------
    // Initialization lifecycle guard
    // -----------------------------------------------------------------

    /// Whether this equipment has been fully registered via
    /// `Dwelling::add_equipment` and is now running -- LUT setters
    /// reject calls when this returns `true`.
    fn is_initialized(&self) -> bool {
        false
    }

    /// Called by `Dwelling::add_equipment` after successful registration.
    /// Equipment that supports LUT injection must override this to gate
    /// further mutation.
    fn mark_initialized(&mut self) {}

    /// Temporarily clears the initialized guard for `Dwelling`'s own
    /// reconfiguration methods (`set_battery_lut`, `clear_battery_lut`,
    /// `set_ev_charging_curve_lut`, `clear_ev_charging_curve_lut`).
    /// The guard exists to block unmediated mutation via a raw
    /// `dyn Equipment` reference held outside `Dwelling`'s control;
    /// **authorized** reconfiguration through `Dwelling`'s own methods
    /// calls this first, performs the LUT mutation while the gate is
    /// down, then calls [`Self::mark_initialized`] to restore it.
    ///
    /// Equipment that supports LUT injection must override this to
    /// clear the flag.
    fn unmark_initialized(&mut self) {}

    /// The PV orientations this equipment reads irradiance from, empty for
    /// every non-PV equipment. `Dwelling` uses the geometry to register a
    /// returning or replacement panel and reconciles the environment's
    /// registered surfaces against the live roster after every change.
    fn pv_orientations(&self) -> Vec<crate::pv::PvOrientation> {
        Vec::new()
    }

    /// The roof-attached collector capacity of this equipment as
    /// `(roof surface ID, capacity watts)` pairs, empty for every
    /// non-PV equipment and for a panel attached to no roof. `Dwelling`
    /// derives each roof's PV shading coverage from the live roster's
    /// pairs after a roster change, so a removed, replaced, or resized
    /// panel stops shading its old roof.
    fn pv_roof_attachments(&self) -> Vec<(u32, f64)> {
        Vec::new()
    }

    /// Whether this equipment integrates a DC-coupled PV array behind its own
    /// AC inverter. `Dwelling` and the output catalogue read it to emit the PV
    /// end-use column for a hybrid-only home and to run the coordinated site
    /// pipeline. False for every non-hybrid equipment.
    fn has_integrated_dc_pv(&self) -> bool {
        false
    }

    /// Whether the current control state commands a discharge leg that must
    /// receive a site export allowance in the coordinated storage phase. An
    /// EV with no discharge command is an ordinary charging load instead.
    fn has_active_discharge_leg(&self) -> bool {
        false
    }

    /// Prepare the equipment's deliverable PV availability for the coordinated
    /// site pipeline's prepare phase: advance soiling once and cache the
    /// ephemeral harvest without writing any port. The default is a no-op for
    /// equipment with no PV leg; a direct `step` without a prior prepare
    /// evaluates the harvest inline.
    fn prepare_site_pv(&mut self, _env: &EnvironmentState, _dt: Duration) -> Result<()> {
        Ok(())
    }

    /// The deliverable PV availability the coordinated prepare phase cached
    /// for this step (W, AC-equivalent, positive = producing), or `None` when
    /// no prepare ran. Read by the pipeline's Phase 1 sum and its Phase 4
    /// proportional allocation.
    fn prepared_pv_availability_w(&self) -> Option<f64> {
        None
    }

    /// The prepared AC availability an earlier device may rely on before a
    /// hybrid commits its own plan. An explicit charge can reserve the DC
    /// harvest for its pack; discharge, idle and load-following intents share it.
    fn prepared_pv_shared_ac_w(&self) -> Option<f64> {
        self.prepared_pv_availability_w()
    }

    /// The prepared harvest's full AC-equivalent resource for BMS dispatch,
    /// before AC-deliverable caps. A hybrid can recover DC above its shared
    /// inverter's AC ceiling into its own pack, so that resource is distinct
    /// from the availability the site coordinator can deliver to other loads.
    fn prepared_pv_harvest_ac_w(&self) -> Option<f64> {
        self.prepared_pv_availability_w()
    }

    /// Apply the site coordinator's export allowances for the next step.
    /// The values compose with device limits without replacing them and are
    /// cleared on re-initialization and checkpoint restore. Equipment without
    /// a coordinated export leg rejects the call rather than ignoring a cap.
    fn set_site_export_allowances(
        &mut self,
        _allowances: EquipmentSiteExportAllowances,
    ) -> Result<()> {
        Err(HaresError::InvalidState(format!(
            "equipment '{}' has no coordinated site-export leg",
            self.descriptor().name
        )))
    }

    /// The step's power attribution for the end-use ledger, or `None` for
    /// equipment that does not need one. A hybrid battery reports the split
    /// between its grid-facing flow and its DC PV legs.
    fn power_attribution(&self) -> Option<EquipmentPowerAttribution> {
        None
    }

    /// The AC-equivalent PV generation this step contributes to the
    /// electrical summary's observed-PV channel (W, positive = producing),
    /// or `None` for equipment with no integrated DC PV. A hybrid battery
    /// reports the DC PV it delivered to the AC bus plus its DC-to-battery
    /// charge converted at the inverter efficiency, so a dispatch actor
    /// reads the array's usable solar even while the pack is charging.
    fn pv_generation_ac_w(&self) -> Option<f64> {
        None
    }

    /// This equipment's home/away/disconnected connection state, or `None`
    /// for equipment that is not a vehicle. The observation vocabulary's
    /// `ev_connected` channels read it: only [`EvConnectionState::HomePluggedIn`]
    /// counts as connected, while away charging and a disconnected vehicle do
    /// not. The default is `None`, so non-EV equipment and the Python
    /// `CustomEquipment` adapter inherit it without a breaking change.
    fn ev_connection_state(&self) -> Option<EvConnectionState> {
        None
    }

    /// The electric-resistance strip heater's delivered power and rated
    /// capacity this step, `(delivered_w, rated_w)`, or `None` for
    /// equipment with no electric backup hardware. The observation
    /// vocabulary's `aux_strip_frac` reads it: the delivered numerator is
    /// `f64::NAN` before the first step and after a restore (the transient
    /// `last_backup_er_w` is cleared), so a stale fraction can never be
    /// reported. Fuel-fired backup reports `None` (it is not a strip
    /// heater). The default is `None`, so non-heater equipment and the
    /// Python `CustomEquipment` adapter inherit it without a breaking
    /// change.
    fn aux_strip_power_and_rating_w(&self) -> Option<(f64, f64)> {
        None
    }

    // -----------------------------------------------------------------
    // LUT injection (overridden by Battery and EV)
    // -----------------------------------------------------------------

    /// Set or clear the CC-CV charging curve LUT.
    fn set_charging_curve_lut(
        &mut self,
        _lut: Option<ndinterp::RegularGridInterpolator>,
    ) -> Result<()> {
        if self.is_initialized() {
            return Err(HaresError::InvalidState(format!(
                "equipment '{}' is already initialized; cannot set charging curve LUT",
                self.descriptor().name
            )));
        }
        Err(HaresError::Equipment(format!(
            "equipment '{}' does not support charging curve LUT",
            self.descriptor().name
        )))
    }

    /// Replace the OCV table with a custom one (e.g. LFP, NCA chemistry).
    fn set_ocv_table(&mut self, _table: battery::OcvTable) -> Result<()> {
        if self.is_initialized() {
            return Err(HaresError::InvalidState(format!(
                "equipment '{}' is already initialized; cannot set OCV table",
                self.descriptor().name
            )));
        }
        Err(HaresError::Equipment(format!(
            "equipment '{}' does not support OCV table",
            self.descriptor().name
        )))
    }

    /// Replace the negative electrode potential table.
    fn set_u_neg_table(&mut self, _table: battery::UNegTable) -> Result<()> {
        if self.is_initialized() {
            return Err(HaresError::InvalidState(format!(
                "equipment '{}' is already initialized; cannot set UNeg table",
                self.descriptor().name
            )));
        }
        Err(HaresError::Equipment(format!(
            "equipment '{}' does not support UNeg table",
            self.descriptor().name
        )))
    }

    /// Reset OCV table to hardcoded Li-NMC default.
    fn reset_ocv_table(&mut self) -> Result<()> {
        Err(HaresError::Equipment(format!(
            "equipment '{}' does not support OCV table",
            self.descriptor().name
        )))
    }

    /// Reset UNeg table to hardcoded Li-NMC default.
    fn reset_u_neg_table(&mut self) -> Result<()> {
        Err(HaresError::Equipment(format!(
            "equipment '{}' does not support UNeg table",
            self.descriptor().name
        )))
    }

    /// Whether a custom charging curve LUT is currently set.
    fn has_charging_curve_lut(&self) -> bool {
        false
    }

    /// Whether a custom (non-default) OCV table is currently set.
    fn has_custom_ocv_table(&self) -> bool {
        false
    }

    /// Whether a custom (non-default) UNeg table is currently set.
    fn has_custom_u_neg_table(&self) -> bool {
        false
    }

    /// OCV data provenance for diagnostic observability.
    /// Returns None for equipment that does not use OCV tables.
    fn ocv_source(&self) -> Option<&str> {
        None
    }

    /// Additional init-time provenance lines for the run's provenance
    /// surface.
    ///
    /// Equipment types that expose model-parameter provenance beyond the
    /// standard zone-id / OCV-source records override this to surface
    /// scaling choices, coefficient conventions, or other init-time
    /// metadata.
    fn provenance_lines(&self) -> Vec<String> {
        Vec::new()
    }

    // -----------------------------------------------------------------
    // Host-implemented equipment seams
    // -----------------------------------------------------------------

    /// Whether this equipment publishes its declared [`hares_types::TelemetryField`]s
    /// as per-instance output columns (`equipment:{instance}:{field}`) at
    /// every verbosity, opt-in.
    ///
    /// Built-in equipment declares its output columns through the
    /// catalogue's static per-capability tables, so the default is `false`
    /// and no built-in schema changes. An equipment implemented outside the
    /// built-in registry (a host binding) overrides it to `true` so the
    /// catalogue emits one column per declared field, preserving the
    /// field's own unit, kind, aggregation, sampling and nullability.
    fn publishes_declared_telemetry_columns(&self) -> bool {
        false
    }

    /// Whether this equipment is implemented by the host rather than built
    /// into the engine.
    ///
    /// The engine's error policy reads this marker to classify a failure:
    /// a host equipment's failure is fail-closed and names the equipment,
    /// while a built-in failure keeps the step-failure budget. It is
    /// deliberately separate from [`Self::publishes_declared_telemetry_columns`]
    /// so an equipment can publish declared columns without changing the
    /// error policy, and vice versa. The default is `false`.
    fn is_host_equipment(&self) -> bool {
        false
    }

    /// Takes the pending error a non-`Result` trait hook
    /// ([`Self::prepare_control`], [`Self::update_control`], or
    /// [`Self::reset_stochastic_state`]) recorded, or `None` when none was.
    ///
    /// Those hooks cannot return a `Result`, so an equipment that fails
    /// inside one stores the failure and the engine checks this immediately
    /// after the call, before any unrelated work follows it. The default
    /// reports no pending error.
    fn take_pending_error(&mut self) -> Option<HaresError> {
        None
    }

    /// Schedule column indices whose derived data the live roster must
    /// preserve. Scheduled-load, event-load, and water-heater types expose
    /// their sources here so surviving trait-object equipment protects the
    /// same shared columns as a retained spec.
    fn schedule_column_indices(&self) -> Vec<usize> {
        Vec::new()
    }

    /// Hot-water draw metadata for a wet appliance, when this equipment is
    /// one. The default is `None` for non-wet equipment; wet appliances return
    /// their config-derived values, including an explicit zero draw.
    fn wet_appliance_schedule_info(&self) -> Option<hares_types::WetApplianceScheduleInfo> {
        None
    }

    /// Hot-water schedule metadata for a water heater, when this equipment is
    /// one. The default is `None` for non-water-heating equipment.
    fn water_heater_schedule_info(&self) -> Option<hares_types::WaterHeaterScheduleInfo> {
        None
    }

    /// Rewrites the schedule-column indices held by this equipment after a
    /// retained box rejoins with its detached derived schedule data restored
    /// into different slots. Returns `true` when every requested old index was
    /// found and updated; `false` (the default) means the equipment cannot
    /// carry schedule column references, so the caller rejects the
    /// restoration rather than leaving stale indices behind.
    fn remap_schedule_columns(
        &mut self,
        _remaps: &[hares_types::ScheduleColumnRemap],
    ) -> Result<bool> {
        Ok(false)
    }

    /// Access the wrapper that carries detached schedule ownership when this
    /// equipment box was returned by the live roster API. Ordinary equipment
    /// returns `None`.
    fn as_detached_equipment(&self) -> Option<&DetachedEquipment> {
        None
    }

    /// Mutable counterpart of [`Self::as_detached_equipment`].
    fn as_detached_equipment_mut(&mut self) -> Option<&mut DetachedEquipment> {
        None
    }
}

/// A transparent equipment box wrapper that carries caller-retained live
/// schedule ownership while the equipment is removed from, or evicted by, a
/// dwelling. All simulation/control behavior delegates to the wrapped box; the
/// opaque attachment is consumed when the equipment rejoins through the
/// dwelling's roster API or released when the wrapper drops.
pub struct DetachedEquipment {
    inner: Box<dyn Equipment>,
    attachment: Option<Box<dyn std::any::Any + Send + Sync>>,
}

impl DetachedEquipment {
    /// Wrap `inner` with an opaque attachment consumed on re-registration.
    #[must_use]
    pub fn new(
        inner: Box<dyn Equipment>,
        attachment: Box<dyn std::any::Any + Send + Sync>,
    ) -> Self {
        Self {
            inner,
            attachment: Some(attachment),
        }
    }

    /// Borrow the attachment without consuming it.
    #[must_use]
    pub fn attachment(&self) -> Option<&(dyn std::any::Any + Send + Sync)> {
        self.attachment.as_deref()
    }

    /// Take the attachment, leaving the wrapper transparent.
    pub fn take_attachment(&mut self) -> Option<Box<dyn std::any::Any + Send + Sync>> {
        self.attachment.take()
    }

    /// Replace the attachment (used when a previously returned wrapper is
    /// removed again, so wrappers never nest).
    pub fn set_attachment(&mut self, attachment: Box<dyn std::any::Any + Send + Sync>) {
        self.attachment = Some(attachment);
    }
}

impl Equipment for DetachedEquipment {
    delegate_equipment_body!(inner);

    fn as_detached_equipment(&self) -> Option<&DetachedEquipment> {
        Some(self)
    }

    fn as_detached_equipment_mut(&mut self) -> Option<&mut DetachedEquipment> {
        Some(self)
    }
}

/// Re-export postcard CRC32 serialisation helpers from the serial module.
pub use serial::{
    EquipmentRollback, load_postcard, load_versioned, try_save_postcard, try_save_versioned,
};

#[cfg(test)]
mod tests {
    use super::linear_temp_derate;
    use std::borrow::Cow;
    use std::time::Duration;

    use crate::config::ConfigPayload;
    use crate::{
        DetachedEquipment, Equipment, EquipmentConfig, EquipmentRegistry, EquipmentZoneBindings,
        IdealTarget, IdealZonePreview, load_versioned, try_save_postcard, try_save_versioned,
    };
    use chrono::{FixedOffset, TimeZone};
    use hares_types::{
        ControlCapabilities, ControlSignal, CoreCapabilities, CoreFlows, CoreOutput,
        CorePerformance, CoreState, DRLevel, ElectricalService, EndUse, EnvironmentState,
        EquipmentDescriptor, EquipmentId, EvConnectionState, ExecutionStage, FuelType, GridState,
        HvacControllerConnectivity, HvacControllerMetadata, HvacControllerUpdate,
        HvacControllerWiring, IdealCapacityMode, IdealZoneCapacity, InverterPriority,
        OperatingMode, PortDeclaration, PortSlots, ProtocolId, RemoteDrAddressability,
        ResolvedHvacController, SurfaceIrradiance, Telemetry, TelemetryField, ThermostatAxis,
        WeatherState, ZoneId, ZoneState,
    };
    use serde::ser::Error as _;
    use serde::{Deserialize, Serialize};

    #[derive(Clone)]
    struct MockEquipment {
        descriptor: EquipmentDescriptor,
        ports: Vec<PortDeclaration>,
        telemetry: Telemetry,
        mode: OperatingMode,
        state_value: f64,
        core_output: CoreOutput,
        initialized: bool,
        electrical_service: Option<ElectricalService>,
        pv_orientations: Vec<crate::pv::PvOrientation>,
        pv_roof_attachments: Vec<(u32, f64)>,
        prepare_control_calls: usize,
        rollback_state_calls: usize,
        rollback_hook_error: bool,
        resolved_der: Option<crate::ResolvedDer1547>,
        der_updates: Vec<crate::DerUpdate>,
        hvac_controller: Option<ResolvedHvacController>,
        hvac_controller_updates: Vec<HvacControllerUpdate>,
        validate_signal_rejection: Option<&'static str>,
        applied_signals: Vec<ControlSignal>,
        ideal_target: Option<(ZoneId, f64)>,
        ideal_band_targets: Option<(ZoneId, f64, f64)>,
        ideal_capacity_has_delivery: bool,
    }

    impl MockEquipment {
        fn new(control_capabilities: ControlCapabilities) -> Self {
            Self {
                descriptor: EquipmentDescriptor {
                    id: EquipmentId(1),
                    name: "Mock".to_string(),
                    end_use: EndUse::OTHER,
                    equipment_type: Cow::Borrowed("Mock"),
                    zone: Some(ZoneId(1)),
                    fuel: FuelType::Electric,
                    stage: ExecutionStage::Independent,
                    control_capabilities,
                    core_capabilities: CoreCapabilities::empty(),
                    telemetry_fields: vec![TelemetryField::ratio("x", "mock value")],
                    zone_type: None,
                },
                ports: vec![PortDeclaration::electrical()],
                telemetry: Telemetry::with_capacity(2),
                mode: OperatingMode::Off,
                state_value: 0.0,
                core_output: CoreOutput::default(),
                initialized: false,
                electrical_service: None,
                pv_orientations: Vec::new(),
                pv_roof_attachments: Vec::new(),
                prepare_control_calls: 0,
                rollback_state_calls: 0,
                rollback_hook_error: false,
                resolved_der: None,
                der_updates: Vec::new(),
                hvac_controller: None,
                hvac_controller_updates: Vec::new(),
                validate_signal_rejection: None,
                applied_signals: Vec::new(),
                ideal_target: None,
                ideal_band_targets: None,
                ideal_capacity_has_delivery: false,
            }
        }
    }

    impl Equipment for MockEquipment {
        fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
            Vec::new()
        }

        fn update_der(&mut self, update: &crate::DerUpdate) -> crate::Result<bool> {
            self.der_updates.push(update.clone());
            Ok(true)
        }

        fn resolved_der(&self) -> Option<crate::ResolvedDer1547> {
            self.resolved_der
        }

        fn descriptor(&self) -> &EquipmentDescriptor {
            &self.descriptor
        }

        fn rename(&mut self, name: String) {
            self.descriptor.name = name;
        }

        fn set_equipment_id(&mut self, id: EquipmentId) -> crate::Result<()> {
            crate::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
        }

        fn ports(&self) -> &[PortDeclaration] {
            &self.ports
        }

        fn init(
            &mut self,
            _config: &EquipmentConfig,
            _env: &EnvironmentState,
        ) -> crate::Result<()> {
            self.telemetry.insert("x", self.state_value);
            Ok(())
        }

        fn set_electrical_service(&mut self, service: ElectricalService) {
            self.electrical_service = Some(service);
        }

        fn validate_electrical_service(
            &self,
            service: ElectricalService,
        ) -> crate::Result<Vec<crate::ElectricalServiceWarning>> {
            Ok(vec![crate::ElectricalServiceWarning::new(
                hares_types::Warning::new(
                    self.descriptor.name.as_str(),
                    format!("mock validated {} V", service.line_to_neutral_v),
                ),
            )])
        }

        fn prepare_control(&mut self, _env: &EnvironmentState) {
            self.prepare_control_calls += 1;
        }

        fn update_control(&mut self, _env: &EnvironmentState) -> OperatingMode {
            self.mode
        }

        fn step(
            &mut self,
            _env: &EnvironmentState,
            _dt: Duration,
            _ports: &mut PortSlots,
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn telemetry(&self) -> &Telemetry {
            &self.telemetry
        }

        fn core_output(&self) -> &CoreOutput {
            &self.core_output
        }

        fn save_state(&self) -> crate::Result<Vec<u8>> {
            #[derive(Serialize)]
            struct State {
                state_value: f64,
            }
            try_save_versioned(
                &State {
                    state_value: self.state_value,
                },
                Self::checkpoint_version(),
                "Mock",
            )
        }

        fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
            #[derive(Deserialize)]
            struct State {
                state_value: f64,
            }
            let decoded: State = load_versioned(
                state,
                Self::checkpoint_version(),
                "Mock",
                self.descriptor().id,
            )?;
            self.state_value = decoded.state_value;
            Ok(())
        }

        fn rollback_state(&mut self, state: &crate::EquipmentRollback) -> crate::ComponentRollback {
            self.rollback_state_calls += 1;
            if self.rollback_hook_error {
                return crate::ComponentRollback::RestoredWithHookError(
                    hares_types::HaresError::Equipment("mock hook error".to_string()),
                );
            }
            let Some(bytes) = state.as_bytes() else {
                return crate::ComponentRollback::Corrupted(hares_types::HaresError::Equipment(
                    format!(
                        "Mock rollback snapshot kind mismatch for equipment {:?}: expected raw bytes",
                        self.descriptor().id
                    ),
                ));
            };
            match self.load_state(bytes) {
                Ok(()) => crate::ComponentRollback::Restored,
                Err(err) => crate::ComponentRollback::Corrupted(err),
            }
        }

        fn apply_signal(&mut self, signal: &ControlSignal) -> crate::Result<()> {
            self.applied_signals.push(signal.clone());
            if let ControlSignal::PowerSetpoint { active_power_w, .. } = signal {
                self.state_value = *active_power_w;
                self.telemetry.insert("x", self.state_value);
            }
            Ok(())
        }

        fn validate_signal(&self, signal: &ControlSignal) -> crate::Result<()> {
            if let Some(message) = self.validate_signal_rejection {
                return Err(hares_types::HaresError::Control(message.to_string()));
            }
            super::validate_equipment_signal(self, signal)
        }

        fn hvac_controller(&self) -> Option<ResolvedHvacController> {
            self.hvac_controller
        }

        fn prepare_hvac_controller_update(
            &self,
            update: HvacControllerUpdate,
        ) -> crate::Result<ResolvedHvacController> {
            let current = self.hvac_controller.ok_or_else(|| {
                hares_types::HaresError::Control(format!(
                    "{}: no HVAC controller",
                    self.descriptor.name
                ))
            })?;
            current.try_update(
                update,
                self.descriptor
                    .control_capabilities
                    .contains(ControlCapabilities::DEMAND_RESPONSE),
            )
        }

        fn apply_hvac_controller(&mut self, update: HvacControllerUpdate) -> crate::Result<bool> {
            let candidate = self.prepare_hvac_controller_update(update)?;
            let changed = self.hvac_controller != Some(candidate);
            self.hvac_controller_updates.push(update);
            self.hvac_controller = Some(candidate);
            Ok(changed)
        }

        fn is_initialized(&self) -> bool {
            self.initialized
        }

        fn mark_initialized(&mut self) {
            self.initialized = true;
        }

        fn unmark_initialized(&mut self) {
            self.initialized = false;
        }

        fn pv_orientations(&self) -> Vec<crate::pv::PvOrientation> {
            self.pv_orientations.clone()
        }

        fn pv_roof_attachments(&self) -> Vec<(u32, f64)> {
            self.pv_roof_attachments.clone()
        }

        fn ideal_target(&self) -> Option<(ZoneId, f64)> {
            self.ideal_target
        }

        fn ideal_band_targets(&self) -> Option<(ZoneId, f64, f64)> {
            self.ideal_band_targets
        }

        fn ideal_capacity_has_delivery(
            &self,
            _env: &EnvironmentState,
            _target_c: f64,
            _solved_capacity_w: f64,
        ) -> bool {
            self.ideal_capacity_has_delivery
        }
    }

    fn sample_env() -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: 21.0,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: 10.0,
                outdoor_humidity_ratio: 0.005,
                wind_speed_m_s: 2.0,
                wind_dir_deg: 0.0,
                ground_temp_c: 12.0,
                sky_temp_c: 8.0,
                pressure_kpa: 101.325,
                solar_irradiance: vec![SurfaceIrradiance {
                    surface_id: 1,
                    direct_w_m2: 0.0,
                    diffuse_w_m2: 0.0,
                    reflected_w_m2: 0.0,
                    angle_of_incidence_rad: 0.0,
                }],
                ghi_w_m2: 0.0,
                dni_w_m2: 0.0,
                dhi_w_m2: 0.0,
                solar_altitude_deg: 0.0,
                ..Default::default()
            },
            grid: GridState {
                voltage_pu: 1.0,
                frequency_hz: 60.0,
                nominal_frequency_hz: 60.0,
                island_bus_voltage_pu: None,
                main_energized_fraction: 1.0,
                sub_buses: Vec::new(),
            },
            schedule_row: None,
            unavailable_periods: hares_types::UnavailablePeriodState::default(),
            domains: hares_types::DomainSlots::default(),
            equipment_telemetry: std::collections::HashMap::new(),
            equipment_core: Default::default(),
            dst_offset_secs: 0,
            current_time: FixedOffset::east_opt(0)
                .expect("UTC offset")
                .with_ymd_and_hms(2026, 3, 18, 12, 0, 0)
                .single()
                .expect("valid"),
            time_res: chrono::Duration::seconds(60),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    /// `delegate_equipment!` must forward the initialization-lifecycle
    /// guard methods and the identity setter to the wrapped inner equipment
    /// — the macro used to forward none of the guard methods, so every
    /// wrapper type (GasGenerator, FuelCell, the four heat-pump heater
    /// newtypes) silently reported `false`/no-op regardless of its inner
    /// type's guard state. The production inner types use the trait
    /// defaults (behaviorally identical either way), so the regression is
    /// proven with a guard-tracking inner: the wrapper's mark/is roundtrip
    /// only works if the calls actually reach the inner equipment.
    struct WrappedMock {
        inner: MockEquipment,
    }
    delegate_equipment!(WrappedMock, inner, MockEquipment);

    /// A `delegate_equipment!` wrapper over the real `IdealHvac`, so the
    /// control-law forwarding is exercised on a configured built-in whose
    /// answer can differ from the trait default.
    struct WrappedIdealHvac {
        inner: crate::hvac::ideal_hvac::IdealHvac,
    }
    delegate_equipment!(WrappedIdealHvac, inner, crate::hvac::ideal_hvac::IdealHvac);

    /// A custom HVAC implementation that explicitly declares the configured
    /// load-to-setpoint law, unlike `MockEquipment` which inherits the trait
    /// default.
    struct ExplicitLoadToSetpointMock {
        inner: MockEquipment,
    }

    impl Equipment for ExplicitLoadToSetpointMock {
        fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
            self.inner.resolved_parameters()
        }

        fn descriptor(&self) -> &EquipmentDescriptor {
            self.inner.descriptor()
        }

        fn rename(&mut self, name: String) {
            self.inner.rename(name);
        }

        fn set_equipment_id(&mut self, id: EquipmentId) -> crate::Result<()> {
            self.inner.set_equipment_id(id)
        }

        fn ports(&self) -> &[PortDeclaration] {
            self.inner.ports()
        }

        fn init(&mut self, config: &EquipmentConfig, env: &EnvironmentState) -> crate::Result<()> {
            self.inner.init(config, env)
        }

        fn update_control(&mut self, env: &EnvironmentState) -> OperatingMode {
            self.inner.update_control(env)
        }

        fn step(
            &mut self,
            env: &EnvironmentState,
            dt: Duration,
            ports: &mut PortSlots,
        ) -> Result<(), hares_types::HaresError> {
            self.inner.step(env, dt, ports)
        }

        fn telemetry(&self) -> &Telemetry {
            self.inner.telemetry()
        }

        fn core_output(&self) -> &CoreOutput {
            self.inner.core_output()
        }

        fn save_state(&self) -> crate::Result<Vec<u8>> {
            self.inner.save_state()
        }

        fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
            self.inner.load_state(state)
        }

        fn apply_signal(&mut self, signal: &ControlSignal) -> crate::Result<()> {
            self.inner.apply_signal(signal)
        }

        fn hvac_load_to_setpoint(&self, _time_res_s: i64) -> Option<bool> {
            let end_use = &self.inner.descriptor.end_use;
            (*end_use == EndUse::HVAC_HEATING || *end_use == EndUse::HVAC_COOLING).then_some(true)
        }
    }

    /// The live DER seam forwards through `delegate_equipment!` too: a
    /// wrapper that fell back to the trait defaults would reject every
    /// update and report no DER at all.
    #[test]
    fn delegate_equipment_forwards_the_live_der_seam_to_inner() {
        let resolved = crate::ResolvedDer1547 {
            grid_code: crate::GridCode::Ieee1547CatII,
            technology: crate::Der1547Technology::NonSynchronous,
            inverter_priority: hares_types::InverterPriority::Var,
            volt_var: None,
            volt_watt: None,
        };
        let mut inner = MockEquipment::new(ControlCapabilities::POWER_SETPOINT);
        inner.resolved_der = Some(resolved);
        let mut wrapper = WrappedMock { inner };
        let update = crate::DerUpdate {
            inverter_capacity_va: Some(7000.0),
            der_1547: None,
        };
        assert!(
            wrapper
                .update_der(&update)
                .expect("the inner accepts the update"),
            "the wrapper reports the inner's own outcome"
        );
        assert_eq!(
            wrapper.inner.der_updates,
            vec![update],
            "the update reaches the inner equipment"
        );
        assert_eq!(
            wrapper.resolved_der(),
            Some(resolved),
            "the read-back reaches the wrapper"
        );
    }

    /// An equipment that models no DER takes the trait defaults: a DER
    /// update is refused rather than silently ignored, and the read-back
    /// reports nothing.
    #[test]
    fn equipment_without_a_der_refuses_an_update_and_reports_none() {
        let mut equipment = NonDerEquipment::new();
        let update = crate::DerUpdate {
            inverter_capacity_va: Some(5000.0),
            der_1547: None,
        };
        let err = equipment
            .update_der(&update)
            .expect_err("equipment without a DER cannot accept a DER update");
        assert!(
            err.to_string().contains("no live DER configuration"),
            "the refusal names the missing capability: {err}"
        );
        assert!(equipment.resolved_der().is_none());
        assert!(
            equipment.inverter_capacity_va().is_none(),
            "equipment without a DER reports no apparent-power rating"
        );
    }

    /// The narrowest equipment that takes every DER default: a non-DER
    /// class in production (a water heater, a custom adapter).
    struct NonDerEquipment {
        descriptor: EquipmentDescriptor,
        ports: Vec<PortDeclaration>,
        telemetry: Telemetry,
        core_output: CoreOutput,
    }

    impl NonDerEquipment {
        fn new() -> Self {
            Self {
                descriptor: EquipmentDescriptor {
                    id: EquipmentId(77),
                    name: "NonDer".to_string(),
                    end_use: EndUse::OTHER,
                    equipment_type: Cow::Borrowed("NonDer"),
                    zone: Some(ZoneId(1)),
                    fuel: FuelType::Electric,
                    stage: ExecutionStage::Independent,
                    control_capabilities: ControlCapabilities::empty(),
                    core_capabilities: CoreCapabilities::empty(),
                    telemetry_fields: Vec::new(),
                    zone_type: None,
                },
                ports: Vec::new(),
                telemetry: Telemetry::with_capacity(0),
                core_output: CoreOutput::default(),
            }
        }
    }

    impl Equipment for NonDerEquipment {
        fn descriptor(&self) -> &EquipmentDescriptor {
            &self.descriptor
        }

        fn ports(&self) -> &[PortDeclaration] {
            &self.ports
        }

        fn init(&mut self, _: &EquipmentConfig, _: &EnvironmentState) -> crate::Result<()> {
            Ok(())
        }

        fn update_control(&mut self, _: &EnvironmentState) -> OperatingMode {
            OperatingMode::Off
        }

        fn step(
            &mut self,
            _: &EnvironmentState,
            _: Duration,
            _: &mut PortSlots,
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn telemetry(&self) -> &Telemetry {
            &self.telemetry
        }

        fn core_output(&self) -> &CoreOutput {
            &self.core_output
        }

        fn save_state(&self) -> crate::Result<Vec<u8>> {
            Ok(Vec::new())
        }

        fn load_state(&mut self, _: &[u8]) -> crate::Result<()> {
            Ok(())
        }

        fn rename(&mut self, name: String) {
            self.descriptor.name = name;
        }

        fn set_equipment_id(&mut self, id: EquipmentId) -> crate::Result<()> {
            crate::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
        }

        fn apply_signal(&mut self, _: &ControlSignal) -> crate::Result<()> {
            Ok(())
        }

        fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
            Vec::new()
        }
    }

    #[test]
    fn delegate_equipment_forwards_guard_methods_and_identity_to_inner() {
        let expected_orientations = vec![crate::pv::PvOrientation {
            tilt_deg: 25.0,
            azimuth_deg: 180.0,
            surface_id: 7,
        }];
        let expected_attachments = vec![(7, 6000.0)];
        let mut inner = MockEquipment::new(ControlCapabilities::POWER_SETPOINT);
        inner.pv_orientations = expected_orientations.clone();
        inner.pv_roof_attachments = expected_attachments.clone();
        let mut wrapper = WrappedMock { inner };
        assert!(!wrapper.is_initialized());
        wrapper.mark_initialized();
        assert!(
            wrapper.is_initialized(),
            "mark_initialized through the wrapper must reach the inner equipment's guard flag"
        );
        wrapper.unmark_initialized();
        assert!(
            !wrapper.is_initialized(),
            "unmark_initialized through the wrapper must reach the inner equipment's guard flag"
        );
        // The identity setter forwards too -- and the guard it consults is
        // the inner's (now down), so the write lands.
        wrapper
            .set_equipment_id(EquipmentId(9))
            .expect("identity write through the wrapper must land");
        assert_eq!(wrapper.descriptor().id, EquipmentId(9));
        // With the inner's guard back up, the forwarded setter must reject --
        // the guard check runs on the inner, not on a wrapper-level default.
        wrapper.mark_initialized();
        assert!(
            wrapper.set_equipment_id(EquipmentId(10)).is_err(),
            "the forwarded setter must consult the inner equipment's guard flag"
        );
        // Both PV inspection accessors forward through the macro rather than
        // falling back to Equipment's empty defaults.
        assert_eq!(
            wrapper.pv_orientations(),
            expected_orientations,
            "pv_orientations through the wrapper must reach the inner equipment"
        );
        assert_eq!(
            wrapper.pv_roof_attachments(),
            expected_attachments,
            "pv_roof_attachments through the wrapper must reach the inner equipment"
        );
        // save_rollback_state and rollback_state forward directly to the inner
        // equipment rather than falling back to Equipment's defaults.
        assert_eq!(
            wrapper
                .save_rollback_state()
                .expect("save_rollback_state forwards")
                .as_bytes(),
            Some(
                wrapper
                    .inner
                    .save_state()
                    .expect("inner save_state")
                    .as_slice()
            ),
        );
        wrapper.inner.rollback_hook_error = true;
        assert!(
            matches!(
                wrapper.rollback_state(&crate::EquipmentRollback::from_bytes(Vec::new())),
                crate::ComponentRollback::RestoredWithHookError(_)
            ),
            "rollback_state through the wrapper must forward the inner equipment's ComponentRollback outcome"
        );
        assert_eq!(
            wrapper.inner.rollback_state_calls, 1,
            "rollback_state through the wrapper must reach the inner equipment"
        );
    }

    #[test]
    fn delegate_equipment_forwards_prepare_control_to_inner() {
        let mut wrapper = WrappedMock {
            inner: MockEquipment::new(ControlCapabilities::empty()),
        };

        wrapper.prepare_control(&sample_env());

        assert_eq!(
            wrapper.inner.prepare_control_calls, 1,
            "prepare_control through the wrapper must reach the inner equipment"
        );
    }

    #[test]
    fn delegate_equipment_forwards_electrical_service_to_inner() {
        let mut wrapper = WrappedMock {
            inner: MockEquipment::new(ControlCapabilities::empty()),
        };
        let service = ElectricalService::iec_three_phase_400v();

        wrapper.set_electrical_service(service);

        assert_eq!(wrapper.inner.electrical_service, Some(service));
    }

    #[test]
    fn delegate_equipment_forwards_electrical_service_validation_to_inner() {
        let wrapper = WrappedMock {
            inner: MockEquipment::new(ControlCapabilities::empty()),
        };
        let service = ElectricalService::iec_three_phase_400v();

        let warnings = wrapper
            .validate_electrical_service(service)
            .expect("the inner mock accepts the service");

        assert_eq!(
            warnings.len(),
            1,
            "the wrapper must forward validation to the inner equipment, not return the default"
        );
        assert!(
            warnings[0].warning().message.contains("230"),
            "the inner mock's validation warning travels back through the wrapper: {}",
            warnings[0].warning().message
        );
    }

    #[test]
    fn dyn_equipment_is_object_safe() {
        let e: Box<dyn Equipment> =
            Box::new(MockEquipment::new(ControlCapabilities::POWER_SETPOINT));
        assert_eq!(e.descriptor().name, "Mock");
    }

    #[test]
    fn apply_control_rejects_unsupported_signals() {
        let mut eq = MockEquipment::new(ControlCapabilities::MODE_OVERRIDE);
        let signal = ControlSignal::PowerSetpoint {
            active_power_w: 3000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        };
        let err = eq.apply_control(&signal).unwrap_err();
        assert!(err.to_string().contains("unsupported control signal"));
    }

    #[test]
    fn telemetry_returns_reference_and_explicit_clone_is_independent() {
        let mut eq = MockEquipment::new(ControlCapabilities::POWER_SETPOINT);
        eq.init(
            &EquipmentConfig::with_payload(
                "Mock".to_string(),
                "Mock".to_string(),
                ConfigPayload::default(),
            ),
            &sample_env(),
        )
        .unwrap();
        // Reference reflects the live state.
        assert_eq!(eq.telemetry().get("x"), Some(0.0));
        // Explicit clone is independent; mutations don't affect the original.
        let mut t1 = eq.telemetry().clone();
        t1.insert("x", 99.0);
        assert_ne!(t1.get("x"), eq.telemetry().get("x"));
    }

    #[test]
    fn registry_create_unknown_returns_err() {
        let registry = EquipmentRegistry::new();
        let result = registry.create(
            "DoesNotExist",
            EquipmentConfig::with_payload(
                "x".to_string(),
                "x".to_string(),
                ConfigPayload::default(),
            ),
        );
        assert!(result.is_err());
    }

    #[test]
    fn registry_factory_is_send_sync_and_constructs_uninitialized_equipment() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<crate::EquipmentFactory>();

        let mut registry = EquipmentRegistry::new();
        registry.register(
            "Mock",
            Box::new(|_cfg| Box::new(MockEquipment::new(ControlCapabilities::POWER_SETPOINT))),
        );

        let equipment = registry
            .create(
                "Mock",
                EquipmentConfig::with_payload(
                    "x".to_string(),
                    "Mock".to_string(),
                    ConfigPayload::default(),
                ),
            )
            .unwrap();
        assert_eq!(equipment.descriptor().equipment_type, "Mock");
    }

    #[test]
    fn equipment_ideal_target_default_returns_none() {
        let eq = MockEquipment::new(ControlCapabilities::POWER_SETPOINT);
        assert!(eq.ideal_target().is_none());
    }

    #[test]
    fn equipment_without_ideal_capacity_capability_rejects_ideal_capacity_signal() {
        let mut eq = MockEquipment::new(ControlCapabilities::POWER_SETPOINT);
        let signal = ControlSignal::IdealCapacity {
            capacity_w: 1000.0,
            degraded: false,
        };
        let result = eq.apply_control(&signal);
        assert!(result.is_err());
    }

    // ---------------------------------------------------------------
    // Equipment trait LUT default tests
    // ---------------------------------------------------------------

    #[test]
    fn default_set_charging_curve_lut_returns_err() {
        let mut eq = MockEquipment::new(ControlCapabilities::POWER_SETPOINT);
        let lut = crate::ndinterp::RegularGridInterpolator::new(
            vec![vec![0.0, 1.0]],
            vec![1.0, 0.0],
            crate::ndinterp::ExtrapolationStrategy::Clamp,
        )
        .unwrap();
        let result = eq.set_charging_curve_lut(Some(lut));
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("does not support"));
    }

    #[test]
    fn default_set_ocv_table_returns_err() {
        let mut eq = MockEquipment::new(ControlCapabilities::POWER_SETPOINT);
        let table = crate::battery::ocv::OcvTable::default_li_nmc();
        let result = eq.set_ocv_table(table);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("does not support"));
    }

    #[test]
    fn default_set_u_neg_table_returns_err() {
        let mut eq = MockEquipment::new(ControlCapabilities::POWER_SETPOINT);
        let table = crate::battery::ocv::UNegTable::default_li_nmc();
        let result = eq.set_u_neg_table(table);
        assert!(result.is_err());
    }

    #[test]
    fn default_reset_ocv_table_returns_err() {
        let mut eq = MockEquipment::new(ControlCapabilities::POWER_SETPOINT);
        assert!(eq.reset_ocv_table().is_err());
    }

    #[test]
    fn default_reset_u_neg_table_returns_err() {
        let mut eq = MockEquipment::new(ControlCapabilities::POWER_SETPOINT);
        assert!(eq.reset_u_neg_table().is_err());
    }

    #[test]
    fn default_ocv_source_returns_none() {
        let eq = MockEquipment::new(ControlCapabilities::POWER_SETPOINT);
        assert!(eq.ocv_source().is_none());
    }

    // ---------------------------------------------------------------
    // Initialized guard trait-level tests (T-0534)
    // ---------------------------------------------------------------

    #[test]
    fn default_lut_setters_reject_after_mark_initialized() {
        let mut eq = MockEquipment::new(ControlCapabilities::POWER_SETPOINT);
        eq.mark_initialized();
        assert!(eq.is_initialized());
        let table = crate::battery::ocv::OcvTable::default_li_nmc();
        let err = eq.set_ocv_table(table).unwrap_err();
        assert!(err.to_string().contains("already initialized"));
    }

    #[test]
    fn default_take_health_counts_reports_no_counters() {
        let mut eq = MockEquipment::new(ControlCapabilities::POWER_SETPOINT);
        assert_eq!(
            eq.take_health_counts(),
            hares_types::EquipmentHealthCounts::default(),
            "equipment without health counters takes the trait default"
        );
    }

    #[test]
    fn default_is_initialized_returns_false() {
        let eq = MockEquipment::new(ControlCapabilities::POWER_SETPOINT);
        assert!(!eq.is_initialized());
    }

    #[test]
    fn built_in_equipment_takes_the_host_equipment_seam_defaults() {
        let mut eq = MockEquipment::new(ControlCapabilities::POWER_SETPOINT);
        assert!(
            !eq.publishes_declared_telemetry_columns(),
            "built-in equipment declares through the catalogue's static tables, not per-instance columns"
        );
        assert!(
            !eq.is_host_equipment(),
            "built-in equipment is not host-implemented"
        );
        assert_eq!(
            eq.take_pending_error(),
            None,
            "an equipment that records no pending error takes the trait default"
        );
    }

    #[test]
    fn linear_temp_derate_at_min_returns_zero() {
        assert_eq!(linear_temp_derate(-20.0, -20.0, 10.0), 0.0);
    }

    #[test]
    fn linear_temp_derate_below_min_returns_zero() {
        assert_eq!(linear_temp_derate(-30.0, -20.0, 10.0), 0.0);
    }

    #[test]
    fn linear_temp_derate_at_max_returns_one() {
        assert_eq!(linear_temp_derate(10.0, -20.0, 10.0), 1.0);
    }

    #[test]
    fn linear_temp_derate_above_max_returns_one() {
        assert_eq!(linear_temp_derate(50.0, -20.0, 10.0), 1.0);
    }

    #[test]
    fn linear_temp_derate_midpoint() {
        assert!((linear_temp_derate(-5.0, -20.0, 10.0) - 0.5).abs() < 1e-10);
    }

    #[test]
    fn linear_temp_derate_quarter_point() {
        assert!((linear_temp_derate(-12.5, -20.0, 10.0) - 0.25).abs() < 1e-10);
    }

    #[test]
    fn linear_temp_derate_degenerate_span_returns_zero() {
        assert_eq!(linear_temp_derate(5.0, 10.0, 10.0), 0.0);
    }

    #[test]
    fn equipment_core_output_default_returns_empty() {
        let eq = MockEquipment::new(ControlCapabilities::POWER_SETPOINT);
        let out = eq.core_output();
        assert!(out.flows.electric_w.is_none());
        assert!(out.flows.reactive_power_var.is_none());
        assert!(out.flows.fuel_w.is_none());
        assert!(out.state.operating_mode.is_none());
        assert!(out.state.soc.is_none());
    }

    #[test]
    fn equipment_core_output_returns_cached_field() {
        use hares_types::ElectricPower;
        let mut eq = MockEquipment::new(ControlCapabilities::POWER_SETPOINT);
        eq.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(1.5)),
                reactive_power_var: Some(0.2),
                fuel_w: None,
                thermal_output_w: None,
                sensible_cooling_w: None,
                latent_cooling_w: None,
            },
            state: CoreState {
                operating_mode: Some(OperatingMode::Charging),
                soc: Some(std::convert::TryInto::try_into(0.8).unwrap()),
                speed_index: None,
                setpoint_c: None,
            },
            performance: CorePerformance::default(),
        };
        let out = eq.core_output();
        assert!(
            matches!(out.flows.electric_w, Some(ElectricPower::Consumption(kw)) if (kw - 1.5).abs() < 1e-10)
        );
        assert_eq!(out.state.operating_mode, Some(OperatingMode::Charging));
    }

    #[test]
    fn every_control_signal_variant_has_at_least_one_equipment_consumer() {
        use std::panic::AssertUnwindSafe;

        let registry = EquipmentRegistry::new();
        let payload = ConfigPayload::default();

        // Collect the union of all declared capabilities across all built-in
        // equipment types. Use catch_unwind because some constructors
        // (e.g. TanklessWH) panic on missing typed config in their `new()`
        // rather than deferring to init().
        let mut all_caps = ControlCapabilities::empty();
        for class in registry.known_names() {
            let raw_cfg = EquipmentConfig::with_payload(
                class.to_string(),
                class.to_string(),
                payload.clone(),
            );
            let caps = std::panic::catch_unwind(AssertUnwindSafe(|| {
                let mut eq = registry.create(class, raw_cfg.clone()).ok()?;
                let _ = eq.init(&raw_cfg, &sample_env());
                Some(eq.descriptor().control_capabilities)
            }));
            if let Ok(Some(caps)) = caps {
                all_caps |= caps;
            }
        }

        // Signal representatives: one per ControlSignal variant with its
        // required capability.
        let representatives: &[(ControlSignal, ControlCapabilities)] = &[
            (
                ControlSignal::ThermalSetpoint {
                    heating_setpoint_c: Some(20.0),
                    cooling_setpoint_c: Some(24.0),
                    deadband_c: Some(1.0),
                },
                ControlCapabilities::THERMAL_SETPOINT,
            ),
            (
                ControlSignal::HumiditySetpoint {
                    target_rh: 0.45,
                    min_rh: None,
                    max_rh: None,
                },
                ControlCapabilities::HUMIDITY_SETPOINT,
            ),
            (
                ControlSignal::PowerSetpoint {
                    active_power_w: 1000.0,
                    reactive_power_var: None,
                    min_soc: None,
                    max_soc: None,
                },
                ControlCapabilities::POWER_SETPOINT,
            ),
            (
                ControlSignal::PowerLimit {
                    max_power_w: 5000.0,
                    ramp_rate_w_per_s: None,
                },
                ControlCapabilities::POWER_LIMIT,
            ),
            (
                ControlSignal::SOCTarget {
                    target_soc: 0.5,
                    min_soc: None,
                    max_soc: None,
                },
                ControlCapabilities::SOC_TARGET,
            ),
            (
                ControlSignal::ModeOverride {
                    mode: OperatingMode::Off,
                },
                ControlCapabilities::MODE_OVERRIDE,
            ),
            (
                ControlSignal::DutyCycle {
                    on_fraction: 0.5,
                    period_s: None,
                    component: None,
                },
                ControlCapabilities::DUTY_CYCLE,
            ),
            (
                ControlSignal::LoadFraction { fraction: 0.5 },
                ControlCapabilities::LOAD_FRACTION,
            ),
            (
                ControlSignal::GridConnect { connected: true },
                ControlCapabilities::GRID_CONNECT,
            ),
            (
                ControlSignal::SelfConsumption {
                    enabled: true,
                    solar_only_charging: false,
                },
                ControlCapabilities::SELF_CONSUMPTION,
            ),
            (
                ControlSignal::DemandResponse {
                    level: DRLevel::Moderate,
                    duration_s: Some(600.0),
                },
                ControlCapabilities::DEMAND_RESPONSE,
            ),
            (
                ControlSignal::ProtocolNative {
                    protocol: ProtocolId(1),
                    payload: vec![0x01],
                },
                ControlCapabilities::PROTOCOL_NATIVE,
            ),
            (
                ControlSignal::CurtailmentPercent { percent: 50.0 },
                ControlCapabilities::CURTAILMENT_PERCENT,
            ),
            (
                ControlSignal::ReactiveSetpoint { var: 1.0 },
                ControlCapabilities::REACTIVE_SETPOINT,
            ),
            (
                ControlSignal::PowerFactorSetpoint { power_factor: 0.95 },
                ControlCapabilities::POWER_FACTOR_SETPOINT,
            ),
            (
                ControlSignal::InverterPriorityMode {
                    priority: InverterPriority::Watt,
                },
                ControlCapabilities::INVERTER_PRIORITY_MODE,
            ),
            (
                ControlSignal::IdealCapacity {
                    capacity_w: 1000.0,
                    degraded: false,
                },
                ControlCapabilities::IDEAL_CAPACITY,
            ),
            (
                ControlSignal::ThermalSetpointDelta {
                    heating_delta_c: Some(1.0),
                    cooling_delta_c: None,
                },
                ControlCapabilities::THERMAL_SETPOINT_DELTA,
            ),
            (
                ControlSignal::IdealCapacityModeOverride {
                    mode: IdealCapacityMode::On,
                },
                ControlCapabilities::IDEAL_CAPACITY_MODE_OVERRIDE,
            ),
            (
                ControlSignal::EvPlugIn {
                    state: EvConnectionState::HomePluggedIn,
                },
                ControlCapabilities::EV_PLUG_IN,
            ),
            (
                ControlSignal::EvDrive { energy_j: 1.0 },
                ControlCapabilities::EV_DRIVE,
            ),
            (
                ControlSignal::EvAwayCharge { power_w: 1.0 },
                ControlCapabilities::EV_AWAY_CHARGE,
            ),
            (
                ControlSignal::EvSetReadyBy {
                    departure_hour: 7.0,
                    target_soc: 0.8,
                },
                ControlCapabilities::EV_SET_READY_BY,
            ),
            (
                ControlSignal::EventDelay { delay_s: 60.0 },
                ControlCapabilities::EVENT_DELAY,
            ),
            (
                ControlSignal::MaxCapacityFraction { fraction: 0.8 },
                ControlCapabilities::MAX_CAPACITY_FRACTION,
            ),
            (
                ControlSignal::NonHvacZoneInput {
                    zone: ZoneId(1),
                    watts: 100.0,
                },
                ControlCapabilities::NON_HVAC_ZONE_INPUT,
            ),
            (
                ControlSignal::ReactiveModeRelease,
                ControlCapabilities::REACTIVE_SETPOINT,
            ),
            (
                ControlSignal::UsageMultiplier { multiplier: 1.5 },
                ControlCapabilities::USAGE_MULTIPLIER,
            ),
            (
                ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
                    zone: ZoneId(1),
                    capacity_w: 1000.0,
                    degraded: false,
                }),
                ControlCapabilities::ZONE_SCOPED_CONTROL | ControlCapabilities::IDEAL_CAPACITY,
            ),
            (
                ControlSignal::ZoneThermalSetpoint {
                    zone: ZoneId(1),
                    heating_setpoint_c: Some(20.0),
                    cooling_setpoint_c: Some(24.0),
                    deadband_c: Some(1.0),
                },
                ControlCapabilities::ZONE_SCOPED_CONTROL | ControlCapabilities::THERMAL_SETPOINT,
            ),
            (
                ControlSignal::ZoneThermalSetpointDelta {
                    zone: ZoneId(1),
                    heating_delta_c: Some(1.0),
                    cooling_delta_c: None,
                },
                ControlCapabilities::ZONE_SCOPED_CONTROL
                    | ControlCapabilities::THERMAL_SETPOINT_DELTA,
            ),
            (
                ControlSignal::ZoneModeOverride {
                    zone: ZoneId(1),
                    mode: Some(OperatingMode::Heating),
                },
                ControlCapabilities::ZONE_SCOPED_CONTROL | ControlCapabilities::MODE_OVERRIDE,
            ),
        ];

        for (signal, required) in representatives {
            assert!(
                all_caps.contains(*required),
                "ControlSignal variant {signal:?} (requires {required:?}) has no equipment \
                 consumer — add an equipment type that declares this capability, \
                 or remove the variant if it is no longer planned"
            );
        }
    }

    #[test]
    fn save_state_propagates_serialization_error_not_panic() {
        use std::borrow::Cow;
        use std::time::Duration;

        use hares_types::{
            ControlCapabilities, CoreCapabilities, CoreOutput, EndUse, EquipmentDescriptor,
            EquipmentId, ExecutionStage, FuelType, OperatingMode, PortDeclaration, Telemetry,
            ZoneId,
        };
        use serde::Serialize;

        #[derive(Clone)]
        struct BadSerializingEquipment {
            descriptor: EquipmentDescriptor,
            ports: Vec<PortDeclaration>,
            telemetry: Telemetry,
            core_output: CoreOutput,
        }

        impl BadSerializingEquipment {
            fn new() -> Self {
                Self {
                    descriptor: EquipmentDescriptor {
                        id: EquipmentId(999),
                        name: "BadSer".to_string(),
                        end_use: EndUse::OTHER,
                        equipment_type: Cow::Borrowed("BadSer"),
                        zone: Some(ZoneId(1)),
                        fuel: FuelType::Electric,
                        stage: ExecutionStage::Independent,
                        control_capabilities: ControlCapabilities::empty(),
                        core_capabilities: CoreCapabilities::empty(),
                        telemetry_fields: vec![],
                        zone_type: None,
                    },
                    ports: vec![],
                    telemetry: Telemetry::with_capacity(0),
                    core_output: CoreOutput::default(),
                }
            }
        }

        impl Equipment for BadSerializingEquipment {
            fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
                Vec::new()
            }

            fn descriptor(&self) -> &EquipmentDescriptor {
                &self.descriptor
            }
            fn rename(&mut self, name: String) {
                self.descriptor.name = name;
            }
            fn set_equipment_id(&mut self, id: EquipmentId) -> crate::Result<()> {
                crate::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
            }
            fn ports(&self) -> &[PortDeclaration] {
                &self.ports
            }
            fn init(&mut self, _: &EquipmentConfig, _: &EnvironmentState) -> crate::Result<()> {
                Ok(())
            }
            fn update_control(&mut self, _: &EnvironmentState) -> OperatingMode {
                OperatingMode::Off
            }
            fn step(
                &mut self,
                _: &EnvironmentState,
                _: Duration,
                _: &mut PortSlots,
            ) -> std::result::Result<(), hares_types::HaresError> {
                Ok(())
            }
            fn telemetry(&self) -> &Telemetry {
                &self.telemetry
            }
            fn core_output(&self) -> &CoreOutput {
                &self.core_output
            }
            fn apply_signal(&mut self, _: &ControlSignal) -> crate::Result<()> {
                Ok(())
            }

            fn save_state(&self) -> crate::Result<Vec<u8>> {
                struct AlwaysFails;
                impl Serialize for AlwaysFails {
                    fn serialize<S: serde::Serializer>(
                        &self,
                        _: S,
                    ) -> std::result::Result<S::Ok, S::Error> {
                        Err(<S as serde::Serializer>::Error::custom(
                            "deliberate failure",
                        ))
                    }
                }
                try_save_postcard(&AlwaysFails)
            }

            fn load_state(&mut self, _: &[u8]) -> crate::Result<()> {
                Ok(())
            }
        }

        let eq = BadSerializingEquipment::new();
        let result = eq.save_state();
        assert!(
            result.is_err(),
            "save_state on equipment with a failing Serialize impl should return Err, not panic"
        );
    }

    // ---------------------------------------------------------------
    // Numeric bounds validation tests via the Equipment trait boundary
    // ---------------------------------------------------------------

    /// Create a MockEquipment that declares all capabilities.
    fn mock_with_all_caps() -> MockEquipment {
        MockEquipment::new(ControlCapabilities::all())
    }

    #[test]
    fn apply_control_rejects_negative_load_fraction() {
        let mut eq = mock_with_all_caps();
        let signal = ControlSignal::LoadFraction { fraction: -0.5 };
        let err = eq.apply_control(&signal).unwrap_err();
        assert!(
            err.to_string().contains("LoadFraction"),
            "expected LoadFraction error, got: {err}"
        );
    }

    #[test]
    fn apply_control_rejects_infinite_power_setpoint() {
        let mut eq = mock_with_all_caps();
        let signal = ControlSignal::PowerSetpoint {
            active_power_w: f64::INFINITY,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        };
        let err = eq.apply_control(&signal).unwrap_err();
        assert!(
            err.to_string().contains("PowerSetpoint"),
            "expected PowerSetpoint error, got: {err}"
        );
    }

    #[test]
    fn apply_control_rejects_nan_ideal_capacity() {
        let mut eq = mock_with_all_caps();
        let signal = ControlSignal::IdealCapacity {
            capacity_w: f64::NAN,
            degraded: false,
        };
        let err = eq.apply_control(&signal).unwrap_err();
        assert!(
            err.to_string().contains("IdealCapacity"),
            "expected IdealCapacity error, got: {err}"
        );
    }

    #[test]
    fn apply_control_rejects_negative_power_limit() {
        let mut eq = mock_with_all_caps();
        let signal = ControlSignal::PowerLimit {
            max_power_w: -5.0,
            ramp_rate_w_per_s: None,
        };
        let err = eq.apply_control(&signal).unwrap_err();
        assert!(
            err.to_string().contains("PowerLimit"),
            "expected PowerLimit error, got: {err}"
        );
    }

    #[test]
    fn apply_control_rejects_out_of_range_soc_target() {
        let mut eq = mock_with_all_caps();
        let signal = ControlSignal::SOCTarget {
            target_soc: -0.5,
            min_soc: None,
            max_soc: None,
        };
        let err = eq.apply_control(&signal).unwrap_err();
        assert!(
            err.to_string().contains("SOCTarget"),
            "expected SOCTarget error, got: {err}"
        );
    }

    #[test]
    fn apply_control_rejects_duty_cycle_two_hundred_percent() {
        let mut eq = mock_with_all_caps();
        let signal = ControlSignal::DutyCycle {
            on_fraction: 2.0,
            period_s: None,
            component: None,
        };
        let err = eq.apply_control(&signal).unwrap_err();
        assert!(
            err.to_string().contains("DutyCycle"),
            "expected DutyCycle error, got: {err}"
        );
    }

    #[test]
    fn apply_control_rejects_out_of_range_curtailment_percent() {
        let mut eq = mock_with_all_caps();
        let signal = ControlSignal::CurtailmentPercent { percent: 150.0 };
        let err = eq.apply_control(&signal).unwrap_err();
        assert!(
            err.to_string().contains("CurtailmentPercent"),
            "expected CurtailmentPercent error, got: {err}"
        );
    }

    #[test]
    fn apply_control_rejects_invalid_thermal_setpoint_deadband_collision() {
        let mut eq = mock_with_all_caps();
        let signal = ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(22.0),
            cooling_setpoint_c: Some(23.0),
            deadband_c: Some(2.0),
        };
        let err = eq.apply_control(&signal).unwrap_err();
        assert!(
            err.to_string().contains("ThermalSetpoint"),
            "expected ThermalSetpoint error, got: {err}"
        );
    }

    #[test]
    fn apply_control_accepts_valid_thermal_setpoint() {
        let mut eq = mock_with_all_caps();
        let signal = ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(20.0),
            cooling_setpoint_c: Some(24.0),
            deadband_c: Some(1.0),
        };
        assert!(
            eq.apply_control(&signal).is_ok(),
            "expected valid ThermalSetpoint to be accepted"
        );
    }

    #[test]
    fn apply_control_rejects_negative_event_delay() {
        let mut eq = mock_with_all_caps();
        let signal = ControlSignal::EventDelay { delay_s: -60.0 };
        let err = eq.apply_control(&signal).unwrap_err();
        assert!(
            err.to_string().contains("EventDelay"),
            "expected EventDelay error, got: {err}"
        );
    }

    fn resolved_controller(
        connectivity: HvacControllerConnectivity,
        wiring: HvacControllerWiring,
    ) -> ResolvedHvacController {
        ResolvedHvacController::new(HvacControllerMetadata::new(connectivity, wiring), 1.0)
    }

    fn mock_with_controller(
        capabilities: ControlCapabilities,
        controller: Option<ResolvedHvacController>,
    ) -> MockEquipment {
        let mut equipment = MockEquipment::new(capabilities);
        equipment.hvac_controller = controller;
        equipment
    }

    fn active_dr_signal(level: DRLevel, duration_s: Option<f64>) -> ControlSignal {
        ControlSignal::DemandResponse { level, duration_s }
    }

    #[test]
    fn active_demand_response_is_rejected_on_a_not_addressable_hvac_unit() {
        let controller = resolved_controller(
            HvacControllerConnectivity::Smart {
                remote_dr_addressable: RemoteDrAddressability::NotAddressable,
            },
            HvacControllerWiring::Unspecified,
        );
        for duration_s in [None, Some(3600.0)] {
            let signal = active_dr_signal(DRLevel::Moderate, duration_s);
            let equipment =
                mock_with_controller(ControlCapabilities::DEMAND_RESPONSE, Some(controller));
            let err = equipment
                .validate_signal(&signal)
                .expect_err("validate_signal rejects active DR");
            assert!(
                matches!(err, hares_types::HaresError::Control(_)),
                "{err:?}"
            );

            let mut equipment =
                mock_with_controller(ControlCapabilities::DEMAND_RESPONSE, Some(controller));
            let err = equipment
                .apply_control(&signal)
                .expect_err("apply_control rejects active DR");
            assert!(
                matches!(err, hares_types::HaresError::Control(_)),
                "{err:?}"
            );
            assert!(
                equipment.applied_signals.is_empty(),
                "a rejected signal never reaches the equipment arm"
            );
        }
    }

    #[test]
    fn effective_normal_demand_response_is_accepted_on_a_not_addressable_unit() {
        let controller = resolved_controller(
            HvacControllerConnectivity::Conventional,
            HvacControllerWiring::Unspecified,
        );
        for signal in [
            active_dr_signal(DRLevel::Normal, None),
            active_dr_signal(DRLevel::Moderate, Some(0.0)),
            active_dr_signal(DRLevel::Normal, Some(0.0)),
        ] {
            let equipment =
                mock_with_controller(ControlCapabilities::DEMAND_RESPONSE, Some(controller));
            equipment
                .validate_signal(&signal)
                .expect("effective Normal is always accepted");

            let mut equipment =
                mock_with_controller(ControlCapabilities::DEMAND_RESPONSE, Some(controller));
            equipment
                .apply_control(&signal)
                .expect("effective Normal applies on a not-addressable unit");
            assert_eq!(equipment.applied_signals, vec![signal]);
        }
    }

    #[test]
    fn addressable_and_unspecified_hvac_units_accept_active_demand_response() {
        for controller in [
            resolved_controller(
                HvacControllerConnectivity::Smart {
                    remote_dr_addressable: RemoteDrAddressability::Addressable,
                },
                HvacControllerWiring::Unspecified,
            ),
            ResolvedHvacController::new(HvacControllerMetadata::default(), 1.0),
        ] {
            let signal = active_dr_signal(DRLevel::High, None);
            let equipment =
                mock_with_controller(ControlCapabilities::DEMAND_RESPONSE, Some(controller));
            equipment
                .validate_signal(&signal)
                .expect("addressable and legacy units accept active DR");

            let mut equipment =
                mock_with_controller(ControlCapabilities::DEMAND_RESPONSE, Some(controller));
            equipment
                .apply_control(&signal)
                .expect("addressable and legacy units apply active DR");
            assert_eq!(equipment.applied_signals, vec![signal]);
        }
    }

    #[test]
    fn non_hvac_equipment_and_local_controls_are_unaffected_by_the_remote_dr_gate() {
        let signal = active_dr_signal(DRLevel::Critical, None);
        let mut non_hvac = mock_with_controller(ControlCapabilities::DEMAND_RESPONSE, None);
        non_hvac
            .validate_signal(&signal)
            .expect("non-HVAC DR equipment keeps its own handling");
        non_hvac
            .apply_control(&signal)
            .expect("non-HVAC DR equipment keeps its own handling");

        let not_addressable = resolved_controller(
            HvacControllerConnectivity::Conventional,
            HvacControllerWiring::Unspecified,
        );
        let local = ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(20.0),
            cooling_setpoint_c: Some(24.0),
            deadband_c: None,
        };
        let mut hvac = mock_with_controller(
            ControlCapabilities::DEMAND_RESPONSE | ControlCapabilities::THERMAL_SETPOINT,
            Some(not_addressable),
        );
        hvac.validate_signal(&local)
            .expect("a local control is not a DR curtailment");
        hvac.apply_control(&local)
            .expect("a local control applies to a not-addressable unit");
        assert_eq!(hvac.applied_signals, vec![local]);
    }

    #[test]
    fn static_capability_and_numeric_bounds_precede_the_remote_dr_gate() {
        let not_addressable = resolved_controller(
            HvacControllerConnectivity::Conventional,
            HvacControllerWiring::Unspecified,
        );
        let active = active_dr_signal(DRLevel::Moderate, None);
        let mut incapable =
            mock_with_controller(ControlCapabilities::THERMAL_SETPOINT, Some(not_addressable));
        let err = incapable
            .validate_signal(&active)
            .expect_err("the capability gate runs before addressability");
        assert!(
            err.to_string().contains("unsupported control signal"),
            "{err}"
        );
        let err = incapable
            .apply_control(&active)
            .expect_err("the capability gate runs before addressability");
        assert!(
            err.to_string().contains("unsupported control signal"),
            "{err}"
        );

        let malformed = active_dr_signal(DRLevel::Moderate, Some(-1.0));
        let mut capable =
            mock_with_controller(ControlCapabilities::DEMAND_RESPONSE, Some(not_addressable));
        let err = capable
            .validate_signal(&malformed)
            .expect_err("numeric bounds run before addressability");
        assert!(err.to_string().contains("duration_s"), "{err}");
        let err = capable
            .apply_control(&malformed)
            .expect_err("numeric bounds run before addressability");
        assert!(err.to_string().contains("duration_s"), "{err}");
    }

    #[test]
    fn prepared_control_signal_classifies_gate_outcomes_in_canonical_order() {
        let not_addressable = resolved_controller(
            HvacControllerConnectivity::Conventional,
            HvacControllerWiring::Unspecified,
        );
        let addressable = resolved_controller(
            HvacControllerConnectivity::Smart {
                remote_dr_addressable: RemoteDrAddressability::Addressable,
            },
            HvacControllerWiring::Unspecified,
        );
        let unspecified = ResolvedHvacController::new(HvacControllerMetadata::default(), 1.0);

        let incapable =
            mock_with_controller(ControlCapabilities::THERMAL_SETPOINT, Some(not_addressable));
        let capable_not_addr =
            mock_with_controller(ControlCapabilities::DEMAND_RESPONSE, Some(not_addressable));
        let capable_addr =
            mock_with_controller(ControlCapabilities::DEMAND_RESPONSE, Some(addressable));
        let capable_unspec =
            mock_with_controller(ControlCapabilities::DEMAND_RESPONSE, Some(unspecified));
        let non_hvac = mock_with_controller(ControlCapabilities::DEMAND_RESPONSE, None);

        // Capability precedes numeric bounds and addressability.
        let malformed = active_dr_signal(DRLevel::Moderate, Some(-5.0));
        let prepared_malformed = crate::PreparedControlSignal::new(&malformed);
        match prepared_malformed.evaluate(&incapable) {
            crate::ControlGateOutcome::Rejected(err) => {
                assert!(
                    err.to_string().contains("unsupported control signal"),
                    "{err}"
                );
            }
            other => panic!("expected capability rejection before numeric bounds, got {other:?}"),
        }
        // Numeric bounds precede addressability.
        match prepared_malformed.evaluate(&capable_not_addr) {
            crate::ControlGateOutcome::Rejected(err) => {
                assert!(err.to_string().contains("duration_s"), "{err}");
            }
            other => {
                panic!("expected numeric-bounds rejection before addressability, got {other:?}")
            }
        }

        // Valid active DR (both indefinite and finite) classifies only
        // not-addressable HVAC units as expected non-delivery.
        for active in [
            active_dr_signal(DRLevel::High, None),
            active_dr_signal(DRLevel::GridEmergency, Some(300.0)),
        ] {
            let prepared = crate::PreparedControlSignal::new(&active);
            assert!(matches!(
                prepared.evaluate(&capable_not_addr),
                crate::ControlGateOutcome::NotRemoteDrAddressable
            ));
            assert!(matches!(
                prepared.evaluate(&capable_addr),
                crate::ControlGateOutcome::Allowed
            ));
            assert!(matches!(
                prepared.evaluate(&capable_unspec),
                crate::ControlGateOutcome::Allowed
            ));
            assert!(matches!(
                prepared.evaluate(&non_hvac),
                crate::ControlGateOutcome::Allowed
            ));
            assert!(matches!(
                prepared.evaluate(&incapable),
                crate::ControlGateOutcome::Rejected(_)
            ));
        }

        // Releases (Normal and zero-duration) are allowed on not-addressable
        // DR-capable HVAC units.
        for release in [
            active_dr_signal(DRLevel::Normal, None),
            active_dr_signal(DRLevel::High, Some(0.0)),
        ] {
            let prepared = crate::PreparedControlSignal::new(&release);
            assert!(matches!(
                prepared.evaluate(&capable_not_addr),
                crate::ControlGateOutcome::Allowed
            ));
        }
    }

    #[test]
    fn is_active_demand_response_resolves_the_zero_duration_boundary() {
        assert!(!crate::is_active_demand_response(&active_dr_signal(
            DRLevel::Normal,
            None
        )));
        assert!(!crate::is_active_demand_response(&active_dr_signal(
            DRLevel::Moderate,
            Some(0.0)
        )));
        assert!(crate::is_active_demand_response(&active_dr_signal(
            DRLevel::Moderate,
            None
        )));
        assert!(crate::is_active_demand_response(&active_dr_signal(
            DRLevel::GridEmergency,
            Some(60.0)
        )));
        assert!(!crate::is_active_demand_response(
            &ControlSignal::ModeOverride {
                mode: OperatingMode::Off,
            }
        ));
    }

    #[test]
    fn delegate_equipment_forwards_validate_signal_and_the_controller_seam() {
        let inner_controller = resolved_controller(
            HvacControllerConnectivity::Conventional,
            HvacControllerWiring::LowVoltage,
        );
        let inner = mock_with_controller(
            ControlCapabilities::DEMAND_RESPONSE | ControlCapabilities::THERMAL_SETPOINT,
            Some(inner_controller),
        );
        let mut wrapper = WrappedMock { inner };
        assert_eq!(
            wrapper.hvac_controller(),
            Some(inner_controller),
            "the controller read-back reaches the wrapper"
        );
        let update = HvacControllerUpdate {
            smart_thermostat: Some(true),
            ..HvacControllerUpdate::default()
        };
        let prepared = wrapper
            .prepare_hvac_controller_update(update)
            .expect("the inner prepares the update");
        assert_eq!(
            prepared.connectivity(),
            HvacControllerConnectivity::Smart {
                remote_dr_addressable: RemoteDrAddressability::NotAddressable,
            }
        );
        assert!(
            wrapper
                .apply_hvac_controller(update)
                .expect("the inner applies the update"),
            "upgrading conventional to smart changes the controller"
        );
        assert_eq!(wrapper.inner.hvac_controller_updates, vec![update]);
        assert_eq!(wrapper.hvac_controller(), Some(prepared));
        assert_eq!(
            wrapper
                .hvac_controller()
                .expect("the wrapper still reports a controller")
                .wiring(),
            HvacControllerWiring::LowVoltage
        );

        let active = active_dr_signal(DRLevel::High, None);
        let err = wrapper
            .validate_signal(&active)
            .expect_err("the forwarded controller blocks active DR");
        assert!(
            matches!(err, hares_types::HaresError::Control(_)),
            "{err:?}"
        );
        let err = wrapper
            .apply_control(&active)
            .expect_err("the forwarded controller blocks active DR on apply");
        assert!(
            matches!(err, hares_types::HaresError::Control(_)),
            "{err:?}"
        );

        wrapper.inner.validate_signal_rejection = Some("inner state rejected");
        let local = ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(20.0),
            cooling_setpoint_c: Some(24.0),
            deadband_c: None,
        };
        let err = wrapper
            .validate_signal(&local)
            .expect_err("the inner state-dependent validation reaches the wrapper");
        assert!(err.to_string().contains("inner state rejected"), "{err}");
    }

    #[test]
    fn custom_hvac_defaults_to_inactive_load_to_setpoint() {
        let mut equipment = MockEquipment::new(ControlCapabilities::empty());
        equipment.descriptor.end_use = EndUse::HVAC_HEATING;

        assert_eq!(equipment.hvac_load_to_setpoint(60), Some(false));
    }

    #[test]
    fn custom_hvac_default_never_samples_live_ideal_targets() {
        for (ideal_target, ideal_band_targets) in [
            (Some((ZoneId(1), 20.0)), None),
            (None, Some((ZoneId(1), 20.0, 26.0))),
            (Some((ZoneId(1), 20.0)), Some((ZoneId(1), 20.0, 26.0))),
        ] {
            let mut equipment = MockEquipment::new(ControlCapabilities::IDEAL_CAPACITY);
            for end_use in [EndUse::HVAC_HEATING, EndUse::HVAC_COOLING] {
                equipment.descriptor.end_use = end_use.clone();
                equipment.ideal_target = ideal_target;
                equipment.ideal_band_targets = ideal_band_targets;

                assert_eq!(
                    equipment.hvac_load_to_setpoint(60),
                    Some(false),
                    "the default must not sample {end_use:?} ideal targets"
                );
            }
            equipment.descriptor.end_use = EndUse::OTHER;
            assert_eq!(equipment.hvac_load_to_setpoint(60), None);
        }
    }

    #[test]
    fn explicit_custom_hvac_override_reports_active_without_live_targets() {
        let mut mock = MockEquipment::new(ControlCapabilities::empty());
        mock.descriptor.end_use = EndUse::HVAC_HEATING;
        assert!(mock.ideal_target().is_none());
        assert!(mock.ideal_band_targets().is_none());
        let equipment = ExplicitLoadToSetpointMock { inner: mock };
        assert_eq!(
            equipment.hvac_load_to_setpoint(60),
            Some(true),
            "an explicit override reports its configured law even with no live targets"
        );

        let mut mock = MockEquipment::new(ControlCapabilities::empty());
        mock.descriptor.end_use = EndUse::HVAC_COOLING;
        let equipment = ExplicitLoadToSetpointMock { inner: mock };
        assert_eq!(equipment.hvac_load_to_setpoint(60), Some(true));

        let mut mock = MockEquipment::new(ControlCapabilities::empty());
        mock.descriptor.end_use = EndUse::OTHER;
        let equipment = ExplicitLoadToSetpointMock { inner: mock };
        assert_eq!(equipment.hvac_load_to_setpoint(60), None);
    }

    fn ideal_hvac_config_with_mode(mode: &str) -> EquipmentConfig {
        let mut cfg = EquipmentConfig::from_typed(
            "IH-detached".to_string(),
            "Ideal HVAC".to_string(),
            crate::IdealHvacConfig::default(),
        )
        .expect("typed IdealHvac config");
        cfg.test_extras_mut().insert("zone_id".into(), 1.0.into());
        cfg.test_extras_mut()
            .insert("heating_setpoint_c".into(), 20.0.into());
        cfg.test_extras_mut()
            .insert("cooling_setpoint_c".into(), 26.0.into());
        cfg.test_extras_mut()
            .insert("capacity_w".into(), 10_000.0.into());
        cfg.test_extras_mut()
            .insert("ideal_capacity_mode".into(), mode.into());
        cfg
    }

    #[test]
    fn detached_equipment_and_delegate_equipment_forward_ideal_band_targets() {
        let cfg = ideal_hvac_config_with_mode("on");
        let env = sample_env();
        let mut inner = crate::hvac::ideal_hvac::IdealHvac::new(cfg.clone());
        inner.init(&cfg, &env).expect("init IdealHvac");
        inner.update_control(&env);
        assert_eq!(inner.ideal_band_targets(), Some((ZoneId(1), 20.0, 26.0)));

        let detached = crate::DetachedEquipment::new(Box::new(inner), Box::new(()));
        assert_eq!(
            detached.ideal_target(),
            Some((ZoneId(1), 20.0)),
            "DetachedEquipment forwards ideal_target"
        );
        assert_eq!(
            detached.ideal_band_targets(),
            Some((ZoneId(1), 20.0, 26.0)),
            "DetachedEquipment must forward ideal_band_targets to the wrapped equipment"
        );

        let mut mock = MockEquipment::new(ControlCapabilities::THERMAL_SETPOINT);
        mock.ideal_band_targets = Some((ZoneId(2), 19.0, 25.0));
        let wrapper = WrappedMock { inner: mock };
        assert_eq!(
            wrapper.ideal_band_targets(),
            Some((ZoneId(2), 19.0, 25.0)),
            "delegate_equipment! must forward ideal_band_targets to the wrapped equipment"
        );
    }

    #[test]
    fn detached_equipment_and_delegate_equipment_forward_load_to_setpoint_law() {
        let env = sample_env();
        let forced_off_ideal = || {
            let cfg = ideal_hvac_config_with_mode("on");
            let mut inner = crate::hvac::ideal_hvac::IdealHvac::new(cfg.clone());
            inner.init(&cfg, &env).expect("init IdealHvac");
            inner
                .apply_control(&ControlSignal::ModeOverride {
                    mode: OperatingMode::Off,
                })
                .expect("force IdealHvac off");
            inner.update_control(&env);
            assert!(inner.ideal_target().is_none());
            assert!(inner.ideal_band_targets().is_none());
            assert_eq!(inner.hvac_load_to_setpoint(60), Some(true));
            inner
        };

        let detached = crate::DetachedEquipment::new(Box::new(forced_off_ideal()), Box::new(()));
        assert_eq!(
            detached.hvac_load_to_setpoint(60),
            Some(true),
            "DetachedEquipment must forward a configured load-to-setpoint law even when \
             the final step is idle with no live targets"
        );

        let wrapper = WrappedIdealHvac {
            inner: forced_off_ideal(),
        };
        assert_eq!(
            wrapper.hvac_load_to_setpoint(60),
            Some(true),
            "delegate_equipment! must forward a configured load-to-setpoint law even when \
             the final step is idle with no live targets"
        );

        let configured_off_ideal = || {
            let cfg = ideal_hvac_config_with_mode("off");
            let mut inner = crate::hvac::ideal_hvac::IdealHvac::new(cfg.clone());
            inner.init(&cfg, &env).expect("init IdealHvac");
            inner.update_control(&env);
            assert_eq!(inner.hvac_load_to_setpoint(60), Some(false));
            inner
        };

        let detached =
            crate::DetachedEquipment::new(Box::new(configured_off_ideal()), Box::new(()));
        assert_eq!(
            detached.hvac_load_to_setpoint(60),
            Some(false),
            "DetachedEquipment must forward a configured non-ideal law"
        );

        let wrapper = WrappedIdealHvac {
            inner: configured_off_ideal(),
        };
        assert_eq!(
            wrapper.hvac_load_to_setpoint(60),
            Some(false),
            "delegate_equipment! must forward a configured non-ideal law"
        );
    }

    // -----------------------------------------------------------------
    // Additive multi-zone trait seams
    // -----------------------------------------------------------------

    /// The default implementations of the additive multi-zone seams preserve
    /// single-zone behaviour: descriptor zone, core output, and one declared
    /// end use.
    #[test]
    fn additive_zone_seam_defaults_preserve_single_zone_behaviour() {
        let env = sample_env();
        let mut eq = MockEquipment::new(ControlCapabilities::POWER_SETPOINT);
        eq.descriptor.zone = Some(ZoneId(3));
        eq.descriptor.end_use = EndUse::HVAC_HEATING;
        eq.ideal_target = Some((ZoneId(3), 21.5));
        eq.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(hares_types::ElectricPower::Consumption(250.0)),
                thermal_output_w: Some(1234.0),
                ..Default::default()
            },
            ..Default::default()
        };

        assert!(!eq.has_multiple_ideal_targets());
        let mut targets = Vec::new();
        eq.ideal_targets(&mut targets);
        assert_eq!(
            targets,
            vec![IdealTarget {
                zone: ZoneId(3),
                target_c: 21.5,
                axis: ThermostatAxis::Heating,
            }]
        );

        eq.descriptor.end_use = EndUse::HVAC_COOLING;
        targets.clear();
        eq.ideal_targets(&mut targets);
        assert_eq!(
            targets,
            vec![IdealTarget {
                zone: ZoneId(3),
                target_c: 21.5,
                axis: ThermostatAxis::Cooling,
            }]
        );

        eq.ideal_target = None;
        targets.clear();
        eq.ideal_targets(&mut targets);
        assert!(targets.is_empty());
        eq.ideal_target = Some((ZoneId(3), 21.5));
        eq.descriptor.end_use = EndUse::HVAC_HEATING;

        eq.ideal_capacity_has_delivery = true;
        let present = [IdealZonePreview {
            zone: ZoneId(9),
            target_c: 21.5,
            solved_capacity_w: 500.0,
        }];
        assert!(eq.ideal_capacity_has_delivery_for_zone(&env, ZoneId(9), &present));
        assert!(
            !eq.ideal_capacity_has_delivery_for_zone(&env, ZoneId(3), &present),
            "a zone absent from the joint solve cannot deliver"
        );
        eq.ideal_capacity_has_delivery = false;
        assert!(!eq.ideal_capacity_has_delivery_for_zone(&env, ZoneId(9), &present));

        assert_eq!(eq.zone_bindings(), EquipmentZoneBindings::Single(ZoneId(3)));
        assert!(eq.serves_hvac_zone(ZoneId(3)));
        assert!(!eq.serves_hvac_zone(ZoneId(4)));
        assert_eq!(eq.per_zone_thermal_output_w(ZoneId(3)), Some(1234.0));
        assert_eq!(eq.per_zone_thermal_output_w(ZoneId(4)), None);
        assert_eq!(eq.per_zone_hvac_electric_w(ZoneId(3)), Some(250.0));
        assert_eq!(eq.per_zone_hvac_electric_w(ZoneId(4)), None);
        assert_eq!(eq.per_zone_unmet_sensible_w(ZoneId(3)), None);
        assert_eq!(eq.per_zone_setpoints_c(ZoneId(3)), None);
        assert!(!eq.is_dual_mode_hvac());
        assert_eq!(
            eq.declared_end_uses(),
            std::slice::from_ref(&EndUse::HVAC_HEATING)
        );
        assert_eq!(eq.electric_power_for_end_use(&EndUse::HVAC_HEATING), 250.0);
        assert_eq!(eq.electric_power_for_end_use(&EndUse::HVAC_COOLING), 0.0);

        eq.descriptor.zone = None;
        assert_eq!(eq.zone_bindings(), EquipmentZoneBindings::None);
        eq.descriptor.zone = Some(ZoneId(3));
        eq.descriptor.end_use = EndUse::OTHER;
        assert!(!eq.serves_hvac_zone(ZoneId(3)));
    }

    static MANY_ZONES: [ZoneId; 2] = [ZoneId(77), ZoneId(78)];
    static DECLARED_DUAL_END_USES: [EndUse; 2] = [EndUse::HVAC_HEATING, EndUse::HVAC_COOLING];

    struct NewSeamOverrideMock {
        inner: MockEquipment,
    }

    impl Equipment for NewSeamOverrideMock {
        fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
            self.inner.resolved_parameters()
        }

        fn descriptor(&self) -> &EquipmentDescriptor {
            self.inner.descriptor()
        }

        fn ports(&self) -> &[PortDeclaration] {
            self.inner.ports()
        }

        fn init(&mut self, config: &EquipmentConfig, env: &EnvironmentState) -> crate::Result<()> {
            self.inner.init(config, env)
        }

        fn update_control(&mut self, env: &EnvironmentState) -> OperatingMode {
            self.inner.update_control(env)
        }

        fn step(
            &mut self,
            env: &EnvironmentState,
            dt: Duration,
            ports: &mut PortSlots,
        ) -> Result<(), hares_types::HaresError> {
            self.inner.step(env, dt, ports)
        }

        fn telemetry(&self) -> &Telemetry {
            self.inner.telemetry()
        }

        fn core_output(&self) -> &CoreOutput {
            self.inner.core_output()
        }

        fn save_state(&self) -> crate::Result<Vec<u8>> {
            self.inner.save_state()
        }

        fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
            self.inner.load_state(state)
        }

        fn rename(&mut self, name: String) {
            self.inner.rename(name);
        }

        fn set_equipment_id(&mut self, id: EquipmentId) -> crate::Result<()> {
            self.inner.set_equipment_id(id)
        }

        fn apply_signal(&mut self, signal: &ControlSignal) -> crate::Result<()> {
            self.inner.apply_signal(signal)
        }

        fn has_multiple_ideal_targets(&self) -> bool {
            true
        }

        fn ideal_targets(&self, out: &mut Vec<IdealTarget>) {
            out.push(IdealTarget {
                zone: ZoneId(77),
                target_c: 17.5,
                axis: ThermostatAxis::Cooling,
            });
            out.push(IdealTarget {
                zone: ZoneId(78),
                target_c: 22.5,
                axis: ThermostatAxis::Heating,
            });
        }

        fn ideal_capacity_has_delivery_for_zone(
            &self,
            _env: &EnvironmentState,
            zone: ZoneId,
            solved: &[IdealZonePreview],
        ) -> bool {
            solved
                .iter()
                .find(|entry| entry.zone == zone)
                .is_some_and(|entry| zone == ZoneId(77) && entry.solved_capacity_w > 0.0)
        }

        fn zone_bindings(&self) -> EquipmentZoneBindings<'_> {
            EquipmentZoneBindings::Many(&MANY_ZONES)
        }

        fn serves_hvac_zone(&self, zone: ZoneId) -> bool {
            zone == ZoneId(77)
        }

        fn per_zone_thermal_output_w(&self, zone: ZoneId) -> Option<f64> {
            (zone == ZoneId(77)).then_some(777.0)
        }

        fn per_zone_hvac_electric_w(&self, zone: ZoneId) -> Option<f64> {
            (zone == ZoneId(77)).then_some(88.0)
        }

        fn per_zone_unmet_sensible_w(&self, zone: ZoneId) -> Option<(f64, f64)> {
            (zone == ZoneId(77)).then_some((1.5, 2.5))
        }

        fn per_zone_setpoints_c(&self, zone: ZoneId) -> Option<(f64, f64)> {
            (zone == ZoneId(77)).then_some((18.0, 26.0))
        }

        fn is_dual_mode_hvac(&self) -> bool {
            true
        }

        fn declared_end_uses(&self) -> &[EndUse] {
            &DECLARED_DUAL_END_USES
        }

        fn electric_power_for_end_use(&self, end_use: &EndUse) -> f64 {
            if *end_use == EndUse::HVAC_COOLING {
                42.0
            } else {
                0.0
            }
        }
    }

    struct WrappedNewSeams {
        inner: NewSeamOverrideMock,
    }

    delegate_equipment!(WrappedNewSeams, inner, NewSeamOverrideMock);

    fn assert_new_seams_reach_eq(eq: &dyn Equipment, env: &EnvironmentState) {
        assert!(eq.has_multiple_ideal_targets());
        let mut targets = Vec::new();
        eq.ideal_targets(&mut targets);
        assert_eq!(
            targets,
            vec![
                IdealTarget {
                    zone: ZoneId(77),
                    target_c: 17.5,
                    axis: ThermostatAxis::Cooling,
                },
                IdealTarget {
                    zone: ZoneId(78),
                    target_c: 22.5,
                    axis: ThermostatAxis::Heating,
                },
            ]
        );
        let solved = [
            IdealZonePreview {
                zone: ZoneId(77),
                target_c: 20.0,
                solved_capacity_w: 10.0,
            },
            IdealZonePreview {
                zone: ZoneId(78),
                target_c: 20.0,
                solved_capacity_w: 10.0,
            },
        ];
        assert!(eq.ideal_capacity_has_delivery_for_zone(env, ZoneId(77), &solved));
        assert!(!eq.ideal_capacity_has_delivery_for_zone(env, ZoneId(78), &solved));
        assert_eq!(eq.zone_bindings(), EquipmentZoneBindings::Many(&MANY_ZONES));
        assert!(eq.serves_hvac_zone(ZoneId(77)));
        assert!(!eq.serves_hvac_zone(ZoneId(78)));
        assert_eq!(eq.per_zone_thermal_output_w(ZoneId(77)), Some(777.0));
        assert_eq!(eq.per_zone_thermal_output_w(ZoneId(78)), None);
        assert_eq!(eq.per_zone_hvac_electric_w(ZoneId(77)), Some(88.0));
        assert_eq!(eq.per_zone_hvac_electric_w(ZoneId(78)), None);
        assert_eq!(eq.per_zone_unmet_sensible_w(ZoneId(77)), Some((1.5, 2.5)));
        assert_eq!(eq.per_zone_unmet_sensible_w(ZoneId(78)), None);
        assert_eq!(eq.per_zone_setpoints_c(ZoneId(77)), Some((18.0, 26.0)));
        assert_eq!(eq.per_zone_setpoints_c(ZoneId(78)), None);
        assert!(eq.is_dual_mode_hvac());
        assert_eq!(eq.declared_end_uses(), &DECLARED_DUAL_END_USES);
        assert_eq!(eq.electric_power_for_end_use(&EndUse::HVAC_HEATING), 0.0);
        assert_eq!(eq.electric_power_for_end_use(&EndUse::HVAC_COOLING), 42.0);
    }

    #[test]
    fn delegate_equipment_body_forwards_every_new_zone_seam() {
        let env = sample_env();
        let wrapper = WrappedNewSeams {
            inner: NewSeamOverrideMock {
                inner: MockEquipment::new(ControlCapabilities::empty()),
            },
        };
        assert_new_seams_reach_eq(&wrapper, &env);

        let detached = DetachedEquipment::new(
            Box::new(NewSeamOverrideMock {
                inner: MockEquipment::new(ControlCapabilities::empty()),
            }),
            Box::new(()),
        );
        assert_new_seams_reach_eq(&detached, &env);
        assert!(
            !detached.writes_only_declared_ports(),
            "delegate_equipment_body! must forward the declared-write opt-in (the mock defaults false)"
        );
        assert!(
            !wrapper.writes_only_declared_ports(),
            "delegate_equipment! must forward the declared-write opt-in (the mock defaults false)"
        );
    }

    #[test]
    fn delegate_equipment_forwards_the_declared_write_boundary_opt_in() {
        let cfg = ideal_hvac_config_with_mode("on");
        let env = sample_env();
        let mut inner = crate::hvac::ideal_hvac::IdealHvac::new(cfg.clone());
        inner.init(&cfg, &env).expect("init IdealHvac");
        assert!(
            inner.writes_only_declared_ports(),
            "the audited built-in IdealHvac opts into the declared-write boundary"
        );
        let wrapper = WrappedIdealHvac { inner };
        assert!(
            wrapper.writes_only_declared_ports(),
            "delegate_equipment! must forward the wrapped equipment's opt-in"
        );
        let detached = DetachedEquipment::new(Box::new(wrapper), Box::new(()));
        assert!(
            detached.writes_only_declared_ports(),
            "DetachedEquipment must forward the wrapped equipment's opt-in"
        );
    }

    #[test]
    fn built_in_legacy_equipment_rejects_zone_scoped_signals() {
        let zone = ZoneId(1);
        let signals = [
            ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
                zone,
                capacity_w: 1200.0,
                degraded: false,
            }),
            ControlSignal::ZoneThermalSetpoint {
                zone,
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: None,
                deadband_c: None,
            },
            ControlSignal::ZoneThermalSetpointDelta {
                zone,
                heating_delta_c: Some(1.0),
                cooling_delta_c: None,
            },
            ControlSignal::ZoneModeOverride {
                zone,
                mode: Some(OperatingMode::Heating),
            },
        ];
        let registry = EquipmentRegistry::new();
        let classes = registry.known_names();
        for class in &classes {
            let raw_cfg = EquipmentConfig::with_payload(
                class.to_string(),
                class.to_string(),
                ConfigPayload::default(),
            );
            let mut eq = registry
                .create(class, raw_cfg)
                .expect("every registered class constructs");
            let caps = eq.descriptor().control_capabilities;
            if *class == "Multi Head Mini Split" {
                assert!(
                    caps.contains(ControlCapabilities::ZONE_SCOPED_CONTROL),
                    "the composite consumer declares ZONE_SCOPED_CONTROL"
                );
                continue;
            }
            assert!(
                !caps.contains(ControlCapabilities::ZONE_SCOPED_CONTROL),
                "legacy class '{class}' must not declare ZONE_SCOPED_CONTROL"
            );
            for signal in &signals {
                assert!(
                    eq.apply_control(signal).is_err(),
                    "legacy class '{class}' must reject {signal:?}"
                );
            }
        }
        assert!(
            !classes.is_empty(),
            "the registry must expose built-in classes"
        );
    }
}
