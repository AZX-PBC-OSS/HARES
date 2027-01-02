//! Electric vehicle charging equipment model.

use std::borrow::Cow;
use std::time::Duration;

use chrono::{DateTime, FixedOffset, Timelike};
use hares_physics::zip::{PowerFactorCache, ResolvedZip, ZipLoad};
use hares_types::telemetry_keys as tk;
use hares_types::{
    BatteryChemistry, BusAvailability, ChargingLevel, ChargingPriority, ChargingStrategy,
    ControlCapabilities, ControlSignal, CoreCapabilities, CoreFlows, CoreOutput, CorePerformance,
    CoreState, DRLevel, ElectricPower, EndUse, EnvironmentState, EquipmentDescriptor, EquipmentId,
    EvConnectionState, EvDriverMode, ExecutionStage, FuelType, HaresError, InverterPriority,
    OperatingMode, PlugInPolicy, PortContribution, PortDeclaration, PortSlots, Soc, Telemetry,
    TelemetrySlotCache, Warning, demand_response_command,
};

use crate::battery::ocv::{OcvTable, UNegTable};
use crate::config::constructor_equipment_id;
use crate::der1547::{
    Der1547Controller, Der1547Outcome, Der1547Technology, DerRating, DerUpdate, ResolvedDer1547,
};
use crate::der1547_voltage::{
    PowerWindow, Q_SOURCE_POWER_SETPOINT, Q_SOURCE_REACTIVE_SETPOINT, ReactiveControlMode,
    compose_power_reference_w, reactive_q_source_code,
};
use crate::inverter_limit::{
    enforce_apparent_power_circle, pre_commit_active_ceiling_w, reactive_headroom_var,
};
use crate::{
    ComponentRollback, Equipment, EquipmentConfig, EquipmentRegistry, EquipmentRollback,
    EquipmentSiteExportAllowances, load_versioned, try_save_versioned,
};

pub mod catalog;
mod charging_curve;
mod checkpoint;
mod config;
mod continuity;
mod telemetry;

pub use charging_curve::{ChargingCurveLut, parse_pybamm_lut_csv};
pub(crate) use checkpoint::EvRollbackExtra;
pub use config::{
    EV_AC_MAX_CHARGING_POWER_W, EV_L1_DEFAULT_CHARGING_POWER_W, EvConfig, parse_charging_level,
};
pub use continuity::EvContinuityState;

use checkpoint::EvCheckpoint;
use config::*;
use telemetry::{default_telemetry, telemetry_fields};

fn telemetry_code(level: ChargingLevel) -> f64 {
    match level {
        ChargingLevel::L1 => 1.0,
        ChargingLevel::L2 => 2.0,
    }
}

fn dr_level_code(level: DRLevel) -> f64 {
    match level {
        DRLevel::Normal => 0.0,
        DRLevel::Moderate => 1.0,
        DRLevel::High => 2.0,
        DRLevel::Critical => 3.0,
        DRLevel::GridEmergency => 4.0,
    }
}

/// Minimum CC-CV power multiplier at SOC = 1.0.
/// When no LUT is present and SOC is at or above the transition point,
/// effective charging power is scaled linearly from 1.0 at the transition
/// SOC down to this value at 100% SOC.
const CC_CV_MIN_MULTIPLIER: f64 = 0.3;

pub struct Ev {
    descriptor: EquipmentDescriptor,
    ports: Vec<PortDeclaration>,
    telemetry: Telemetry,
    core_output: CoreOutput,

    /// Current usable pack capacity (J), degraded from rated by state of
    /// health. Updated at each day boundary in `update_degradation` as
    /// `battery_capacity_j_rated * SOH`. This is the divisor used for all
    /// SOC arithmetic (driving, charging, V2L/V2G discharge) so the runtime
    /// SOC, range, and charging duration reflect the aged pack — mirroring
    /// the Battery model's `capacity_j_nominal` (battery/mod.rs).
    battery_capacity_j: f64,
    /// Rated (beginning-of-life) pack capacity (J), held constant from
    /// initialization. Not stored in the checkpoint: `init` sets it from
    /// config, and `load_state` recomputes `battery_capacity_j` from it and
    /// the restored SOH.
    battery_capacity_j_rated: f64,
    charging_level: ChargingLevel,
    rated_power_w: f64,
    charging_efficiency: f64,
    l1_current_a: Option<f64>,
    l1_voltage_v: Option<f64>,
    soc_max: f64,
    charging_curve_lut: Option<crate::ndinterp::RegularGridInterpolator>,
    min_charge_temp_c: f64,
    full_power_temp_c: f64,
    heater_power_w: f64,
    heater_threshold_c: f64,
    thermal_mass_j_per_k: f64,
    ua_w_per_k: f64,
    // Pack electrical topology — the I²R heating and terminal-voltage
    // solve share the stationary Battery's `pack_electrical` home.
    n_series: u32,
    n_parallel: u32,
    cell_resistance_ohm: f64,
    v2l_enabled: bool,
    v2l_soc_reserve: f64,
    v2l_max_discharge_w: f64,
    v2g_enabled: bool,
    v2g_soc_reserve: f64,
    v2g_max_discharge_w: f64,
    /// The site coordinator's ephemeral AC export budget for this step (W,
    /// positive; `+inf` when uncapped). Composed with the leg ratings by
    /// `min` without mutating them. Ephemeral runtime scratch, never
    /// checkpointed.
    site_export_allowance_w: f64,
    /// The site coordinator's ZIP-adjusted local net for this step (W), or
    /// `None` to read the live port net. See
    /// [`EquipmentSiteExportAllowances::local_net_w`]. Ephemeral runtime
    /// scratch, never checkpointed.
    local_net_w: Option<f64>,
    discharge_respects_deadline: bool,
    /// The export inverter's grid-code controller, `Some` when the config
    /// carries a `der_1547` block. Its state rides the checkpoint. The
    /// layer's trip tables govern the grid-connected export function only;
    /// a storage profile's frequency response also governs home charging.
    der1547: Option<Der1547Controller>,
    /// The layer's outcome for the step in flight, `Some` on the steps
    /// the layer stepped: the step's outcome is authoritative for the
    /// channels it sets (a fail-safe trip latches like the standard
    /// trips, and the firing step's window is spent in the run state),
    /// so the publication reads it there and the run state on the steps
    /// the layer does not step.
    der1547_step_outcome: Option<Der1547Outcome>,
    /// The internal voltage-response channels published on the last step.
    der1547_vv_q_pu: f64,
    der1547_vw_limit_pu: f64,
    q_source: f64,
    /// The active-power base the grid-code response ramps against.
    der_active_rating_w: f64,
    /// The nominal frequency of the service the dwelling is connected to.
    service_nominal_freq_hz: f64,
    /// The typed configuration retained so a later continuity capture can
    /// prove that published output belongs to the same EVSE and pack hardware.
    hardware_config: Option<EvConfig>,
    /// The live inverter priority a runtime `InverterPriorityMode` pinned,
    /// if any. `None` keeps the priority the live `der_1547` profile
    /// resolves.
    inverter_priority_override: Option<InverterPriority>,
    /// Which reactive authority drives the inverter: an external setpoint
    /// outranks an explicit power factor, which outranks the autonomous
    /// response.
    reactive_mode: ReactiveControlMode,
    /// Whether the inverter was reactive-online on its last step (or since a
    /// home plug-in), so a zero published source distinguishes a genuine
    /// offline state from an online unity-power-factor step.
    reactive_online: bool,
    /// Grid excursions seen while the layer is unconfigured (the counted
    /// event behind the run's first warning). Always 0 when configured.
    der1547_unconfigured_excursions: u32,
    der1547_unconfigured_warned: bool,
    der1547_unconfigured_in_excursion: bool,
    /// The pack's live AC discharge ceiling [W] published for the driver
    /// actor's dispatch votes: the tighter of each enabled leg's rating
    /// and that leg's energy above its effective discharge floor over the
    /// step. Recomputed each step; the constructor and init publish the
    /// rated value (zero when neither leg is enabled).
    discharge_ceiling_w: f64,
    /// Reversible temperature-capacity derate (the NREL SSC d0 Arrhenius —
    /// the same model the stationary Battery applies): a cold pack holds
    /// less charge. Applied in `refresh_usable_capacity` on top of the
    /// temperature-independent degradation SOH, exactly once.
    capacity_derate_model: crate::battery::CapacityDerateModel,

    soc: f64,
    battery_temp_c: f64,
    heater_active: bool,
    /// Post-cap actual heater draw [W] on the last step — the pack-side DC
    /// draw actually delivered, used identically by the thermal equation,
    /// the pack netting, and the `HEATER_POWER_W` telemetry (the Battery's
    /// computed-value pattern). `heater_active` is true exactly when this
    /// is > 0, so "active but drawing nothing" is unrepresentable.
    heater_draw_w: f64,
    /// I²R ohmic heating [W] in the cell resistance on the last step —
    /// the only pack heating the electrical model produces (charger
    /// conversion losses dissipate in the charger, not the cells).
    ohmic_loss_w: f64,
    /// Pack-side net charge rate [kW] on the last step (positive = cells
    /// gaining energy through their terminals). Operating mode keys on
    /// this, never on the port total: a preconditioning pack (charge leg
    /// zero, heater drawing, charger import raised to the heater's
    /// AC-equivalent) nets exactly zero and reports `Heating`, not
    /// `Charging`.
    pack_net_charge_w: f64,
    /// Drive energy [kWh] dispatched since the last step, awaiting its
    /// thermal application: the SOC debit happens at signal time; the I²R
    /// heat at the trip's equivalent discharge current is applied over the
    /// next step (which knows the timestep), then the pending clears.
    pending_drive_j: f64,
    /// Operating mode computed on the last step (or restored from a
    /// checkpoint). `update_control` reports it — mode is a step outcome,
    /// not something re-derivable from port power mid-control-phase.
    last_mode: OperatingMode,
    connection_state: EvConnectionState,
    away_charger_power_w: f64,
    away_charge_actual_w: f64,
    active_power_w: f64,
    /// Cumulative drive energy [kWh] dispatched by the driver actor but not
    /// deliverable by the pack (a trip longer than the vehicle's remaining
    /// range). Published as `DRIVE_SHORTFALL_KWH` so a drive shortfall is
    /// observable output state, never silently dropped mobility.
    drive_shortfall_j: f64,

    ready_soc: f64,
    ready_by_hour: Option<f64>,
    ready_by_soc: Option<f64>,

    chemistry: BatteryChemistry,
    /// The pack's fuel economy in J/m (SI).
    fuel_economy_j_per_m: f64,
    custom_ocv: bool,
    custom_u_neg: bool,

    // Degradation tracking (Smith 2017, shared with Battery)
    degradation: crate::battery::degradation::DegradationState,
    rainflow: crate::battery::degradation::RainflowCounter,
    ocv_table: OcvTable,
    u_neg_table: UNegTable,
    last_daily_update_day: i32,

    v2l_active: bool,
    v2l_power_w: f64,

    charging_strategy: ChargingStrategy,
    plug_in_policy: PlugInPolicy,
    /// Whether the dwelling auto-registers the built-in `EvDriver:<name>` actor
    /// for this EV. Configuration-derived, not checkpointed: a restored EV
    /// takes its mode from the config `init` reads.
    driver_mode: EvDriverMode,

    power_limit_w: Option<f64>,
    /// External active power setpoint [kW]. Positive = charging command,
    /// negative = V2G/V2L discharge command. When set, the interaction
    /// with Ready‑By deadline enforcement depends on `charging_priority`:
    /// `DeadlineGuarantee` treats this as a soft floor and raises power
    /// above it when the deadline is urgent; `ExternalAuthority` bypasses
    /// deadline enforcement entirely.
    power_setpoint_w: Option<f64>,
    /// How the EV resolves conflicts between an external PowerSetpoint and
    /// the internal Ready‑By departure deadline. See [`ChargingPriority`].
    charging_priority: ChargingPriority,
    /// min_soc carried by the last PowerSetpoint signal. Used to enforce
    /// a SOC floor during discharge (OCHRE EV.py:298).
    power_setpoint_min_soc: Option<f64>,
    /// max_soc carried by the last PowerSetpoint signal. Used as a charge
    /// ceiling — when charging, the EV will not exceed this SOC even if
    /// the power setpoint would otherwise allow it. Symmetric with
    /// power_setpoint_min_soc which acts as a discharge floor.
    power_setpoint_max_soc: Option<f64>,
    /// Warn-once flag: the Ready-By + over-rated PowerSetpoint divergence
    /// warning fired for this EV this run. Reset by `init`, so a re-initialized
    /// EV warns once per run again.
    ready_by_power_warned: bool,
    /// Warnings raised since the last drain.
    warnings: Vec<Warning>,
    /// Demand response severity level (e.g. shed load, curtailment).
    dr_level: DRLevel,
    dr_duration_remaining_s: Option<f64>,
    soc_target: Option<f64>,
    soc_target_min: Option<f64>,
    soc_target_max: Option<f64>,

    cc_cv_transition_soc: f64,
    cc_cv_derating: f64,

    // Reactive power / smart-inverter control (V2G/V2L inverter-coupled DER,
    // IEEE 1547-2018 / SAE J3072 require reactive capability).
    /// Reactive-power override [kVAR]. `None` = no override (baseline
    /// power-factor path); `Some(0.0)` is a commanded zero and forces Q = 0.
    q_setpoint_var: Option<f64>,
    q_setpoint_source: u8,
    power_factor: f64,
    /// The config's displacement power factor: the Automatic mode baseline a
    /// `ReactiveModeRelease` restores. `power_factor` carries the live value
    /// a `PowerFactorSetpoint` commanded.
    baseline_power_factor: f64,
    /// Memo of `power_factor`'s tangent, refreshed when the factor is set.
    power_factor_cache: PowerFactorCache,
    charger_capacity_va: f64,
    /// Reactive power emitted on the last step [kVAR] — same signed value on
    /// port, CoreOutput, and telemetry. Positive = absorbing, negative =
    /// supplying.
    reactive_power_var: f64,

    /// Guards against post-registration LUT mutation via the `Equipment` trait
    /// setters. Set to `true` by `Dwelling::add_equipment` → `mark_initialized()`.
    initialized: bool,
    telemetry_caches: EvTelemetryCaches,
}

/// Slot caches for the EV's per-step telemetry writes, so a steady-state step
/// resolves each dense slot without hashing its key. A schema change (re-init
/// or restore) refreshes a cache in place.
#[derive(Debug, Default)]
struct EvTelemetryCaches {
    soc: TelemetrySlotCache,
    active_power_kw: TelemetrySlotCache,
    away_charge_power_kw: TelemetrySlotCache,
    battery_temp_c: TelemetrySlotCache,
    capacity_fade_pct: TelemetrySlotCache,
    capacity_kwh: TelemetrySlotCache,
    capacity_kwh_rated: TelemetrySlotCache,
    cc_cv_derate: TelemetrySlotCache,
    charge_derate: TelemetrySlotCache,
    charging_level: TelemetrySlotCache,
    connection_state: TelemetrySlotCache,
    der1547_tripped: TelemetrySlotCache,
    der1547_trip_reason: TelemetrySlotCache,
    der1547_ride_through_s: TelemetrySlotCache,
    der1547_enter_service_s: TelemetrySlotCache,
    der1547_fw_adj_pu: TelemetrySlotCache,
    der1547_unconfigured_excursions: TelemetrySlotCache,
    der1547_vv_q_pu: TelemetrySlotCache,
    der1547_vw_limit_pu: TelemetrySlotCache,
    q_source: TelemetrySlotCache,
    discharge_ceiling_w: TelemetrySlotCache,
    dr_level: TelemetrySlotCache,
    dr_power_fraction: TelemetrySlotCache,
    drive_shortfall_kwh: TelemetrySlotCache,
    fuel_economy_kwh_per_mi: TelemetrySlotCache,
    heater_power_w: TelemetrySlotCache,
    ohmic_loss_w: TelemetrySlotCache,
    reactive_power_kvar: TelemetrySlotCache,
    v2l_active: TelemetrySlotCache,
    v2l_power_kw: TelemetrySlotCache,
}

/// The discharge leg a negative `PowerSetpoint` resolves to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DischargeLeg {
    /// Vehicle-to-grid (export to the home bus/grid).
    V2G,
    /// Vehicle-to-load (backup of dedicated loads).
    V2L,
}

/// The active-power base of the enabled export function. A disabled leg's
/// configured rating is not inverter capability and cannot dilute the
/// enabled leg's per-unit grid-code response.
fn enabled_export_rating_w(
    v2g_enabled: bool,
    v2g_max_discharge_w: f64,
    v2l_enabled: bool,
    v2l_max_discharge_w: f64,
) -> f64 {
    let v2g_rating_w = if v2g_enabled {
        v2g_max_discharge_w
    } else {
        0.0
    };
    let v2l_rating_w = if v2l_enabled {
        v2l_max_discharge_w
    } else {
        0.0
    };
    v2g_rating_w.max(v2l_rating_w)
}

/// The reactive-control state resolved before the active-power commit and
/// shared with the final reactive calculation, so the VA circle limits
/// active power once before the pack energy commits and the final reactive
/// headroom follows the delivered active power.
#[derive(Clone, Copy, Debug, Default)]
struct ReactiveStep {
    /// Whether the inverter may exchange autonomous/commanded reactive power
    /// with the utility-connected bus.
    online: bool,
    /// The autonomous Volt-VAR request in bus var when the live profile
    /// configures a curve and the inverter is online.
    volt_var_request_var: Option<f64>,
    /// The reactive component resolved by the pre-commit VA circle when it
    /// must survive a later active-delivery clamp.
    held_q_var: Option<f64>,
}

/// Resolved power for one charging-physics step, as seen by the port,
/// the pack, and the thermal model. Three named quantities, kept
/// distinct because they diverge exactly when the heater runs:
///
/// - the **charge leg** (AC, charging conversion only) — what the SOC
///   credit and the mode classifier key on;
/// - the **heater draw** (pack-side DC) — fed by the charger's raised
///   import while connected (netting the pack to zero when the charge
///   leg is zero), or by the pack itself during V2L/V2G discharge;
/// - the **export** (AC, negative) — the port power while discharging.
#[derive(Clone, Copy, Debug, Default)]
struct ChargeStepPower {
    /// Charge-leg AC power [kW] — the charging conversion only, never
    /// the heater's AC-equivalent.
    charge_leg_ac_w: f64,
    /// Actual post-cap heater draw [W], pack-side DC.
    heater_draw_w: f64,
    /// Exported AC power [kW] (negative); zero unless discharging.
    export_ac_w: f64,
    /// Active power on the inverter leg before grid-support (Frequency-Watt /
    /// Volt-Watt) shaping, in IEEE injection-positive W.
    pre_grid_support_injection_w: f64,
    /// True while resolving a V2L/V2G discharge.
    is_discharge: bool,
}

impl Ev {
    /// Sets the displacement power factor and refreshes its tangent memo, so
    /// the baseline reactive path reads the cached tangent.
    fn set_power_factor(&mut self, power_factor: f64) {
        self.power_factor = power_factor;
        self.power_factor_cache = PowerFactorCache::new(power_factor);
    }

    /// The inverter ratings the grid-code response scales by: the active
    /// rating its frequency- and Volt-Watt responses ramp against, and the
    /// apparent rating its Volt-VAR request converts to bus var and its VA
    /// circle limits.
    fn der_rating(&self, charger_capacity_va: f64) -> DerRating {
        DerRating {
            p_max_w: self.der_active_rating_w,
            s_rated_va: charger_capacity_va,
        }
    }

    /// The active-power ceiling a negative Volt-Watt `p2_pu` scales its
    /// charging request against.
    fn der_charge_rating_w(&self) -> f64 {
        self.home_evse_rating_w()
    }

    /// The inverter priority the VA circle runs: the runtime
    /// `InverterPriorityMode` pin when one is set, else the live profile's own
    /// resolution (`Var` with a Volt-VAR curve, `Watt` otherwise), else
    /// `Watt` for an inverter with no grid-code layer.
    fn resolved_inverter_priority(&self) -> InverterPriority {
        self.inverter_priority_override
            .or_else(|| self.der1547.as_ref().map(|c| c.tables().inverter_priority))
            .unwrap_or(InverterPriority::Watt)
    }

    /// True when the live profile configures a Volt-VAR curve.
    fn volt_var_configured(&self) -> bool {
        self.der1547
            .as_ref()
            .is_some_and(|c| c.tables().volt_var.is_some())
    }

    /// True when the live profile configures an autonomous voltage response:
    /// the condition under which the inverter delivers its reactive power
    /// through the continuous VA circle rather than the legacy clamp.
    fn voltage_response_configured(&self) -> bool {
        self.der1547.as_ref().is_some_and(|c| {
            let tables = c.tables();
            tables.volt_var.is_some() || tables.volt_watt.is_some()
        })
    }

    /// True when the continuous pre-commit VA circle governs the inverter.
    /// A default profile with no voltage response keeps the legacy arithmetic
    /// bit for bit; an explicit priority pin or profile priority also selects
    /// the circle.
    fn va_circle_active(&self) -> bool {
        self.voltage_response_configured()
            || self.inverter_priority_override.is_some()
            || self
                .der1547
                .as_ref()
                .is_some_and(|c| c.settings().priority.is_some())
    }

    /// The `q_source` code the live reactive authority publishes while the
    /// inverter is reactive-online.
    fn live_reactive_q_source(&self) -> f64 {
        reactive_q_source_code(
            self.reactive_mode,
            self.q_setpoint_source,
            self.power_factor,
            self.volt_var_configured(),
        )
    }

    /// Refreshes the persisted reactive source after an authority change.
    /// An offline inverter published zero and stays zero; a reactive-online
    /// inverter follows the new authority even when the old source was an
    /// online unity-power-factor zero, keeping an immediate checkpoint
    /// consistent with the restored controller. Step telemetry itself
    /// updates on the next step.
    fn refresh_reactive_source(&mut self) {
        if !self.reactive_online {
            return;
        }
        self.q_source = self.live_reactive_q_source();
    }

    /// True when reactive output follows the displacement power factor rather
    /// than a fixed reactive request.
    fn uses_power_factor_baseline(&self) -> bool {
        match self.reactive_mode {
            ReactiveControlMode::ExternalQ => false,
            ReactiveControlMode::PowerFactor => true,
            ReactiveControlMode::Automatic => !self.volt_var_configured(),
        }
    }

    /// Hands reactive control to an external command: an absolute reactive
    /// setpoint outranks the explicit power factor and the autonomous
    /// response until a release returns the inverter to Automatic.
    fn command_external_q(&mut self, q_var: f64, source: u8) {
        self.reactive_mode = ReactiveControlMode::ExternalQ;
        self.q_setpoint_var = Some(q_var);
        self.q_setpoint_source = source;
        self.refresh_reactive_source();
    }

    /// Returns reactive control to the autonomous response with a bumpless
    /// transfer: the Volt-VAR filter already tracks the reactive power the
    /// inverter delivered, so the next request ramps from it through the
    /// profile's open-loop response time. Without a Volt-VAR curve the
    /// automatic authority is the config's displacement power factor restored
    /// here.
    fn release_reactive_mode(&mut self) {
        self.reactive_mode = ReactiveControlMode::Automatic;
        self.q_setpoint_var = None;
        self.q_setpoint_source = 0;
        self.set_power_factor(self.baseline_power_factor);
        self.refresh_reactive_source();
    }

    /// The reactive power the current authority requests before the VA circle
    /// headroom applies, in bus var, from the desired active injection.
    fn reactive_request_var(
        &self,
        p_injection_w: f64,
        volt_var_request_var: Option<f64>,
    ) -> crate::Result<f64> {
        let ac_throughput_w = -p_injection_w;
        let power_factor_var = if self.power_factor < 1.0 {
            ac_throughput_w * self.power_factor_cache.tan_phi(self.power_factor)
        } else {
            0.0
        };
        Ok(match self.reactive_mode {
            ReactiveControlMode::ExternalQ => self.q_setpoint_var.ok_or_else(|| {
                HaresError::Equipment(format!(
                    "EV '{}': the external reactive mode has no commanded setpoint",
                    self.descriptor.name
                ))
            })?,
            ReactiveControlMode::PowerFactor => power_factor_var,
            ReactiveControlMode::Automatic => match volt_var_request_var {
                Some(q_var) => q_var,
                None => power_factor_var,
            },
        })
    }

    #[must_use]
    pub fn new(config: EquipmentConfig) -> Self {
        let descriptor = EquipmentDescriptor {
            id: EquipmentId(constructor_equipment_id(&config)),
            name: config.name.clone(),
            end_use: EndUse::EV,
            equipment_type: Cow::Borrowed("EV"),
            zone: None,
            fuel: FuelType::Electric,
            stage: ExecutionStage::Electrical,
            control_capabilities: ControlCapabilities::POWER_SETPOINT
                | ControlCapabilities::SOC_TARGET
                | ControlCapabilities::POWER_LIMIT
                | ControlCapabilities::EV_PLUG_IN
                | ControlCapabilities::EV_DRIVE
                | ControlCapabilities::EV_AWAY_CHARGE
                | ControlCapabilities::EV_SET_READY_BY
                | ControlCapabilities::DEMAND_RESPONSE
                | ControlCapabilities::REACTIVE_SETPOINT
                | ControlCapabilities::POWER_FACTOR_SETPOINT
                | ControlCapabilities::INVERTER_PRIORITY_MODE,
            core_capabilities: CoreCapabilities::ELECTRIC
                | CoreCapabilities::REACTIVE
                | CoreCapabilities::HAS_SOC
                | CoreCapabilities::HAS_MODE,
            telemetry_fields: telemetry_fields(),
            zone_type: None,
        };

        // Raw-config parsing on this path is gone: an EV is built from a
        // typed `EvConfig` only, and a raw payload stays the
        // construction error `init` refuses it with. The placeholder the
        // constructor builds holds the typed defaults until `init_typed`
        // applies the config.
        let charging_level = ChargingLevel::L2;
        let battery_capacity_j = DEFAULT_CAPACITY_J;
        let rated_power_w = DEFAULT_MAX_CHARGING_POWER_W;
        let soc_max = DEFAULT_SOC_MAX;

        let initial_connection_state = EvConnectionState::HomePluggedIn;
        let chemistry = BatteryChemistry::Nmc;
        let fuel_economy_j_per_m = DEFAULT_FUEL_ECONOMY_J_PER_M;
        let charging_strategy = ChargingStrategy::Immediate { target_soc: 1.0 };
        let plug_in_policy = PlugInPolicy::Always;
        let driver_mode = EvDriverMode::Auto;
        let charging_priority = ChargingPriority::default();

        let ev = Self {
            descriptor,
            ports: vec![PortDeclaration::electrical()],
            telemetry: default_telemetry(charging_level),
            core_output: CoreOutput::default(),
            battery_capacity_j: DEFAULT_CAPACITY_J,
            battery_capacity_j_rated: DEFAULT_CAPACITY_J,
            charging_level,
            rated_power_w,
            charging_efficiency: DEFAULT_EFFICIENCY,
            l1_current_a: None,
            l1_voltage_v: None,
            soc_max,
            charging_curve_lut: None,
            min_charge_temp_c: DEFAULT_MIN_CHARGE_TEMP_C,
            full_power_temp_c: DEFAULT_FULL_POWER_TEMP_C,
            heater_power_w: DEFAULT_HEATER_POWER_W,
            heater_threshold_c: DEFAULT_HEATER_THRESHOLD_C,
            thermal_mass_j_per_k: default_thermal_mass_j_per_k(battery_capacity_j),
            ua_w_per_k: default_ua_w_per_k(battery_capacity_j),
            n_series: DEFAULT_N_SERIES,
            n_parallel: default_n_parallel(battery_capacity_j),
            cell_resistance_ohm: DEFAULT_CELL_RESISTANCE_OHM,
            v2l_enabled: false,
            v2l_soc_reserve: DEFAULT_V2L_SOC_RESERVE,
            v2l_max_discharge_w: DEFAULT_V2L_MAX_DISCHARGE_W,
            v2g_enabled: false,
            v2g_soc_reserve: DEFAULT_V2G_SOC_RESERVE,
            v2g_max_discharge_w: DEFAULT_V2G_MAX_DISCHARGE_W,
            site_export_allowance_w: f64::INFINITY,
            local_net_w: None,
            discharge_respects_deadline: true,
            der1547: None,
            der1547_step_outcome: None,
            der1547_vv_q_pu: 0.0,
            der1547_vw_limit_pu: 0.0,
            q_source: 0.0,
            der_active_rating_w: DEFAULT_V2G_MAX_DISCHARGE_W.max(DEFAULT_V2L_MAX_DISCHARGE_W),
            service_nominal_freq_hz: 60.0,
            hardware_config: None,
            inverter_priority_override: None,
            reactive_mode: ReactiveControlMode::Automatic,
            reactive_online: false,
            der1547_unconfigured_excursions: 0,
            der1547_unconfigured_warned: false,
            der1547_unconfigured_in_excursion: false,
            discharge_ceiling_w: 0.0,
            capacity_derate_model: crate::battery::CapacityDerateModel::default(),
            soc: DEFAULT_SOC.clamp(0.0, 1.0),
            battery_temp_c: DEFAULT_BATTERY_TEMP_C,
            heater_active: false,
            heater_draw_w: 0.0,
            ohmic_loss_w: 0.0,
            pack_net_charge_w: 0.0,
            pending_drive_j: 0.0,
            last_mode: OperatingMode::Off,
            connection_state: initial_connection_state,
            away_charger_power_w: 0.0,
            away_charge_actual_w: 0.0,
            active_power_w: 0.0,
            drive_shortfall_j: 0.0,
            ready_soc: soc_max,
            ready_by_hour: None,
            ready_by_soc: None,
            chemistry,
            fuel_economy_j_per_m,
            custom_ocv: false,
            custom_u_neg: false,
            v2l_active: false,
            v2l_power_w: 0.0,
            charging_strategy,
            plug_in_policy,
            driver_mode,
            power_limit_w: None,
            power_setpoint_w: None,
            charging_priority,
            power_setpoint_min_soc: None,
            power_setpoint_max_soc: None,
            ready_by_power_warned: false,
            warnings: Vec::new(),
            dr_level: DRLevel::Normal,
            dr_duration_remaining_s: None,
            soc_target: None,
            soc_target_min: None,
            soc_target_max: None,
            cc_cv_transition_soc: DEFAULT_CC_CV_TRANSITION_SOC,
            cc_cv_derating: 1.0,
            q_setpoint_var: None,
            q_setpoint_source: 0,
            power_factor: 1.0,
            baseline_power_factor: 1.0,
            power_factor_cache: PowerFactorCache::new(1.0),
            charger_capacity_va: rated_power_w
                .max(DEFAULT_V2G_MAX_DISCHARGE_W)
                .max(DEFAULT_V2L_MAX_DISCHARGE_W),
            reactive_power_var: 0.0,
            initialized: false,
            degradation: crate::battery::degradation::DegradationState::default(),
            rainflow: crate::battery::degradation::RainflowCounter::default(),
            ocv_table: OcvTable::for_chemistry(chemistry),
            u_neg_table: UNegTable::for_chemistry(chemistry),
            last_daily_update_day: 0,
            telemetry_caches: EvTelemetryCaches::default(),
        };
        tracing::info!(
            battery_temp_c = ev.battery_temp_c,
            "EV constructed (battery_temp_c is the pre-init placeholder; init resolves it by cascade: explicit config, else outdoor ambient)"
        );
        ev
    }

    pub fn charging_strategy(&self) -> &ChargingStrategy {
        &self.charging_strategy
    }

    /// The EV's effective driver mode: [`EvDriverMode::Auto`] unless the config
    /// set `driver_mode` to `Manual`.
    pub fn driver_mode(&self) -> EvDriverMode {
        self.driver_mode
    }

    fn init_typed(
        &mut self,
        config: &EquipmentConfig,
        env: &EnvironmentState,
    ) -> crate::Result<()> {
        let c = config.require_typed::<EvConfig>("EV")?;
        c.validate()?;

        // One conversion per field at construction: the config enters in
        // SI (J, W, J/m), the pack still works in kWh and kW until the
        // run-state commit. The SI values are kept for the read-back,
        // which reports them directly.
        self.battery_capacity_j_rated = c.capacity_j;
        self.battery_capacity_j = c.capacity_j;

        self.charging_level = match c.charging_level.as_deref() {
            None => ChargingLevel::L2,
            Some(s) => config::parse_charging_level(s)?,
        };

        self.charging_efficiency = c.charging_efficiency.unwrap_or(DEFAULT_EFFICIENCY);
        self.l1_current_a = c.l1_current_a;
        self.l1_voltage_v = c.l1_voltage_v;
        self.soc_max = c.soc_max.unwrap_or(DEFAULT_SOC_MAX);

        // The validated config's `max_charging_power_w` is the EVSE rating:
        // it is honored verbatim (bounded only by the shared AC envelope in
        // `EvConfig::validate`) rather than rewritten into a level-specific
        // band, so a legitimate 15 kW L2, 22 kW three-phase, or 3.68 kW L1
        // rating reaches the physics unchanged. The runtime ceiling is
        // derived per connection and level by `home_evse_rating_w` and
        // `effective_charge_ceiling_w`.
        self.rated_power_w = c.max_charging_power_w;

        self.min_charge_temp_c = c.min_charge_temp_c.unwrap_or(DEFAULT_MIN_CHARGE_TEMP_C);
        self.full_power_temp_c = c.full_power_temp_c.unwrap_or(DEFAULT_FULL_POWER_TEMP_C);
        self.heater_power_w = c.heater_power_w.unwrap_or(DEFAULT_HEATER_POWER_W);
        self.heater_threshold_c = c.heater_threshold_c.unwrap_or(DEFAULT_HEATER_THRESHOLD_C);
        self.thermal_mass_j_per_k = c
            .thermal_mass_j_per_k
            .unwrap_or_else(|| default_thermal_mass_j_per_k(self.battery_capacity_j));
        self.ua_w_per_k = c
            .ua_w_per_k
            .unwrap_or_else(|| default_ua_w_per_k(self.battery_capacity_j));
        self.n_series = c.n_series.unwrap_or(DEFAULT_N_SERIES);
        self.n_parallel = c
            .n_parallel
            .unwrap_or_else(|| default_n_parallel(self.battery_capacity_j));
        self.cell_resistance_ohm = c.cell_resistance_ohm.unwrap_or(DEFAULT_CELL_RESISTANCE_OHM);

        self.cc_cv_transition_soc = c
            .cc_cv_transition_soc
            .unwrap_or(DEFAULT_CC_CV_TRANSITION_SOC);

        self.v2l_enabled = c.v2l_enabled.unwrap_or(false);
        self.v2l_soc_reserve = c.v2l_soc_reserve.unwrap_or(DEFAULT_V2L_SOC_RESERVE);
        self.v2l_max_discharge_w = c.v2l_max_discharge_w.unwrap_or(DEFAULT_V2L_MAX_DISCHARGE_W);
        self.v2g_enabled = c.v2g_enabled.unwrap_or(false);
        self.v2g_soc_reserve = c.v2g_soc_reserve.unwrap_or(DEFAULT_V2G_SOC_RESERVE);
        self.v2g_max_discharge_w = c.v2g_max_discharge_w.unwrap_or(DEFAULT_V2G_MAX_DISCHARGE_W);

        self.discharge_respects_deadline = c.discharge_respects_deadline;
        // The export inverter's grid-code layer: built from the config's
        // `der_1547` block. The droop's per-unit base is the export
        // rating: the larger of the enabled legs' discharge ceilings. An EV
        // with no enabled export leg has no DER function for the layer to
        // govern, and a V2L-only inverter cannot deliver an export
        // Volt-Watt ceiling, so either is a configuration error.
        self.der_active_rating_w = enabled_export_rating_w(
            self.v2g_enabled,
            self.v2g_max_discharge_w,
            self.v2l_enabled,
            self.v2l_max_discharge_w,
        );
        self.service_nominal_freq_hz = env.grid.nominal_frequency_hz;
        // An apparent power, dimensionally W: the held value is VA (SI).
        self.charger_capacity_va = c.charger_capacity_va.unwrap_or_else(|| {
            self.rated_power_w
                .max(self.v2g_max_discharge_w)
                .max(self.v2l_max_discharge_w)
        });
        self.der1547 = match &c.der_1547 {
            Some(settings) => {
                // `EvConfig::validate` already enforced the capability split;
                // the controller validates the profile and rating.
                Some(Der1547Controller::new(
                    settings,
                    Der1547Technology::EnergyStorage,
                    self.der_rating(self.charger_capacity_va),
                    &self.descriptor.name,
                    self.service_nominal_freq_hz,
                )?)
            }
            None => None,
        };
        self.der1547_unconfigured_excursions = 0;
        self.der1547_unconfigured_warned = false;
        self.der1547_unconfigured_in_excursion = false;
        self.capacity_derate_model = crate::battery::CapacityDerateModel::default();

        self.chemistry = match c.chemistry.as_deref() {
            Some(s) => s
                .parse::<BatteryChemistry>()
                .map_err(|e| HaresError::Equipment(format!("invalid chemistry: {e}")))?,
            None => BatteryChemistry::Nmc,
        };
        if !self.custom_ocv {
            self.ocv_table = OcvTable::for_chemistry(self.chemistry);
        }
        if !self.custom_u_neg {
            self.u_neg_table = UNegTable::for_chemistry(self.chemistry);
        }

        self.fuel_economy_j_per_m = c
            .fuel_economy_j_per_m
            .unwrap_or(DEFAULT_FUEL_ECONOMY_J_PER_M);
        self.ready_soc = c.ready_soc.unwrap_or(self.soc_max);
        self.power_limit_w = c.power_limit_w;
        self.driver_mode = c.driver_mode.unwrap_or_default();
        self.charging_priority = c.charging_priority.unwrap_or_default();

        self.baseline_power_factor = c.power_factor.unwrap_or(1.0);
        self.set_power_factor(self.baseline_power_factor);
        // The discharge ceiling's rated value for publication before the
        // first step (recomputed live each step).
        self.discharge_ceiling_w = self.rated_discharge_ceiling_w();
        // Re-initialization drops any coordinated-site scratch from a prior
        // step; it is per-step runtime state, never config.
        self.site_export_allowance_w = f64::INFINITY;
        self.local_net_w = None;
        self.q_setpoint_var = None;
        self.q_setpoint_source = 0;
        self.reactive_mode = ReactiveControlMode::Automatic;
        self.inverter_priority_override = None;

        self.connection_state = match c.initial_connection_state.as_deref() {
            Some(s) => s.parse::<EvConnectionState>().map_err(|e| {
                HaresError::Equipment(format!("invalid initial_connection_state: {e}"))
            })?,
            None => EvConnectionState::HomePluggedIn,
        };

        let initial_soc = c.initial_soc.unwrap_or(DEFAULT_SOC);
        self.soc = initial_soc.clamp(0.0, 1.0);

        // Degradation tracking starts fresh at init, with the day boundary
        // anchored to the environment's current day — the Battery's init
        // contract (battery/mod.rs init_typed). Without the anchor, the
        // first step would fire a spurious day boundary carrying a
        // one-step "day" integral; without the reset, a re-init would
        // carry stale degradation state.
        self.degradation = crate::battery::degradation::DegradationState::default();
        self.rainflow = crate::battery::degradation::RainflowCounter::default();
        self.last_daily_update_day = {
            use chrono::Datelike;
            env.current_time.date_naive().num_days_from_ce()
        };

        // Pack temperature initialization — the Battery's cascade
        // (battery/mod.rs init_typed): explicit config wins, else the
        // zone's temperature, else outdoor ambient. The EV carries no zone
        // (`zone: None` on the descriptor — pack sits outdoors/garage, no
        // zone thermal coupling by design), so the cascade here is config,
        // else outdoor ambient. `DEFAULT_BATTERY_TEMP_C` is only the
        // pre-init construction placeholder: with the day-scale post-fix
        // thermal mass (τ ≈ 8.5 h at 75 kWh) a wrong initial temperature
        // would persist past a day, so `init` binds real weather — the
        // dwelling calls it with `initial_env` from
        // `environment.update(&clock, &[])`, never a zeroed state.
        self.battery_temp_c = c.battery_temp_c.unwrap_or(env.weather.outdoor_temp_c);
        tracing::info!(
            battery_temp_c = self.battery_temp_c,
            source = if c.battery_temp_c.is_some() {
                "config"
            } else {
                "outdoor_ambient"
            },
            "EV pack temperature initialized"
        );

        if let Some(strat_str) = c.charging_strategy.as_deref() {
            self.charging_strategy = parse_charging_strategy(strat_str)?;
        } else {
            self.charging_strategy = ChargingStrategy::Immediate { target_soc: 1.0 };
        }

        if let Some(policy_str) = c.plug_in_policy.as_deref() {
            self.plug_in_policy = parse_plug_in_policy(policy_str)?;
        } else {
            self.plug_in_policy = PlugInPolicy::Always;
        }

        // A `Manual` EV registers no built-in driver, so an explicit
        // `charging_strategy` or `plug_in_policy` has no consumer. The fields
        // are still parsed and validated above (fail-closed on malformed
        // input); this warning makes the ignored configuration observable
        // rather than silently inert.
        if self.driver_mode == EvDriverMode::Manual {
            let unused: Vec<&str> = [
                c.charging_strategy.is_some().then_some("charging_strategy"),
                c.plug_in_policy.is_some().then_some("plug_in_policy"),
            ]
            .into_iter()
            .flatten()
            .collect();
            if !unused.is_empty() {
                self.warnings.push(Warning::new(
                    self.descriptor.name.as_str(),
                    format!(
                        "EV: driver_mode is Manual but {} {} configured; {} \
                         unused without a built-in driver",
                        unused.join(" and "),
                        if unused.len() == 1 { "is" } else { "are" },
                        if unused.len() == 1 {
                            "the setting is"
                        } else {
                            "the settings are"
                        },
                    ),
                ));
            }
        }

        // Reset transient state
        self.charging_curve_lut = None;
        self.ready_by_hour = None;
        self.ready_by_soc = None;
        self.away_charger_power_w = 0.0;
        self.away_charge_actual_w = 0.0;
        self.heater_active = false;
        self.heater_draw_w = 0.0;
        self.ohmic_loss_w = 0.0;
        self.pack_net_charge_w = 0.0;
        self.pending_drive_j = 0.0;
        self.last_mode = OperatingMode::Off;
        self.active_power_w = 0.0;
        self.v2l_active = false;
        self.v2l_power_w = 0.0;
        self.power_setpoint_w = None;
        self.power_setpoint_min_soc = None;
        self.power_setpoint_max_soc = None;
        self.soc_target = None;
        self.soc_target_min = None;
        self.soc_target_max = None;
        self.cc_cv_derating = 1.0;
        self.reactive_power_var = 0.0;
        self.der1547_vv_q_pu = 0.0;
        self.der1547_vw_limit_pu = 0.0;
        self.q_source = 0.0;
        self.reactive_online = false;
        // The usable capacity is temperature-dependent (the reversible
        // derate) and the pack temperature was just resolved by the
        // cascade above — refresh before the first telemetry so the
        // init-time reading (and any signal that lands before the first
        // step, e.g. an EvDrive) uses the thermally-scaled divisor.
        self.refresh_usable_capacity();
        self.telemetry = default_telemetry(self.charging_level);
        self.core_output = CoreOutput::default();
        self.hardware_config = Some(c.clone());
        self.write_telemetry();

        Ok(())
    }

    /// Compute the charge-leg demand [kW AC] for this timestep: the power
    /// the BMS wants to charge at, after capability (rated power, charging
    /// level, temperature derate / LUT), the headroom-to-target taper, the
    /// commanded `power_setpoint_w` (a *total*-draw bound with the
    /// heater's AC-equivalent carved out — see `heater_ac_eq_w`), and the
    /// Ready-By deadline logic. Supply-cap allocation between the charge
    /// leg and the heater, and the DR multiplier, happen in
    /// [`run_charging_physics`] — one allocator, one priority rule.
    ///
    /// Returns `(demand_w, deadline_raise_active, capability_w)`: the flag
    /// is true when
    /// a `DeadlineGuarantee` ready-by deadline raised the demand above what
    /// the commanded setpoint alone would allow — the documented exception
    /// under which the allocator lets the total draw exceed the command
    /// (the setpoint is a soft floor under that priority; without the flag
    /// the allocator could not distinguish a BMS raise from an
    /// setpoint-derived demand and would either defeat the deadline
    /// contract or let the heater ignore dispatched commands). The
    /// capability is the pack's own derated charge ceiling (see
    /// [`Ev::derated_charge_ceiling_w`]); the droop additionally composes
    /// the SOC headroom and charger input bound at its call site.
    ///
    /// `charge_derate` is applied before the taper limit so that the taper
    /// correctly prevents SOC overshoot even under cold-temperature derating.
    /// `evse_ceiling_w` is the effective AC charging ceiling for the current
    /// connection and level (see [`Ev::effective_charge_ceiling_w`]).
    fn compute_charging_power_w(
        &mut self,
        now: DateTime<FixedOffset>,
        dt: Duration,
        charge_derate: f64,
        evse_ceiling_w: f64,
        heater_ac_eq_w: f64,
    ) -> crate::Result<(f64, bool, f64)> {
        // `min_charge_temp_c` safety cutoff, unconditional: charging Li-ion
        // at or below the plating boundary is blocked under every
        // configuration, including a charging-curve LUT whose temperature
        // axis was fitted only above the cutoff (the normal measurement
        // regime) — a curve cannot grant permission the BMS physics denies.
        if self.battery_temp_c <= self.min_charge_temp_c {
            return Ok((0.0, false, 0.0));
        }

        // The pack's own derated charge ceiling. The droop's floor also
        // composes SOC headroom and the charger input bound at the call site.
        let derated_rated = self.derated_charge_ceiling_w(evse_ceiling_w, charge_derate)?;

        // A controller-set `soc_target` and a latched ready-by deadline
        // target are two different contracts — "charge toward this
        // ceiling" and "reach this SOC by departure_hour" — and which one
        // wins when both are set is exactly what the configured
        // `ChargingPriority` decides:
        //
        // - `DeadlineGuarantee` (the default): the deadline is the hard
        //   contract — deadline enforcement deliberately outranks soft
        //   controller limits (the same contract that lets an urgent
        //   deadline charge through a latched zero-power hold). The
        //   effective destination is the max of the two: a controller
        //   target above the deadline's raises the destination, while one
        //   below it (e.g. the driver actor's range-anxiety minimal top-up
        //   at the anxiety band) cannot silently veto the deadline. With
        //   a plain `.or()` here, a latched band target both shrank
        //   `bms_ready_by_power`'s deficit basis (a maximally urgent
        //   deadline recomputed its deficit against the band, concluded
        //   "plenty of time", and commanded zero) and capped the early
        //   return below the departure target — nothing charged while the
        //   deadline went unmet.
        //
        // - `ExternalAuthority`: the external controller bears sole
        //   responsibility for the departure SOC — "BMS deadline logic is
        //   not applied" (the priority arm's own contract). The
        //   controller's commanded destination therefore governs: it
        //   shadows a deadline target latched earlier in the session,
        //   exactly as its setpoint shadows the BMS's pacing, so a stale
        //   higher deadline target must not silently raise where the
        //   controller told the pack to stop.
        //
        // With no controller target set there is nothing to compete with
        // the deadline's own target, which is the destination under both
        // priorities.
        let soc_limit = self.charge_soc_limit();

        if self.soc >= soc_limit {
            return Ok((0.0, false, derated_rated));
        }

        // A commanded `power_setpoint_w` is a total-draw bound: the
        // heater's AC-equivalent is carved out within the command and the
        // charge leg receives the remainder, so the vehicle never draws
        // more than its dispatch commands. With no heater running this is
        // the plain setpoint bound.
        let setpoint_charge_bound_w = match self.power_setpoint_w {
            Some(sp) => (sp - heater_ac_eq_w).max(0.0).min(derated_rated),
            None => derated_rated,
        };
        let mut requested = self
            .power_setpoint_w
            .map_or(derated_rated, |_| setpoint_charge_bound_w)
            .max(0.0)
            .min(derated_rated);

        let mut cc_cv_mult = 1.0_f64;

        // Diagnostic captures for the deadline‑vs‑setpoint interaction.
        #[cfg(feature = "observe")]
        let mut ev_ready_by_bypassed = false;
        #[cfg(feature = "observe")]
        let mut ev_ready_by_power_before_setpoint: Option<f64> = None;
        #[cfg(feature = "observe")]
        let mut ev_ready_by_power_after_setpoint: Option<f64> = None;

        // Deadline‑vs‑setpoint resolution. The BMS Ready‑By logic always
        // runs when a deadline is set; how its result interacts with an
        // external PowerSetpoint depends on `charging_priority`.
        if self.ready_by_hour.is_some() {
            let bms_power = self.bms_ready_by_power(now, derated_rated, soc_limit);
            cc_cv_mult = if self.charging_curve_lut.is_some() {
                1.0
            } else {
                Self::cc_cv_taper_multiplier(self.soc, self.cc_cv_transition_soc)
            };

            match self.charging_priority {
                ChargingPriority::DeadlineGuarantee => {
                    if self.power_setpoint_w.is_some() {
                        // External setpoint is a soft floor: BMS deadline
                        // enforcement raises power above the setpoint when
                        // the deadline is urgent. When the BMS reports no
                        // urgency (returns 0.0), the external setpoint is
                        // honoured unchanged. PowerLimit is still applied
                        // as a final cap after this max operation.
                        #[cfg(feature = "observe")]
                        {
                            ev_ready_by_power_before_setpoint = Some(requested);
                        }
                        requested = bms_power.max(requested);
                        #[cfg(feature = "observe")]
                        {
                            ev_ready_by_power_after_setpoint = Some(requested);
                        }
                    } else {
                        // No external setpoint: BMS has full control.
                        requested = bms_power;
                    }
                }
                ChargingPriority::ExternalAuthority => {
                    if self.power_setpoint_w.is_some() {
                        // External controller bears sole responsibility;
                        // BMS deadline logic is not applied. CC‑CV
                        // tapering is a BMS‑level mechanism; since the
                        // external setpoint is used verbatim, the
                        // telemetry must report no CC‑CV derating here.
                        cc_cv_mult = 1.0;
                        #[cfg(feature = "observe")]
                        {
                            ev_ready_by_bypassed = true;
                        }
                    } else {
                        requested = bms_power;
                    }
                }
            }
        }

        // Ready-By active with a PowerSetpoint above the rated power: the
        // scheduler's urgency power and the equipment's rated power disagree.
        // Warn once per run per EV (non-fatal; the warning log bounds it).
        if let (Some(_ready_hour), Some(sp_w)) = (self.ready_by_hour, self.power_setpoint_w)
            && sp_w > 0.0
            && !self.ready_by_power_warned
        {
            // When both Ready-By and PowerSetpoint are active, the
            // setpoint originates from the scheduler's urgency power
            // (ctx.max_charge_w). It must not exceed the home EVSE rating
            // by more than a small tolerance; divergence beyond 110%
            // indicates the schedule and equipment configuration disagree
            // about the EV's capabilities.
            let home_rating_w = self.home_evse_rating_w();
            let max_allowed = home_rating_w * 1.1;
            if sp_w > max_allowed {
                self.ready_by_power_warned = true;
                self.warnings.push(Warning::new(
                    self.descriptor.name.as_str(),
                    format!(
                        "EV: PowerSetpoint ({sp_w} W) exceeds home EVSE rating \
                         ({home_rating_w} W) while Ready-By active: scheduler urgency \
                         power inconsistent with equipment capabilities"
                    ),
                ));
            }
        }

        self.cc_cv_derating = cc_cv_mult;

        #[cfg(feature = "observe")]
        {
            let lut_active = self.charging_curve_lut.is_some();
            let lut_derate = if lut_active && evse_ceiling_w > 0.0 {
                derated_rated / evse_ceiling_w
            } else {
                1.0
            };
            let eff_before = derated_rated * self.charging_efficiency;
            let eff_after = eff_before * cc_cv_mult;
            tracing::debug!(
                lut_active,
                lut_derate,
                eff_power_before_cc_cv = eff_before,
                eff_power_after_cc_cv = eff_after,
                ev_cc_cv_derating = cc_cv_mult,
                ev_ready_by_bypassed,
                ev_ready_by_power_before_setpoint,
                ev_ready_by_power_after_setpoint,
                soc = self.soc,
                "compute_charging_power_w: LUT active={lut_active}, CC‑CV derating multiplier={cc_cv_mult}",
            );
        }

        // Taper bound on the charge leg: the AC power that lands SOC exactly
        // on the target in one step. With the heater diverting DC, the
        // charger's raised import covers the diversion, so the charge-leg
        // bound is unchanged (`headroom/η`) — mathematically the same rule
        // as bounding the *total* import at `(headroom_dc + heater_dc)/η`
        // with the heater carved out; either form lands the pack exactly on
        // target, never above it.
        let taper_limit = self.charge_headroom_w(dt);

        let power = requested.min(derated_rated).min(taper_limit).max(0.0);
        // A DeadlineGuarantee ready-by raise pushed the demand above what
        // the commanded setpoint alone would allow — the documented
        // exception the allocator honors (see the method doc).
        let deadline_raise_active = self
            .power_setpoint_w
            .is_some_and(|_| power > setpoint_charge_bound_w + 1e-12);
        Ok((power, deadline_raise_active, derated_rated))
    }

    /// The SOC destination regular and grid-support charging both respect.
    /// The configured priority resolves controller and deadline targets;
    /// explicit target and setpoint windows then narrow the result.
    fn charge_soc_limit(&self) -> f64 {
        let target = match (self.soc_target, self.ready_by_soc) {
            (Some(controller), Some(deadline)) => match self.charging_priority {
                ChargingPriority::DeadlineGuarantee => controller.max(deadline),
                ChargingPriority::ExternalAuthority => controller,
            },
            (Some(controller), None) => controller,
            (None, Some(deadline)) => deadline,
            (None, None) => self.ready_soc,
        };
        let mut limit = target;
        if let Some(min) = self.soc_target_min {
            limit = limit.max(min);
        }
        if let Some(max) = self.soc_target_max {
            limit = limit.min(max);
        }
        if let Some(max) = self.power_setpoint_max_soc {
            limit = limit.min(max);
        }
        limit.clamp(0.0, self.soc_max)
    }

    /// The AC charge power that lands exactly on the SOC destination this
    /// step. Sharing the ordinary taper bound with the droop floor prevents
    /// grid-support absorption from drawing energy into an already-full pack.
    fn charge_headroom_w(&self, dt: Duration) -> f64 {
        let dt_s = dt.as_secs_f64().max(MIN_TIMESTEP_HOURS * 3600.0);
        (self.charge_soc_limit() - self.soc).max(0.0) * self.battery_capacity_j
            / dt_s
            / self.charging_efficiency
    }

    /// The deliverable charge ceiling [W] at the current pack state: the
    /// effective charge ceiling under a configured charging-curve LUT (its
    /// temperature axis carries the manufacturer's derate) or the linear BMS
    /// temperature ramp, whichever model is active. The single source both
    /// `compute_charging_power_w` and the droop's negative charge floor use,
    /// so a grid code cannot drive the charge past the pack's own capability.
    ///
    /// One physical effect, applied once: a configured LUT's temperature
    /// axis IS the temperature-dependent charge capability, so the linear
    /// ramp's derate is not multiplied on top of it. Without a LUT the linear
    /// ramp (`min_charge_temp_c` to `full_power_temp_c`) is the model. The
    /// plating cutoff is enforced here too, so a LUT fitted only above the
    /// cutoff cannot grant permission the BMS physics denies.
    fn derated_charge_ceiling_w(
        &mut self,
        evse_ceiling_w: f64,
        charge_derate: f64,
    ) -> crate::Result<f64> {
        if self.battery_temp_c <= self.min_charge_temp_c {
            return Ok(0.0);
        }
        // The shared c-rate rule (pack_electrical): power over the
        // degradation-adjusted rating, never the live usable capacity
        // (the LUT's own [soc, temp, c_rate, soh] axes already carry the
        // temperature and degradation effects, so a temperature-derated
        // divisor would apply the temperature twice (the c-rate inflated
        // ≈1.3× at 0 °C, bin-shifting the lookup) and diverge from the
        // Battery sibling (whose `capacity_kwh_nominal` is the same
        // rated × SOH rating). Hoisted above the `as_mut` borrow: the
        // method reads all of `self`, which the LUT borrow excludes.
        let lut_divisor_j = self.degradation_adjusted_capacity_j();
        let curve_limited_rated = if let Some(lut) = self.charging_curve_lut.as_mut() {
            let soh = 1.0 - self.degradation.capacity_fade_fraction();
            let c_rate = crate::pack_electrical::charging_lut_c_rate(evse_ceiling_w, lut_divisor_j);
            evse_ceiling_w * lut.interpolate(&[self.soc, self.battery_temp_c, c_rate, soh])? as f64
        } else {
            evse_ceiling_w
        };
        Ok(if self.charging_curve_lut.is_some() {
            curve_limited_rated
        } else {
            curve_limited_rated * charge_derate
        })
    }

    /// Returns the CC‑CV tapering multiplier for a given SOC.
    ///
    /// When `soc < transition_soc`: multiplier = 1.0 (constant-power CC region).
    /// When `soc >= transition_soc`: linear taper from 1.0 at `transition_soc`
    /// to `CC_CV_MIN_MULTIPLIER` at SOC = 1.0 (CV taper region).
    fn cc_cv_taper_multiplier(soc: f64, transition_soc: f64) -> f64 {
        if soc < transition_soc {
            return 1.0;
        }
        let range = 1.0 - transition_soc;
        if range <= 0.0 {
            return 1.0;
        }
        if soc >= 1.0 {
            return CC_CV_MIN_MULTIPLIER;
        }
        let t = (soc - transition_soc) / range;
        (1.0 - (1.0 - CC_CV_MIN_MULTIPLIER) * t).max(CC_CV_MIN_MULTIPLIER)
    }

    fn bms_ready_by_power(
        &self,
        now: DateTime<FixedOffset>,
        derated_rated: f64,
        soc_limit: f64,
    ) -> f64 {
        let ready_by_hour = match self.ready_by_hour {
            Some(h) => h,
            None => return derated_rated,
        };

        let soc_deficit = (soc_limit - self.soc).max(0.0);
        if soc_deficit <= 0.0 {
            return 0.0;
        }

        let cc_cv_mult = if self.charging_curve_lut.is_some() {
            1.0
        } else {
            Self::cc_cv_taper_multiplier(self.soc, self.cc_cv_transition_soc)
        };

        let eff_power = derated_rated * self.charging_efficiency * cc_cv_mult;
        if eff_power <= 0.0 {
            return derated_rated;
        }

        #[cfg(debug_assertions)]
        {
            if self.charging_curve_lut.is_some() {
                assert!(
                    cc_cv_mult == 1.0,
                    "CC‑CV margin must not be applied when a charging‑curve LUT is present"
                );
            }
        }

        #[cfg(feature = "observe")]
        if self.charging_curve_lut.is_none() && self.soc >= self.cc_cv_transition_soc {
            tracing::debug!(
                soc = self.soc,
                transition_soc = self.cc_cv_transition_soc,
                cc_cv_taper_mult = cc_cv_mult,
                "bms_ready_by_power: SOC‑based CC‑CV taper applied in no‑LUT path",
            );
        }

        let current_hour =
            now.hour() as f64 + now.minute() as f64 / 60.0 + now.second() as f64 / 3600.0;

        // A deadline in the future paces the deficit at the average power
        // that lands it by the deadline (clamped to the rated power). A
        // deadline in the past reads as tomorrow's: the ready-by departure
        // recurs daily, so an earlier hour is the next day's departure.
        // The pre-fix model was bang-bang with a ±1 h past-deadline grace
        // window - full rate only when the deficit could not land in time,
        // zero otherwise, and full rate for up to an hour past a latched
        // deadline whose departure never fired. Proportional pacing
        // trickles early and ramps as the deadline nears; past the
        // departure, charging for it has no value (the vehicle departs, or
        // the driver's cancellation clears the deadline).
        let hours_until_deadline = if ready_by_hour > current_hour {
            ready_by_hour - current_hour
        } else {
            24.0 - current_hour + ready_by_hour
        };

        if hours_until_deadline <= 0.0 {
            return derated_rated;
        }

        // The AC power that delivers the deficit's DC energy over the
        // remaining hours: the DC rate is the deficit over the time left;
        // the inverter conversion and the CC-CV taper apply on top. The
        // pace recomputes every step, so the taper's deepening as the SOC
        // rises self-corrects the pace.
        let required_dc_w = soc_deficit * self.battery_capacity_j / (hours_until_deadline * 3600.0);
        let conversion = (self.charging_efficiency * cc_cv_mult).max(f64::MIN_POSITIVE);
        derated_rated.min(required_dc_w / conversion)
    }

    /// The discharge leg a latched negative setpoint resolves to: V2G when
    /// enabled, else V2L, the same precedence the charge physics applies.
    /// `None` when no discharge is commanded (not home, no negative
    /// setpoint, or neither leg enabled).
    fn commanded_discharge_leg(&self) -> Option<DischargeLeg> {
        match self.connection_state {
            EvConnectionState::HomePluggedIn
                if self.power_setpoint_w.is_some_and(|sp| sp < 0.0) =>
            {
                if self.v2g_enabled {
                    Some(DischargeLeg::V2G)
                } else if self.v2l_enabled {
                    Some(DischargeLeg::V2L)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// Effective discharge floor: `max(reserve, commanded min_soc,
    /// ready_by_soc)` — the SOC the pack never lands below while
    /// discharging. Shared by both discharge legs (they differ only in
    /// reserve and power ceiling); the pre-fix V2L/V2G twins were
    /// byte-identical apart from those two constants.
    fn effective_discharge_floor(&self, leg: DischargeLeg) -> f64 {
        let reserve = match leg {
            DischargeLeg::V2G => self.v2g_soc_reserve,
            DischargeLeg::V2L => self.v2l_soc_reserve,
        };
        let reserve_floor = self
            .power_setpoint_min_soc
            .map_or(reserve, |ms| reserve.max(ms));

        let effective_floor = if self.discharge_respects_deadline
            && let Some(ready_by_soc) = self.ready_by_soc
        {
            reserve_floor.max(ready_by_soc)
        } else {
            reserve_floor
        };

        #[cfg(feature = "observe")]
        tracing::debug!(
            leg = ?leg,
            ev_discharge_floor_effective = effective_floor,
            ev_discharge_deadline_interlocked = (effective_floor > reserve_floor),
            soc = self.soc,
            "effective discharge floor = {effective_floor}, interlocked = {}",
            effective_floor > reserve_floor,
        );

        effective_floor
    }
    /// Resolve a discharge step: the exported AC power (negative, DR-scaled)
    /// and the actual heater draw [kW DC] the pack supplies alongside it.
    ///
    /// The discharge budget covers the **total pack-side draw** — the export
    /// converted at `charging_efficiency` plus the heater's unconverted DC
    /// draw — so the pack never lands below the effective floor: not past
    /// the reserve, not past a commanded `min_soc`, not past `ready_by_soc`.
    /// At the floor both the export and the heater stop (preconditioning
    /// protects future mobility; draining the pack below the departure
    /// floor to warm it destroys the very mobility it protects).
    ///
    /// Priority below the chargeable temperature mirrors the charge-side
    /// rule: the heater takes headroom priority (preconditioning is the
    /// precondition for any future recharge); above it the export draws
    /// first and the heater takes the remainder.
    ///
    /// DR composition is unchanged from the pre-fix code: the fraction is
    /// a multiplier on the exported power; the heater's pack-side draw is
    /// bounded by the floor invariant, not by the DR fraction.
    fn compute_discharge(
        &self,
        leg: DischargeLeg,
        dt: Duration,
        heater_desired_dc_w: f64,
        local_load_w: f64,
    ) -> (f64, f64) {
        let effective_floor = self.effective_discharge_floor(leg);
        if self.soc <= effective_floor {
            // At the floor both the export and the heater stop.
            return (0.0, 0.0);
        }
        let setpoint_magnitude = self.power_setpoint_w.unwrap_or(0.0).abs();
        let max_discharge_w = match leg {
            DischargeLeg::V2G => self.v2g_max_discharge_w,
            DischargeLeg::V2L => self.v2l_max_discharge_w,
        }
        .min(self.total_discharge_allowance_w(local_load_w));
        let dt_s = dt.as_secs_f64().max(MIN_TIMESTEP_HOURS * 3600.0);
        let eta = self.charging_efficiency.max(0.01);
        // Budget the cap in the DC domain the pack actually draws from: the
        // pack delivers the exported AC power at 1/charging_efficiency in
        // DC, so the sustainable AC power for the available DC energy is
        // that energy times the efficiency, spread over the step — or every
        // floor landing overshoots by one step's (1/efficiency − 1).
        let available_dc_w = (self.soc - effective_floor) * self.battery_capacity_j / dt_s;
        let commanded_ac = setpoint_magnitude.min(max_discharge_w).max(0.0);

        let (heater_dc_w, export_ac_w) = if self.battery_temp_c <= self.min_charge_temp_c {
            // Heater priority below the chargeable temperature.
            let heater = heater_desired_dc_w.min(available_dc_w).max(0.0);
            let export = commanded_ac.min((available_dc_w - heater).max(0.0) * eta);
            (heater, export)
        } else {
            // Export priority; the heater takes the remaining DC headroom.
            let export = commanded_ac.min(available_dc_w * eta);
            let heater = heater_desired_dc_w
                .min((available_dc_w - export / eta).max(0.0))
                .max(0.0);
            (heater, export)
        };

        (-(export_ac_w * self.dr_power_fraction()), heater_dc_w)
    }

    fn charge_derate_factor(&self) -> f64 {
        crate::linear_temp_derate(
            self.battery_temp_c,
            self.min_charge_temp_c,
            self.full_power_temp_c,
        )
    }

    /// The DC power the pack's energy above one discharge leg's effective
    /// floor sustains over the step, with the AC conversion efficiency
    /// applied to it. The one home of the budget `compute_discharge`
    /// spends and of the ceilings the dispatch votes and the IEEE 1547
    /// availability input read.
    fn discharge_headroom(&self, leg: DischargeLeg, dt_s: f64) -> (f64, f64) {
        let effective_floor = self.effective_discharge_floor(leg);
        let available_dc_w =
            ((self.soc - effective_floor) * self.battery_capacity_j / dt_s).max(0.0);
        (available_dc_w, self.charging_efficiency.max(0.01))
    }

    fn leg_rating_w(&self, leg: DischargeLeg) -> f64 {
        match leg {
            DischargeLeg::V2G => self.v2g_max_discharge_w,
            DischargeLeg::V2L => self.v2l_max_discharge_w,
        }
    }

    /// One discharge leg's live AC ceiling [W]: the tighter of the leg's
    /// rating and the AC power the pack's energy above the leg's effective
    /// discharge floor sustains over the step (the same energy budget
    /// `compute_discharge` spends against, before that method's heater
    /// allocation: the ceiling is the dispatch vote's bound, and the
    /// heater's priority share is the step's to spend). Zero at or below
    /// the floor.
    fn total_discharge_allowance_w(&self, local_load_w: f64) -> f64 {
        // The site allowance governs only grid export. Already-committed
        // household load may be served even under strict zero-export.
        local_load_w.max(0.0) + self.site_export_allowance_w
    }

    fn leg_discharge_ceiling_w(&self, leg: DischargeLeg, dt_s: f64, local_load_w: f64) -> f64 {
        let (available_dc_w, eta) = self.discharge_headroom(leg, dt_s);
        self.leg_rating_w(leg)
            .min(available_dc_w * eta)
            .min(self.total_discharge_allowance_w(local_load_w))
            .max(0.0)
    }

    /// One discharge leg's AC export budget for the step, before the
    /// demand-response scaling: the tighter of the leg's rating and what
    /// the pack's energy above the leg's floor sustains after the pack
    /// heater's priority draw. The heater takes its share first only at or
    /// below the pack's charge-temperature floor (the branch
    /// `compute_discharge` spends in); above it the export has priority
    /// and the heater absorbs the shortfall, so the energy budget bounds
    /// the export alone. This is the bound the delivered export is under,
    /// and so the one the frequency-droop availability input carries.
    fn leg_discharge_budget_w(
        &self,
        leg: DischargeLeg,
        dt: Duration,
        heater_desired_dc_w: f64,
        local_load_w: f64,
    ) -> f64 {
        let dt_s = dt.as_secs_f64().max(MIN_TIMESTEP_HOURS * 3600.0);
        let (available_dc_w, eta) = self.discharge_headroom(leg, dt_s);
        let headroom_dc_w = if self.battery_temp_c <= self.min_charge_temp_c {
            (available_dc_w - heater_desired_dc_w.min(available_dc_w).max(0.0)).max(0.0)
        } else {
            available_dc_w
        };
        self.leg_rating_w(leg)
            .min(headroom_dc_w * eta)
            .min(self.total_discharge_allowance_w(local_load_w))
            .max(0.0)
    }

    /// The pack's live AC discharge ceiling [W]: the tighter of the
    /// enabled legs' live ceilings (a ceiling that can never overstate
    /// either leg a vote might resolve to). Zero when neither leg is
    /// enabled - the pack has no discharge capability, and a dispatch
    /// vote sized on the charge rating would overstate it.
    fn live_discharge_ceiling_w(&self, dt: Duration, local_load_w: f64) -> f64 {
        let dt_s = dt.as_secs_f64().max(MIN_TIMESTEP_HOURS * 3600.0);
        let mut ceiling = f64::INFINITY;
        let mut any_leg = false;
        if self.v2g_enabled {
            any_leg = true;
            ceiling =
                ceiling.min(self.leg_discharge_ceiling_w(DischargeLeg::V2G, dt_s, local_load_w));
        }
        if self.v2l_enabled {
            any_leg = true;
            ceiling =
                ceiling.min(self.leg_discharge_ceiling_w(DischargeLeg::V2L, dt_s, local_load_w));
        }
        if any_leg { ceiling.max(0.0) } else { 0.0 }
    }

    /// The rated discharge ceiling for publication before the first step:
    /// the tighter of the enabled legs' ratings, zero when neither leg is
    /// enabled.
    fn rated_discharge_ceiling_w(&self) -> f64 {
        let mut ceiling = f64::INFINITY;
        let mut any_leg = false;
        if self.v2g_enabled {
            any_leg = true;
            ceiling = ceiling.min(self.v2g_max_discharge_w);
        }
        if self.v2l_enabled {
            any_leg = true;
            ceiling = ceiling.min(self.v2l_max_discharge_w);
        }
        if any_leg { ceiling.max(0.0) } else { 0.0 }
    }

    fn dr_power_fraction(&self) -> f64 {
        match self.dr_level {
            DRLevel::Normal => 1.0,
            DRLevel::Moderate => 0.8,
            DRLevel::High => 0.5,
            DRLevel::Critical => 0.25,
            DRLevel::GridEmergency => 0.0,
        }
    }

    /// The L1 circuit's power [W]: the configured current times voltage
    /// when both are present, else the vehicle's rated power. Validation
    /// guarantees a current never arrives without a voltage.
    fn l1_power_w(&self) -> f64 {
        match (self.l1_current_a, self.l1_voltage_v) {
            (Some(current_a), Some(voltage_v)) => (current_a * voltage_v).max(0.0),
            _ => self.rated_power_w,
        }
    }

    /// The home EVSE rating [W]: the level's circuit power bounded by the
    /// vehicle's rated power. L1 is limited by the configured circuit
    /// (current x voltage) as well as the onboard charger; L2 is the rated
    /// power. Shared by the home charging path, the driver seed, and the
    /// Ready-By urgency warning so one rating governs them all.
    fn home_evse_rating_w(&self) -> f64 {
        match self.charging_level {
            ChargingLevel::L1 => self.l1_power_w().min(self.rated_power_w),
            ChargingLevel::L2 => self.rated_power_w,
        }
    }

    /// The effective AC charging ceiling [W] for the current connection:
    /// the home EVSE rating at home, the commanded away charger bounded by
    /// the vehicle's rated power away (the away site's EVSE is independent
    /// of the home circuit), and zero while disconnected. Pure arithmetic
    /// over the EV's own fields; the single source of truth for the
    /// charging power ceiling.
    fn effective_charge_ceiling_w(&self) -> f64 {
        match self.connection_state {
            EvConnectionState::HomePluggedIn => self.home_evse_rating_w(),
            EvConnectionState::AwayPluggedIn => self.away_charger_power_w.min(self.rated_power_w),
            EvConnectionState::Disconnected => 0.0,
        }
    }

    /// The AC input ceiling the charger may draw [W]: the effective charge
    /// ceiling capped by the home's dispatched power limit (the away site's
    /// EVSE is independent of the home circuit, so the limit does not bind
    /// away). The charge leg's supply bound and the droop's negative charge
    /// floor are the same scalar, so a configured grid code cannot drive the
    /// charge past the operator's limit.
    fn charge_input_ceiling_w(&self) -> f64 {
        let evse_rating_w = self.effective_charge_ceiling_w();
        match self.connection_state {
            EvConnectionState::HomePluggedIn => self
                .power_limit_w
                .map(|lim| evse_rating_w.min(lim.max(0.0)))
                .unwrap_or(evse_rating_w),
            _ => evse_rating_w,
        }
    }

    /// Compute reactive power [VAR] for the legacy no-voltage-response path
    /// under active-power priority, given the inverter-leg active power.
    ///
    /// Precedence (mirrors battery/mod.rs exactly):
    /// 1. `q_setpoint_var` (from `ReactiveSetpoint` or
    ///    `PowerSetpoint.reactive_power_var`) — absolute override, passes
    ///    through as-commanded.
    /// 2. Else `power_factor` baseline: `Q = P · tan(acos(pf))` through
    ///    `power_factor_cache` and the shared `ZipLoad` formula. Baseline sign follows
    ///    var flow: charging P>0 → Q>0 absorbing; V2G/V2L discharge P<0 →
    ///    Q<0 supplying.
    ///
    /// kVA clamp: `|Q| ≤ sqrt(max(0, S² − P²))` with
    /// `S = charger_capacity_va` — active-power priority (P never
    /// curtailed by Q).
    fn compute_reactive_var(&self, active_power_w: f64) -> f64 {
        // A `Some` q_setpoint (including a commanded 0.0) is an absolute
        // override; only `None` falls through to the power-factor baseline.
        let q = match self.q_setpoint_var {
            Some(q) => q,
            None if self.power_factor < 1.0 => {
                active_power_w * self.power_factor_cache.tan_phi(self.power_factor)
            }
            None => 0.0,
        };
        let s = self.charger_capacity_va;
        let p2 = active_power_w * active_power_w;
        let q_max = (s * s - p2).max(0.0).sqrt();
        q.clamp(-q_max, q_max)
    }

    fn write_telemetry(&mut self) {
        self.telemetry
            .set_existing_cached(&mut self.telemetry_caches.soc, tk::SOC, self.soc);
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.active_power_kw,
            tk::ACTIVE_POWER_KW,
            self.active_power_w,
        );
        // The grid-code layer's channels. The step the layer stepped
        // publishes its outcome, the same source the PV's and the
        // battery's channels read: a fail-safe trip on a poisoned grid
        // reading latches like the standard trips, and the firing
        // step's window is spent in the run state. The steps the layer
        // does not step (an idle export leg) publish the run state, so
        // a latched trip stays reported while the export leg is off.
        match &self.der1547 {
            Some(controller) => {
                let state = controller.state();
                let (tripped, trip_reason, ride_through_s, enter_service_s, fw_adj_pu) =
                    match self.der1547_step_outcome {
                        Some(outcome) => (
                            outcome.tripped,
                            outcome.trip_reason,
                            outcome.ride_through_s,
                            outcome.enter_service_s,
                            outcome.fw_adj_pu,
                        ),
                        None => (
                            state.tripped,
                            state.trip_reason,
                            state.max_accumulator_s(),
                            state.es_s,
                            state.last_fw_adj_pu,
                        ),
                    };
                self.telemetry.set_existing_cached(
                    &mut self.telemetry_caches.der1547_tripped,
                    tk::DER1547_TRIPPED,
                    f64::from(tripped),
                );
                self.telemetry.set_existing_cached(
                    &mut self.telemetry_caches.der1547_trip_reason,
                    tk::DER1547_TRIP_REASON,
                    f64::from(trip_reason),
                );
                self.telemetry.set_existing_cached(
                    &mut self.telemetry_caches.der1547_ride_through_s,
                    tk::DER1547_RIDE_THROUGH_S,
                    ride_through_s,
                );
                self.telemetry.set_existing_cached(
                    &mut self.telemetry_caches.der1547_enter_service_s,
                    tk::DER1547_ENTER_SERVICE_S,
                    enter_service_s,
                );
                self.telemetry.set_existing_cached(
                    &mut self.telemetry_caches.der1547_fw_adj_pu,
                    tk::DER1547_FW_ADJ_PU,
                    fw_adj_pu,
                );
                self.telemetry.set_existing_cached(
                    &mut self.telemetry_caches.der1547_unconfigured_excursions,
                    tk::DER1547_UNCONFIGURED_EXCURSIONS,
                    0.0,
                );
            }
            None => {
                self.telemetry.set_existing_cached(
                    &mut self.telemetry_caches.der1547_tripped,
                    tk::DER1547_TRIPPED,
                    0.0,
                );
                self.telemetry.set_existing_cached(
                    &mut self.telemetry_caches.der1547_trip_reason,
                    tk::DER1547_TRIP_REASON,
                    0.0,
                );
                self.telemetry.set_existing_cached(
                    &mut self.telemetry_caches.der1547_ride_through_s,
                    tk::DER1547_RIDE_THROUGH_S,
                    0.0,
                );
                self.telemetry.set_existing_cached(
                    &mut self.telemetry_caches.der1547_enter_service_s,
                    tk::DER1547_ENTER_SERVICE_S,
                    0.0,
                );
                self.telemetry.set_existing_cached(
                    &mut self.telemetry_caches.der1547_fw_adj_pu,
                    tk::DER1547_FW_ADJ_PU,
                    0.0,
                );
                self.telemetry.set_existing_cached(
                    &mut self.telemetry_caches.der1547_unconfigured_excursions,
                    tk::DER1547_UNCONFIGURED_EXCURSIONS,
                    f64::from(self.der1547_unconfigured_excursions),
                );
            }
        }
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.connection_state,
            tk::CONNECTION_STATE,
            match self.connection_state {
                EvConnectionState::HomePluggedIn => 0.0,
                EvConnectionState::AwayPluggedIn => 1.0,
                EvConnectionState::Disconnected => 2.0,
            },
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.charging_level,
            tk::CHARGING_LEVEL,
            telemetry_code(self.charging_level),
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.battery_temp_c,
            tk::BATTERY_TEMP_C,
            self.battery_temp_c,
        );
        // Value-carrying: the actual post-cap heater draw (the Battery's
        // computed-value pattern), not the nameplate gated on a bool — a
        // throttled or DR-scaled heater reports its true draw, including
        // the commanded-zero case (0 W).
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.heater_power_w,
            tk::HEATER_POWER_W,
            self.heater_draw_w,
        );
        // I²R cell heating on the last step — the only pack heating the
        // electrical model produces.
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.ohmic_loss_w,
            tk::OHMIC_LOSS_W,
            self.ohmic_loss_w,
        );
        let charge_derate = self.charge_derate_factor();
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.charge_derate,
            tk::CHARGE_DERATE,
            charge_derate,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.discharge_ceiling_w,
            tk::DISCHARGE_CEILING_W,
            self.discharge_ceiling_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.cc_cv_derate,
            tk::CC_CV_DERATE,
            self.cc_cv_derating,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.v2l_active,
            tk::V2L_ACTIVE,
            if self.v2l_active { 1.0 } else { 0.0 },
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.v2l_power_kw,
            tk::V2L_POWER_KW,
            self.v2l_power_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.capacity_fade_pct,
            tk::CAPACITY_FADE_PCT,
            self.degradation.capacity_fade_fraction() * 100.0,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.away_charge_power_kw,
            tk::AWAY_CHARGE_POWER_KW,
            self.away_charge_actual_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.capacity_kwh,
            tk::CAPACITY_KWH,
            self.battery_capacity_j,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.capacity_kwh_rated,
            tk::CAPACITY_KWH_RATED,
            self.battery_capacity_j_rated,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.fuel_economy_kwh_per_mi,
            tk::FUEL_ECONOMY_KWH_PER_MI,
            // The reporting unit is kWh/mi; the held value is J/m (SI),
            // converted once here.
            uom::si::f64::Energy::new::<uom::si::energy::joule>(
                self.fuel_economy_j_per_m
                    * uom::si::f64::Length::new::<uom::si::length::mile>(1.0)
                        .get::<uom::si::length::meter>(),
            )
            .get::<uom::si::energy::kilowatt_hour>(),
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.drive_shortfall_kwh,
            tk::DRIVE_SHORTFALL_KWH,
            self.drive_shortfall_j,
        );
        let dr_power_fraction = self.dr_power_fraction();
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.dr_power_fraction,
            tk::DR_POWER_FRACTION,
            dr_power_fraction,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.dr_level,
            tk::DR_LEVEL,
            dr_level_code(self.dr_level),
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.reactive_power_kvar,
            tk::REACTIVE_POWER_KVAR,
            self.reactive_power_var,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.der1547_vv_q_pu,
            tk::DER1547_VV_Q_PU,
            self.der1547_vv_q_pu,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.der1547_vw_limit_pu,
            tk::DER1547_VW_LIMIT_PU,
            self.der1547_vw_limit_pu,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.q_source,
            tk::Q_SOURCE,
            self.q_source,
        );

        #[cfg(feature = "observe")]
        tracing::debug!(
            effective_wall_j_per_m = self.fuel_economy_j_per_m,
            battery_capacity_j = self.battery_capacity_j,
            battery_capacity_j_rated = self.battery_capacity_j_rated,
            capacity_fade_pct = self.degradation.capacity_fade_fraction() * 100.0,
            charging_efficiency = self.charging_efficiency,
            "EV runtime: effective wall-to-wheels fuel economy diagnostic",
        );
    }

    /// Usable pack capacity [kWh]: rated × SOH × the reversible
    /// temperature derate — the same factored layering as the stationary
    /// Battery (`capacity_j = capacity_kwh_nominal × derate`,
    /// battery/mod.rs): the degradation fade stays temperature-independent
    /// (see the `deg_const` notes on why both branches' reversible
    /// temperature scaling lives at the equipment layer), and the
    /// temperature-capacity contraction — a cold pack holds less charge,
    /// Smith 2017 Eq. 3's d0 model, the NREL SSC d0 Arrhenius the
    /// Battery's default derate carries — applies exactly once.
    ///
    /// Called at each step (the pack temperature moves every step) and at
    /// the degradation day boundary (the SOH moves daily). SOC is
    /// stored-energy over usable capacity, so the BMS reading of a
    /// warming/cooling pack moves with the divisor — the physical
    /// behavior a real BMS reports.
    fn refresh_usable_capacity(&mut self) {
        let soh = 1.0 - self.degradation.capacity_fade_fraction();
        let derate = self.capacity_derate_model.evaluate(self.battery_temp_c);
        self.battery_capacity_j = self.battery_capacity_j_rated * soh * derate;
    }

    /// Degradation-adjusted pack capacity (J) — `rated × SOH`, the
    /// temperature-independent rating (the EV's counterpart of the
    /// Battery's `capacity_j_nominal`). The charging-LUT c-rate divisor
    /// uses this, never the live usable capacity, which moves with the
    /// pack temperature (the reversible derate). The driver's seed
    /// (`actor_seed`) uses the rated capacity: it is a build parameter.
    fn degradation_adjusted_capacity_j(&self) -> f64 {
        self.battery_capacity_j_rated * (1.0 - self.degradation.capacity_fade_fraction())
    }

    fn update_degradation(&mut self, env: &EnvironmentState, dt_s: f64) -> crate::Result<()> {
        // OCHRE Battery.py:315-346: calculate_degradation() runs *before*
        // degradation_data.append() so the midnight timestep belongs to the
        // *next* day's degradation window.  HARES mirrors this ordering:
        // the day-boundary check and update_daily() run *before* the current
        // step's rainflow.push() and degradation.accumulate().
        let current_day = {
            use chrono::Datelike;
            env.current_time.date_naive().num_days_from_ce()
        };
        if current_day != self.last_daily_update_day {
            self.degradation
                .update_daily(&self.u_neg_table, &self.rainflow)?;

            // Feed the aged state of health back into the usable pack
            // capacity so runtime SOC arithmetic (driving, charging, V2L/V2G)
            // reflects the degraded pack. Mirrors the Battery model's daily
            // update `capacity_kwh_nominal = capacity_kwh_rated * SOH`
            // (battery/mod.rs). Without this the EV would move SOC using the
            // undegraded divisor, understating range loss and charge duration.
            self.refresh_usable_capacity();
            let soh = 1.0 - self.degradation.capacity_fade_fraction();
            if !(self.battery_capacity_j > 0.0 || soh <= 0.0) {
                return Err(HaresError::InvariantViolation {
                    check_name: "ev_battery_capacity_kwh_underflow".to_string(),
                    value: self.battery_capacity_j,
                    tolerance: 0.0,
                });
            }

            self.degradation.reset_day_tracking(self.soc);
            self.rainflow.reset_daily();
            self.last_daily_update_day = current_day;
        }

        let cell_temp_k = self.battery_temp_c + 273.15;
        let v_oc = self.ocv_table.voltage_at_soc(self.soc);
        self.rainflow.push(self.soc);
        self.degradation
            .accumulate(dt_s, cell_temp_k, v_oc, self.soc)?;
        Ok(())
    }

    /// The shared pack-electrical view of this EV's topology.
    fn pack_electrical(&self) -> crate::pack_electrical::PackElectrical {
        crate::pack_electrical::PackElectrical {
            n_series: self.n_series,
            n_parallel: self.n_parallel,
            cell_resistance_ohm: self.cell_resistance_ohm,
        }
    }

    /// Resolve one step of charging physics: heater gate, charge demand,
    /// discharge export, supply-cap allocation with the priority rule,
    /// and the DR multiplier on the allocated AC total.
    ///
    /// Alignment with the stationary Battery's architecture:
    ///
    /// - **Heater gate** — activates on pack temperature alone whenever the
    ///   vehicle is connected with an energized supply: charging, idle, or
    ///   discharging (Battery precedent: the heater protects cells from
    ///   freezing regardless of charge/discharge demand — Tesla PW3 Heat
    ///   Mode practice). The pre-fix gate required charge demand, so a
    ///   pack whose charging was derated to zero by the plating cutoff
    ///   could not be preconditioned by any configuration while the heater
    ///   still billed energy — dead exactly when needed. The discharge-side
    ///   floor bound is enforced inside `compute_discharge` (at the floor
    ///   both the export and the heater stop). `Disconnected` stays
    ///   drift-only; a de-energized home bus and an uncommanded away
    ///   charger both remove the supply.
    /// - **Heater placement** — a pack-side DC load (HV PTC, as in real
    ///   EVs), not an AC-side pad heater like the stationary Battery's.
    ///   While connected, the charger's import covers it (the BMS raise),
    ///   so the pack nets zero in the heater-only state and the port
    ///   carries the charger's AC input alone in every state — import when
    ///   charging or covering the heater, export when discharging. The
    ///   heater never discharges the pack while plugged in.
    /// - **Supply cap & priority** — the bound on the charger's AC input is
    ///   `min(rating, dispatched power_limit)` at home (the away branch
    ///   uses the away charger's commanded rating), covering charging plus
    ///   the heater's AC-equivalent. The priority rule swaps exactly at
    ///   `min_charge_temp_c`: below it charging is physically zero and
    ///   warming the pack is the only path to ever charging, so the heater
    ///   takes the bound; above it charging draws first and the heater
    ///   takes the remainder — the heater never consumes dispatch budget
    ///   that charging could have used, so a dispatched limit can never
    ///   produce a heater-monopolized blackout. A *commanded*
    ///   `power_setpoint_w` is a total-draw bound: the heater is carved
    ///   out within the command and the charge leg receives the remainder,
    ///   so the vehicle never draws more than its dispatch commands — with
    ///   one documented exception: a `DeadlineGuarantee` ready-by deadline
    ///   may raise the charge demand above the command (the setpoint is a
    ///   soft floor under that priority), and then the supply-bound rule
    ///   governs the allocation.
    /// - **DR** — the fraction is a multiplier on the allocated AC total
    ///   (charge leg + heater AC-equivalent), exactly as the code has
    ///   always applied it to charge power; never a term inside the `min`
    ///   (the withdrawn ceiling form agrees with the multiplier only at
    ///   full demand and would silently weaken dispatch obedience in the
    ///   derated regime). A commanded zero (`GridEmergency`, or
    ///   `power_limit_w = 0`) zeroes the port.
    /// - **Explicit-Euler overshoot note** — the heater's per-step
    ///   temperature rise is bounded by `P·dt/C` (≈9 K at the 5 kW default,
    ///   480 kJ/K mass, 900 s steps): a thermostat duty cycle around the
    ///   threshold, bounded and stable at the simulation's design
    ///   resolution; coarser steps coarsen it the same way they coarsen
    ///   the ambient relaxation.
    fn run_charging_physics(
        &mut self,
        env: &EnvironmentState,
        dt: Duration,
        local_load_w: f64,
    ) -> crate::Result<ChargeStepPower> {
        // The live discharge ceiling, recomputed for publication (the
        // driver actor's dispatch votes read it). Published every step,
        // whatever the commanded leg: a vote is cast before the leg
        // resolves.
        self.discharge_ceiling_w = self.live_discharge_ceiling_w(dt, local_load_w);
        // The step-outcome capture is per step: the steps that do not
        // step the layer publish the run state instead.
        self.der1547_step_outcome = None;

        // An unavailable period zeroing the EV's rows (`Vacancy` or
        // `Power Outage`, the `electric_vehicle_charging` and
        // `electric_vehicle_discharging` table rows) leaves the vehicle
        // idle for the step: no charge leg, no discharge leg, no pack
        // heater. An HPXML `Power Outage` is OpenStudio-HPXML's end-use
        // convention, not a bus state, so this gates beside the bus gate
        // below rather than replacing it.
        if env.unavailable_periods.zeroes_electric_vehicle() {
            tracing::debug!(
                connection = ?self.connection_state,
                "the step's unavailable periods zero the EV's rows: the \
                 vehicle is idle for the step"
            );
            if let Some(controller) = &mut self.der1547 {
                controller.note_inactive_step();
            }
            return Ok(ChargeStepPower {
                charge_leg_ac_w: 0.0,
                heater_draw_w: 0.0,
                export_ac_w: 0.0,
                pre_grid_support_injection_w: 0.0,
                is_discharge: false,
            });
        }
        let charge_derate = self.charge_derate_factor();

        // Discharge leg: a negative setpoint at home with V2G/V2L enabled.
        let discharge_leg = self.commanded_discharge_leg();

        // Heater gate (see the method doc).
        let heater_eligible = self.heater_power_w > 0.0
            && self.battery_temp_c <= self.heater_threshold_c
            && match self.connection_state {
                // At home the EVSE supply is the bus: charging, idle, or
                // discharging (the vehicle itself keeps an islanded bus
                // energized). A de-energized bus removes the supply.
                EvConnectionState::HomePluggedIn => {
                    discharge_leg.is_some() || env.grid.bus_energized(self.electrical_bus_id())
                }
                // Away: the only modeled supply is the commanded away
                // charger.
                EvConnectionState::AwayPluggedIn => self.away_charger_power_w > 0.0,
                // Contact open: drift only.
                EvConnectionState::Disconnected => false,
            };
        let heater_desired_dc_w = if heater_eligible {
            self.heater_power_w
        } else {
            0.0
        };
        let heater_ac_eq_w = heater_desired_dc_w / self.charging_efficiency.max(0.01);

        if let Some(leg) = discharge_leg {
            let (mut export_ac_w, heater_dc_w) =
                self.compute_discharge(leg, dt, heater_desired_dc_w, local_load_w);

            // The configured grid-code layer (grid-connected export
            // surface): the abnormal-condition trip tables, the
            // frequency-droop (frequency-Watt) function and the
            // return-to-service delay apply to the export leg's
            // grid-connected interchange. On a utility-outage step the
            // outage model's contract governs instead: the layer is
            // bypassed (its timers reset, a latched trip waits on the
            // enter-service windows): the export leg can be the island's
            // source and is never tripped off its own island. The charge
            // leg is the vehicle's load-side behavior and never trips; a
            // storage profile's frequency response still governs it at home (see
            // the charge leg below). An unconfigured layer warns once on
            // the first excursion it declines to govern.
            // The availability input is the export the delivered power is
            // already under: the resolved leg's own budget (its rating,
            // the pack's energy above the leg's floor, and the pack
            // heater's priority draw) with the demand response fraction
            // applied. The dispatch vote's pack-wide ceiling is the min
            // across the enabled legs because a vote may resolve to
            // either; the layer is stepped after the leg resolves, so the
            // bound is that leg's, or a smaller sibling's rating would
            // bind the droop below the export the model is delivering.
            // The stationary battery's availability input carries the
            // same deliverable-bound composition.
            let export_budget_w =
                self.leg_discharge_budget_w(leg, dt, heater_desired_dc_w, local_load_w);
            let droop_availability_w = export_budget_w * self.dr_power_fraction();
            // A storage profile's frequency response may drive the export
            // leg into absorption (the AS/NZS stage-two charge ramp): the
            // floor is the negative deliverable charge bound, the pack's
            // own derated charge ceiling (the configured charging-curve LUT
            // or the temperature ramp) capped by SOC headroom, the charger's
            // input ceiling, and demand response. Profiles without a
            // charge-leg response floor at zero injection, so their export
            // function never becomes a load; a signed Volt-Watt charging
            // request needs the same floor.
            let needs_charge_floor = self.der1547.as_ref().is_some_and(|c| {
                c.governs_charge() || c.tables().volt_watt.is_some_and(|curve| curve.p2_pu < 0.0)
            });
            let charge_floor_w = if needs_charge_floor {
                let evse_rating_w = self.effective_charge_ceiling_w();
                let capability_w = self.derated_charge_ceiling_w(evse_rating_w, charge_derate)?;
                -(capability_w
                    .min(self.charge_input_ceiling_w())
                    .min(self.charge_headroom_w(dt))
                    * self.dr_power_fraction())
            } else {
                0.0
            };
            let droop_floor_w = if self.der1547.as_ref().is_some_and(|c| c.governs_charge()) {
                charge_floor_w
            } else {
                0.0
            };
            let bus_id = self.electrical_bus_id();
            let utility_up = !env.grid.grid_outage();
            let v_pu = env.grid.bus_voltage_pu(bus_id);
            let der_charge_rating_w = self.der_charge_rating_w();
            let der_active_rating_w = self.der_active_rating_w;
            let pre_grid_support_injection_w = -export_ac_w;
            let mut vw_limit_pu = 0.0;
            match &mut self.der1547 {
                Some(controller) => {
                    // `compute_discharge` returns the port's sign
                    // (negative = export); the controller's contract is
                    // injection space (positive = export), negated here.
                    let outcome = controller.step(
                        v_pu,
                        env.grid.frequency_hz,
                        dt.as_secs_f64(),
                        utility_up,
                        -export_ac_w,
                        droop_availability_w,
                        droop_floor_w,
                    )?;
                    let volt_watt_ceiling_w = if utility_up {
                        controller.volt_watt_ceiling_w(v_pu, dt.as_secs_f64(), der_charge_rating_w)
                    } else {
                        None
                    };
                    vw_limit_pu = volt_watt_ceiling_w
                        .map_or(0.0, |ceiling_w| ceiling_w / der_active_rating_w);
                    if outcome.tripped {
                        export_ac_w = 0.0;
                    } else {
                        let p_ref_w = match volt_watt_ceiling_w {
                            Some(ceiling_w) => compose_power_reference_w(
                                outcome.p_ref_w,
                                ceiling_w,
                                PowerWindow {
                                    available_w: droop_availability_w,
                                    floor_w: charge_floor_w,
                                },
                            ),
                            None => outcome.p_ref_w,
                        };
                        if p_ref_w != -export_ac_w {
                            // The reference governs whenever it differs from
                            // the model's own output, even when the droop's net
                            // adjustment is zero (a zero pre-disturbance anchor
                            // holds injection at zero). When the droop is
                            // inactive the layer returns the model's output
                            // bitwise, so the nominal path is untouched.
                            export_ac_w = -p_ref_w;
                        }
                    }
                    self.der1547_step_outcome = Some(outcome);
                }
                None => {
                    let v = env.grid.bus_voltage_pu(self.electrical_bus_id());
                    let f = env.grid.frequency_hz;
                    let excursion = env.grid.bus_energized(self.electrical_bus_id())
                        && crate::der1547::Der1547Controller::excursion_present(
                            v,
                            f,
                            env.grid.nominal_frequency_hz,
                        );
                    if excursion && !self.der1547_unconfigured_in_excursion {
                        self.der1547_unconfigured_excursions += 1;
                        if !self.der1547_unconfigured_warned {
                            self.der1547_unconfigured_warned = true;
                            tracing::warn!(
                                ev = %self.descriptor.name,
                                bus_voltage_pu = v,
                                grid_frequency_hz = f,
                                "EV export inverter has no der_1547 trip \
                                 tables configured: the grid-code voltage and \
                                 frequency response layer is inactive and the \
                                 export rides the excursion as a pinned source; \
                                 configure `der_1547` to enable it"
                            );
                        }
                    }
                    self.der1547_unconfigured_in_excursion = excursion;
                }
            }
            self.der1547_vw_limit_pu = vw_limit_pu;

            if export_ac_w > 0.0 {
                // The droop drove the export leg into absorption (the
                // AS/NZS stage-two charge ramp): the inverter is now
                // charging, so the step is accounted on the charge leg. The
                // discharge leg's net-rate formula
                // (`-(-P_ac/eta + heater)`) assumes an export and would
                // credit the pack `P_ac/eta` rather than `P_ac * eta`,
                // over-charging the SOC by `1/eta^2`. Above the plating
                // cutoff the charge leg has supply priority, so the heater
                // receives only the charger input the absorption leaves.
                let eta = self.charging_efficiency.max(0.01);
                let charger_limit_w = self.charge_input_ceiling_w() * self.dr_power_fraction();
                let heater_ac_w = (heater_dc_w / eta).min((charger_limit_w - export_ac_w).max(0.0));
                return Ok(ChargeStepPower {
                    charge_leg_ac_w: export_ac_w,
                    heater_draw_w: heater_ac_w * eta,
                    export_ac_w: 0.0,
                    pre_grid_support_injection_w,
                    is_discharge: false,
                });
            }

            return Ok(ChargeStepPower {
                charge_leg_ac_w: 0.0,
                heater_draw_w: (heater_dc_w),
                export_ac_w,
                pre_grid_support_injection_w,
                is_discharge: true,
            });
        }

        // No export leg conducts this step: the charge leg runs. It is the
        // vehicle's load-side behavior and never trips, but EN 50549-1,
        // custom, and AS/NZS storage profiles govern it at home. The seam
        // advances their shared pre-disturbance latch and clears it for the
        // IEEE profiles, exactly as an inactive step does.

        // Charger capability bound: one effective ceiling derived from the
        // connection and level (home EVSE rating, the away charger bounded
        // by the vehicle's rated power, or zero while disconnected).
        let evse_rating_w = self.effective_charge_ceiling_w();

        let (charge_demand_w, deadline_raise_active, charge_capability_w) = self
            .compute_charging_power_w(
                env.civil_time(),
                dt,
                charge_derate,
                evse_rating_w,
                heater_ac_eq_w,
            )?;

        // Supply bound on the charger's AC input: `min(rating, dispatched
        // power_limit)` at home; the away charger's rating away (the away
        // site's EVSE is not dispatched through the home's power_limit).
        let supply_bound_w = self.charge_input_ceiling_w();
        // A commanded `power_setpoint_w` (including a commanded 0.0) is a
        // total-draw bound on charge + heater AC-equivalent — UNLESS a
        // `DeadlineGuarantee` ready-by deadline raised the charge demand
        // above the command (the setpoint is a soft floor under that
        // priority, a pinned contract): then the supply-bound priority
        // rule governs and the total may legitimately exceed the command.
        let commanded_total_w = self
            .power_setpoint_w
            .filter(|sp| *sp >= 0.0)
            .filter(|_| !deadline_raise_active)
            .map(|sp| supply_bound_w.min(sp.max(0.0)));
        let total_bound_w = commanded_total_w.unwrap_or(supply_bound_w);
        // Within a binding command the heater is carved out first and the
        // charge leg receives the remainder (the vehicle never draws more
        // than its dispatch commands); within the supply bound charging
        // draws first and the heater takes the remainder.
        let setpoint_binding = commanded_total_w.is_some_and(|c| c < supply_bound_w);

        let (charge_ac_w, heater_ac_w) = if self.battery_temp_c <= self.min_charge_temp_c {
            // Below the plating cutoff charging is physically zero; warming
            // the pack is the only path to ever charging.
            let h = heater_ac_eq_w.min(total_bound_w);
            (0.0, h)
        } else if setpoint_binding {
            let h = heater_ac_eq_w.min(total_bound_w);
            let c = charge_demand_w.min((total_bound_w - h).max(0.0));
            (c, h)
        } else {
            // Supply-bound: charging draws first, the heater takes the
            // remainder — the heater never takes budget charging could use.
            let c = charge_demand_w.min(total_bound_w);
            let h = heater_ac_eq_w.min((total_bound_w - c).max(0.0));
            (c, h)
        };

        // DR multiplier on the allocated AC total.
        let dr = self.dr_power_fraction();
        let mut charge_ac_w = charge_ac_w * dr;
        let mut heater_ac_w = heater_ac_w * dr;
        let charge_headroom_w = self.charge_headroom_w(dt);
        let home = self.connection_state == EvConnectionState::HomePluggedIn;
        let utility_up = home && !env.grid.grid_outage();
        let bus_id = self.electrical_bus_id();
        let v_pu = env.grid.bus_voltage_pu(bus_id);
        let der_charge_rating_w = self.der_charge_rating_w();
        let der_active_rating_w = self.der_active_rating_w;
        let pre_grid_support_injection_w = -charge_ac_w;
        let mut vw_limit_pu = 0.0;
        if let Some(controller) = &mut self.der1547 {
            // The charge floor composes pack capability, SOC headroom, the
            // charger input bound, and demand response. Under a binding
            // PowerSetpoint the heater keeps its priority allocation; under
            // the ordinary supply bound the adjusted charge leg has priority
            // and the heater takes the remaining supply, up to its request.
            let total_limit_w = total_bound_w * dr;
            let mut charge_floor_w = charge_capability_w
                .min(supply_bound_w)
                .min(charge_headroom_w)
                * dr;
            if setpoint_binding {
                charge_floor_w = charge_floor_w.min((total_limit_w - heater_ac_w).max(0.0));
            }
            let model_charge_ac_w = charge_ac_w;
            let p_normal_w = -charge_ac_w;
            let p_ref_w = if home
                && (controller.tables().volt_var.is_some()
                    || controller.tables().volt_watt.is_some())
            {
                // Reactive export conducts on idle and charging steps too,
                // so its protection cannot wait for an active discharge
                // command. The charge leg itself remains load-side: an
                // export trip does not curtail it, and an export-only
                // profile's frequency response does not govern it. Home
                // outage steps also run the controller's reset/return-to-
                // service contract instead of preserving a stale disturbance.
                let mut outcome = controller.step(
                    v_pu,
                    env.grid.frequency_hz,
                    dt.as_secs_f64(),
                    utility_up,
                    p_normal_w,
                    0.0,
                    -charge_floor_w,
                )?;
                let governs_charge = controller.governs_charge();
                let p_ref_w = if outcome.tripped {
                    if governs_charge {
                        // The export trip does not disable the independent
                        // charge leg's frequency response.
                        let p_ref_w = controller.droop_charge_reference_w(
                            env.grid.frequency_hz,
                            utility_up,
                            p_normal_w,
                            -charge_floor_w,
                        );
                        outcome.fw_adj_pu = controller.state().last_fw_adj_pu;
                        p_ref_w
                    } else {
                        p_normal_w
                    }
                } else if governs_charge {
                    outcome.p_ref_w
                } else {
                    p_normal_w
                };
                if !governs_charge {
                    controller.note_inactive_step();
                    outcome.fw_adj_pu = 0.0;
                }
                self.der1547_step_outcome = Some(outcome);
                p_ref_w
            } else {
                controller.droop_charge_reference_w(
                    env.grid.frequency_hz,
                    utility_up,
                    p_normal_w,
                    -charge_floor_w,
                )
            };
            let p_ref_w = if utility_up {
                match controller.volt_watt_ceiling_w(v_pu, dt.as_secs_f64(), der_charge_rating_w) {
                    Some(ceiling_w) => {
                        vw_limit_pu = ceiling_w / der_active_rating_w;
                        compose_power_reference_w(
                            p_ref_w,
                            ceiling_w,
                            PowerWindow {
                                available_w: 0.0,
                                floor_w: -charge_floor_w,
                            },
                        )
                    }
                    None => p_ref_w,
                }
            } else {
                p_ref_w
            };
            charge_ac_w = (-p_ref_w).clamp(0.0, charge_floor_w);
            if !setpoint_binding && charge_ac_w != model_charge_ac_w {
                heater_ac_w = (heater_ac_eq_w * dr).min((total_limit_w - charge_ac_w).max(0.0));
            }
        }
        self.der1547_vw_limit_pu = vw_limit_pu;
        Ok(ChargeStepPower {
            charge_leg_ac_w: charge_ac_w,
            heater_draw_w: heater_ac_w * self.charging_efficiency.max(0.01),
            export_ac_w: 0.0,
            pre_grid_support_injection_w,
            is_discharge: false,
        })
    }

    /// Apply the resolved power to SOC and pack temperature — one unified
    /// equation for every connection state:
    ///
    /// `dT = (Q_I2R + Q_heater − UA·(T − T_ambient)) · dt / C`
    ///
    /// Pack heating is I²R through the cell resistance only (the shared
    /// `pack_electrical` solve). A model that injects the charger's AC→DC
    /// conversion loss `(1−η)·P` into the pack — ~1.15 kW at Level 2
    /// against a ~480 kJ/K mass — drives packs to 165–281 °C and the
    /// Arrhenius degradation fit out of its domain; conversion losses
    /// dissipate in the charger's power electronics, not the cells.
    /// The Bernardi reversible-entropic term `I·T·(dU/dT)` is omitted: at
    /// Level 2 currents it is ~1.7 W against ~10 W ohmic (both dwarfed by
    /// ~110 W of UA loss and the kilowatt-class heater in the regime this
    /// model matters for) — a documented modeling boundary, not a
    /// silently-held approximation. Drive energy heats the pack at its
    /// equivalent discharge current through the same solve — the
    /// discharge-side instance of the same loss-attribution rule.
    fn apply_soc_and_thermal(&mut self, dt: Duration, step: &ChargeStepPower, ambient_c: f64) {
        let dt_s = dt.as_secs_f64().max(MIN_TIMESTEP_HOURS * 3600.0);
        let eta = self.charging_efficiency.max(0.01);
        let heater_dc_w = step.heater_draw_w;

        // Pack-side net rate — what the cells actually gain or lose
        // through their terminals. While connected the charger's raised
        // import covers the heater, so the net rate is exactly the charge
        // leg's DC credit — the heater never slows SOC gain while plugged
        // in (the additional-load identity); during discharge the pack
        // supplies the export conversion plus the heater's unconverted
        // DC draw.
        //
        // The same quantity is the I²R basis. The heater current crosses
        // the cell internal resistance only on discharge, where the pack
        // is its source; while connected the heater is a parallel DC load
        // on the charger bus and its current never passes through the
        // cells, so it must not enter the ohmic solve — its heat reaches
        // the pack through the thermal equation instead. Feeding the
        // heater-inclusive bus draw to the solve would count the heater's
        // current as cell heating while SOC nets it out of the pack: two
        // pictures of the same state that cannot both be true (the
        // D2 loss-attribution class — one effect, attributed once).
        let net_dc_w = if step.is_discharge {
            let export_dc_w = -step.export_ac_w / eta;
            -(export_dc_w + heater_dc_w)
        } else {
            step.charge_leg_ac_w * eta
        };

        // SOC via the pack-side net rate. A fully-degraded pack (SOH ≤ 0,
        // usable capacity 0) cannot store energy — the same guard the
        // stationary Battery applies — and degradation tracking still
        // continues (it updates SOH and must not be skipped).
        if self.battery_capacity_j > 0.0 {
            self.soc = (self.soc + net_dc_w * dt_s / self.battery_capacity_j).clamp(0.0, 1.0);
        }
        self.pack_net_charge_w = net_dc_w;

        // Drive energy dispatched since the last step: the SOC debit
        // already happened at signal time; apply the I²R heat at the trip's
        // equivalent discharge current over this step (the driver actor
        // dispatches `EvDrive` per step, so the equivalent power is
        // `pending/dt_hours`).
        let drive_dc_w = if self.pending_drive_j > 0.0 {
            let p = self.pending_drive_j / dt_s;
            self.pending_drive_j = 0.0;
            p
        } else {
            0.0
        };

        // I²R through the shared solve on the cells' net DC power (the
        // drive draw is a terminal current like the charge leg — drives
        // happen while disconnected, so the two never co-occur).
        let cell_ocv = self.ocv_table.voltage_at_soc(self.soc);
        let solved = self
            .pack_electrical()
            .solve(cell_ocv, net_dc_w - drive_dc_w);
        self.ohmic_loss_w = solved.ohmic_loss_w;

        // Unified lumped thermal equation.
        let q_in_w = self.ohmic_loss_w + step.heater_draw_w;
        let q_loss_w = self.ua_w_per_k * (self.battery_temp_c - ambient_c);
        self.battery_temp_c += (q_in_w - q_loss_w) * dt_s / self.thermal_mass_j_per_k;
    }

    /// Operating mode from the pack-side net charge rate and the export
    /// leg — never the port total alone — keyed on **exact signs**, the
    /// same exactness the mode-flow guard's zero test enforces (`is_zero()`
    /// is an exact match on 0.0, `hares-types/src/equipment.rs`). A
    /// "treat-as-nothing" tolerance here would classify sub-threshold
    /// power as `Off` while the published electric flow carries the
    /// actual value, and Rule 2 (Off forbids non-zero flows) would fail
    /// the dwelling step — the taper limit is a continuum
    /// `(soc_limit − soc) · capacity / dt / η`, so a landing that rounds
    /// even one ULP short of the target produces a nonzero charge leg
    /// inside (0, 1e-9] kW, reachable from ordinary charging.
    ///
    /// A charger-fed preconditioning pack (charge leg zero, heater
    /// drawing, charger import raised to the heater's AC-equivalent)
    /// nets exactly zero and reports `Heating`; a pack-fed
    /// preconditioning pack (a commanded V2L/V2G export curtailed to
    /// zero — e.g. a GridEmergency DR event — while the discharge-side
    /// heater draws from the pack) nets negative with a zero port and
    /// reports `Standby`: the vehicle is energized and connected but
    /// exchanges nothing at the port, the same label the stationary
    /// Battery reports for a commanded-zero discharge — the only
    /// guard-valid label, because the pack-side draw is port-invisible
    /// by design (a pack-side DC load, never a port flow), so no active
    /// mode's nonzero-flow requirement can be satisfied honestly.
    /// `Discharging` keys on the export leg, not the pack net: a negative
    /// net from the heater alone is internal preconditioning, not a
    /// grid-facing discharge. An EV commanded to vars at zero real power
    /// is genuinely active (the inverter is exchanging reactive power —
    /// standby var support, a normal smart-inverter mode) and reports
    /// `On`; all-zero flows report `Off`.
    ///
    /// `Heating` reuse boundary: the variant's into-zone meaning applies to
    /// zoned equipment; the EV carries `zone: None` (pack outdoors/garage,
    /// no zone coupling) and produces thermal output at the equipment level
    /// only — the dwelling-level zone classifiers are zone-guarded and
    /// never see it. Giving the EV a zone would put a preconditioning pack
    /// into those classifiers while emitting no zone thermal power; that
    /// invariant is documented here so the change is not made casually.
    fn classify_mode(
        net_charge_w: f64,
        export_ac_w: f64,
        heater_draw_w: f64,
        reactive_var: f64,
    ) -> OperatingMode {
        if net_charge_w > 0.0 {
            OperatingMode::Charging
        } else if export_ac_w < 0.0 {
            OperatingMode::Discharging
        } else if heater_draw_w > 0.0 {
            if net_charge_w >= 0.0 {
                OperatingMode::Heating
            } else {
                OperatingMode::Standby
            }
        } else if reactive_var != 0.0 {
            OperatingMode::On
        } else {
            OperatingMode::Off
        }
    }
}

impl Ev {
    /// Builds the serialized checkpoint payload from the live vehicle state.
    fn checkpoint(&self) -> EvCheckpoint {
        let home = self.connection_state == EvConnectionState::HomePluggedIn;
        let heater_supplied = home
            || (self.connection_state == EvConnectionState::AwayPluggedIn
                && self.away_charger_power_w > 0.0);
        EvCheckpoint {
            soc: self.soc,
            connection_state: self.connection_state,
            away_charger_power_w: self.away_charger_power_w,
            // A checkpoint normalizes outputs its restored connection
            // cannot supply without rewriting the live last-step outcome.
            active_power_w: if home { self.active_power_w } else { 0.0 },
            power_limit_w: self.power_limit_w,
            power_setpoint_w: self.power_setpoint_w,
            power_setpoint_min_soc: self.power_setpoint_min_soc,
            power_setpoint_max_soc: self.power_setpoint_max_soc,
            dr_level: self.dr_level,
            dr_duration_remaining_s: self.dr_duration_remaining_s,
            soc_target: self.soc_target,
            soc_target_min: self.soc_target_min,
            soc_target_max: self.soc_target_max,
            battery_temp_c: self.battery_temp_c,
            ready_soc: self.ready_soc,
            ready_by_hour: self.ready_by_hour,
            ready_by_soc: self.ready_by_soc,
            v2l_enabled: self.v2l_enabled,
            v2l_soc_reserve: self.v2l_soc_reserve,
            v2l_max_discharge_w: self.v2l_max_discharge_w,
            v2g_enabled: self.v2g_enabled,
            v2g_soc_reserve: self.v2g_soc_reserve,
            v2g_max_discharge_w: self.v2g_max_discharge_w,
            degradation: self.degradation.clone(),
            rainflow: self.rainflow.clone(),
            last_daily_update_day: self.last_daily_update_day,
            q_setpoint_var: self.q_setpoint_var,
            q_setpoint_source: self.q_setpoint_source,
            power_factor: self.power_factor,
            reactive_mode: self.reactive_mode,
            charger_capacity_va: self.charger_capacity_va,
            inverter_priority_override: self.inverter_priority_override,
            drive_shortfall_j: self.drive_shortfall_j,
            pending_drive_j: self.pending_drive_j,
            reactive_power_var: if home { self.reactive_power_var } else { 0.0 },
            heater_draw_w: if heater_supplied {
                self.heater_draw_w
            } else {
                0.0
            },
            reactive_online: self.reactive_online,
            q_source: self.q_source,
            v2l_active: home && self.v2l_active,
            v2l_power_w: if home { self.v2l_power_w } else { 0.0 },
            away_charge_actual_w: self.away_charge_actual_w,
            last_mode: if home {
                self.last_mode
            } else {
                OperatingMode::Off
            },
            der1547: self.der1547.as_ref().map(Der1547Controller::snapshot),
            der1547_unconfigured_excursions: self.der1547_unconfigured_excursions,
            der1547_unconfigured_warned: self.der1547_unconfigured_warned,
            der1547_unconfigured_in_excursion: self.der1547_unconfigured_in_excursion,
        }
    }

    /// Validates a decoded checkpoint and applies it to the live vehicle.
    ///
    /// Every validation runs before any mutation, so a rejected checkpoint
    /// leaves the live inverter, pack state and controller exactly as they
    /// were. Shared by checkpoint restore and `Preserve` continuity.
    fn apply_checkpoint(&mut self, cp: EvCheckpoint) -> crate::Result<()> {
        // Validate the live DER payload before anything mutates: a rejected
        // checkpoint leaves the live inverter, pack state and controller
        // exactly as they were.
        let owner = self.descriptor.name.as_str();
        if !(cp.power_factor.is_finite() && cp.power_factor > 0.0 && cp.power_factor <= 1.0) {
            return Err(HaresError::Equipment(format!(
                "{owner}: EV checkpoint power_factor {} is not a displacement power \
                 factor in (0, 1]",
                cp.power_factor
            )));
        }
        if cp.q_setpoint_var.is_some_and(|q_var| !q_var.is_finite()) {
            return Err(HaresError::Equipment(format!(
                "{owner}: EV checkpoint q_setpoint_var {:?} is not a finite \
                 reactive-power setpoint",
                cp.q_setpoint_var
            )));
        }
        let reactive_authority_valid = match cp.reactive_mode {
            ReactiveControlMode::ExternalQ => {
                cp.q_setpoint_var.is_some()
                    && matches!(
                        cp.q_setpoint_source,
                        Q_SOURCE_REACTIVE_SETPOINT | Q_SOURCE_POWER_SETPOINT
                    )
            }
            ReactiveControlMode::Automatic | ReactiveControlMode::PowerFactor => {
                cp.q_setpoint_var.is_none() && cp.q_setpoint_source == 0
            }
        };
        if !reactive_authority_valid {
            return Err(HaresError::Equipment(format!(
                "{owner}: EV checkpoint reactive authority is inconsistent: mode \
                 {:?}, q_setpoint_var {:?}, q_setpoint_source {}",
                cp.reactive_mode, cp.q_setpoint_var, cp.q_setpoint_source
            )));
        }
        if !(cp.charger_capacity_va.is_finite() && cp.charger_capacity_va > 0.0) {
            return Err(HaresError::Equipment(format!(
                "{owner}: EV checkpoint charger_capacity_va {} VA is not a finite \
                 positive apparent-power rating",
                cp.charger_capacity_va
            )));
        }
        let checkpoint_active_rating_w = enabled_export_rating_w(
            cp.v2g_enabled,
            cp.v2g_max_discharge_w,
            cp.v2l_enabled,
            cp.v2l_max_discharge_w,
        );
        if !(checkpoint_active_rating_w.is_finite() && checkpoint_active_rating_w >= 0.0) {
            return Err(HaresError::Equipment(format!(
                "{owner}: EV checkpoint active-power rating ({checkpoint_active_rating_w} W) \
                 is not a finite non-negative export rating"
            )));
        }
        if cp.der1547.is_some() && cp.charger_capacity_va < checkpoint_active_rating_w {
            return Err(HaresError::Equipment(format!(
                "{owner}: EV checkpoint charger_capacity_va {} VA is below the \
                 active-power rating ({checkpoint_active_rating_w} W) required by the \
                 grid-code layer",
                cp.charger_capacity_va
            )));
        }
        let der1547 = match cp.der1547 {
            Some(snapshot) => {
                let settings = snapshot.settings.to_settings();
                config::validate_der_capability(cp.v2g_enabled, cp.v2l_enabled, &settings, owner)?;
                let mut controller = Der1547Controller::new(
                    &settings,
                    Der1547Technology::EnergyStorage,
                    DerRating {
                        p_max_w: checkpoint_active_rating_w,
                        s_rated_va: cp.charger_capacity_va,
                    },
                    owner,
                    self.service_nominal_freq_hz,
                )?;
                controller.restore_snapshot(snapshot, owner)?;
                Some(controller)
            }
            None => None,
        };
        let volt_var_configured = der1547
            .as_ref()
            .is_some_and(|controller| controller.tables().volt_var.is_some());
        let q_source_valid = if cp.reactive_online {
            cp.q_source
                == reactive_q_source_code(
                    cp.reactive_mode,
                    cp.q_setpoint_source,
                    cp.power_factor,
                    volt_var_configured,
                )
        } else {
            cp.q_source == 0.0
        };
        if !q_source_valid {
            return Err(HaresError::Equipment(format!(
                "{owner}: EV checkpoint reactive source {} is inconsistent with mode {:?} \
                 and reactive-online state {}",
                cp.q_source, cp.reactive_mode, cp.reactive_online
            )));
        }
        self.soc = cp.soc;
        self.connection_state = cp.connection_state;
        self.away_charger_power_w = cp.away_charger_power_w;
        self.active_power_w = cp.active_power_w;
        self.power_limit_w = cp.power_limit_w;
        self.power_setpoint_w = cp.power_setpoint_w;
        self.power_setpoint_min_soc = cp.power_setpoint_min_soc;
        self.power_setpoint_max_soc = cp.power_setpoint_max_soc;
        self.dr_level = cp.dr_level;
        self.dr_duration_remaining_s = cp.dr_duration_remaining_s;
        self.soc_target = cp.soc_target;
        self.soc_target_min = cp.soc_target_min;
        self.soc_target_max = cp.soc_target_max;
        self.battery_temp_c = cp.battery_temp_c;
        // The heater draw is checkpointed and restored verbatim (the same
        // lossless pattern the reactive flow uses): its basis, the
        // charge-leg/heater split of the port total, is transient step
        // state, not derivable at restore, and zeroing it would pair the
        // restored `Heating` mode (which `classify_mode` only ever
        // produces with a nonzero draw) with a zero heater column while
        // the port total still carries the heater's AC-equivalent, a
        // state no live step publishes. `heater_active` is derived from
        // the restored draw (draw > 0), the pairing the step's own
        // value-carrying telemetry contract makes canonical (active
        // exactly when drawing).
        self.heater_draw_w = cp.heater_draw_w;
        self.heater_active = cp.heater_draw_w > 0.0;
        self.ready_soc = cp.ready_soc;
        self.ready_by_hour = cp.ready_by_hour;
        self.ready_by_soc = cp.ready_by_soc;
        self.v2l_enabled = cp.v2l_enabled;
        self.v2l_soc_reserve = cp.v2l_soc_reserve;
        self.v2l_max_discharge_w = cp.v2l_max_discharge_w;
        self.v2g_enabled = cp.v2g_enabled;
        self.v2g_soc_reserve = cp.v2g_soc_reserve;
        self.v2g_max_discharge_w = cp.v2g_max_discharge_w;
        self.der_active_rating_w = checkpoint_active_rating_w;
        self.degradation = cp.degradation;
        self.rainflow = cp.rainflow;
        self.last_daily_update_day = cp.last_daily_update_day;
        self.q_setpoint_var = cp.q_setpoint_var;
        self.q_setpoint_source = cp.q_setpoint_source;
        self.set_power_factor(cp.power_factor);
        self.reactive_mode = cp.reactive_mode;
        self.reactive_online = cp.reactive_online;
        self.charger_capacity_va = cp.charger_capacity_va;
        self.inverter_priority_override = cp.inverter_priority_override;
        self.drive_shortfall_j = cp.drive_shortfall_j;
        self.pending_drive_j = cp.pending_drive_j;
        self.last_mode = cp.last_mode;
        // The grid-code layer restores the live configuration the
        // checkpoint was taken under (profile, run state and voltage-response
        // filters), or removes the layer when the checkpoint carries none.
        self.der1547 = der1547;
        // The previous target's transient outcome belongs to its own step,
        // not to the checkpoint being restored.
        self.der1547_step_outcome = None;
        self.der1547_unconfigured_excursions = cp.der1547_unconfigured_excursions;
        self.der1547_unconfigured_warned = cp.der1547_unconfigured_warned;
        self.der1547_unconfigured_in_excursion = cp.der1547_unconfigured_in_excursion;

        // `battery_capacity_j` is static config set by `init`, not
        // stored in the checkpoint (the caller must call `init` before
        // `load_state`). Recompute the usable capacity from the rated
        // capacity, the restored SOH, and the restored pack temperature's
        // derate so SOC arithmetic resumes with the aged, thermally-scaled
        // divisor. Mirrors Battery::load_state (battery/mod.rs).
        self.refresh_usable_capacity();

        // The V2L columns are checkpointed and restored verbatim (the
        // same lossless pattern as the heater draw and reactive flow): the
        // step keys `v2l_active` on dispatch **presence** (a negative
        // setpoint latched with V2L/V2G enabled), not on the computed
        // export, so it stays true at the reserve floor and under export
        // DR while the export computes to exactly zero, and the mode is
        // `Off` in those corners (zero pack net rate). Deriving either
        // column from checkpointed state (`last_mode`, the port sign)
        // therefore diverges from the saved state exactly where the
        // dwelling's islanding reads them: `island_source_available`
        // gates on both the dispatch-presence flag and the delivered
        // export, so a faithful restore needs both columns verbatim;
        // this corner is what proved the earlier `last_mode` derivation
        // unfaithful.
        self.v2l_active = cp.v2l_active;
        self.v2l_power_w = cp.v2l_power_w;
        // The away session's actual intake is checkpointed and restored
        // verbatim (the same lossless pattern): it is the charge-side
        // counterpart of `v2l_power_w`, the documented way away charging
        // is observed (`AWAY_CHARGE_POWER_KW`), and its basis (the away
        // charge leg) is not derivable at restore (the away state
        // publishes zero port power, so no checkpointed column
        // reconstructs it). Leaving it zeroed would misreport an active
        // away session as drawing nothing until the next step recomputes
        // the leg, the same restored-state-disagrees-with-saved-state
        // family the heater draw, reactive flow, and V2L dispatch state
        // fixes closed.
        self.away_charge_actual_w = cp.away_charge_actual_w;
        // The ohmic loss and pack-side net rate are step outcomes the
        // next step recomputes from live state; the heater draw and the
        // reactive flow are step-published values restored verbatim (the
        // lossless pattern; see the comments at their restore sites).
        // The step keys the reactive computation on the **inverter leg**:
        // the charge/export conversion only, because the DC-fed pack
        // heater is resistive and produces no vars and consumes no kVA
        // headroom, and that basis is not derivable at restore (the
        // heater draw that splits the port total into leg + heater
        // AC-equivalent is transient step state). Recomputing over the
        // restored port total (the heater-inclusive basis) would
        // attribute the heater's watts to the inverter: inflating the
        // power-factor baseline in idle preconditioning (vars from a
        // resistive load) and zeroing the kVA headroom a commanded
        // q-setpoint needs at a bound-binding session. The verbatim
        // restore keeps the published (mode, flows) pair both
        // guard-valid and faithful to the step-published values.
        self.reactive_power_var = cp.reactive_power_var;
        self.ohmic_loss_w = 0.0;
        self.pack_net_charge_w = 0.0;
        self.q_source = cp.q_source;
        self.der1547_vv_q_pu = 0.0;
        self.der1547_vw_limit_pu = 0.0;

        self.write_telemetry();
        self.core_output = {
            CoreOutput {
                flows: CoreFlows {
                    electric_w: Some(ElectricPower::Bidirectional(self.active_power_w)),
                    reactive_power_var: Some(self.reactive_power_var),
                    fuel_w: None,
                    thermal_output_w: None,
                    sensible_cooling_w: None,
                    latent_cooling_w: None,
                },
                state: CoreState {
                    operating_mode: Some(self.last_mode),
                    soc: Soc::try_from(self.soc).ok(),
                    speed_index: None,
                    setpoint_c: None,
                },
                performance: CorePerformance::default(),
            }
        };
        // A restore lands on a fresh step boundary; any coordinated-site
        // scratch is per-step runtime state and must not survive it.
        self.site_export_allowance_w = f64::INFINITY;
        self.local_net_w = None;
        Ok(())
    }
}

impl Equipment for Ev {
    fn writes_only_declared_ports(&self) -> bool {
        true
    }

    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        vec![
            hares_types::ResolvedParameter::new(
                "battery_capacity_j",
                self.battery_capacity_j_rated,
                hares_types::Unit::Joule,
            ),
            hares_types::ResolvedParameter::new(
                "max_charging_power_w",
                self.rated_power_w,
                hares_types::Unit::Watt,
            ),
        ]
    }

    /// Applies a live DER reconfiguration atomically: the apparent-power
    /// rating and the grid-code profile are validated in full before anything
    /// mutates, so a rejected request leaves the pack state, the controller
    /// and every live field as they were.
    fn update_der(&mut self, update: &DerUpdate) -> crate::Result<bool> {
        let owner = self.descriptor.name.as_str();
        update.validate(self.der1547.as_ref(), owner)?;
        let capacity_va = update
            .inverter_capacity_va
            .unwrap_or(self.charger_capacity_va);
        // Only a surviving grid-code controller needs the apparent rating
        // to cover the export rating. The legacy clamp also runs below it.
        let retains_der = match &update.der_1547 {
            None => self.der1547.is_some(),
            Some(None) => false,
            Some(Some(_)) => true,
        };
        if retains_der && capacity_va < self.der_active_rating_w {
            return Err(HaresError::Equipment(format!(
                "{owner}: a DER update requires an inverter_capacity_va that is \
                 finite and at least the active-power rating ({} W), got {capacity_va} VA",
                self.der_active_rating_w
            )));
        }
        if let Some(Some(settings)) = &update.der_1547 {
            config::validate_der_capability(self.v2g_enabled, self.v2l_enabled, settings, owner)?;
        }
        let rating = self.der_rating(capacity_va);
        let mut controller = self.der1547.clone();
        match &update.der_1547 {
            None => {
                if let Some(live) = controller.as_mut() {
                    live.set_rating(rating, owner)?;
                }
            }
            Some(None) => controller = None,
            Some(Some(settings)) => {
                let installed = match controller.as_mut() {
                    Some(live) => {
                        live.reconfigure(settings, rating, owner)?;
                        None
                    }
                    None => Some(Der1547Controller::new(
                        settings,
                        Der1547Technology::EnergyStorage,
                        rating,
                        owner,
                        self.service_nominal_freq_hz,
                    )?),
                };
                if let Some(installed) = installed {
                    controller = Some(installed);
                }
            }
        }
        let changed = self.charger_capacity_va != capacity_va || self.der1547 != controller;
        self.charger_capacity_va = capacity_va;
        self.der1547 = controller;
        if changed {
            self.refresh_reactive_source();
        }
        Ok(changed)
    }

    fn resolved_der(&self) -> Option<ResolvedDer1547> {
        self.der1547.as_ref().map(|controller| {
            let mut resolved = controller.resolved();
            resolved.inverter_priority = self.resolved_inverter_priority();
            resolved
        })
    }

    fn inverter_capacity_va(&self) -> Option<f64> {
        Some(self.charger_capacity_va)
    }

    fn descriptor(&self) -> &EquipmentDescriptor {
        &self.descriptor
    }

    fn ports(&self) -> &[PortDeclaration] {
        &self.ports
    }

    fn init(&mut self, config: &EquipmentConfig, env: &EnvironmentState) -> crate::Result<()> {
        self.ready_by_power_warned = false;
        self.warnings.clear();
        self.init_typed(config, env)?;
        crate::config::stamp_electrical_bus(&mut self.ports, config)?;
        Ok(())
    }

    fn drain_warnings(&mut self, out: &mut Vec<Warning>) {
        out.append(&mut self.warnings);
    }

    fn has_active_discharge_leg(&self) -> bool {
        self.commanded_discharge_leg().is_some()
    }

    fn ev_connection_state(&self) -> Option<EvConnectionState> {
        Some(self.connection_state)
    }

    fn set_site_export_allowances(
        &mut self,
        allowances: EquipmentSiteExportAllowances,
    ) -> crate::Result<()> {
        let budget_w = allowances.max_ac_export_w;
        if budget_w.is_nan() || budget_w < 0.0 {
            return Err(HaresError::Control(format!(
                "EV site export allowance must be non-negative or +inf, got {budget_w}"
            )));
        }
        if let Some(local_net_w) = allowances.local_net_w
            && !local_net_w.is_finite()
        {
            return Err(HaresError::Control(format!(
                "EV site local net must be finite, got {local_net_w}"
            )));
        }
        self.site_export_allowance_w = budget_w;
        self.local_net_w = allowances.local_net_w;
        Ok(())
    }

    fn is_island_source_capable(&self) -> bool {
        // A vehicle with a V2L or V2G leg can hold the home bus during an
        // outage; a plain charging vehicle cannot.
        self.v2l_enabled || self.v2g_enabled
    }

    fn supports_bidirectional_power(&self) -> bool {
        // V2G (grid export) is a bidirectional capability distinct from
        // V2L: a V2G vehicle can export to the grid, while a V2L-only
        // vehicle backs the home bus during an outage without exporting.
        // `BusTopology` rejects a V2G vehicle here with the specific
        // bidirectional message and rejects a V2L-only vehicle through
        // `is_island_source_capable`, since neither can be modeled on a
        // sub-bus.
        self.v2g_enabled
    }

    fn island_source_available(&self) -> bool {
        // An EV plugged in at home and actually delivering V2L/V2G export is
        // a source that can hold the home bus energized during a utility
        // outage. A merely plugged-in EV is NOT counted — most EVSEs cannot
        // island a home, and HARES only dispatches EV discharge on explicit
        // (negative) setpoints. Nor is a commanded-but-delivering-nothing
        // discharge counted: a setpoint the SOC floor or a DR shed curtailed
        // to zero watts produces no energy, and an island held by it runs
        // every load on phantom power. The check mirrors the stationary
        // Battery's: the last step's delivered export is positive (the
        // dispatch is producing, not merely latched), the pack sits above
        // the commanded leg's effective discharge floor (a pack at its
        // reserve cannot give another watt), and DR is not commanding a
        // full shed. Uses the previous step's delivery, so EV-driven
        // islanding takes effect one step after export begins and collapses
        // the first step delivery stops.
        let soc_above_floor = self
            .commanded_discharge_leg()
            .is_some_and(|leg| self.soc > self.effective_discharge_floor(leg));
        matches!(self.connection_state, EvConnectionState::HomePluggedIn)
            && self.v2l_active
            && self.v2l_power_w > 0.0
            && soc_above_floor
            && self.dr_power_fraction() > 0.0
    }

    fn update_control(&mut self, _env: &EnvironmentState) -> OperatingMode {
        // Mode is a step outcome, keyed on the pack-side net charge rate
        // (see `classify_mode`): the control phase runs between steps, so
        // the last computed mode is the honest report — re-deriving it
        // from port power here would misclassify a preconditioning pack
        // (charge leg zero, heater drawing) as Charging.
        self.last_mode
    }

    fn step(
        &mut self,
        env: &EnvironmentState,
        dt: Duration,
        ports: &mut PortSlots,
    ) -> std::result::Result<(), HaresError> {
        let ambient_c = env.weather.outdoor_temp_c;
        // The usable capacity moves with the pack temperature every step
        // (the reversible derate) and with SOH at day boundaries.
        self.refresh_usable_capacity();
        self.der1547_vv_q_pu = 0.0;
        self.der1547_vw_limit_pu = 0.0;
        self.q_source = 0.0;
        self.reactive_online = false;
        let local_net_w = self
            .local_net_w
            .unwrap_or_else(|| ports.electrical.net_active_w());
        let power_result = self.run_charging_physics(env, dt, local_net_w);
        // Site allowances are one-step dispatch scratch, not persistent
        // limits. Clear them on both success and error after the physics
        // that reads them has finished.
        self.site_export_allowance_w = f64::INFINITY;
        self.local_net_w = None;
        let mut power = power_result?;

        // Grid outage (de-energized home bus): the EVSE has no supply, so
        // charging and battery preconditioning stop — gated at the control
        // decision (WH precedent; the heater gate already excludes a dead
        // bus, this re-zeroing keeps the charge leg honest too). V2L/V2G
        // *discharge* is NOT gated: the EV is then a source (it can island
        // the home — see `island_source_available`). Islanded homes keep an
        // energized bus, so charging from on-site backup remains possible.
        // See docs/outage-behavior.md.
        if self.connection_state == EvConnectionState::HomePluggedIn
            && !power.is_discharge
            && !env.grid.bus_energized(self.electrical_bus_id())
        {
            power.charge_leg_ac_w = 0.0;
            power.heater_draw_w = 0.0;
        }

        let availability = BusAvailability::of(&env.grid, self.electrical_bus_id());
        let mut full_charge_leg_ac_w = power.charge_leg_ac_w;

        // Islanded charge clamp: no phantom island import during an outage.
        // While the utility is out and the bus is energized (an island a
        // battery, a generator or this EV's own discharge holds), there is
        // no grid to import from: every watt of charge must come from
        // on-site generation surplus. The clamp reads the same local net as
        // dispatch (negative = surplus), including PV the coordinated
        // pipeline has prepared but not yet committed to the ports. The
        // legacy fallback is the live port net. An 11.5 kW EVSE on a 5 kW
        // island charges at the surplus, not at the rating with the deficit
        // booked as unserved. Away charging is off-site and unaffected; a
        // dead bus is handled by the gate above; the discharge leg carries
        // no charge leg, so it passes through untouched.
        if self.connection_state == EvConnectionState::HomePluggedIn
            && power.charge_leg_ac_w > 0.0
            && env.grid.grid_outage()
            && env.grid.bus_energized(self.electrical_bus_id())
        {
            let visible_surplus_w = (-local_net_w).max(0.0);
            // The coordinator's local net already carries scaled loads and
            // prepared PV. Compare the full-step command with the equivalent
            // full-step surplus, then scale the capped command exactly once.
            // Keeping the capped full-step value also gives the unserved
            // split the same demand the port and pack actually serve.
            let full_surplus_w = visible_surplus_w / availability.fraction();
            full_charge_leg_ac_w = full_charge_leg_ac_w.min(full_surplus_w);
            power.charge_leg_ac_w = availability.served(full_charge_leg_ac_w);
        }

        match self.connection_state {
            EvConnectionState::HomePluggedIn => {
                let bus_id = self.electrical_bus_id();
                let bus_energized = env.grid.bus_energized(bus_id);
                let eta = self.charging_efficiency.max(0.01);
                let mut full_export_ac_w = power.export_ac_w;
                let der_tripped = match (&self.der1547, self.der1547_step_outcome) {
                    (Some(_), Some(outcome)) => outcome.tripped,
                    (Some(controller), None) => controller.state().tripped,
                    (None, _) => false,
                };
                // Utility-connected reactive response requires the grid (not
                // an outage island), an energized bus, and an online inverter.
                // A tripped inverter never leaks VARs; the legacy path keeps
                // its outage island V2L reactive behaviour, gated on the
                // trip latch as well.
                let utility_connected = !env.grid.grid_outage() && bus_energized;
                let response_online = utility_connected
                    && !der_tripped
                    && !env.unavailable_periods.zeroes_electric_vehicle();
                let legacy_online = (power.is_discharge || bus_energized) && !der_tripped;

                let voltage_response = self.voltage_response_configured();
                let resolved_priority = self.resolved_inverter_priority();
                let va_circle_active = self.va_circle_active();
                let mut volt_var_request_var = None;
                if self.reactive_mode == ReactiveControlMode::Automatic && response_online {
                    let p_injection_desired_w = if power.is_discharge {
                        -full_export_ac_w
                    } else {
                        -full_charge_leg_ac_w
                    };
                    // Active-power curtailment to zero must not trip the
                    // nighttime gate when the inverter had pre-response active
                    // throughput; a negative-p2 charge request from idle is
                    // active too.
                    let volt_var_active_p_w = if p_injection_desired_w != 0.0 {
                        p_injection_desired_w
                    } else {
                        power.pre_grid_support_injection_w
                    };
                    volt_var_request_var = self.der1547.as_mut().and_then(|controller| {
                        controller.volt_var_request_var(
                            env.grid.bus_voltage_pu(bus_id),
                            dt.as_secs_f64(),
                            volt_var_active_p_w,
                        )
                    });
                }
                let mut reactive = ReactiveStep {
                    online: response_online,
                    volt_var_request_var,
                    held_q_var: None,
                };
                if va_circle_active && reactive.online {
                    let s_rated_va = self.charger_capacity_va;
                    if s_rated_va > 0.0 {
                        let p_desired_bus_w = if power.is_discharge {
                            full_export_ac_w
                        } else {
                            full_charge_leg_ac_w
                        };
                        let p_desired_injection_w = -p_desired_bus_w;
                        let q_request_var =
                            self.reactive_request_var(p_desired_injection_w, volt_var_request_var)?;
                        let p_ceiling_w = pre_commit_active_ceiling_w(
                            p_desired_injection_w,
                            q_request_var,
                            s_rated_va,
                            resolved_priority,
                        );
                        if p_ceiling_w != p_desired_injection_w {
                            if resolved_priority == InverterPriority::Cpf {
                                reactive.held_q_var = Some(
                                    enforce_apparent_power_circle(
                                        p_desired_injection_w,
                                        q_request_var,
                                        s_rated_va,
                                        resolved_priority,
                                    )
                                    .1,
                                );
                            } else if self.uses_power_factor_baseline() {
                                reactive.held_q_var = Some(q_request_var);
                            }
                            let p_ceiling_bus_w = -p_ceiling_w;
                            if power.is_discharge {
                                full_export_ac_w = p_ceiling_bus_w;
                                power.export_ac_w = p_ceiling_bus_w;
                            } else {
                                full_charge_leg_ac_w = p_ceiling_bus_w;
                                power.charge_leg_ac_w = p_ceiling_bus_w;
                            }
                        }
                    }
                }
                let full_active_power_w = if power.is_discharge {
                    full_export_ac_w
                } else {
                    full_charge_leg_ac_w + power.heater_draw_w / eta
                };
                let switchover_unserved_w = availability.unserved(full_active_power_w.max(0.0));
                if bus_energized {
                    // The pack, heater, and port all consume or deliver the
                    // same step-average energy. The charge leg's islanded
                    // clamp already capped and scaled it; scale the other legs here.
                    power.heater_draw_w = availability.served(power.heater_draw_w);
                    power.export_ac_w = availability.served(power.export_ac_w);
                }
                self.v2l_active = power.is_discharge;
                self.v2l_power_w = if power.is_discharge {
                    -power.export_ac_w
                } else {
                    0.0
                };

                // Billing rule: the port carries the charger's AC input
                // alone in every state — import when charging or covering
                // the heater (the BMS raise), export when discharging. The
                // pack-side heater is not an AC-side load, so it adds no
                // port power of its own.
                let full_inverter_leg_w = if power.is_discharge {
                    full_export_ac_w
                } else {
                    full_charge_leg_ac_w
                };
                self.active_power_w = if bus_energized {
                    availability.served(full_active_power_w)
                } else {
                    full_active_power_w
                };

                self.away_charge_actual_w = 0.0;

                // Reactive power: smart-inverter var control (IEEE 1547-2018 /
                // SAE J3072). Both the power-factor baseline and the kVA
                // headroom clamp key on the *inverter leg* — the charge/
                // discharge conversion — never the heater-inclusive port
                // total: a PTC pack heater is resistive and DC-fed, not
                // inverter-coupled, so it produces no vars and consumes no
                // inverter kVA headroom (the same inverter-leg keying the
                // stationary Battery uses, where its port P adds the
                // standby and cell-heater loads on top). A de-energized bus
                // produces no vars either — a commanded q-setpoint cannot
                // be served by a dead EVSE.
                let legacy_reactive = !voltage_response
                    && resolved_priority == InverterPriority::Watt
                    && reactive.held_q_var.is_none()
                    && reactive.volt_var_request_var.is_none();
                let mode_online = if legacy_reactive {
                    legacy_online
                } else {
                    reactive.online
                };
                let q_var = if !mode_online {
                    0.0
                } else if legacy_reactive {
                    let q = self.compute_reactive_var(full_inverter_leg_w);
                    if bus_energized {
                        availability.served(q)
                    } else {
                        q
                    }
                } else {
                    let requested_q_var = if let Some(q_var) = reactive.held_q_var {
                        q_var
                    } else {
                        self.reactive_request_var(
                            -full_inverter_leg_w,
                            reactive.volt_var_request_var,
                        )?
                    };
                    let s_va = self.charger_capacity_va;
                    let q_max = reactive_headroom_var(s_va, full_inverter_leg_w);
                    let q = requested_q_var.clamp(-q_max, q_max);
                    if bus_energized {
                        availability.served(q)
                    } else {
                        q
                    }
                };
                self.reactive_online = mode_online;
                self.q_source = if mode_online {
                    self.live_reactive_q_source()
                } else {
                    0.0
                };
                self.der1547_vv_q_pu = if reactive.online
                    && self.reactive_mode == ReactiveControlMode::Automatic
                {
                    match reactive.volt_var_request_var {
                        Some(q) if self.charger_capacity_va > 0.0 => -q / self.charger_capacity_va,
                        _ => 0.0,
                    }
                } else {
                    0.0
                };
                // A V2G discharge export is a source, never switchover-
                // unserved load. A dead bus keeps the legacy source command.
                self.reactive_power_var = q_var;

                ports.accumulate(&PortContribution::Electrical {
                    active_power_w: (self.active_power_w),
                    reactive_power_var: q_var,
                    bus_id,
                    switchover_unserved_w,
                })?;
            }
            EvConnectionState::AwayPluggedIn => {
                // Away charging: no V2L/V2G, no residential port contribution
                // (an office car park must not appear on the home meter). The
                // away charger supplies both the charge leg and the heater
                // off-site; the heater's energy appears in no dwelling
                // energy balance — the load genuinely is off-site.
                // `away_charge_actual_w` keeps its documented meaning:
                // the actual charge intake after taper, never the rating,
                // and never overloaded with heater draw — the heater draw
                // is observable through `HEATER_POWER_W`.
                self.v2l_active = false;
                self.v2l_power_w = 0.0;
                self.active_power_w = 0.0;
                self.reactive_power_var = 0.0;
                self.away_charge_actual_w = power.charge_leg_ac_w;
            }
            EvConnectionState::Disconnected => {
                // Contact open: no grid connection, Q must be 0, no supply
                // for the heater (thermal drift + drive I²R only, applied
                // by the unified equation below).
                self.active_power_w = 0.0;
                self.away_charge_actual_w = 0.0;
                self.v2l_active = false;
                self.v2l_power_w = 0.0;
                self.reactive_power_var = 0.0;
            }
        }
        if let Some(controller) = &mut self.der1547 {
            controller.volt_var_track_delivered(self.reactive_power_var);
        }

        // The heater ran exactly when it drew power — "active but drawing
        // nothing" is unrepresentable.
        self.heater_active = power.heater_draw_w > 0.0;
        // The actual post-cap draw is step state: telemetry, the pack
        // netting (already applied via `power`), and checkpointing all read
        // this field.
        self.heater_draw_w = power.heater_draw_w;

        self.apply_soc_and_thermal(dt, &power, ambient_c);
        // Re-refresh after the thermal update: the published pair
        // (`CAPACITY_KWH`, `BATTERY_TEMP_C`) must be self-consistent — the
        // capacity the telemetry reports must be the one the reported
        // temperature implies. The SOC arithmetic above correctly used the
        // step-start divisor (the energy moved under the conditions that
        // held when it moved); this refresh is for publication and the
        // next step's arithmetic.
        self.refresh_usable_capacity();
        self.update_degradation(env, dt.as_secs_f64())?;
        self.write_telemetry();
        self.last_mode = match self.connection_state {
            // The away arm contributes nothing to the dwelling: zero port
            // contribution and zero CoreOutput flows — an off-site load must
            // not enter the dwelling's electrical summary (which feeds BMS
            // dispatch through `EnvironmentState.electrical`). The mode/flow
            // guard requires the mode to agree with those flows, so the
            // away mode is `Off`, the dwelling-side truth (the pre-fix
            // output column behaved identically). Away charging remains
            // observable through `AWAY_CHARGE_POWER_KW` and the heater
            // through `HEATER_POWER_W`.
            EvConnectionState::AwayPluggedIn => OperatingMode::Off,
            _ => Self::classify_mode(
                self.pack_net_charge_w,
                power.export_ac_w,
                power.heater_draw_w,
                self.reactive_power_var,
            ),
        };
        self.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Bidirectional(self.active_power_w)),
                reactive_power_var: Some(self.reactive_power_var),
                fuel_w: None,
                thermal_output_w: None,
                sensible_cooling_w: None,
                latent_cooling_w: None,
            },
            state: CoreState {
                operating_mode: Some(self.last_mode),
                soc: Soc::try_from(self.soc).ok(),
                speed_index: None,
                setpoint_c: None,
            },
            performance: CorePerformance::default(),
        };

        // Advance the DR duration once per step, at the step's end: the
        // duration names the steps the event covers, so the step whose
        // interval it covers stays curtailed and the release lands on the
        // next step's control pass.
        if let Some(remaining) = self.dr_duration_remaining_s.as_mut() {
            *remaining -= dt.as_secs_f64();
            if *remaining <= 0.0 {
                self.dr_level = DRLevel::Normal;
                self.dr_duration_remaining_s = None;
            }
        }

        Ok(())
    }

    fn telemetry(&self) -> &Telemetry {
        &self.telemetry
    }

    fn core_output(&self) -> &CoreOutput {
        &self.core_output
    }

    fn resolved_zip(&self) -> Option<ResolvedZip> {
        // Live runtime state: constant-power reactive-only ZIP carrying the
        // current effective power factor (config baseline, later mutated by
        // PowerFactorSetpoint) — mirrors `compute_reactive_var`'s baseline.
        // Real power is charging-strategy-controlled, never ZIP-scaled, so
        // the resolved regime is reactive-only.
        Some(ResolvedZip::reactive_only(ZipLoad::reactive_only(
            0.0,
            0.0,
            1.0,
            self.power_factor,
        )))
    }

    fn capture_continuity_state(&self) -> Option<crate::EquipmentContinuityState> {
        Some(continuity::capture(self))
    }

    fn apply_continuity_state(
        &mut self,
        state: &crate::EquipmentContinuityState,
    ) -> crate::Result<()> {
        continuity::apply(self, state)
    }

    fn actor_seed(&self) -> Option<crate::ActorSeed> {
        // A Manual EV registers no built-in driver: an external controller
        // owns every ControlSignal (the `BmsMode::Manual` contract). The EV
        // still publishes its pack preconditioning through
        // `Equipment::pack_preconditioning`, so a driver a caller registers
        // itself receives the same capability.
        if self.driver_mode == EvDriverMode::Manual {
            return None;
        }
        // The driver actor is the vehicle-use simulation (departures, trips,
        // SOC depletion), not just charging-schedule logic: every strategy,
        // `Immediate` included, needs it or the EV never leaves home, never
        // discharges, and so never has anything to charge back.
        Some(crate::ActorSeed::Ev {
            strategy: self.charging_strategy.clone(),
            plug_in_policy: self.plug_in_policy.clone(),
            // The rated capacity, a build parameter: the seed is compared
            // to decide whether a replacement keeps its driver, so it holds
            // configuration, never the pack's live or aged state (a
            // temperature-scaled value would also freeze one step's weather
            // into the driver's range-anxiety and needed-hours arithmetic).
            capacity_j: self.battery_capacity_j_rated,
            max_charge_w: self.home_evse_rating_w(),
            fuel_economy_j_per_m: self.fuel_economy_j_per_m,
            pack_preconditioning: self.pack_preconditioning(),
        })
    }

    fn pack_preconditioning(&self) -> Option<crate::PackPreconditioning> {
        // The single source of truth for EV pack preconditioning, read by
        // both the built-in driver seed and every metadata reader
        // (`Dwelling::actor_equipment`, `ev_driver_actor_for`) independent of
        // `driver_mode`: a Manual EV still publishes its capability to a
        // caller-registered driver.
        //
        // A charging-curve LUT bypasses the linear BMS temperature ramp in
        // `compute_charging_power_w`, so `charge_derate_at_threshold` from
        // that ramp does not describe the LUT's hold-temperature acceptance
        // rate. Omit the linear-ramp preconditioning shortcut when a LUT is
        // active so the driver stays on the conservative instantaneous
        // fallback instead of under-predicting charge time.
        self.charging_curve_lut.is_none().then(|| {
            crate::PackPreconditioning {
                heater_power_w: self.heater_power_w,
                pack_thermal_mass_j_per_k: self.thermal_mass_j_per_k,
                pack_ua_w_per_k: self.ua_w_per_k,
                heater_threshold_c: self.heater_threshold_c,
                // The derate the pack reaches once warmed to the heater
                // threshold: the hold-temperature charge capability the
                // driver's preconditioning estimate holds at. Zero when
                // the threshold sits at or below the plating cutoff, so
                // the estimate correctly falls back instead of promising
                // a charge the pack could never accept.
                charge_derate_at_threshold: crate::linear_temp_derate(
                    self.heater_threshold_c,
                    self.min_charge_temp_c,
                    self.full_power_temp_c,
                ),
                charging_efficiency: self.charging_efficiency,
            }
        })
    }

    fn save_state(&self) -> crate::Result<Vec<u8>> {
        try_save_versioned(&self.checkpoint(), Self::checkpoint_version(), "Ev")
    }

    fn save_rollback_state(&self) -> crate::Result<EquipmentRollback> {
        let extra = EvRollbackExtra {
            active_power_w: self.active_power_w,
            reactive_power_var: self.reactive_power_var,
            heater_draw_w: self.heater_draw_w,
            heater_active: self.heater_active,
            v2l_active: self.v2l_active,
            v2l_power_w: self.v2l_power_w,
            last_mode: self.last_mode,
            ohmic_loss_w: self.ohmic_loss_w,
            pack_net_charge_w: self.pack_net_charge_w,
            der1547_vv_q_pu: self.der1547_vv_q_pu,
            der1547_vw_limit_pu: self.der1547_vw_limit_pu,
        };
        Ok(crate::serial::save_core_rollback(
            self.save_state()?,
            &self.core_output,
            &self.telemetry,
            crate::serial::RollbackExtra::Ev(extra),
        ))
    }

    fn rollback_state(&mut self, state: &EquipmentRollback) -> ComponentRollback {
        crate::serial::rollback_core_snapshot(state, "Ev", self.descriptor().id, |snap| {
            let extra = snap.extra_ev("Ev", self.descriptor().id)?;
            self.load_state(&snap.checkpoint)?;
            self.active_power_w = extra.active_power_w;
            self.reactive_power_var = extra.reactive_power_var;
            self.heater_draw_w = extra.heater_draw_w;
            self.heater_active = extra.heater_active;
            self.v2l_active = extra.v2l_active;
            self.v2l_power_w = extra.v2l_power_w;
            self.last_mode = extra.last_mode;
            self.ohmic_loss_w = extra.ohmic_loss_w;
            self.pack_net_charge_w = extra.pack_net_charge_w;
            self.der1547_vv_q_pu = extra.der1547_vv_q_pu;
            self.der1547_vw_limit_pu = extra.der1547_vw_limit_pu;
            self.telemetry.clone_from(&snap.telemetry);
            self.core_output.clone_from(&snap.core_output);
            Ok(())
        })
    }

    fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
        let cp: EvCheckpoint = load_versioned(
            state,
            Self::checkpoint_version(),
            "Ev",
            self.descriptor().id,
        )?;
        self.apply_checkpoint(cp)
    }

    fn checkpoint_version() -> u32 {
        // v2: EvCheckpoint gained the reactive-control fields.
        // v3: `q_setpoint_var` became Option<f64> (None = no var override;
        //     Some(0.0) is a commanded zero).
        // v4: gained `drive_shortfall_j` (cumulative drive-energy
        //     shortfall accounting; see the EvDrive arm in apply_signal).
        // v5: gained `pending_drive_j` (drive energy awaiting its I²R
        //     thermal application on the next step) and `last_mode` (the
        //     step-outcome operating mode `update_control` reports); dropped
        //     `heater_active` (derived state — true exactly when the actual
        //     draw > 0, recomputed every step).
        // v6: gained `reactive_power_var` (the step-published reactive
        //     flow, restored verbatim — the inverter-leg basis it is
        //     computed on is not derivable from the checkpoint).
        // v7: gained `heater_draw_w` (the step-published heater draw,
        //     restored verbatim — the charge-leg/heater split of the port
        //     total is transient step state, not derivable at restore);
        //     `heater_active` is derived from the restored draw (draw > 0).
        // v8: gained `v2l_active`/`v2l_power_w` (the step-published V2L
        //     dispatch state and export, restored verbatim — the step keys
        //     the dispatch on presence, not the computed export, so a
        //     floor-held or DR-zeroed dispatch publishes dispatch-active
        //     with zero export and mode `Off`, which no checkpointed basis
        //     can derive; the floor-held corner proved the v7-era
        //     `last_mode` derivation unfaithful there).
        // v9: gained `away_charge_actual_w` (the step-published away
        //     session intake, restored verbatim — its basis, the away
        //     charge leg, is not derivable at restore because the away
        //     state publishes zero port power; the charge-side
        //     counterpart of `v2l_power_w`, completing the family).
        // v10: gained the IEEE 1547 layer's run state (der_1547 trip
        //     timers, trip latch, enter-service accumulation,
        //     frequency-droop latch) and the unconfigured layer's
        //     excursion counter and warn latch.
        // v11: the full live DER state: the apparent-power rating, the
        //     inverter-priority pin, the reactive control mode and published
        //     source, and the whole grid-code controller snapshot (profile, run state and
        //     voltage-response filters) in place of the run state alone, so
        //     a checkpoint taken after a live reconfiguration restores the
        //     inverter it was taken from.
        // v12: the reactive-online state alongside the published source, so an
        //     online unity-power-factor zero is distinguishable from a genuine
        //     offline zero when refreshing or validating the reactive authority.
        12
    }

    /// The pack's stored charge (J), on the Battery reporter's exact
    /// convention (`battery/mod.rs`: SOC × the nominal capacity): the
    /// fraction of the degradation-adjusted pack capacity
    /// (`degradation_adjusted_capacity_j`, rated × SOH) the SoC holds.
    ///
    /// Included: only the pack's charge. Excluded: the reversible
    /// temperature derate (the divisor here is temperature-independent,
    /// exactly as the Battery's reporter keys on `capacity_j_nominal` and
    /// never on the derated `capacity_j`, so a pack-temperature move cannot
    /// be miscounted as stored-energy motion across a step) and
    /// `pending_drive_j` (a commitment to a dispatched trip's I²R thermal
    /// application, not a store of energy: the SoC debit happened at the
    /// `EvDrive` signal, so this reading already reflects it).
    fn stored_energy_j(&self) -> Option<f64> {
        Some(self.soc * self.degradation_adjusted_capacity_j())
    }

    fn validate_signal(&self, signal: &hares_types::ControlSignal) -> crate::Result<()> {
        use hares_types::ensure_signal_supported;
        ensure_signal_supported(self.descriptor().control_capabilities, signal)?;
        match signal {
            hares_types::ControlSignal::EvDrive { .. }
                if self.connection_state != hares_types::EvConnectionState::Disconnected =>
            {
                return Err(hares_types::HaresError::Control(
                    "EvDrive rejected: EV must be Disconnected to drive".to_string(),
                ));
            }
            hares_types::ControlSignal::EvAwayCharge { .. }
                if self.connection_state != hares_types::EvConnectionState::AwayPluggedIn =>
            {
                return Err(hares_types::HaresError::Control(
                    "EvAwayCharge rejected: EV must be AwayPluggedIn".to_string(),
                ));
            }
            _ => {}
        }
        Ok(())
    }

    fn apply_signal(&mut self, signal: &ControlSignal) -> crate::Result<()> {
        match signal {
            ControlSignal::PowerSetpoint {
                active_power_w,
                reactive_power_var,
                min_soc,
                max_soc,
            } => {
                // The signal is W and VAR (SI); read with no conversion.
                // Validate the ENTIRE signal before mutating any state so a
                // rejected setpoint leaves no partial effect (e.g. an armed
                // q_setpoint from a signal whose active power was refused).
                if let Some(q) = reactive_power_var
                    && !q.is_finite()
                {
                    return Err(HaresError::Control(
                        "EV PowerSetpoint reactive_power_var must be finite".to_string(),
                    ));
                }
                // Self-contained guard (see EvDrive): a non-finite active
                // setpoint would silently disarm charging (`f64::max`
                // swallows NaN) or saturate v2g/v2l discharge to the
                // hardware maximum — battery, PV, and scheduled load all
                // guard this value at the arm level too.
                if !active_power_w.is_finite() {
                    return Err(HaresError::Control(format!(
                        "EV PowerSetpoint active_power_w must be finite, got {active_power_w}"
                    )));
                }
                // A non-finite SOC window would be silently substituted with
                // defaults downstream (`max(NaN)` returns the reserve, the
                // `min(NaN)` cap no-ops) — a requested constraint that
                // quietly never applies.
                if let Some(m) = min_soc
                    && !m.is_finite()
                {
                    return Err(HaresError::Control(format!(
                        "EV PowerSetpoint min_soc must be finite, got {m}"
                    )));
                }
                if let Some(m) = max_soc
                    && !m.is_finite()
                {
                    return Err(HaresError::Control(format!(
                        "EV PowerSetpoint max_soc must be finite, got {m}"
                    )));
                }
                if *active_power_w < 0.0 && !self.v2l_enabled && !self.v2g_enabled {
                    return Err(HaresError::Control(
                        "negative PowerSetpoint requires v2l_enabled or v2g_enabled".to_string(),
                    ));
                }
                if let Some(q) = reactive_power_var {
                    self.command_external_q(*q, Q_SOURCE_POWER_SETPOINT);
                }
                self.power_setpoint_w = Some(*active_power_w);
                self.power_setpoint_min_soc = *min_soc;
                self.power_setpoint_max_soc = *max_soc;
            }
            ControlSignal::PowerLimit { max_power_w, .. } => {
                self.power_limit_w = Some((*max_power_w).max(0.0));
            }
            ControlSignal::SOCTarget {
                target_soc,
                min_soc,
                max_soc,
            } => {
                // Self-contained guard (see EvDrive): `f64::clamp` propagates
                // NaN, which makes `soc >= soc_limit` compare false forever —
                // full-power charging toward an unreachable target; ±∞
                // would silently stand in as 1.0/0.0. The battery arm
                // rejects non-finite targets after clamping; match it before
                // storing.
                if !target_soc.is_finite() {
                    return Err(HaresError::Control(format!(
                        "EV SOCTarget target_soc must be finite, got {target_soc}"
                    )));
                }
                if let Some(m) = min_soc
                    && !m.is_finite()
                {
                    return Err(HaresError::Control(format!(
                        "EV SOCTarget min_soc must be finite, got {m}"
                    )));
                }
                if let Some(m) = max_soc
                    && !m.is_finite()
                {
                    return Err(HaresError::Control(format!(
                        "EV SOCTarget max_soc must be finite, got {m}"
                    )));
                }
                self.soc_target = Some((*target_soc).clamp(0.0, 1.0));
                self.soc_target_min = *min_soc;
                self.soc_target_max = *max_soc;
                // A fresh charge target supersedes any zero-power hold
                // dispatched during a prior idle window: without this clear,
                // `compute_charging_power_w` would keep consulting the
                // latched `power_setpoint_w` first and silently veto the
                // new target ("never charges" instead of "always charges").
                self.power_setpoint_w = None;
                self.power_setpoint_min_soc = None;
                self.power_setpoint_max_soc = None;
            }
            ControlSignal::ReactiveSetpoint { var } => {
                if !var.is_finite() {
                    return Err(HaresError::Control(
                        "EV ReactiveSetpoint var must be finite".to_string(),
                    ));
                }
                self.command_external_q(*var, Q_SOURCE_REACTIVE_SETPOINT);
            }
            ControlSignal::ReactiveModeRelease => {
                self.release_reactive_mode();
            }
            ControlSignal::PowerFactorSetpoint { power_factor } => {
                if !power_factor.is_finite() || *power_factor <= 0.0 || *power_factor > 1.0 {
                    return Err(HaresError::Control(
                        "EV PowerFactorSetpoint must be in (0, 1]".to_string(),
                    ));
                }
                self.set_power_factor(*power_factor);
                self.reactive_mode = ReactiveControlMode::PowerFactor;
                self.q_setpoint_var = None;
                self.q_setpoint_source = 0;
                self.refresh_reactive_source();
            }
            ControlSignal::InverterPriorityMode { priority } => {
                self.inverter_priority_override = Some(*priority);
            }
            ControlSignal::EvPlugIn { state } => {
                // Validate transitions: no direct home<->away
                match (self.connection_state, state) {
                    (EvConnectionState::HomePluggedIn, EvConnectionState::AwayPluggedIn)
                    | (EvConnectionState::AwayPluggedIn, EvConnectionState::HomePluggedIn) => {
                        return Err(HaresError::Control(
                            "EV cannot transition directly between HomePluggedIn and AwayPluggedIn; must disconnect first".to_string(),
                        ));
                    }
                    (from, to) if from == *to => {
                        // Same state -- no-op
                        return Ok(());
                    }
                    _ => {}
                }
                self.connection_state = *state;
                self.away_charger_power_w = 0.0;
                self.away_charge_actual_w = 0.0;
                if *state != EvConnectionState::HomePluggedIn {
                    // Leaving home takes reactive authority offline immediately.
                    // save_state derives the other outputs the restored
                    // connection cannot supply without rewriting this step's
                    // published outcome.
                    self.reactive_online = false;
                    self.q_source = 0.0;
                } else {
                    // A home plug-in restores reactive authority between
                    // steps unless the grid-code trip latch keeps it off.
                    let tripped = self
                        .der1547
                        .as_ref()
                        .is_some_and(|controller| controller.state().tripped);
                    self.reactive_online = !tripped;
                    self.refresh_reactive_source();
                }
                if *state == EvConnectionState::Disconnected {
                    self.ready_by_hour = None;
                    self.ready_by_soc = None;
                    // Disconnect ends the actor's charging session: drop any
                    // latched setpoint and target so the next plug-in — home
                    // or away — starts from the equipment's own configured
                    // defaults instead of whatever the previous session left
                    // behind. A latched zero-power hold would silently zero
                    // away charging (the away arm consults the same
                    // `power_setpoint_w`); a stale home-side `soc_target`
                    // would govern away charging by accident of whatever the
                    // home strategy last set, not by design. No caller or
                    // test relies on these surviving a plug cycle.
                    self.power_setpoint_w = None;
                    self.power_setpoint_min_soc = None;
                    self.power_setpoint_max_soc = None;
                    self.soc_target = None;
                    self.soc_target_min = None;
                    self.soc_target_max = None;
                }
            }
            ControlSignal::EvDrive { energy_j } => {
                if self.connection_state != EvConnectionState::Disconnected {
                    return Err(HaresError::Control(
                        "EvDrive rejected: EV must be Disconnected to drive".to_string(),
                    ));
                }
                // Self-contained guard: `apply_control_unchecked` bypasses the
                // central signal validation, and a non-finite or negative
                // energy would create SOC from nowhere (or poison every
                // downstream clamp).
                if !energy_j.is_finite() || *energy_j < 0.0 {
                    return Err(HaresError::Control(format!(
                        "EvDrive energy_j must be finite and >= 0, got {energy_j}"
                    )));
                }
                // The signal is J (SI); read with no conversion.
                let available_j = self.battery_capacity_j * self.soc;
                if *energy_j > available_j {
                    // A finite drive exceeding the pack's remaining energy is
                    // a physical situation — a trip longer than the
                    // vehicle's range — not an invalid value: deliver what
                    // the pack holds (SOC lands exactly at 0, never below)
                    // and account the undeliverable remainder as observable
                    // state (`DRIVE_SHORTFALL_KWH`), never as silently
                    // dropped mobility. The driver actor clamps its trip to
                    // the observed pack energy, so this path carries only
                    // the residual — a mid-trip capacity-fade step, or a
                    // driver with no live equipment observation. Invalid
                    // values (non-finite, negative) are still rejected
                    // loudly above; a rejected step would instead vanish
                    // into a dwelling warning string while the day's
                    // profile kept reporting the dispatched energy.
                    self.drive_shortfall_j += energy_j - available_j;
                    self.soc = 0.0;
                    // Only the delivered energy drives the pack — the I²R
                    // heat of a trip is proportional to the current that
                    // actually flowed.
                    self.pending_drive_j += available_j;
                } else {
                    self.soc = (self.soc - energy_j / self.battery_capacity_j).clamp(0.0, 1.0);
                    // The SOC debit happens here; the trip's I²R heat is
                    // applied over the next step at the equivalent
                    // discharge current (`pending_drive_j / dt_hours`),
                    // because the signal carries energy, not duration —
                    // and the driver dispatches one EvDrive per step.
                    self.pending_drive_j += energy_j;
                }
            }
            ControlSignal::EvAwayCharge { power_w } => {
                if self.connection_state != EvConnectionState::AwayPluggedIn {
                    return Err(HaresError::Control(
                        "EvAwayCharge rejected: EV must be AwayPluggedIn".to_string(),
                    ));
                }
                // Self-contained guard (see EvDrive): a non-finite or negative
                // charge power would silently no-op (`> 0.0` compares false)
                // instead of being reported.
                if !power_w.is_finite() || *power_w < 0.0 {
                    return Err(HaresError::Control(format!(
                        "EvAwayCharge power_w must be finite and >= 0, got {power_w}"
                    )));
                }
                self.away_charger_power_w = *power_w;
            }
            ControlSignal::EvSetReadyBy {
                departure_hour,
                target_soc,
            } => {
                // Self-contained guard (see EvDrive): these feed the charging
                // target and the deadline pacing — NaN or out-of-range values
                // would silently disable or never satisfy charging.
                if !departure_hour.is_finite() || *departure_hour < 0.0 || *departure_hour > 24.0 {
                    return Err(HaresError::Control(format!(
                        "EvSetReadyBy departure_hour must be finite and in [0, 24], got {departure_hour}"
                    )));
                }
                if !target_soc.is_finite() || *target_soc < 0.0 || *target_soc > 1.0 {
                    return Err(HaresError::Control(format!(
                        "EvSetReadyBy target_soc must be finite and in [0, 1], got {target_soc}"
                    )));
                }
                self.ready_by_hour = Some(*departure_hour);
                self.ready_by_soc = Some(*target_soc);
                // Same hold-clearing rule as `SOCTarget`: a ready-by target
                // means "charge toward this by departure", which a latched
                // zero-power hold from a prior idle window would veto.
                self.power_setpoint_w = None;
                self.power_setpoint_min_soc = None;
                self.power_setpoint_max_soc = None;
            }
            ControlSignal::EvClearReadyBy => {
                // The deadline's trip is gone: the target, the pacing and
                // the discharge-floor contribution all drop with it. The
                // driver's cancellation path dispatches this beside
                // consuming the day's event, so a cancelled departure does
                // not keep charging the pack or blocking the discharge
                // legs.
                self.ready_by_hour = None;
                self.ready_by_soc = None;
                self.ready_by_power_warned = false;
            }
            ControlSignal::DemandResponse { level, duration_s } => {
                let (level, duration_s) = demand_response_command(*level, *duration_s);
                self.dr_level = level;
                self.dr_duration_remaining_s = duration_s;
            }
            _ => {
                return Err(HaresError::Control(format!(
                    "EV does not handle control signal: {signal:?}"
                )));
            }
        }

        Ok(())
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

    fn set_charging_curve_lut(
        &mut self,
        lut: Option<crate::ndinterp::RegularGridInterpolator>,
    ) -> crate::Result<()> {
        if self.initialized {
            return Err(HaresError::InvalidState(format!(
                "equipment '{}' is already initialized; cannot set charging curve LUT",
                self.descriptor().name
            )));
        }
        self.charging_curve_lut = lut;
        Ok(())
    }

    fn has_charging_curve_lut(&self) -> bool {
        self.charging_curve_lut.is_some()
    }

    fn set_ocv_table(&mut self, table: OcvTable) -> crate::Result<()> {
        if self.initialized {
            return Err(HaresError::InvalidState(format!(
                "equipment '{}' is already initialized; cannot set OCV table",
                self.descriptor().name
            )));
        }
        self.ocv_table = table;
        self.custom_ocv = true;
        Ok(())
    }

    fn set_u_neg_table(&mut self, table: UNegTable) -> crate::Result<()> {
        if self.initialized {
            return Err(HaresError::InvalidState(format!(
                "equipment '{}' is already initialized; cannot set UNeg table",
                self.descriptor().name
            )));
        }
        self.u_neg_table = table;
        self.custom_u_neg = true;
        Ok(())
    }

    fn reset_ocv_table(&mut self) -> crate::Result<()> {
        self.ocv_table = OcvTable::for_chemistry(self.chemistry);
        self.custom_ocv = false;
        Ok(())
    }

    fn reset_u_neg_table(&mut self) -> crate::Result<()> {
        self.u_neg_table = UNegTable::for_chemistry(self.chemistry);
        self.custom_u_neg = false;
        Ok(())
    }

    fn has_custom_ocv_table(&self) -> bool {
        self.custom_ocv
    }

    fn has_custom_u_neg_table(&self) -> bool {
        self.custom_u_neg
    }

    fn ocv_source(&self) -> Option<&str> {
        Some(self.ocv_table.ocv_source.as_str())
    }

    fn rename(&mut self, name: String) {
        self.descriptor.name = name;
    }

    fn set_equipment_id(&mut self, id: EquipmentId) -> crate::Result<()> {
        crate::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
    }
}

pub fn register_with_registry(registry: &mut EquipmentRegistry) {
    registry.register("EV", Box::new(|config| Box::new(Ev::new(config))));
    registry.register(
        "Electric Vehicle",
        Box::new(|config| Box::new(Ev::new(config))),
    );
    registry.register(
        "Scheduled EV",
        Box::new(|config| {
            Box::new(crate::scheduled_load::ScheduledLoad::new(
                config,
                hares_types::EndUse::EV,
                "Scheduled EV",
            ))
        }),
    );
}

#[cfg(test)]
mod tests;
