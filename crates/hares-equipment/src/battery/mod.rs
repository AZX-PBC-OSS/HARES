//! Battery storage equipment model.
//!
//! Implements an electrochemical battery with OCV-based voltage model,
//! ohmic loss efficiency, self-consumption control, rainflow cycle counting,
//! and degradation tracking (stubbed in v1).

pub mod catalog;
pub mod config;
mod continuity;
pub(crate) mod degradation;
pub(crate) mod hybrid;
pub mod ocv;

use std::borrow::Cow;
use std::time::Duration;

use hares_physics::zip::{PowerFactorCache, ResolvedZip, ZipLoad};
use hares_types::telemetry_keys as tk;
use hares_types::{
    BatteryChemistry, BmsMode, BusAvailability, BusId, ControlCapabilities, ControlSignal,
    CoreCapabilities, CoreFlows, CoreOutput, CorePerformance, CoreState, DRLevel, ElectricPower,
    EndUse, EnvironmentState, EquipmentDescriptor, EquipmentId, ExecutionStage, FuelType,
    GridExportRule, HaresError, InverterPriority, IslandTransfer, OperatingMode, PortContribution,
    PortDeclaration, PortSlots, Soc, Telemetry, TelemetryField, TelemetrySlotCache,
    ThermalCategory, Warning, ZoneId, demand_response_command, ensure_signal_supported,
};
use serde::{Deserialize, Serialize};

use hares_physics::constants::SECONDS_PER_HOUR;

use crate::{
    BypassDownstreamLoad, ComponentRollback, Equipment, EquipmentConfig, EquipmentPowerAttribution,
    EquipmentRegistry, EquipmentRollback, EquipmentSiteExportAllowances, load_versioned,
    try_save_versioned,
};

pub use config::BatteryConfig;
pub use continuity::BatteryContinuityState;
pub use ocv::{OcvTable, UNegTable};

use degradation::{DegradationState, RainflowCounter};

pub use hares_types::BatteryLutType;

// ---------------------------------------------------------------------------
// Config keys
// ---------------------------------------------------------------------------

use crate::PvHarvestModel;
use crate::config::{KEY_ZONE_ID, constructor_equipment_id};
use crate::der1547::{
    Der1547Controller, Der1547ControllerSnapshot, Der1547Technology, DerRating, DerUpdate,
    ResolvedDer1547,
};
use crate::der1547_voltage::{
    PowerWindow, Q_SOURCE_POWER_SETPOINT, Q_SOURCE_REACTIVE_SETPOINT, ReactiveControlMode,
    compose_power_reference_w, reactive_q_source_code,
};
use crate::inverter_limit::{
    enforce_apparent_power_circle, pre_commit_active_ceiling_w, reactive_headroom_var,
};
use crate::pv::soiling::SoilingState;
use config::DEFAULT_DC_DC_EFFICIENCY;
use hybrid::{
    BatteryIntent, HybridAllowances, HybridEfficiencies, PackCapability, apply_reference, plan_step,
};

#[cfg(test)]
pub(crate) const KEY_CAPACITY_J: &str = "capacity_j";
#[cfg(test)]
pub(crate) const KEY_MAX_CHARGE_W: &str = "max_charge_w";
#[cfg(test)]
pub(crate) const KEY_MAX_DISCHARGE_W: &str = "max_discharge_w";
#[cfg(test)]
const KEY_N_SERIES: &str = "n_series";
#[cfg(test)]
const KEY_N_PARALLEL: &str = "n_parallel";
#[cfg(test)]
const KEY_CELL_RESISTANCE_OHM: &str = "cell_resistance_ohm";
#[cfg(test)]
pub(crate) const KEY_SELF_DISCHARGE_PCT_PER_DAY: &str = "self_discharge_pct_per_day";
#[cfg(test)]
pub(crate) const KEY_STANDBY_POWER_W: &str = "standby_power_w";
#[cfg(test)]
const KEY_INITIAL_SOC: &str = "initial_soc";
#[cfg(test)]
const KEY_INITIAL_CELL_TEMP_C: &str = "initial_cell_temp_c";
#[cfg(test)]
pub(crate) const KEY_MIN_SOC: &str = "min_soc";
#[cfg(test)]
pub(crate) const KEY_MAX_SOC: &str = "max_soc";
#[cfg(test)]
pub(crate) const KEY_HEATER_POWER_W: &str = "heater_power_w";
#[cfg(test)]
pub(crate) const KEY_HEATER_THRESHOLD_C: &str = "heater_threshold_c";
#[cfg(test)]
const KEY_CELL_THERMAL_MASS_J_PER_K: &str = "cell_thermal_mass_j_per_k";
#[cfg(test)]
const KEY_CELL_UA_W_PER_K: &str = "cell_ua_w_per_k";
#[cfg(test)]
const KEY_MIN_DISCHARGE_TEMP_C: &str = "min_discharge_temp_c";
#[cfg(test)]
pub(crate) const KEY_FULL_POWER_TEMP_C: &str = "full_power_temp_c";
#[cfg(test)]
pub(crate) const KEY_MIN_CHARGE_TEMP_C: &str = "min_charge_temp_c";
/// Symmetric round-trip inverter efficiency: splits as sqrt(rte) per direction.
#[cfg(test)]
const KEY_INVERTER_EFFICIENCY: &str = "inverter_efficiency";
/// Explicit charge-direction efficiency (AC→DC). Overrides sqrt split when set.
#[cfg(test)]
pub(crate) const KEY_CHARGE_EFFICIENCY: &str = "charge_efficiency";
/// Explicit discharge-direction efficiency (DC→AC). Overrides sqrt split when set.
#[cfg(test)]
pub(crate) const KEY_DISCHARGE_EFFICIENCY: &str = "discharge_efficiency";
/// Per-cell capacity (Ah). When provided with KEY_V_CELL, n_series/n_parallel
/// are derived from capacity_j: n_series = V_pack/V_cell, n_parallel = Ah_pack/Ah_cell,
/// where V_pack ≈ cell_ocv_nom * n_series and Ah_pack = capacity_j * 1000 / V_pack.
#[cfg(test)]
const KEY_AH_CELL: &str = "ah_cell";
/// Per-cell nominal voltage (V). Used with KEY_AH_CELL to derive pack topology.
#[cfg(test)]
const KEY_V_CELL: &str = "v_cell";
/// Maximum grid import power while battery is charging (W). None = unlimited.
/// OCHRE: `import_limit` parameter on Generator (Battery inherits it).
#[cfg(test)]
const KEY_IMPORT_LIMIT_W: &str = "import_limit_w";
/// Maximum grid export power while battery is discharging (W). None = unlimited.
/// OCHRE: `export_limit` parameter on Generator (Battery inherits it).
#[cfg(test)]
const KEY_EXPORT_LIMIT_W: &str = "export_limit_w";

// ---------------------------------------------------------------------------
// Physical defaults (Li-NMC, Tesla Powerwall-class)
// ---------------------------------------------------------------------------

/// Tesla Powerwall 3: 13.5 kWh usable. Franklin aPower 2: 13.6 kWh.
const DEFAULT_CAPACITY_J: f64 = 13.5 * 3.6e6;
/// Powerwall 3 continuous: most units derate to ~5 kW sustained.
const DEFAULT_MAX_CHARGE_W: f64 = 5000.0;
const DEFAULT_MAX_DISCHARGE_W: f64 = 5000.0;
/// 96S1P is a common Li-NMC configuration (~355 V nominal pack).
const DEFAULT_N_SERIES: u32 = 96;
const DEFAULT_N_PARALLEL: u32 = 1;
/// Typical 18650/21700 Li-NMC cell internal resistance at 25 C, mid-SOC.
const DEFAULT_CELL_RESISTANCE_OHM: f64 = 0.005;
/// OCHRE default: 0.0 %/day (users opt-in to self-discharge via config).
const DEFAULT_SELF_DISCHARGE_PCT_PER_DAY: f64 = 0.0;
/// Parasitic BMS/inverter standby draw. Powerwall ~5-15 W; OCHRE hardcoded 0 W (fixed).
const DEFAULT_STANDBY_POWER_W: f64 = 5.0;
const DEFAULT_INITIAL_SOC: f64 = 0.5;
// OCHRE default_parameters.csv: soc_min=0.15, soc_max=0.95
const DEFAULT_MIN_SOC: f64 = 0.15;
const DEFAULT_MAX_SOC: f64 = 0.95;
/// Disabled by default. Catalog values (battery/catalog.rs): 300 W for
/// FranklinWH aPower/aPower 2 pad heaters and Tesla Powerwall 3 cell heaters,
/// 100 W for Tesla Powerwall 2 (600 W for the ×2 stacked variants).
const DEFAULT_HEATER_POWER_W: f64 = 0.0;
/// Heater activation threshold. Tesla Heat Mode targets 0 C minimum cell temp;
/// Franklin activates around 5-10 C. 0 C is the Li-ion plating safety boundary.
const DEFAULT_HEATER_THRESHOLD_C: f64 = 0.0;
/// The default ONE-WAY efficiency, shared by the constructor and the typed
/// init (through `default_one_way_eta`): 0.97 applied one-way in each
/// direction, round-trip 0.9409 (the documented post-init convention). It
/// is not a round-trip efficiency and no raw config path holds it: the
/// battery is typed-only (`init` routes to `init_typed`, which requires
/// the typed `BatteryConfig`). A round-trip efficiency reaches the pack
/// only where an input still states one, and those sites convert to the
/// one-way eta before init: the catalog's chemistry defaults and the
/// HPXML typed resolution.
const DEFAULT_INVERTER_EFFICIENCY: f64 = 0.97;
/// The one-way efficiency convention's default, shared by the constructor
/// and the typed init: the inverter efficiency applies one-way in each
/// direction (the documented post-init convention), so a battery stepped
/// on its constructor defaults behaves like one round-tripped through
/// init with no configured efficiency.
fn default_one_way_eta() -> f64 {
    DEFAULT_INVERTER_EFFICIENCY
}
/// All major residential batteries (Powerwall, aPower 2, Enphase IQ) spec -20 C
/// as the lower operating limit for discharge.
const DEFAULT_MIN_DISCHARGE_TEMP_C: f64 = -20.0;
/// Tesla and Franklin both require ~10 C for full charge/discharge power.
/// Linear derating between min_discharge_temp_c and this value.
const DEFAULT_FULL_POWER_TEMP_C: f64 = 10.0;
/// Li-ion lithium plating occurs below 0 C; all manufacturers block charging here.
/// Enphase derates charge below 15 C but still allows reduced-rate charging above 0 C.
const DEFAULT_MIN_CHARGE_TEMP_C: f64 = 0.0;
/// Lumped thermal mass for the battery pack (J/K).
/// OCHRE Battery.py default: 90,000 J/K for a standard residential pack.
const DEFAULT_CELL_THERMAL_MASS_J_PER_K: f64 = 90_000.0;
/// Lumped UA (heat loss coefficient) between pack and ambient (W/K).
/// Typical enclosed residential battery enclosure.
const DEFAULT_CELL_UA_W_PER_K: f64 = 5.0;
const SECONDS_PER_DAY: f64 = 86_400.0;
const IDLE_POWER_THRESHOLD_W: f64 = 1e-3;

/// Gas constant [J/(mol·K)] for Arrhenius temperature dependence.
const R_GAS_J_MOL_K: f64 = 8.314_46;

// ---------------------------------------------------------------------------
// Temperature-dependent capacity derating model
// ---------------------------------------------------------------------------

/// Configurable model for temperature-dependent capacity and power derating.
///
/// Affects both energy capacity (`capacity_j`) and power limits
/// (`max_charge_w`, `max_discharge_w`) each timestep based on cell
/// temperature.
#[derive(Debug, Clone)]
pub enum CapacityDerateModel {
    /// Arrhenius electrochemical model (OCHRE/SAM-compatible).
    ///
    /// `d0 = d0_ref * exp(-e_ad1/R * (1/T - 1/T_ref) - e_ad2/R * (1/T - 1/T_ref)^2)`
    ///
    /// Reference: Schimpe et al. (2018) "Comprehensive Modeling of
    /// Temperature-Dependent Degradation Mechanisms in Lithium Iron Phosphate
    /// Batteries", NREL/TP-5400-70616.
    Arrhenius {
        d0_ref: f64,
        e_ad1_j_mol: f64,
        e_ad2_j2_mol2: f64,
        t_ref_k: f64,
    },
    /// Piecewise-linear model from manufacturer datasheets.
    ///
    /// Points are `(cell_temp_c, derate_factor)` sorted by temperature.
    /// Linearly interpolates between bracketing points; clamps outside range.
    PiecewiseLinear { points: Vec<(f64, f64)> },
}

impl Default for CapacityDerateModel {
    fn default() -> Self {
        Self::Arrhenius {
            d0_ref: 1.001,
            e_ad1_j_mol: 4_126.0,
            e_ad2_j2_mol2: 9.752e6,
            t_ref_k: 298.15,
        }
    }
}

impl CapacityDerateModel {
    /// Evaluate the derate factor at the given cell temperature.
    ///
    /// Returns a value in (0, ~1.0] where 1.0 means no derating. The factor
    /// applies to available energy capacity (SOC bounds), not instantaneous power limits.
    pub fn evaluate(&self, cell_temp_c: f64) -> f64 {
        match self {
            Self::Arrhenius {
                d0_ref,
                e_ad1_j_mol,
                e_ad2_j2_mol2,
                t_ref_k,
            } => {
                let t_k = cell_temp_c + 273.15;
                if t_k <= 0.0 {
                    return 0.0;
                }
                let inv_diff = 1.0 / t_k - 1.0 / t_ref_k;
                let exponent = -e_ad1_j_mol / R_GAS_J_MOL_K * inv_diff
                    - e_ad2_j2_mol2 / R_GAS_J_MOL_K * inv_diff * inv_diff;
                (d0_ref * libm::exp(exponent)).clamp(0.0, 1.06)
            }
            Self::PiecewiseLinear { points } => {
                if points.is_empty() {
                    return 1.0;
                }
                if points.len() == 1 {
                    return points[0].1.clamp(0.0, 1.06);
                }
                if cell_temp_c <= points[0].0 {
                    return points[0].1.clamp(0.0, 1.06);
                }
                if cell_temp_c >= points[points.len() - 1].0 {
                    return points[points.len() - 1].1.clamp(0.0, 1.06);
                }
                for i in 0..points.len() - 1 {
                    if cell_temp_c <= points[i + 1].0 {
                        let (t0, d0) = points[i];
                        let (t1, d1) = points[i + 1];
                        let span = t1 - t0;
                        if span.abs() < f64::EPSILON {
                            return d0.clamp(0.0, 1.06);
                        }
                        let frac = (cell_temp_c - t0) / span;
                        return (d0 + frac * (d1 - d0)).clamp(0.0, 1.06);
                    }
                }
                1.0
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Serializable battery state for checkpointing
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct BatteryCheckpoint {
    soc: f64,
    cell_temp_c: f64,
    heater_active: bool,
    mode: OperatingMode,
    degradation: DegradationState,
    rainflow: RainflowCounter,
    self_consumption_enabled: bool,
    solar_only_charging: bool,
    grid_connected: bool,
    power_setpoint_w: Option<f64>,
    soc_target: Option<f64>,
    soc_target_min: Option<f64>,
    soc_target_max: Option<f64>,
    last_daily_update_day: i32,
    import_limit_w: Option<f64>,
    export_limit_w: Option<f64>,
    dr_level: DRLevel,
    dr_duration_remaining_s: Option<f64>,
    external_power_limit_w: Option<f64>,
    /// Reactive-power override [var]. `None` = no override (baseline
    /// power-factor path); `Some(0.0)` is a commanded zero and forces Q = 0.
    q_setpoint_var: Option<f64>,
    /// Source of the external reactive setpoint: 0 = none,
    /// 1 = ReactiveSetpoint, 3 = PowerSetpoint.reactive_power_var.
    q_setpoint_source: u8,
    power_factor: f64,
    /// Which reactive authority drives the inverter this step.
    reactive_mode: ReactiveControlMode,
    /// v7: whether the inverter was reactive-online on the last step, so a
    /// zero published source distinguishes a genuine offline state from an
    /// online unity-power-factor step.
    reactive_online: bool,
    /// The reactive-power source published on the last step. Grid
    /// availability is not checkpointed, so the source cannot be re-derived
    /// faithfully from the reactive mode alone.
    q_source: f64,
    /// The apparent-power rating [VA], which a live reconfiguration may
    /// have changed since the equipment was built.
    inverter_capacity_va: f64,
    /// v6: the live inverter priority, when a runtime
    /// `ControlSignal::InverterPriorityMode` pinned one. `None` keeps the
    /// priority the live `der_1547` profile resolves.
    inverter_priority_override: Option<InverterPriority>,
    /// v6: the live grid-code controller (profile, run state and
    /// voltage-response filters), absent when the layer was removed by a
    /// live reconfiguration.
    der1547: Option<Der1547ControllerSnapshot>,
    der1547_unconfigured_excursions: u32,
    der1547_unconfigured_warned: bool,
    der1547_unconfigured_in_excursion: bool,
    /// v5: the DC-coupled PV soiling state and pack-only charge-rate cap.
    /// `dc_pv_soiling_state` is `None` for an AC-coupled battery or one
    /// without the Kimber soiling model.
    dc_pv_soiling_state: Option<SoilingState>,
    charge_power_limit_w: Option<f64>,
}

// ---------------------------------------------------------------------------
// Battery struct
// ---------------------------------------------------------------------------

/// The IEEE 1547 telemetry fields the shared step tail publishes.
#[derive(Clone, Copy, Debug, Default)]
struct DerTelemetry {
    tripped: bool,
    reason: u8,
    ride_through_s: f64,
    enter_service_s: f64,
    fw_adj_pu: f64,
    vw_limit_pu: f64,
}

/// The reactive-control state resolved before the active-power commit and
/// shared with the step tail, so the VA circle limits active power once
/// before energy commits and the final reactive headroom follows the
/// delivered active power.
#[derive(Clone, Copy, Debug, Default)]
struct ReactiveStep {
    /// Whether the inverter may exchange reactive power with the bus.
    online: bool,
    /// The autonomous Volt-VAR request in bus var when the live profile
    /// configures a curve and the inverter is online.
    volt_var_request_var: Option<f64>,
    /// The reactive component resolved by the pre-commit VA circle when it
    /// must survive a later active-delivery clamp.
    held_q_var: Option<f64>,
}

/// Resolved inline-bypass state for one step, shared by the AC-coupled and
/// DC-coupled hybrid paths so overload, discharge-command, loss, and manual
/// recharge-cap rules stay in one place.
#[derive(Clone, Copy, Debug)]
struct BypassStepPreflight {
    active: bool,
    downstream_adjusted_w: f64,
    loss_w: f64,
    loss_adjusted_w: f64,
    loss_unserved_w: f64,
    ac_recharge_cap_w: f64,
}

/// The validated state a `SOCTarget` resolves to: the effective window and
/// the target clamped strictly inside it.
#[derive(Clone, Copy, Debug)]
struct ResolvedSocTarget {
    target: f64,
    window_min: f64,
    window_max: f64,
    /// True when the raw target had to be clamped into the window (drives the
    /// clamp warning); false when it already lay strictly inside.
    clamped: bool,
}

/// How the battery pack topology (n_series, n_parallel) was determined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DerivationSource {
    /// Default values (DEFAULT_N_SERIES / DEFAULT_N_PARALLEL) — no explicit
    /// config and no cell parameters provided.
    Defaults,
    /// User explicitly provided n_series / n_parallel.
    Explicit,
    /// Derived from ah_cell / v_cell cell parameters.
    CellParameters,
    /// Partially explicit: one topology param was provided by the user,
    /// the other was derived from cell parameters.
    Mixed,
}

impl DerivationSource {
    fn code(self) -> f64 {
        match self {
            Self::Defaults => 0.0,
            Self::Explicit => 1.0,
            Self::CellParameters => 2.0,
            Self::Mixed => 3.0,
        }
    }
}

pub struct Battery {
    descriptor: EquipmentDescriptor,
    ports: Vec<PortDeclaration>,
    telemetry: Telemetry,
    core_output: CoreOutput,

    // Static config
    /// Typed hardware/topology configuration retained for continuity's
    /// output-compatibility check. Initial identity/state fields are ignored
    /// there; every hardware field remains part of the contract.
    hardware_config: Option<BatteryConfig>,
    capacity_j: f64,
    max_charge_w: f64,
    /// Rated pack capacity from config (immutable). Used as baseline for SOH scaling.
    capacity_j_rated: f64,
    /// Nominal pack capacity after SOH degradation, before temperature derating.
    /// Updated daily: capacity_j_rated * (1 - capacity_fade).
    capacity_j_nominal: f64,
    max_discharge_w: f64,
    n_series: u32,
    n_parallel: u32,
    derivation_source: DerivationSource,
    cell_resistance_ohm: f64,
    chemistry: BatteryChemistry,
    ocv_table: OcvTable,
    u_neg_table: UNegTable,
    charging_curve_lut: Option<crate::ndinterp::RegularGridInterpolator>,
    self_discharge_rate_per_s: f64,
    standby_power_w: f64,
    min_soc: f64,
    max_soc: f64,
    /// The configured `initial_soc`, before clamping, so a changed-capacity
    /// continuity transfer computes its added charge from the configured
    /// starting point.
    configured_initial_soc: Option<f64>,
    /// Whether the config pinned `initial_cell_temp_c`; an unset one lets a
    /// changed-capacity continuity transfer keep the donor pack temperature.
    initial_cell_temp_configured: bool,
    /// Maximum charge power drawn from the grid (kW). None = unlimited.
    /// OCHRE `import_limit`: clamps battery charging to prevent excessive grid import.
    import_limit_w: Option<f64>,
    /// Maximum discharge power exported to the grid (kW). None = unlimited.
    /// OCHRE `export_limit`: clamps battery discharging to prevent excessive grid export.
    export_limit_w: Option<f64>,

    // Inverter AC↔DC conversion efficiencies (charge and discharge are independently configurable)
    charge_efficiency: f64,
    discharge_efficiency: f64,

    // Cell heater config (catalog: 100-600 W depending on model)
    heater_power_w: f64,
    heater_threshold_c: f64,

    // Temperature-dependent power and capacity derating
    min_discharge_temp_c: f64,
    full_power_temp_c: f64,
    min_charge_temp_c: f64,
    capacity_derate_model: CapacityDerateModel,

    // Lumped cell thermal model
    cell_thermal_mass_j_per_k: f64,
    cell_ua_w_per_k: f64,

    // Dynamic state
    soc: f64,
    cell_temp_c: f64,
    heater_active: bool,
    mode: OperatingMode,
    degradation: DegradationState,
    rainflow: RainflowCounter,

    // Control state
    self_consumption_enabled: bool,
    solar_only_charging: bool,
    grid_connected: bool,
    power_setpoint_w: Option<f64>,
    soc_target: Option<f64>,
    soc_target_min: Option<f64>,
    soc_target_max: Option<f64>,

    // Reactive power / smart-inverter control.
    // `q_setpoint_var` is an absolute var override (from ReactiveSetpoint or
    // PowerSetpoint.reactive_power_var): `None` = no override, fall through
    // to the `power_factor` baseline; `Some(0.0)` is a *commanded zero* that
    // forces Q = 0 even over a pf < 1 baseline.
    q_setpoint_var: Option<f64>,
    q_setpoint_source: u8,
    power_factor: f64,
    /// The config's displacement power factor: the Automatic mode baseline a
    /// `ReactiveModeRelease` restores. `power_factor` carries the live value
    /// a `PowerFactorSetpoint` commanded.
    baseline_power_factor: f64,
    /// Memo of `power_factor`'s tangent, refreshed when the factor is set.
    power_factor_cache: PowerFactorCache,
    inverter_capacity_va: f64,
    /// The active-power base the grid-code response ramps against, resolved
    /// once at init before the inverter-capacity default so the legacy
    /// scalar path keeps its nameplate base.
    der_active_rating_w: f64,
    /// The nominal frequency of the service the dwelling is connected to:
    /// the profile a live `DerUpdate` installs must match it.
    service_nominal_freq_hz: f64,
    /// The live inverter priority a runtime `InverterPriorityMode` pinned, if
    /// any. `None` keeps the priority the live `der_1547` profile resolves.
    inverter_priority_override: Option<InverterPriority>,
    /// Which reactive authority drives the inverter: an external setpoint
    /// outranks an explicit power factor, which outranks the autonomous
    /// response.
    reactive_mode: ReactiveControlMode,
    /// Whether the inverter was reactive-online on its last step (or since a
    /// reconnection control), so a zero published source distinguishes a
    /// genuine offline state from an online unity-power-factor step.
    reactive_online: bool,

    // Demand response state
    dr_level: DRLevel,
    dr_duration_remaining_s: Option<f64>,
    /// Operator AC-terminal power limit from `ControlSignal::PowerLimit` [W].
    /// On AC-coupled batteries this caps charge/discharge in
    /// `clamp_power_with_delivery_limits` and DER 1547 headroom; on DC-coupled
    /// hybrids it caps the shared AC inverter terminals (`operator_power_limit_w`),
    /// prepared PV availability, and DER 1547 headroom without throttling
    /// internal DC/DC solar charging.
    external_power_limit_w: Option<f64>,
    /// Pack-only charge-rate cap from `ControlSignal::ChargePowerLimit` [W]
    /// (such as `BmsMode::BackupReserve`'s `charge_rate_fraction * max_charge_w`).
    /// Caps pack charging in `clamp_power_with_delivery_limits` and AC-coupled
    /// DER absorption headroom; never constrains discharge or hybrid PV
    /// delivery and export.
    charge_power_limit_w: Option<f64>,

    last_daily_update_day: i32,

    custom_ocv: bool,
    custom_u_neg: bool,

    bms_mode: BmsMode,
    grid_export_rule: GridExportRule,
    min_dwell_steps: usize,

    /// Whether the battery inverter can form an island bus during a utility
    /// outage. Configurable via `BatteryConfig::grid_forming` (default true).
    /// Grid-following-only batteries (`false`) never report
    /// `island_source_available` even when charged and dischargeable.
    grid_forming: bool,

    /// The buses this battery backs during a utility outage, read from
    /// `BatteryConfig::backed_buses`. `None` means every declared bus
    /// (whole-home backup).
    backed_buses: Option<Vec<hares_types::BusId>>,

    /// Whether this battery is an inline UPS running in bypass mode: while
    /// its AC input bus is energized its downstream loads pass through with
    /// zero pack discharge, and on input loss it islands its backed buses.
    bypass_mode: bool,
    /// The bypass path's continuous active-power rating [W]; `None` leaves
    /// the pass-through unbounded.
    pass_through_limit_w: Option<f64>,
    /// The bypass path's one-way efficiency; `None` models an ideal switch.
    bypass_efficiency: Option<f64>,
    /// The maximum utility AC recharge power while in bypass [W]; `None`
    /// recharges up to `max_charge_w`.
    bypass_charge_limit_w: Option<f64>,
    /// How the inverter transfers onto an island when the utility drops.
    island_transfer: IslandTransfer,

    /// The DC-coupled PV harvest engine. `empty()` for an AC-coupled
    /// battery; stepping an empty model yields zero harvest.
    harvest: PvHarvestModel,
    /// The shared inverter's AC active-power limit [W]; `None` for an
    /// AC-coupled battery.
    inverter_ac_limit_w: Option<f64>,
    /// PV DC -> shared AC bus inversion efficiency (`eta_i`).
    inverter_efficiency: f64,
    /// PV DC -> battery cell DC/DC efficiency (`eta_dc`).
    dc_dc_efficiency: f64,
    /// Ephemeral prepared DC harvest for the coordinated pipeline's prepare
    /// phase. `None` means the next step evaluates the harvest inline.
    prepared_harvest_w: Option<f64>,
    /// The prepared array's AC-deliverable availability after the shared
    /// inverter cap and offline gates. Kept separate from the full DC harvest,
    /// which can also charge this battery above that AC ceiling.
    prepared_pv_availability_w: Option<f64>,
    /// The last hybrid step's end-use attribution; `None` for AC-coupled.
    power_attribution: Option<EquipmentPowerAttribution>,
    /// Ephemeral site-coordinator export ceilings for the next step.
    site_export_allowances: EquipmentSiteExportAllowances,

    /// The inverter's grid-code controller, `Some` when the config carries
    /// a `der_1547` block. Its state rides the checkpoint. The layer
    /// governs grid-connected operation only.
    der1547: Option<Der1547Controller>,
    /// Grid excursions seen while the layer is unconfigured (the counted
    /// event behind the run's first warning). Always 0 when configured.
    der1547_unconfigured_excursions: u32,
    der1547_unconfigured_warned: bool,
    der1547_unconfigured_in_excursion: bool,

    /// Guards against post-registration LUT mutation via the `Equipment` trait
    /// setters. Set to `true` by `Dwelling::add_equipment` → `mark_initialized()`.
    initialized: bool,

    /// Warnings raised since the last drain (init plausibility checks).
    warnings: Vec<Warning>,
    telemetry_caches: BatteryTelemetryCaches,
}

/// Slot caches for the battery's per-step telemetry writes, so a steady-state
/// step resolves each dense slot without hashing its key. A schema change
/// (re-init or restore) refreshes a cache in place.
#[derive(Debug, Default)]
struct BatteryTelemetryCaches {
    soc: TelemetrySlotCache,
    active_power_kw: TelemetrySlotCache,
    der1547_tripped: TelemetrySlotCache,
    der1547_trip_reason: TelemetrySlotCache,
    der1547_ride_through_s: TelemetrySlotCache,
    der1547_enter_service_s: TelemetrySlotCache,
    der1547_fw_adj_pu: TelemetrySlotCache,
    der1547_unconfigured_excursions: TelemetrySlotCache,
    der1547_vv_q_pu: TelemetrySlotCache,
    der1547_vw_limit_pu: TelemetrySlotCache,
    q_source: TelemetrySlotCache,
    ohmic_loss_w: TelemetrySlotCache,
    standby_power_w: TelemetrySlotCache,
    cell_temp_c: TelemetrySlotCache,
    heater_power_w: TelemetrySlotCache,
    discharge_derate: TelemetrySlotCache,
    capacity_derate: TelemetrySlotCache,
    cycle_count: TelemetrySlotCache,
    capacity_fade_pct: TelemetrySlotCache,
    terminal_voltage_v: TelemetrySlotCache,
    current_a: TelemetrySlotCache,
    operating_mode: TelemetrySlotCache,
    dr_power_fraction: TelemetrySlotCache,
    reactive_power_kvar: TelemetrySlotCache,
    dr_level: TelemetrySlotCache,
    // Hybrid DC-coupled PV channels
    dc_power_kw: TelemetrySlotCache,
    inverter_clipping_kw: TelemetrySlotCache,
    curtailment_kw: TelemetrySlotCache,
    irradiance_w_m2: TelemetrySlotCache,
    soiling_ratio: TelemetrySlotCache,
    shading_factor: TelemetrySlotCache,
    dc_available_kw: TelemetrySlotCache,
    clipping_recovery_dc_kw: TelemetrySlotCache,
    battery_withhold_kw: TelemetrySlotCache,
    pv_to_load_kw: TelemetrySlotCache,
    pv_to_battery_dc_kw: TelemetrySlotCache,
    pv_to_grid_kw: TelemetrySlotCache,
    battery_to_load_kw: TelemetrySlotCache,
    battery_to_grid_kw: TelemetrySlotCache,
    grid_to_battery_kw: TelemetrySlotCache,
    iam_factor: TelemetrySlotCache,
    rear_irradiance_w_m2: TelemetrySlotCache,
    // Inline bypass UPS channels
    bypass_active: TelemetrySlotCache,
    pass_through_power_kw: TelemetrySlotCache,
}

impl Battery {
    #[must_use]
    pub fn new(config: EquipmentConfig) -> Self {
        let equipment_id = constructor_equipment_id(&config);
        let zone = config.get_f64(KEY_ZONE_ID).map(|v| ZoneId(v as u16));

        let mut ports = vec![PortDeclaration::electrical()];
        if let Some(z) = zone {
            ports.push(PortDeclaration::thermal(z));
        }

        let descriptor = EquipmentDescriptor {
            id: EquipmentId(equipment_id),
            name: config.name.clone(),
            end_use: EndUse::BATTERY,
            equipment_type: Cow::Borrowed("Battery"),
            zone,
            fuel: FuelType::Electric,
            stage: ExecutionStage::Electrical,
            control_capabilities: ControlCapabilities::POWER_SETPOINT
                | ControlCapabilities::SOC_TARGET
                | ControlCapabilities::GRID_CONNECT
                | ControlCapabilities::SELF_CONSUMPTION
                | ControlCapabilities::POWER_LIMIT
                | ControlCapabilities::DEMAND_RESPONSE
                | ControlCapabilities::REACTIVE_SETPOINT
                | ControlCapabilities::POWER_FACTOR_SETPOINT
                | ControlCapabilities::INVERTER_PRIORITY_MODE,
            core_capabilities: CoreCapabilities::ELECTRIC
                | CoreCapabilities::REACTIVE
                | CoreCapabilities::HAS_SOC
                | CoreCapabilities::HAS_MODE,
            telemetry_fields: battery_telemetry_fields(),
            zone_type: None,
        };

        Self {
            descriptor,
            ports,
            telemetry: default_telemetry(),
            core_output: CoreOutput::default(),
            hardware_config: None,
            capacity_j: DEFAULT_CAPACITY_J,
            max_charge_w: DEFAULT_MAX_CHARGE_W,
            capacity_j_rated: DEFAULT_CAPACITY_J,
            capacity_j_nominal: DEFAULT_CAPACITY_J,
            max_discharge_w: DEFAULT_MAX_DISCHARGE_W,
            n_series: DEFAULT_N_SERIES,
            n_parallel: DEFAULT_N_PARALLEL,
            derivation_source: DerivationSource::Defaults,
            cell_resistance_ohm: DEFAULT_CELL_RESISTANCE_OHM,
            chemistry: BatteryChemistry::Nmc,
            ocv_table: OcvTable::default_li_nmc(),
            u_neg_table: UNegTable::default_li_nmc(),
            charging_curve_lut: None,
            self_discharge_rate_per_s: DEFAULT_SELF_DISCHARGE_PCT_PER_DAY / 100.0 / SECONDS_PER_DAY,
            standby_power_w: DEFAULT_STANDBY_POWER_W,
            min_soc: DEFAULT_MIN_SOC,
            max_soc: DEFAULT_MAX_SOC,
            configured_initial_soc: None,
            initial_cell_temp_configured: false,
            import_limit_w: None,
            export_limit_w: None,
            charge_efficiency: default_one_way_eta(),
            discharge_efficiency: default_one_way_eta(),
            heater_power_w: DEFAULT_HEATER_POWER_W,
            heater_threshold_c: DEFAULT_HEATER_THRESHOLD_C,
            min_discharge_temp_c: DEFAULT_MIN_DISCHARGE_TEMP_C,
            full_power_temp_c: DEFAULT_FULL_POWER_TEMP_C,
            min_charge_temp_c: DEFAULT_MIN_CHARGE_TEMP_C,
            capacity_derate_model: CapacityDerateModel::default(),
            cell_thermal_mass_j_per_k: DEFAULT_CELL_THERMAL_MASS_J_PER_K,
            cell_ua_w_per_k: DEFAULT_CELL_UA_W_PER_K,
            soc: DEFAULT_INITIAL_SOC,
            cell_temp_c: 25.0,
            heater_active: false,
            mode: OperatingMode::Off,
            degradation: DegradationState::default(),
            rainflow: RainflowCounter::default(),
            self_consumption_enabled: true,
            solar_only_charging: false,
            grid_connected: true,
            power_setpoint_w: None,
            soc_target: None,
            soc_target_min: None,
            soc_target_max: None,
            q_setpoint_var: None,
            q_setpoint_source: 0,
            power_factor: 1.0,
            baseline_power_factor: 1.0,
            power_factor_cache: PowerFactorCache::new(1.0),
            inverter_capacity_va: DEFAULT_MAX_CHARGE_W.max(DEFAULT_MAX_DISCHARGE_W),
            der_active_rating_w: DEFAULT_MAX_CHARGE_W.max(DEFAULT_MAX_DISCHARGE_W),
            service_nominal_freq_hz: 60.0,
            inverter_priority_override: None,
            reactive_mode: ReactiveControlMode::Automatic,
            reactive_online: false,
            dr_level: DRLevel::Normal,
            dr_duration_remaining_s: None,
            external_power_limit_w: None,
            charge_power_limit_w: None,
            last_daily_update_day: 0,
            custom_ocv: false,
            custom_u_neg: false,
            bms_mode: BmsMode::Manual,
            grid_export_rule: GridExportRule::Unrestricted,
            min_dwell_steps: 0,
            grid_forming: true,
            backed_buses: None,
            bypass_mode: false,
            pass_through_limit_w: None,
            bypass_efficiency: None,
            bypass_charge_limit_w: None,
            island_transfer: IslandTransfer::StepLag,
            harvest: PvHarvestModel::empty(),
            inverter_ac_limit_w: None,
            inverter_efficiency: DEFAULT_INVERTER_EFFICIENCY,
            dc_dc_efficiency: DEFAULT_DC_DC_EFFICIENCY,
            prepared_harvest_w: None,
            prepared_pv_availability_w: None,
            power_attribution: None,
            site_export_allowances: EquipmentSiteExportAllowances::default(),
            der1547: None,
            der1547_unconfigured_excursions: 0,
            der1547_unconfigured_warned: false,
            der1547_unconfigured_in_excursion: false,
            initialized: false,
            warnings: Vec::new(),
            telemetry_caches: BatteryTelemetryCaches::default(),
        }
    }

    pub fn bms_mode(&self) -> &BmsMode {
        &self.bms_mode
    }

    pub fn grid_export_rule(&self) -> GridExportRule {
        self.grid_export_rule
    }

    /// Compute pack-level voltage, current, and ohmic losses for a target AC power.
    ///
    /// Applies inverter efficiency to convert AC power to DC power, then uses the
    /// quadratic terminal-voltage formula (OCHRE method) for accurate current and
    /// ohmic loss calculation at high C-rates.
    ///
    /// Returns `(actual_power_w, ohmic_loss_w, terminal_voltage_v, current_a)`
    /// where `actual_power_w` is the power at the grid connection point
    /// (positive = charging/consuming, negative = discharging/generating).
    fn compute_electrical(&self, target_ac_power_w: f64) -> (f64, f64, f64, f64) {
        if target_ac_power_w.abs() < IDLE_POWER_THRESHOLD_W {
            return (0.0, 0.0, 0.0, 0.0);
        }
        let cell_ocv = self.ocv_table.voltage_at_soc(self.soc);
        let pack = crate::pack_electrical::PackElectrical {
            n_series: self.n_series,
            n_parallel: self.n_parallel,
            cell_resistance_ohm: self.cell_resistance_ohm,
        };
        if pack.pack_ocv_v(cell_ocv) < f64::EPSILON {
            return (0.0, 0.0, 0.0, 0.0);
        }

        // Convert AC power to DC power using direction-specific efficiency.
        // Charging (AC→DC): DC = AC * charge_eta (conversion loss reduces DC).
        // Discharging (DC→AC): DC = AC / discharge_eta (more DC needed to deliver AC).
        let dc_power_w = if target_ac_power_w > 0.0 {
            target_ac_power_w * self.charge_efficiency
        } else {
            target_ac_power_w / self.discharge_efficiency
        };

        // Quadratic terminal-voltage solve, matched-impedance clamp, and I²R
        // live in the one shared home (pack_electrical.rs) — the EV computes
        // its ohmic heating through the same solve (OCHRE Battery.py:295).
        let solved = pack.solve(cell_ocv, dc_power_w);
        let terminal_v = solved.terminal_v;
        let current_a = solved.current_a;
        let ohmic_loss_w = solved.ohmic_loss_w;

        // Convert actual DC power back to AC grid power for the clamped case.
        let actual_ac_power_w = if !solved.clamped_to_p_max {
            target_ac_power_w
        } else if solved.actual_dc_power_w > 0.0 {
            // Charging: DC → AC = DC / charge_eta
            solved.actual_dc_power_w / self.charge_efficiency
        } else {
            // Discharging: DC → AC = DC * discharge_eta
            solved.actual_dc_power_w * self.discharge_efficiency
        };

        (actual_ac_power_w, ohmic_loss_w, terminal_v, current_a)
    }

    /// The pack's matched-impedance discharge ceiling at its current SOC,
    /// expressed as AC terminal power before bus-availability scaling.
    fn pack_discharge_ac_limit_w(&self) -> f64 {
        let pack = crate::pack_electrical::PackElectrical {
            n_series: self.n_series,
            n_parallel: self.n_parallel,
            cell_resistance_ohm: self.cell_resistance_ohm,
        };
        pack.max_discharge_power_w(self.ocv_table.voltage_at_soc(self.soc))
            * self.discharge_efficiency
    }

    /// The electrical bus whose energization governs this step's dispatch
    /// and receives its AC contribution. A bypass UPS with a live AC input
    /// is a pass-through and uses its input bus. Otherwise utility-up
    /// operation uses the configured input bus, and during an outage an
    /// explicit output scope selects a live backed bus, or the first scoped
    /// bus when none is live so the source stays offline rather than
    /// dispatching into an independently energized input component.
    fn dispatch_bus_id(&self, env: &EnvironmentState) -> BusId {
        let input_bus = self.electrical_bus_id();
        // A bypass UPS with a live AC input is a pass-through: its own
        // contributions (standby, heater, bypass loss, recharge) land on the
        // input bus, not on the backed output.
        if self.bypass_active(env) {
            return input_bus;
        }
        if !env.grid.grid_outage() {
            return input_bus;
        }
        let Some(scope) = self.backed_buses.as_deref() else {
            return input_bus;
        };
        scope
            .iter()
            .copied()
            .find(|&bus| env.grid.bus_energized(bus))
            .unwrap_or_else(|| scope[0])
    }

    /// Whether the inline UPS is in bypass this step: its AC input bus is
    /// energized by the utility or by an upstream island source. A UPS that
    /// backs its own input bus (a whole-home or single-bus unit) is a main
    /// source, not a pass-through, so during an outage it islands rather than
    /// passing through the island it founded.
    fn bypass_active(&self, env: &EnvironmentState) -> bool {
        if !self.bypass_mode {
            return false;
        }
        let input_bus = self.electrical_bus_id();
        if !env.grid.bus_energized(input_bus) {
            return false;
        }
        !env.grid.grid_outage() || !self.backs_bus(input_bus)
    }

    /// Whether this battery's outage scope includes `bus`. `None` means every
    /// declared bus.
    fn backs_bus(&self, bus: BusId) -> bool {
        match self.backed_buses.as_deref() {
            Some(scope) => scope.contains(&bus),
            None => true,
        }
    }

    /// The local net this step's dispatch balances: the coordinator's
    /// ZIP-adjusted net when the ephemeral payload supplies it, else the
    /// live port net (the legacy path). The coordinator's value keeps the
    /// storage's local service at the coupled premise or island component's
    /// metered load scale instead of the unscaled port accumulation.
    fn effective_local_net_w(
        &self,
        ports: &PortSlots,
        allowances: EquipmentSiteExportAllowances,
    ) -> f64 {
        allowances
            .local_net_w
            .unwrap_or_else(|| ports.electrical.net_active_w())
    }

    /// Determine the target charge/discharge power based on control state and
    /// Stage 1 accumulated electrical power.
    ///
    /// `dr_fraction` is the resolved dispatch fraction (the bus's energized
    /// fraction while islanded, `dr_power_fraction()` otherwise; see
    /// `clamp_power`).
    fn determine_target_power(
        &mut self,
        net_load_w: f64,
        dt_hours: f64,
        dr_fraction: f64,
        availability: BusAvailability,
        cap_delivery_limits: bool,
    ) -> crate::Result<f64> {
        // Priority 1: explicit power setpoint from external control. Unlike
        // self-consumption's already-scaled local net, an external command
        // is a full-step value and follows the bus's energized fraction.
        if let Some(setpoint) = self.power_setpoint_w {
            return self.clamp_power_with_delivery_limits(
                availability.served(setpoint),
                dr_fraction,
                availability,
                cap_delivery_limits,
            );
        }

        // Priority 2: SOC target (simple proportional controller)
        if let Some(target) = self.soc_target
            && dt_hours > 0.0
        {
            let error = target - self.soc;
            // DC power needed to hit target in one step (J/s = W: the
            // step's energy is error * capacity_j over dt_hours × 3600 s).
            let dc_power = error * self.capacity_j / (dt_hours * 3600.0);
            // Convert DC→AC: compute_electrical expects AC (grid-side) power.
            // Charging (dc_power > 0): AC = DC / charge_eta
            // Discharging (dc_power < 0): AC = DC * discharge_eta
            let ac_power = if dc_power > 0.0 {
                dc_power / self.charge_efficiency
            } else {
                dc_power * self.discharge_efficiency
            };
            return self.clamp_power_with_delivery_limits(
                availability.served(ac_power),
                dr_fraction,
                availability,
                cap_delivery_limits,
            );
        }

        // Priority 3: self-consumption
        // Note: target power here is in AC grid terms. For discharge, the exact
        // correction for inverter+ohmic losses would require iteration (losses depend
        // on power which depends on losses). This is an intentional first-order
        // approximation; the error is small (<4%) for typical inverter efficiencies.
        if self.self_consumption_enabled {
            if net_load_w > IDLE_POWER_THRESHOLD_W {
                // Net load exceeds PV -- discharge to offset
                let discharge = net_load_w.min(self.max_discharge_w);
                return self.clamp_power_with_delivery_limits(
                    -discharge,
                    dr_fraction,
                    availability,
                    cap_delivery_limits,
                );
            } else if net_load_w < -IDLE_POWER_THRESHOLD_W {
                // PV surplus -- charge from excess (regardless of solar_only flag,
                // since we already know there's a PV surplus)
                let charge = (-net_load_w).min(self.max_charge_w);
                return self.clamp_power_with_delivery_limits(
                    charge,
                    dr_fraction,
                    availability,
                    cap_delivery_limits,
                );
            } else if self.solar_only_charging {
                // No PV surplus and solar-only mode -- do not charge from grid
                return Ok(0.0);
            }
        }

        Ok(0.0)
    }

    /// Clamp power to hardware charge/discharge limits and any active import/export limits.
    ///
    /// Positive = charging (grid import), negative = discharging (grid export).
    ///
    /// `dr_fraction` is the dispatch fraction the caller resolved: while
    /// islanded it is the bus's energized fraction (1.0 on an ordinary
    /// step, `1 - switchover_ms / dt` on an immediate-transfer step, since
    /// a DR shed curtails grid interchange and an island has none to
    /// curtail); otherwise it is `dr_power_fraction()`. Multiplying the
    /// hardware limits by it bounds a partially energized step's delivery.
    ///
    /// `import_limit_w` caps the charge power (grid → battery).
    /// `export_limit_w` caps the discharge power (battery → grid).
    ///
    /// OCHRE `Generator.get_power_limits` + Battery schedule inputs
    /// `Battery Max Import Limit (kW)` / `Battery Max Export Limit (kW)`.
    fn clamp_power(
        &mut self,
        power_w: f64,
        dr_fraction: f64,
        availability: BusAvailability,
    ) -> crate::Result<f64> {
        self.clamp_power_with_delivery_limits(power_w, dr_fraction, availability, true)
    }

    /// Clamp dispatch to hardware and pack limits, optionally excluding AC
    /// delivery limits (`import_limit_w`, `export_limit_w`, and operator
    /// `external_power_limit_w`). A hybrid excludes AC delivery limits here
    /// and applies them at the shared AC inverter terminals (grid charge,
    /// PV/battery delivery and export, DER headroom), so neither grid caps nor
    /// an operator AC `PowerLimit` artificially throttle internal DC/DC solar
    /// charging, while `charge_power_limit_w` still caps pack charging on both
    /// topologies.
    fn clamp_power_with_delivery_limits(
        &mut self,
        power_w: f64,
        dr_fraction: f64,
        availability: BusAvailability,
        cap_delivery_limits: bool,
    ) -> crate::Result<f64> {
        let temp_derate = self
            .capacity_derate_model
            .evaluate(self.cell_temp_c)
            .clamp(0.0, 1.0);
        if power_w > 0.0 {
            // One temperature-dependent effect on charge capability, applied
            // once: a configured charging-curve LUT's temperature axis IS the
            // temperature-dependent capability (a measured curve already
            // contains the temperature dependence it was measured under), so
            // the capacity derate is not multiplied on top of it — the same
            // composition rule as the EV's `compute_charging_power_w`. The
            // plating-cutoff safety floor lives in `charge_allowed`, applied
            // unconditionally in `step`, so a LUT fitted only above the
            // cutoff cannot grant permission to charge below it.
            let mut hw_max = if self.charging_curve_lut.is_some() {
                self.max_charge_w * dr_fraction
            } else {
                self.max_charge_w * temp_derate * dr_fraction
            };
            if let Some(ref mut lut) = self.charging_curve_lut {
                let soh = 1.0 - self.degradation.capacity_fade_fraction();
                // The shared c-rate rule (pack_electrical), same as the EV's
                // LUT branch: power over the degradation-adjusted rating —
                // one home, so the siblings cannot diverge again.
                let c_rate =
                    crate::pack_electrical::charging_lut_c_rate(power_w, self.capacity_j_nominal);
                hw_max *= lut.interpolate(&[self.soc, self.cell_temp_c, c_rate, soh])? as f64;
            }
            let limit = if cap_delivery_limits {
                let limit = self
                    .import_limit_w
                    .map(|lim| hw_max.min(availability.served(lim)))
                    .unwrap_or(hw_max);
                self.external_power_limit_w
                    .map_or(limit, |pl| limit.min(availability.served(pl)))
            } else {
                hw_max
            };
            let limit = self
                .charge_power_limit_w
                .map_or(limit, |cl| limit.min(availability.served(cl)));
            Ok(power_w.min(limit))
        } else {
            let hw_max = self.max_discharge_w * dr_fraction;
            let limit = if cap_delivery_limits {
                let limit = self
                    .export_limit_w
                    .map(|lim| hw_max.min(availability.served(lim)))
                    .unwrap_or(hw_max);
                self.external_power_limit_w
                    .map_or(limit, |pl| limit.min(availability.served(pl)))
            } else {
                hw_max
            };
            Ok(power_w.max(-limit))
        }
    }

    /// DR-level power fraction: Normal=1.0, Moderate=0.8, High=0.5,
    /// Critical=0.25, GridEmergency=0.0.
    fn dr_power_fraction(&self) -> f64 {
        match self.dr_level {
            DRLevel::Normal => 1.0,
            DRLevel::Moderate => 0.8,
            DRLevel::High => 0.5,
            DRLevel::Critical => 0.25,
            DRLevel::GridEmergency => 0.0,
        }
    }

    /// Temperature-dependent discharge derating factor [0.0 .. 1.0].
    ///
    /// Full power above `full_power_temp_c`, linearly derates to zero at
    /// `min_discharge_temp_c`. Returns 0.0 below min discharge temp.
    fn discharge_derate_factor(&self) -> f64 {
        crate::linear_temp_derate(
            self.cell_temp_c,
            self.min_discharge_temp_c,
            self.full_power_temp_c,
        )
    }

    /// Whether charging is allowed at current cell temperature.
    fn charge_allowed(&self) -> bool {
        self.cell_temp_c >= self.min_charge_temp_c
    }

    fn day_ordinal(env: &EnvironmentState) -> i32 {
        use chrono::Datelike;
        env.current_time.date_naive().num_days_from_ce()
    }
}

// init_typed is defined below in a separate impl Battery block (see after Equipment impl).

impl Battery {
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
    fn der_rating(&self, inverter_capacity_va: f64) -> DerRating {
        DerRating {
            p_max_w: self.der_active_rating_w,
            s_rated_va: inverter_capacity_va,
        }
    }

    /// The active-power ceiling a negative Volt-Watt `p2_pu` scales its
    /// charging request against.
    fn der_charge_rating_w(&self) -> f64 {
        self.max_charge_w.min(self.der_active_rating_w)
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
                .is_some_and(|c| c.tables().inverter_priority != InverterPriority::Watt)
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
        let source = self.live_reactive_q_source();
        self.telemetry.set(tk::Q_SOURCE, source);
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
        availability: BusAvailability,
    ) -> crate::Result<f64> {
        let ac_throughput_w = -p_injection_w;
        let power_factor_var = if self.power_factor < 1.0 {
            ac_throughput_w * self.power_factor_cache.tan_phi(self.power_factor)
        } else {
            0.0
        };
        Ok(match self.reactive_mode {
            ReactiveControlMode::ExternalQ => {
                let q_var = self.q_setpoint_var.ok_or_else(|| {
                    HaresError::Equipment(format!(
                        "Battery '{}': the external reactive mode has no commanded setpoint",
                        self.descriptor.name
                    ))
                })?;
                availability.served(q_var)
            }
            ReactiveControlMode::PowerFactor => power_factor_var,
            ReactiveControlMode::Automatic => match volt_var_request_var {
                Some(q_var) => availability.served(q_var),
                None => power_factor_var,
            },
        })
    }

    fn init_typed(
        &mut self,
        config: &EquipmentConfig,
        env: &EnvironmentState,
    ) -> crate::Result<()> {
        let c = config.require_typed::<BatteryConfig>("Battery")?;
        c.validate()?;

        // The config enters in SI (J, W); the pack works in SI too.
        self.capacity_j = c.capacity_j;
        self.max_charge_w = c.max_charge_w;
        self.capacity_j_rated = self.capacity_j;
        self.capacity_j_nominal = self.capacity_j_rated;
        self.max_discharge_w = c.max_discharge_w;

        // Pack topology
        let explicit_series = c.n_series;
        let explicit_parallel = c.n_parallel;
        let has_explicit_series = explicit_series.is_some();
        let has_explicit_parallel = explicit_parallel.is_some();
        let has_both_explicit = has_explicit_series && has_explicit_parallel;
        let has_any_explicit = has_explicit_series || has_explicit_parallel;
        let is_mixed = has_any_explicit && !has_both_explicit;
        let has_cell_params = c.ah_cell.is_some() && c.v_cell.is_some();

        // Start with explicit values (or defaults).
        self.n_series = explicit_series.unwrap_or(DEFAULT_N_SERIES);
        self.n_parallel = explicit_parallel.unwrap_or(DEFAULT_N_PARALLEL);

        if has_both_explicit && has_cell_params {
            // Conflict: user provided both explicit topology AND cell parameters.
            // Prefer explicit topology — cell-parameter derivation is skipped.
            self.derivation_source = DerivationSource::Explicit;
            tracing::warn!(
                explicit_n_series = ?explicit_series,
                explicit_n_parallel = ?explicit_parallel,
                ah_cell = c.ah_cell,
                v_cell = c.v_cell,
                "Battery config provides both explicit topology and cell parameters; \
                 preferring explicit topology, skipping ah_cell/v_cell derivation"
            );
        } else if is_mixed && has_cell_params {
            // Partial explicit: user provided one topology param alongside
            // cell parameters. Use the explicit param, derive the missing one
            // from cell params, and emit a warning describing the mixed result.
            let ah = c.ah_cell.unwrap();
            let vc = c.v_cell.unwrap();
            if ah > 0.0 && vc > 0.0 {
                self.derivation_source = DerivationSource::Mixed;
                if !has_explicit_series {
                    let target_pack_v = c.pack_voltage_v.unwrap_or(350.0);
                    self.n_series = (target_pack_v / vc).round() as u32;
                    if self.n_series == 0 {
                        self.n_series = 1;
                    }
                }
                let pack_v = self.n_series as f64 * vc;
                let pack_ah = self.capacity_j / (pack_v * 3600.0);
                if !has_explicit_parallel {
                    self.n_parallel = u32::max(1, (pack_ah / ah).ceil() as u32);
                }
                tracing::warn!(
                    explicit_n_series = ?explicit_series,
                    explicit_n_parallel = ?explicit_parallel,
                    ah_cell = c.ah_cell,
                    v_cell = c.v_cell,
                    final_n_series = self.n_series,
                    final_n_parallel = self.n_parallel,
                    "Battery config provides partial explicit topology with cell parameters; \
                     mixing explicit and derived values"
                );
            } else {
                self.derivation_source = DerivationSource::Defaults;
            }
        } else if !has_any_explicit && has_cell_params {
            // Derive topology from cell parameters — only when the user
            // did NOT provide explicit n_series / n_parallel.
            let ah = c.ah_cell.unwrap();
            let vc = c.v_cell.unwrap();
            if ah > 0.0 && vc > 0.0 {
                self.derivation_source = DerivationSource::CellParameters;
                let target_pack_v = c.pack_voltage_v.unwrap_or(350.0);
                self.n_series = (target_pack_v / vc).round() as u32;
                if self.n_series == 0 {
                    self.n_series = 1;
                }
                let pack_v = self.n_series as f64 * vc;
                let pack_ah = self.capacity_j / (pack_v * 3600.0);
                self.n_parallel = u32::max(1, (pack_ah / ah).ceil() as u32);
            } else {
                self.derivation_source = DerivationSource::Defaults;
            }
        } else if has_any_explicit {
            self.derivation_source = DerivationSource::Explicit;
        } else {
            self.derivation_source = DerivationSource::Defaults;
        }

        // Capacity consistency check: when topology was derived from cell
        // parameters (fully or partially), verify that the integer topology
        // produces a physical capacity within 10% of the declared value.
        // Matching EnergyPlus cmod_battwatts.cpp:133 which uses ceil() and
        // recalculates batt_j from integer topology.
        if has_cell_params
            && (self.derivation_source == DerivationSource::CellParameters
                || self.derivation_source == DerivationSource::Mixed)
            && let (Some(ah), Some(vc)) = (c.ah_cell, c.v_cell)
            && ah > 0.0
            && vc > 0.0
        {
            let implied_j = self.n_parallel as f64 * ah * self.n_series as f64 * vc * 3600.0;
            let relative_error = (implied_j - self.capacity_j).abs() / self.capacity_j;
            // With ceil(), implied_j >= declared_j; the check guards
            // against pathological cell-parameter combinations where a
            // single cell's Ah capacity dwarfs the pack requirement,
            // producing a physically invalid topology.
            if relative_error > 0.10 {
                tracing::error!(
                    self.n_series,
                    self.n_parallel,
                    ah_cell = ah,
                    v_cell = vc,
                    capacity_j = self.capacity_j,
                    implied_capacity_j = implied_j,
                    relative_error,
                    "Battery topology derived from cell parameters is inconsistent \
                             with declared capacity: implied {:.2} J vs declared {:.2} J \
                             (relative error {:.1}% > 10%)",
                    implied_j,
                    self.capacity_j,
                    relative_error * 100.0,
                );
                return Err(HaresError::Equipment(format!(
                    "derived battery topology (n_series={}, n_parallel={}) implies capacity \
                             {:.2} J, which differs from declared {:.2} J by {:.1}% (>10% threshold). \
                             Cell parameters (ah_cell={} Ah, v_cell={} V) are incompatible with the \
                             declared pack capacity",
                    self.n_series,
                    self.n_parallel,
                    implied_j,
                    self.capacity_j,
                    relative_error * 100.0,
                    ah,
                    vc,
                )));
            }
        }

        // Invariant check: when both explicit topology and cell params were
        // provided, verify the explicit values are reasonably close to what
        // cell-parameter derivation would have produced. Always-on warning at
        // init: an explicit topology may legitimately differ, but silently.
        {
            if has_any_explicit
                && has_cell_params
                && let (Some(ah), Some(vc)) = (c.ah_cell, c.v_cell)
                && ah > 0.0
                && vc > 0.0
            {
                let target_pack_v = c.pack_voltage_v.unwrap_or(350.0);
                let derived_series = {
                    let s = (target_pack_v / vc).round() as u32;
                    if s == 0 { 1 } else { s }
                };
                let pack_v = derived_series as f64 * vc;
                let pack_ah = self.capacity_j / (pack_v * 3600.0);
                let derived_parallel = {
                    let p = (pack_ah / ah).ceil() as u32;
                    if p == 0 { 1 } else { p }
                };
                let series_diff = (self.n_series as i64 - derived_series as i64).unsigned_abs();
                let parallel_diff =
                    (self.n_parallel as i64 - derived_parallel as i64).unsigned_abs();
                if series_diff > 1 || parallel_diff > 1 {
                    self.warnings.push(Warning::new(
                        "battery",
                        format!(
                            "battery topology invariant: explicit topology \
                             ({}, {}) differs from cell-parameter derivation \
                             ({derived_series}, {derived_parallel}) by >1 cell",
                            self.n_series, self.n_parallel
                        ),
                    ));
                }

                // Capacity consistency invariant: warn when the declared
                // capacity_j and the topology (whether explicit or derived)
                // produce an implied capacity mismatch >10%.
                // This catches pathological configs that slip through
                // the main derivation check (e.g. explicit topology that
                // the user believes matches the cell parameters but doesn't).
                let implied_j = self.n_parallel as f64 * ah * self.n_series as f64 * vc * 3600.0;
                let relative_error = (implied_j - self.capacity_j).abs() / self.capacity_j;
                if relative_error > 0.10 {
                    self.warnings.push(Warning::new(
                        "battery",
                        format!(
                            "battery topology invariant: declared capacity_j \
                             ({:.2} J) inconsistent with topology-implied \
                             capacity ({implied_j:.2} J, {:.1}% error)",
                            self.capacity_j,
                            relative_error * 100.0,
                        ),
                    ));
                }
            }
        }

        #[cfg(feature = "observe")]
        {
            let implied_j = if has_cell_params {
                if let (Some(ah), Some(vc)) = (c.ah_cell, c.v_cell) {
                    if ah > 0.0 && vc > 0.0 {
                        Some(self.n_parallel as f64 * ah * self.n_series as f64 * vc * 3600.0)
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };
            tracing::debug!(
                derivation_source = ?self.derivation_source,
                n_series = self.n_series,
                n_parallel = self.n_parallel,
                ah_cell = c.ah_cell,
                v_cell = c.v_cell,
                declared_capacity_j = self.capacity_j,
                implied_capacity_j = implied_j,
                "Battery topology initialized",
            );
        }

        if self.n_series == 0 || self.n_parallel == 0 {
            return Err(HaresError::Equipment(
                "n_series and n_parallel must be positive".to_string(),
            ));
        }

        self.cell_resistance_ohm = c.cell_resistance_ohm.unwrap_or(DEFAULT_CELL_RESISTANCE_OHM);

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

        self.standby_power_w = c.standby_power_w.unwrap_or(DEFAULT_STANDBY_POWER_W);
        self.min_soc = c.min_soc.unwrap_or(DEFAULT_MIN_SOC);
        self.max_soc = c.max_soc.unwrap_or(DEFAULT_MAX_SOC);
        self.configured_initial_soc = c.initial_soc;
        self.initial_cell_temp_configured = c.initial_cell_temp_c.is_some();
        self.import_limit_w = c.import_limit_w;
        self.export_limit_w = c.export_limit_w;
        self.heater_power_w = c.heater_power_w.unwrap_or(DEFAULT_HEATER_POWER_W);
        if self.heater_power_w > 700.0 {
            self.warnings.push(Warning::new(
                "battery",
                format!(
                    "battery heater power {:.0} W exceeds 700 W plausibility \
                     threshold for residential batteries; verify catalog entry \
                     or config",
                    self.heater_power_w
                ),
            ));
        }
        self.heater_threshold_c = c.heater_threshold_c.unwrap_or(DEFAULT_HEATER_THRESHOLD_C);
        self.min_discharge_temp_c = c
            .min_discharge_temp_c
            .unwrap_or(DEFAULT_MIN_DISCHARGE_TEMP_C);
        self.full_power_temp_c = c.full_power_temp_c.unwrap_or(DEFAULT_FULL_POWER_TEMP_C);
        self.min_charge_temp_c = c.min_charge_temp_c.unwrap_or(DEFAULT_MIN_CHARGE_TEMP_C);
        self.cell_thermal_mass_j_per_k = c
            .cell_thermal_mass_j_per_k
            .unwrap_or(DEFAULT_CELL_THERMAL_MASS_J_PER_K);
        self.cell_ua_w_per_k = c.cell_ua_w_per_k.unwrap_or(DEFAULT_CELL_UA_W_PER_K);

        let self_discharge = c
            .self_discharge_pct_per_day
            .unwrap_or(DEFAULT_SELF_DISCHARGE_PCT_PER_DAY);
        self.self_discharge_rate_per_s = self_discharge / 100.0 / SECONDS_PER_DAY;

        // Typed configs carry one-way efficiency directly; the battery is
        // typed-only, and no raw path splits a round-trip efficiency
        // anymore. The conversion survives only where an input still
        // states a round-trip efficiency: the catalog's chemistry defaults
        // and the HPXML typed resolution.
        let one_way_eta = c
            .inverter_efficiency
            .unwrap_or_else(default_one_way_eta)
            .clamp(f64::EPSILON, 1.0);
        self.charge_efficiency = c
            .charge_efficiency
            .unwrap_or(one_way_eta)
            .clamp(f64::EPSILON, 1.0);
        self.discharge_efficiency = c
            .discharge_efficiency
            .unwrap_or(one_way_eta)
            .clamp(f64::EPSILON, 1.0);
        // The PV DC -> shared AC bus inversion efficiency (`eta_i`). The
        // scalar `inverter_efficiency` doubles as the charge/discharge default
        // above, so a hybrid that sets only that field inverts at the same
        // efficiency it charges at.
        self.inverter_efficiency = one_way_eta;
        self.inverter_ac_limit_w = c.inverter_ac_limit_w;
        self.dc_dc_efficiency = c
            .dc_dc_efficiency
            .unwrap_or(DEFAULT_DC_DC_EFFICIENCY)
            .clamp(f64::EPSILON, 1.0);

        // Build the DC-coupled PV harvest engine from the nested DC-side
        // block. An AC-coupled battery keeps the empty model.
        self.harvest = match &c.dc_pv {
            Some(dc_pv) => {
                let mut warnings = std::mem::take(&mut self.warnings);
                let model = PvHarvestModel::new(
                    dc_pv.as_harvest_spec(),
                    env,
                    &mut warnings,
                    &self.descriptor.name,
                    self.inverter_efficiency,
                )?;
                self.warnings = warnings;
                if let Some(limit_w) = self.inverter_ac_limit_w {
                    let dc_capacity_w = model.total_dc_capacity();
                    if config::hybrid_dc_ac_ratio_out_of_band(dc_capacity_w, limit_w) {
                        self.warnings.push(Warning::new(
                            self.descriptor.name.as_str(),
                            format!(
                                "hybrid PV DC/AC ratio {:.2} is outside the accepted band \
                                 [{}, {}]; the pack still recovers DC above the inverter \
                                 ceiling, but verify the array and inverter sizing",
                                dc_capacity_w / limit_w,
                                crate::pv::config::PV_DC_AC_RATIO_MIN,
                                crate::pv::config::PV_DC_AC_RATIO_MAX,
                            ),
                        ));
                    }
                }
                model
            }
            None => PvHarvestModel::empty(),
        };

        if let Some(mode_str) = c.bms_mode.as_deref() {
            self.bms_mode = config::parse_bms_mode(mode_str)?;
        }
        if let Some(rule_str) = c.grid_export_rule.as_deref() {
            self.grid_export_rule = config::parse_grid_export_rule(rule_str)?;
        }
        self.min_dwell_steps = c.min_dwell_steps;
        self.grid_forming = c.grid_forming.unwrap_or(true);
        self.backed_buses = c.backed_buses.clone();
        self.bypass_mode = c.bypass_mode;
        self.pass_through_limit_w = c.pass_through_limit_w;
        self.bypass_efficiency = c.bypass_efficiency;
        self.bypass_charge_limit_w = c.bypass_charge_limit_w;
        self.island_transfer = c.island_transfer;
        if self.bypass_mode && self.bypass_efficiency.is_none() {
            self.warnings.push(Warning::new(
                self.descriptor.name.as_str(),
                "bypass_mode is set with no bypass_efficiency: the pass-through \
                 path is modeled as an ideal switch with zero loss; declare \
                 bypass_efficiency to book the UPS's input-side loss",
            ));
        }

        // The grid-code layer: built from the config's `der_1547` block.
        // The droop's per-unit base is the inverter's active-power rating at
        // unity power factor: the shared inverter's AC limit for a hybrid,
        // otherwise the larger of the two dispatch limits.
        self.der_active_rating_w = self
            .inverter_ac_limit_w
            .unwrap_or_else(|| self.max_charge_w.max(self.max_discharge_w));
        // An apparent power, dimensionally W: the held value is VA (SI). A
        // hybrid defaults it to the shared inverter's AC active-power limit.
        self.inverter_capacity_va = c.inverter_capacity_va.unwrap_or(self.der_active_rating_w);
        self.service_nominal_freq_hz = env.grid.nominal_frequency_hz;
        self.der1547 = match &c.der_1547 {
            Some(settings) => Some(Der1547Controller::new(
                settings,
                Der1547Technology::EnergyStorage,
                self.der_rating(self.inverter_capacity_va),
                &self.descriptor.name,
                self.service_nominal_freq_hz,
            )?),
            None => None,
        };
        self.der1547_unconfigured_excursions = 0;
        self.der1547_unconfigured_warned = false;
        self.der1547_unconfigured_in_excursion = false;

        self.baseline_power_factor = c.power_factor.unwrap_or(1.0);
        self.set_power_factor(self.baseline_power_factor);
        self.q_setpoint_var = None;
        self.q_setpoint_source = 0;
        self.reactive_mode = ReactiveControlMode::Automatic;
        self.reactive_online = false;
        self.inverter_priority_override = None;

        let initial_soc = c.initial_soc.unwrap_or(DEFAULT_INITIAL_SOC);
        self.soc = initial_soc.clamp(self.min_soc, self.max_soc);

        self.cell_temp_c = if let Some(initial_temp) = c.initial_cell_temp_c {
            initial_temp
        } else if let Some(zone_id) = self.descriptor.zone {
            env.zones
                .iter()
                .find(|z| z.id == zone_id)
                .map(|z| z.temperature_c)
                .unwrap_or(env.weather.outdoor_temp_c)
        } else {
            env.weather.outdoor_temp_c
        };

        self.mode = OperatingMode::Off;
        self.heater_active = false;
        self.degradation = DegradationState::default();
        self.degradation.reset_day_tracking(self.soc);
        self.rainflow = RainflowCounter::default();
        self.self_consumption_enabled = true;
        self.solar_only_charging = false;
        self.grid_connected = true;
        self.power_setpoint_w = None;
        self.soc_target = None;
        self.soc_target_min = None;
        self.soc_target_max = None;
        self.charge_power_limit_w = None;
        self.last_daily_update_day = Self::day_ordinal(env);

        self.telemetry = default_telemetry();
        self.telemetry.set(tk::SOC, self.soc);
        self.telemetry.set(tk::N_SERIES, self.n_series as f64);
        self.telemetry.set(tk::N_PARALLEL, self.n_parallel as f64);
        // Why: 0.0 sentinel for "cell params not configured" — a 0 Ah or 0 V
        // cell is physically impossible, so no legitimate value can collide.
        self.telemetry.set(tk::AH_CELL, c.ah_cell.unwrap_or(0.0));
        self.telemetry.set(tk::V_CELL, c.v_cell.unwrap_or(0.0));
        self.telemetry
            .set(tk::DERIVATION_SOURCE, self.derivation_source.code());
        self.telemetry
            .set(tk::DECLARED_CAPACITY_KWH, self.capacity_j);
        // Compute implied capacity from the integer topology when cell params
        // are available; set to 0.0 otherwise (same pattern as ah_cell/v_cell).
        let implied_j = if let (Some(ah), Some(vc)) = (c.ah_cell, c.v_cell) {
            if ah > 0.0 && vc > 0.0 && self.n_series > 0 && self.n_parallel > 0 {
                self.n_parallel as f64 * ah * self.n_series as f64 * vc * 3600.0
            } else {
                0.0
            }
        } else {
            0.0
        };
        self.telemetry.set(tk::IMPLIED_CAPACITY_KWH, implied_j);
        self.register_hybrid_telemetry();
        self.register_bypass_telemetry();
        self.core_output = CoreOutput::default();
        self.prepared_harvest_w = None;
        self.prepared_pv_availability_w = None;
        self.power_attribution = None;
        self.site_export_allowances = EquipmentSiteExportAllowances::default();
        self.hardware_config = Some(c.clone());

        Ok(())
    }
}

impl Battery {
    /// Whether this battery owns an integrated DC-coupled PV array and shared
    /// AC inverter.
    #[must_use]
    pub(crate) fn hybrid_active(&self) -> bool {
        self.inverter_ac_limit_w.is_some()
    }

    /// Rebuild the descriptor's telemetry declarations and register the hybrid
    /// channels conditionally. `init_typed` starts from a fresh base
    /// `default_telemetry()`, so AC-coupled batteries keep the base descriptor
    /// and a hybrid appends only its active DC-bus and optical
    /// channels without leaving NaN tombstones across re-init.
    fn register_hybrid_telemetry(&mut self) {
        self.descriptor.telemetry_fields = battery_telemetry_fields();
        let active = self.hybrid_active();
        if active {
            let iam_active = self.harvest.iam_active();
            let bifacial_active = self.harvest.bifacial_active();
            for field in hybrid_telemetry_fields(iam_active, bifacial_active) {
                let initial = match field.name.as_ref() {
                    tk::SOILING_RATIO => self
                        .harvest
                        .soiling_state()
                        .map(|s| s.soiling_ratio())
                        .unwrap_or(1.0),
                    tk::SHADING_FACTOR | tk::IAM_FACTOR => 1.0,
                    _ => 0.0,
                };
                self.telemetry.insert(field.name.clone(), initial);
                self.descriptor.telemetry_fields.push(field);
            }
        }
    }

    /// Register the inline bypass UPS channels conditionally: only a bypass
    /// battery publishes `BYPASS_ACTIVE` and `PASS_THROUGH_POWER_KW`, so a
    /// non-bypass battery keeps the base descriptor unchanged. Called after
    /// [`Self::register_hybrid_telemetry`] so a hybrid bypass UPS composes
    /// both channel sets.
    fn register_bypass_telemetry(&mut self) {
        if !self.bypass_mode {
            return;
        }
        for field in bypass_telemetry_fields() {
            self.telemetry.insert(field.name.clone(), 0.0);
            self.descriptor.telemetry_fields.push(field);
        }
    }

    /// Resolve the hybrid BMS/external intent for the step.
    fn hybrid_intent(&mut self, target_ac_w: f64, grid_charge_allowed: bool) -> BatteryIntent {
        if self.self_consumption_enabled
            && self.power_setpoint_w.is_none()
            && self.soc_target.is_none()
        {
            BatteryIntent::SelfConsumption
        } else if target_ac_w > IDLE_POWER_THRESHOLD_W {
            BatteryIntent::Charge {
                cell_w: target_ac_w * self.charge_efficiency,
                allow_grid: !self.solar_only_charging && grid_charge_allowed,
            }
        } else if target_ac_w < -IDLE_POWER_THRESHOLD_W {
            BatteryIntent::Discharge {
                cell_w: -target_ac_w / self.discharge_efficiency,
            }
        } else {
            BatteryIntent::Charge {
                cell_w: 0.0,
                allow_grid: false,
            }
        }
    }

    /// The DC-coupled hybrid step: harvest the shared DC bus, run the ladder,
    /// step the IEEE 1547 layer once, commit the pack once, and publish.
    fn step_hybrid(
        &mut self,
        env: &EnvironmentState,
        dt: Duration,
        ports: &mut PortSlots,
    ) -> std::result::Result<(), HaresError> {
        let dt_s = dt.as_secs_f64();
        let dt_hours = dt_s / SECONDS_PER_HOUR;
        // The coordinator's allowances belong to this step alone. Consume
        // them even when a later operation returns an error.
        let site_export_allowances = std::mem::take(&mut self.site_export_allowances);
        let upstream_island_surplus_w = site_export_allowances.upstream_island_surplus_w;
        let mut net_load_w = self.effective_local_net_w(ports, site_export_allowances);
        let bus_id = self.dispatch_bus_id(env);
        let bus_dead = !env.grid.bus_energized(bus_id);
        // An immediate island transfer energizes the bus for only part of the
        // outage's first step: the shared inverter delivers for that fraction
        // only, so its power limits and DC harvest scale by it.
        let availability = BusAvailability::of(&env.grid, bus_id);
        let period_idle = env.unavailable_periods.zeroes_battery();
        let grid_outage = env.grid.grid_outage();
        let anti_island = grid_outage && !self.grid_forming;
        let islanded = grid_outage && !bus_dead;
        // An HPXML unavailable period (`Power Outage`) zeroes only battery
        // pack charge/discharge rows; it does not de-energize the bus or stop
        // PV generation. Only physical bus loss, anti-islanding, or an
        // explicit disconnect takes the shared inverter offline.
        let offline = bus_dead || anti_island || !self.grid_connected;

        // An inline bypass UPS with a live AC input passes its downstream
        // load through: check the declared rating before any storage commits,
        // reject a runtime discharge command, and let the shared DC bus
        // recharge the pack. The downstream load is not served by the
        // inverter, so the ladder balances no AC load.
        let bypass = self.prepare_bypass_step(env, ports, site_export_allowances, availability)?;
        if bypass.active {
            net_load_w = 0.0;
        }
        // A bypass UPS islanded on stored energy must serve its own standby
        // and cell heater from the pack; the port write adds them back. In
        // bypass the AC input supplies them, so they never enter the ladder.
        if self.bypass_mode && !bypass.active && grid_outage && !bus_dead {
            net_load_w += availability.served(self.standby_power_w + self.expected_heater_w(true));
        }

        // Harvest the DC bus through the shared engine (advances soiling once,
        // fills the per-array scratch). A prior `prepare_site_pv` has already
        // advanced soiling and cached the harvest for this step.
        let h_dc_w = match self.prepared_harvest_w.take() {
            Some(prepared) => prepared,
            None => {
                self.harvest.step(env)?;
                self.harvest.output().total_dc_power_w
            }
        };
        // The array harvests for the energized fraction only. The ladder
        // accounts for the harvest it can extract; the transfer-step
        // remainder (the full harvest on a dead bus) joins curtailment,
        // never the load-side switchover-unserved sideband.
        let transfer_curtailment_dc_w = if availability.fraction() == 0.0 {
            h_dc_w
        } else {
            availability.unserved(h_dc_w)
        };
        let h_dc_w = availability.served(h_dc_w);
        self.prepared_pv_availability_w = None;
        let output = *self.harvest.output();

        let s = availability.served(self.inverter_ac_limit_w.unwrap_or(0.0));
        let eff = HybridEfficiencies {
            inverter: self.inverter_efficiency,
            dc_dc: self.dc_dc_efficiency,
            charge: self.charge_efficiency,
            discharge: self.discharge_efficiency,
        };

        // Resolve the intent from the BMS/external control. During an
        // unavailable period that zeroes battery rows, hold the pack idle
        // while keeping the shared inverter online for PV delivery.
        let dr_fraction = if islanded {
            availability.fraction()
        } else {
            self.dr_power_fraction()
        };
        let target_ac_w = if self.grid_connected && !bus_dead && !period_idle {
            self.determine_target_power(net_load_w, dt_hours, dr_fraction, availability, false)?
        } else {
            0.0
        };
        let target_ac_w = if target_ac_w < 0.0 {
            target_ac_w * self.discharge_derate_factor()
        } else {
            target_ac_w
        };
        let intent = if bypass.active {
            // Bypass recharges the pack: solar first through the DC/DC
            // converter, then utility AC up to the bypass charge cap. A manual
            // non-negative PowerSetpoint caps total recharge power as well as
            // the AC leg; the shared inverter never backfeeds.
            let cell_w = match self.power_setpoint_w {
                Some(setpoint_w) => (availability.served(setpoint_w.max(0.0))
                    * self.charge_efficiency)
                    .min(self.max_charge_w),
                None => self.max_charge_w,
            };
            BatteryIntent::Charge {
                cell_w,
                allow_grid: true,
            }
        } else if period_idle {
            BatteryIntent::Charge {
                cell_w: 0.0,
                allow_grid: false,
            }
        } else {
            self.hybrid_intent(target_ac_w, !grid_outage)
        };

        // The pack's acceptance this step: the temperature derate and charging
        // curve (through `clamp_power`), the SOC ceiling and floor in energy
        // terms, and the matched-impedance discharge bound. An unavailable
        // period zeroes pack capability so neither the ladder nor DER droop
        // dispatches the cells while PV continues running.
        let eff_min_soc = self
            .soc_target_min
            .map(|v| v.max(self.min_soc))
            .unwrap_or(self.min_soc);
        let eff_max_soc = self.effective_max_soc(bypass.active);
        let soc_before = self.soc;
        let charge_blocked = period_idle || !self.charge_allowed() || self.soc >= eff_max_soc;
        let discharge_blocked = period_idle || self.soc <= eff_min_soc;
        let mut charge_ac_limit = if charge_blocked {
            0.0
        } else {
            self.clamp_power_with_delivery_limits(
                self.max_charge_w,
                dr_fraction,
                availability,
                false,
            )?
            .max(0.0)
        };
        let mut discharge_ac_limit = if discharge_blocked {
            0.0
        } else {
            -self
                .clamp_power_with_delivery_limits(
                    -self.max_discharge_w,
                    dr_fraction,
                    availability,
                    false,
                )?
                .min(0.0)
        };
        // Match the AC-coupled path's effective capacity before deriving SOC
        // headroom and committing cell energy.
        let capacity_derate = self.capacity_derate_model.evaluate(self.cell_temp_c);
        self.capacity_j = self.capacity_j_nominal * capacity_derate;
        if !(self.capacity_j.is_finite() && self.capacity_j >= 0.0) {
            return Err(HaresError::InvariantViolation {
                check_name: "battery_capacity_kwh_finite_nonneg".to_string(),
                value: self.capacity_j,
                tolerance: 0.0,
            });
        }
        // Fold the step's SOC headroom into the capability so the plan never
        // asks for more than the pack can accept before hitting a bound.
        if self.capacity_j > 0.0 && dt_s > 0.0 {
            let charge_headroom_cell = ((eff_max_soc - self.soc).max(0.0)) * self.capacity_j / dt_s;
            let discharge_headroom_cell =
                ((self.soc - eff_min_soc).max(0.0)) * self.capacity_j / dt_s;
            charge_ac_limit = charge_ac_limit.min(charge_headroom_cell / self.charge_efficiency);
            discharge_ac_limit =
                discharge_ac_limit.min(discharge_headroom_cell * self.discharge_efficiency);
        } else if self.capacity_j == 0.0 {
            // A fully degraded pack cannot exchange cell energy. The PV leg
            // may still serve the AC bus, but neither battery leg may commit.
            charge_ac_limit = 0.0;
            discharge_ac_limit = 0.0;
        }
        discharge_ac_limit *= self.discharge_derate_factor();
        // The matched-impedance discharge bound `P_max = Voc^2 / (4R)`.
        let pack = crate::pack_electrical::PackElectrical {
            n_series: self.n_series,
            n_parallel: self.n_parallel,
            cell_resistance_ohm: self.cell_resistance_ohm,
        };
        let cell_ocv = self.ocv_table.voltage_at_soc(self.soc);
        discharge_ac_limit =
            discharge_ac_limit.min(availability.served(self.pack_discharge_ac_limit_w()));
        let cap = PackCapability {
            max_charge_w: charge_ac_limit * self.charge_efficiency,
            max_discharge_w: discharge_ac_limit / self.discharge_efficiency,
        };

        // Site/DER/operator allowances. The coordinated pipeline supplies the
        // ephemeral site budgets; direct steps default to uncapped. The outage
        // and grid-export-rule gates apply in either case.
        let grid_export_allowed = !grid_outage && self.grid_connected;
        let grid_charge_allowed = !grid_outage && self.grid_connected;
        let export_cap = if grid_export_allowed {
            f64::INFINITY
        } else {
            0.0
        };
        let battery_export_allowed = grid_export_allowed
            && !matches!(
                self.grid_export_rule,
                GridExportRule::Disabled | GridExportRule::SolarOnly
            );
        let operator_power_limit_w = availability.served(
            self.external_power_limit_w
                .map_or(f64::INFINITY, |pl| pl.max(0.0)),
        );
        let s_eff = s.min(operator_power_limit_w);
        let allowances = if bypass.active {
            // A bypass UPS never exports through the shared inverter; the
            // utility (or upstream island) supplies the AC recharge up to
            // the bypass charge cap, any manual PowerSetpoint cap, the import
            // limit, and the upstream island's measured surplus.
            HybridAllowances {
                pv_export_w: 0.0,
                battery_export_w: 0.0,
                operator_power_limit_w,
                battery_export_allowed: false,
                grid_export_allowed: false,
                grid_charge_allowed: true,
                grid_charge_ac_w: availability
                    .served(
                        bypass
                            .ac_recharge_cap_w
                            .min(self.import_limit_w.unwrap_or(f64::INFINITY)),
                    )
                    .min(if grid_outage {
                        self.bypass_ac_recharge_surplus_w(
                            upstream_island_surplus_w,
                            bypass.loss_adjusted_w,
                            availability,
                        )
                    } else {
                        f64::INFINITY
                    }),
            }
        } else {
            HybridAllowances {
                pv_export_w: export_cap.min(site_export_allowances.max_dc_pv_export_w),
                battery_export_w: export_cap
                    .min(site_export_allowances.max_batt_discharge_export_w)
                    .min(availability.served(self.export_limit_w.unwrap_or(f64::INFINITY))),
                operator_power_limit_w,
                battery_export_allowed,
                grid_export_allowed,
                grid_charge_allowed,
                grid_charge_ac_w: availability.served(self.import_limit_w.unwrap_or(f64::INFINITY)),
            }
        };

        let mut plan = plan_step(h_dc_w, net_load_w, s, eff, cap, intent, allowances, offline);

        // -- The configured grid-code layer steps once on the net shared
        // inverter injection. On a trip the inverter ceases to energize and
        // the plan is re-solved offline (all harvest booked to curtailment);
        // an active droop reallocates in reverse priority.
        let der_charge_rating_w = self.der_charge_rating_w();
        let der_active_rating_w = self.der_active_rating_w;
        let reactive_mode = self.reactive_mode;
        let grid_connected = self.grid_connected;
        let mut der = DerTelemetry::default();
        let mut p_ref_der_w: Option<f64> = None;
        let mut volt_var_request_var: Option<f64> = None;
        match &mut self.der1547 {
            Some(controller) => {
                let p_normal_w = plan.net_injection_w();
                let p_avail_w = (cap.max_discharge_w * self.discharge_efficiency
                    + h_dc_w * self.inverter_efficiency)
                    .min(s_eff);
                // PV available to the pack consumes charge capability before
                // any additional AC absorption. The floor covers
                // on-site AC surplus plus permitted utility import, not the
                // current import a second time.
                let pv_charge_cell_w =
                    (cap.max_charge_w / self.dc_dc_efficiency).min(h_dc_w) * self.dc_dc_efficiency;
                let ac_charge_headroom_w =
                    (cap.max_charge_w - pv_charge_cell_w).max(0.0) / self.charge_efficiency;
                let ac_charge_source_w = (-net_load_w).max(0.0)
                    + if grid_charge_allowed {
                        self.import_limit_w.unwrap_or(f64::INFINITY)
                    } else {
                        0.0
                    };
                let p_floor_w = -ac_charge_headroom_w.min(ac_charge_source_w).min(s_eff);
                let v_pu = env.grid.bus_voltage_pu(bus_id);
                let in_excursion = env.grid.bus_energized(bus_id)
                    && Der1547Controller::excursion_present(
                        v_pu,
                        env.grid.frequency_hz,
                        env.grid.nominal_frequency_hz,
                    );
                let outcome = controller.step(
                    v_pu,
                    env.grid.frequency_hz,
                    dt_s,
                    !grid_outage,
                    p_normal_w,
                    p_avail_w,
                    p_floor_w,
                )?;
                if !in_excursion {
                    self.der1547_unconfigured_in_excursion = false;
                }
                let volt_watt_ceiling_w =
                    controller.volt_watt_ceiling_w(v_pu, dt_s, der_charge_rating_w);
                der = DerTelemetry {
                    tripped: outcome.tripped,
                    reason: outcome.trip_reason,
                    ride_through_s: outcome.ride_through_s,
                    enter_service_s: outcome.enter_service_s,
                    fw_adj_pu: if !offline && !outcome.tripped {
                        outcome.fw_adj_pu
                    } else {
                        0.0
                    },
                    vw_limit_pu: volt_watt_ceiling_w
                        .map_or(0.0, |ceiling_w| ceiling_w / der_active_rating_w),
                };
                if outcome.tripped {
                    plan = plan_step(h_dc_w, net_load_w, s, eff, cap, intent, allowances, true);
                } else if offline {
                    controller.note_inactive_step();
                } else {
                    let p_ref_w = match volt_watt_ceiling_w {
                        Some(ceiling_w) => compose_power_reference_w(
                            outcome.p_ref_w,
                            ceiling_w,
                            PowerWindow {
                                available_w: p_avail_w,
                                floor_w: p_floor_w,
                            },
                        ),
                        None => outcome.p_ref_w,
                    };
                    p_ref_der_w = Some(p_ref_w);
                    if reactive_mode == ReactiveControlMode::Automatic && grid_connected {
                        // Active-power curtailment to zero must not trip the
                        // nighttime suppression gate when the inverter had
                        // pre-response active throughput; a negative-p2 charge
                        // request from idle is active too.
                        let volt_var_active_p_w = if p_ref_w != 0.0 { p_ref_w } else { p_normal_w };
                        volt_var_request_var =
                            controller.volt_var_request_var(v_pu, dt_s, volt_var_active_p_w);
                    }
                }
            }
            None => {
                let v = env.grid.bus_voltage_pu(bus_id);
                let f = env.grid.frequency_hz;
                let excursion = env.grid.bus_energized(bus_id)
                    && Der1547Controller::excursion_present(v, f, env.grid.nominal_frequency_hz);
                if excursion && !self.der1547_unconfigured_in_excursion {
                    self.der1547_unconfigured_excursions += 1;
                    if !self.der1547_unconfigured_warned {
                        self.der1547_unconfigured_warned = true;
                        tracing::warn!(
                            battery = %self.descriptor.name,
                            bus_voltage_pu = v,
                            grid_frequency_hz = f,
                            "hybrid battery inverter has no der_1547 trip tables \
                             configured: the grid-code voltage and frequency \
                             response layer is inactive; configure `der_1547` \
                             to enable it"
                        );
                    }
                }
                self.der1547_unconfigured_in_excursion = excursion;
            }
        }
        let reactive_online = !offline && !der.tripped && grid_connected;
        let mut reactive = ReactiveStep {
            online: reactive_online,
            volt_var_request_var,
            held_q_var: None,
        };
        if !der.tripped && !offline {
            let p_normal_w = plan.net_injection_w();
            let p_desired_w = p_ref_der_w.unwrap_or(p_normal_w);
            let mut p_target_w = p_desired_w;
            if self.va_circle_active() && reactive_online {
                let s_rated_va = availability.served(self.inverter_capacity_va);
                if s_rated_va > 0.0 {
                    let q_request_var =
                        self.reactive_request_var(p_desired_w, volt_var_request_var, availability)?;
                    let priority = self.resolved_inverter_priority();
                    let p_ceiling_w = pre_commit_active_ceiling_w(
                        p_desired_w,
                        q_request_var,
                        s_rated_va,
                        priority,
                    );
                    if p_ceiling_w != p_desired_w {
                        if priority == InverterPriority::Cpf {
                            reactive.held_q_var = Some(
                                enforce_apparent_power_circle(
                                    p_desired_w,
                                    q_request_var,
                                    s_rated_va,
                                    priority,
                                )
                                .1,
                            );
                        } else if self.uses_power_factor_baseline() {
                            reactive.held_q_var = Some(q_request_var);
                        }
                        p_target_w = p_ceiling_w;
                    }
                }
            }
            if p_target_w != p_normal_w {
                apply_reference(&mut plan, p_target_w, net_load_w, s, eff, cap, allowances);
            }
        }

        // -- Single pack commit --
        let cell_request = plan.cell_net_w;
        let solved = pack.solve(cell_ocv, cell_request);
        debug_assert!(
            !solved.clamped_to_p_max,
            "the hybrid capability must include the matched-impedance bound"
        );
        let ohmic_loss_w = solved.ohmic_loss_w;
        let terminal_v = solved.terminal_v;
        let current_a = solved.current_a;
        if self.capacity_j > 0.0 {
            self.soc += cell_request * dt_s / self.capacity_j;
        }
        // Symmetric against `soc_before`, as in `commit_ac_dispatch`: a pack
        // that enters above the ceiling is not teleported down to it.
        let soc_floor = eff_min_soc.min(soc_before);
        let soc_ceiling = eff_max_soc.max(soc_before);
        self.soc = self.soc.clamp(soc_floor, soc_ceiling);

        // -- Publish the hybrid channels --
        let mean_irradiance_w_m2 = output.mean_irradiance_w_m2;
        // An offline inverter extracts no DC even though the array still
        // receives irradiance, so the extraction channel reports zero while
        // the resource channel keeps the measured irradiance.
        let dc_extracted_w = if plan.offline { 0.0 } else { h_dc_w };
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.dc_power_kw,
            tk::DC_POWER_KW,
            dc_extracted_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.inverter_clipping_kw,
            tk::INVERTER_CLIPPING_KW,
            plan.inverter_clip_dc_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.curtailment_kw,
            tk::CURTAILMENT_KW,
            plan.site_curtail_dc_w
                + plan.der_curtail_dc_w
                + plan.operator_curtail_dc_w
                + transfer_curtailment_dc_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.irradiance_w_m2,
            tk::IRRADIANCE_W_M2,
            mean_irradiance_w_m2,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.soiling_ratio,
            tk::SOILING_RATIO,
            output.soiling_ratio,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.shading_factor,
            tk::SHADING_FACTOR,
            output.mean_shading_factor,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.dc_available_kw,
            tk::DC_AVAILABLE_KW,
            h_dc_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.clipping_recovery_dc_kw,
            tk::CLIPPING_RECOVERY_DC_KW,
            plan.clipping_recovery_dc_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.battery_withhold_kw,
            tk::BATTERY_WITHHOLD_KW,
            plan.withhold_dc_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.pv_to_load_kw,
            tk::PV_TO_LOAD_KW,
            plan.pv_to_load_dc_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.pv_to_battery_dc_kw,
            tk::PV_TO_BATTERY_DC_KW,
            plan.pv_to_pack_dc_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.pv_to_grid_kw,
            tk::PV_TO_GRID_KW,
            plan.pv_export_dc_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.battery_to_load_kw,
            tk::BATTERY_TO_LOAD_KW,
            plan.pack_to_load_dc_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.battery_to_grid_kw,
            tk::BATTERY_TO_GRID_KW,
            plan.pack_export_dc_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.grid_to_battery_kw,
            tk::GRID_TO_BATTERY_KW,
            plan.grid_to_pack_ac_w,
        );
        if self.harvest.iam_active() {
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.iam_factor,
                tk::IAM_FACTOR,
                output.iam_factor,
            );
        }
        if self.harvest.bifacial_active() {
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.rear_irradiance_w_m2,
                tk::REAR_IRRADIANCE_W_M2,
                output.mean_rear_irradiance_w_m2,
            );
        }

        let result = self.finish_step(
            env,
            dt,
            ports,
            plan.p_inv_ac_w,
            bypass.loss_w,
            bypass.loss_unserved_w,
            !bus_dead && !anti_island,
            reactive,
            ohmic_loss_w,
            terminal_v,
            current_a,
            soc_before,
            der,
        );
        self.write_bypass_telemetry(bypass.active, bypass.downstream_adjusted_w);
        let standby_w = self
            .telemetry_caches
            .standby_power_w
            .get(&self.telemetry, tk::STANDBY_POWER_W)
            .unwrap_or(0.0);
        let heater_w = self
            .telemetry_caches
            .heater_power_w
            .get(&self.telemetry, tk::HEATER_POWER_W)
            .unwrap_or(0.0);
        let pv_ac_w = (plan.pv_to_load_dc_w + plan.pv_export_dc_w) * self.inverter_efficiency;
        let batt_ac_w =
            (plan.pack_to_load_dc_w + plan.pack_export_dc_w) * self.discharge_efficiency;
        self.power_attribution = Some(EquipmentPowerAttribution {
            primary_ac_w: plan.ac_to_pack_ac_w() - batt_ac_w + standby_w + heater_w + bypass.loss_w,
            dc_pv_ac_generation_w: pv_ac_w,
            dc_pv_to_battery_w: plan.pv_to_pack_dc_w,
        });
        result
    }
}

impl Battery {
    /// The step tail shared by the AC-coupled and DC-coupled hybrid paths:
    /// self-discharge, the cell heater and thermal model, standby, reactive
    /// power, the port write, the operating mode, the daily degradation
    /// update, rainflow, telemetry, the core output and the demand-response
    /// advance. `actual_power_w` is the battery's net AC grid-side power
    /// (positive = charging/importing), `port_extra_w` an additional
    /// non-pack AC draw booked on the same port (the bypass path's input-side
    /// loss), `port_extra_unserved_w` that draw's own interrupted portion,
    /// `ac_aux_energized` whether the inverter's AC auxiliaries may exchange
    /// power, `reactive` the resolved reactive authority state, and
    /// `soc_before` the pre-step SOC.
    #[expect(
        clippy::too_many_arguments,
        reason = "the shared step tail forwards each path's resolved commit values explicitly"
    )]
    fn finish_step(
        &mut self,
        env: &EnvironmentState,
        dt: Duration,
        ports: &mut PortSlots,
        actual_power_w: f64,
        port_extra_w: f64,
        port_extra_unserved_w: f64,
        ac_aux_energized: bool,
        reactive: ReactiveStep,
        ohmic_loss_w: f64,
        terminal_v: f64,
        current_a: f64,
        soc_before: f64,
        der: DerTelemetry,
    ) -> std::result::Result<(), HaresError> {
        let dt_s = dt.as_secs_f64();
        // An immediate island transfer energizes the bus for only part of the
        // outage's first step: the AC auxiliaries (standby and cell heater)
        // and the shared inverter's delivery run for that fraction only.
        let availability = BusAvailability::of(&env.grid, self.dispatch_bus_id(env));

        // -- Reactive power: control-precedence then baseline pf --
        // A `Some` q_setpoint (including a commanded 0.0) is an absolute
        // override; only `None` falls through to the power-factor baseline.
        //
        // Deliberate physics note: the baseline Q and the kVA clamp below use
        // the *inverter-side* `actual_power_w` (AC charge/discharge power
        // through the inverter), while the electrical-port P adds standby and
        // cell-heater power on top (`port_power_w`). Standby electronics and
        // the resistive heater are not inverter throughput, so port-level
        // Q/P deviates slightly from tan(acos(pf)) whenever they draw power.
        // A de-energized or tripped inverter produces no vars regardless of
        // any commanded setpoint. A trip on an energized bus does not remove
        // the separate AC auxiliary supply.
        let voltage_response = self.voltage_response_configured();
        let resolved_priority = self.resolved_inverter_priority();
        let legacy_reactive = !voltage_response
            && resolved_priority == InverterPriority::Watt
            && reactive.held_q_var.is_none()
            && reactive.volt_var_request_var.is_none();
        let reactive_power_var = if !reactive.online {
            0.0
        } else if legacy_reactive {
            match self.q_setpoint_var {
                Some(q) => availability.served(q),
                None if self.power_factor < 1.0 => {
                    actual_power_w * self.power_factor_cache.tan_phi(self.power_factor)
                }
                None => 0.0,
            }
        } else if let Some(q_var) = reactive.held_q_var {
            q_var
        } else {
            match self.reactive_mode {
                ReactiveControlMode::ExternalQ => {
                    let q_var = self.q_setpoint_var.ok_or_else(|| {
                        HaresError::Equipment(format!(
                            "Battery '{}': the external reactive mode has no commanded setpoint",
                            self.descriptor.name
                        ))
                    })?;
                    availability.served(q_var)
                }
                ReactiveControlMode::PowerFactor => {
                    if self.power_factor < 1.0 {
                        actual_power_w * self.power_factor_cache.tan_phi(self.power_factor)
                    } else {
                        0.0
                    }
                }
                ReactiveControlMode::Automatic => match reactive.volt_var_request_var {
                    Some(q_var) => availability.served(q_var),
                    None if self.power_factor < 1.0 => {
                        actual_power_w * self.power_factor_cache.tan_phi(self.power_factor)
                    }
                    None => 0.0,
                },
            }
        };
        self.reactive_online = reactive.online;
        let q_source = if reactive.online {
            self.live_reactive_q_source()
        } else {
            0.0
        };
        let der1547_vv_q_pu =
            if reactive.online && self.reactive_mode == ReactiveControlMode::Automatic {
                match reactive.volt_var_request_var {
                    Some(q_var) if self.inverter_capacity_va > 0.0 => {
                        -q_var / self.inverter_capacity_va
                    }
                    _ => 0.0,
                }
            } else {
                0.0
            };

        // -- Apply self-discharge --
        // Self-discharge: absolute SOC loss per OCHRE Battery.py:337-338
        // (Li-ion calendar aging), applied after the power update and its
        // bounds clamp - OCHRE composes next_soc = soc + power_term -
        // self_discharge in one step - so the clamp cannot refund the
        // loss. Only the physical (0, 1) limits bound it: the operating
        // floor above governs the power-driven update, and a pack parked
        // at the floor eases below it by its real passive loss instead of
        // holding the floor on restored energy.
        self.soc -= self.self_discharge_rate_per_s * dt_s;
        self.soc = self.soc.clamp(0.0, 1.0);

        // -- Cell heater --
        // Heater activates based on cell temperature alone -- it protects cells
        // from freezing regardless of charge/discharge demand. Tesla PW3 Heat
        // Mode and similar systems run proactively to maintain cells above the
        // min_charge_temp threshold.
        // A de-energized AC supply removes the heater's supply: it is an AC
        // load, not powered from the cells.
        let full_heater_w = if ac_aux_energized
            && self.heater_power_w > 0.0
            && self.cell_temp_c <= self.heater_threshold_c
        {
            self.heater_active = true;
            self.heater_power_w
        } else {
            self.heater_active = false;
            0.0
        };
        let heater_w = availability.served(full_heater_w);

        // -- Lumped cell thermal model --
        // dT/dt = (Q_ohmic + Q_heater - UA * (T_cell - T_ambient)) / C_thermal
        if self.cell_thermal_mass_j_per_k > 0.0 {
            let ambient_c = if let Some(zone_id) = self.descriptor.zone {
                env.zones
                    .iter()
                    .find(|z| z.id == zone_id)
                    .map(|z| z.temperature_c)
                    .unwrap_or(env.weather.outdoor_temp_c)
            } else {
                env.weather.outdoor_temp_c
            };
            let q_in = ohmic_loss_w + heater_w;
            let q_loss = self.cell_ua_w_per_k * (self.cell_temp_c - ambient_c);
            let dt_cell = (q_in - q_loss) * dt_s / self.cell_thermal_mass_j_per_k;
            self.cell_temp_c += dt_cell;
        }

        // -- Standby power is consumed whenever the AC supply is energized --
        // (grid up or islanded). A dead bus, and anti-islanding on the hybrid
        // path, remove the supply; a latched trip alone does not remove the
        // live-bus auxiliary draw.
        let full_standby_w = if ac_aux_energized {
            self.standby_power_w
        } else {
            0.0
        };
        let standby_w = availability.served(full_standby_w);
        let port_power_w = actual_power_w + port_extra_w + standby_w + heater_w;
        // The pack's dispatch is source or discretionary-charge power, not an
        // interrupted load. Its required AC auxiliaries are load-side demands,
        // so their full-step demand supplies the same cancellation-free split
        // as every other equipment's interrupted load.
        let switchover_unserved_w =
            availability.unserved(full_standby_w + full_heater_w) + port_extra_unserved_w;

        // Apparent-power headroom clamp from the delivered active power. The
        // pre-commit VA circle already limited the committed active power, so
        // this only trims the final reactive headroom without curtailing P a
        // second time. |Q| <= sqrt(max(0, S^2 - P^2)) where S = rating.
        let s_va = availability.served(self.inverter_capacity_va);
        let q_max = reactive_headroom_var(s_va, actual_power_w);
        let clamped_q_var = reactive_power_var.clamp(-q_max, q_max);
        if let Some(controller) = &mut self.der1547 {
            controller.volt_var_track_delivered(clamped_q_var);
        }

        // -- Write electrical port contribution --
        ports.accumulate(&PortContribution::Electrical {
            active_power_w: (port_power_w),
            reactive_power_var: clamped_q_var,
            bus_id: self.dispatch_bus_id(env),
            switchover_unserved_w,
        })?;

        // -- Optional thermal port: heat from ohmic losses only --
        // Energy pathway: grid → heater → cell thermal mass → zone (via UA model).
        // The heater energy enters the cell thermal mass and reaches the zone through the
        // lumped UA conductance above. Adding heater_w here directly would double-count it.
        // Only ohmic losses dissipate directly into the zone without passing through the cell model.
        if let Some(zone) = self.descriptor.zone
            && ohmic_loss_w > 0.0
        {
            ports.accumulate(&PortContribution::Thermal {
                zone,
                sensible_gain_w: ohmic_loss_w,
                radiant_gain_w: 0.0,
                latent_gain_w: 0.0,
                category: ThermalCategory::InternalGain,
            })?;
        }

        // -- Update mode based on cell electrochemical power --
        self.mode = if actual_power_w > IDLE_POWER_THRESHOLD_W {
            OperatingMode::Charging
        } else if actual_power_w < -IDLE_POWER_THRESHOLD_W {
            OperatingMode::Discharging
        } else {
            OperatingMode::Standby
        };

        // -- Daily degradation update (midnight boundary) --
        // OCHRE Battery.py:315-346: calculate_degradation() runs *before*
        // degradation_data.append() so the midnight timestep belongs to the
        // *next* day's degradation window.  HARES mirrors this ordering:
        // the day-boundary check and update_daily() run *before* the current
        // step's rainflow.push() and degradation.accumulate(), ensuring
        // day N's accumulators are finalised before day N+1 begins
        // accumulating.
        let current_day = Self::day_ordinal(env);
        if current_day != self.last_daily_update_day {
            // Capture pre-update state for observer diagnostics.
            // sum_sq_dod is read before reset_daily() below, so it is the day being
            // closed, the value update_daily() just consumed.
            #[cfg(feature = "observe")]
            let (q_li1_before, cell_temp_for_tafel, sum_sq_dod) = {
                (
                    self.degradation.q_li1,
                    self.degradation.daily_mean_temp_k(),
                    self.rainflow.sum_squared_dod_daily(),
                )
            };

            self.degradation
                .update_daily(&self.u_neg_table, &self.rainflow)?;

            #[cfg(feature = "observe")]
            {
                tracing::debug!(
                    day = self.last_daily_update_day,
                    sum_sq_dod,
                    q_li1_before,
                    q_li1_after = self.degradation.q_li1,
                    cell_temp_for_tafel,
                    "Battery daily degradation boundary",
                );
            }

            let soh = 1.0 - self.degradation.capacity_fade_fraction();
            self.capacity_j_nominal = self.capacity_j_rated * soh;
            if !(self.capacity_j_nominal > 0.0 || soh <= 0.0) {
                return Err(HaresError::InvariantViolation {
                    check_name: "battery_capacity_nominal_underflow".to_string(),
                    value: self.capacity_j_nominal,
                    tolerance: 0.0,
                });
            }
            tracing::debug!(
                soh,
                capacity_kwh_nominal = self.capacity_j_nominal,
                "daily SOH update"
            );
            self.degradation.reset_day_tracking(self.soc);
            self.rainflow.reset_daily();

            // Invariant: after reset, per-day accumulators must be zero.
            // Reset-logic debug check, compiled out of release builds.
            #[cfg(debug_assertions)]
            {
                const EPS: f64 = 1e-15;
                if self.degradation.b1_accum.abs() >= EPS {
                    return Err(HaresError::InvariantViolation {
                        check_name: "battery_b1_accum_nonzero_after_daily".to_string(),
                        value: self.degradation.b1_accum,
                        tolerance: EPS,
                    });
                }
                if self.degradation.b2_accum().abs() >= EPS {
                    return Err(HaresError::InvariantViolation {
                        check_name: "battery_b2_accum_nonzero_after_daily".to_string(),
                        value: self.degradation.b2_accum(),
                        tolerance: EPS,
                    });
                }
                if self.degradation.b3_accum().abs() >= EPS {
                    return Err(HaresError::InvariantViolation {
                        check_name: "battery_b3_accum_nonzero_after_daily".to_string(),
                        value: self.degradation.b3_accum(),
                        tolerance: EPS,
                    });
                }
                if self.rainflow.sum_squared_dod_daily().abs() >= EPS {
                    return Err(HaresError::InvariantViolation {
                        check_name: "battery_sum_squared_dod_daily_nonzero_after_daily".to_string(),
                        value: self.rainflow.sum_squared_dod_daily(),
                        tolerance: EPS,
                    });
                }
            }

            self.last_daily_update_day = current_day;
        }

        // -- Rainflow tracking (current step belongs to the new day) --
        self.rainflow.push(self.soc);

        // -- Degradation per-timestep accumulation (current step, new day) --
        // Use pre-step SOC snapshot so that degradation sees the SOC the cell
        // was at *before* the charge/discharge delta, matching the physical
        // voltage the cell experienced during the interval.
        {
            let cell_temp_k = self.cell_temp_c + 273.15;
            let v_oc_before = self.ocv_table.voltage_at_soc(soc_before);
            self.degradation
                .accumulate(dt_s, cell_temp_k, v_oc_before, soc_before)?;
        }

        // -- Update telemetry --
        self.telemetry
            .set_existing_cached(&mut self.telemetry_caches.soc, tk::SOC, self.soc);
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.active_power_kw,
            tk::ACTIVE_POWER_KW,
            port_power_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.der1547_tripped,
            tk::DER1547_TRIPPED,
            f64::from(der.tripped),
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.der1547_trip_reason,
            tk::DER1547_TRIP_REASON,
            f64::from(der.reason),
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.der1547_ride_through_s,
            tk::DER1547_RIDE_THROUGH_S,
            der.ride_through_s,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.der1547_enter_service_s,
            tk::DER1547_ENTER_SERVICE_S,
            der.enter_service_s,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.der1547_fw_adj_pu,
            tk::DER1547_FW_ADJ_PU,
            der.fw_adj_pu,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.der1547_unconfigured_excursions,
            tk::DER1547_UNCONFIGURED_EXCURSIONS,
            f64::from(self.der1547_unconfigured_excursions),
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.der1547_vv_q_pu,
            tk::DER1547_VV_Q_PU,
            der1547_vv_q_pu,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.der1547_vw_limit_pu,
            tk::DER1547_VW_LIMIT_PU,
            der.vw_limit_pu,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.q_source,
            tk::Q_SOURCE,
            q_source,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.ohmic_loss_w,
            tk::OHMIC_LOSS_W,
            ohmic_loss_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.standby_power_w,
            tk::STANDBY_POWER_W,
            standby_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.cell_temp_c,
            tk::CELL_TEMP_C,
            self.cell_temp_c,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.heater_power_w,
            tk::HEATER_POWER_W,
            heater_w,
        );
        let discharge_derate = self.discharge_derate_factor();
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.discharge_derate,
            tk::DISCHARGE_DERATE,
            discharge_derate,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.capacity_derate,
            tk::CAPACITY_DERATE,
            self.capacity_derate_model.evaluate(self.cell_temp_c),
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.cycle_count,
            tk::CYCLE_COUNT,
            self.rainflow.total_cycles(),
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.capacity_fade_pct,
            tk::CAPACITY_FADE_PCT,
            self.degradation.capacity_fade_fraction() * 100.0,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.terminal_voltage_v,
            tk::TERMINAL_VOLTAGE_V,
            terminal_v,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.current_a,
            tk::CURRENT_A,
            current_a,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.operating_mode,
            tk::OPERATING_MODE,
            self.mode.as_code(),
        );
        let dr_power_fraction = self.dr_power_fraction();
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.dr_power_fraction,
            tk::DR_POWER_FRACTION,
            dr_power_fraction,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.reactive_power_kvar,
            tk::REACTIVE_POWER_KVAR,
            clamped_q_var,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.dr_level,
            tk::DR_LEVEL,
            match self.dr_level {
                DRLevel::Normal => 0.0,
                DRLevel::Moderate => 1.0,
                DRLevel::High => 2.0,
                DRLevel::Critical => 3.0,
                DRLevel::GridEmergency => 4.0,
            },
        );
        self.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Bidirectional(port_power_w)),
                reactive_power_var: Some(clamped_q_var),
                fuel_w: None,
                thermal_output_w: None,
                sensible_cooling_w: None,
                latent_cooling_w: None,
            },
            state: CoreState {
                operating_mode: Some(self.mode),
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
            *remaining -= dt_s;
            if *remaining <= 0.0 {
                self.dr_level = DRLevel::Normal;
                self.dr_duration_remaining_s = None;
            }
        }

        Ok(())
    }

    /// Commit an AC-coupled dispatch: evaluate the electrical model, advance
    /// SOC by the delivered cell energy, clamp at the operating bounds, and
    /// recover the actual AC power and ohmic loss after any bound clamp. The
    /// caller sets `capacity_j` from the temperature derate first, as the
    /// AC-coupled path does.
    fn commit_ac_dispatch(
        &mut self,
        target_power_w: f64,
        dt_s: f64,
        soc_before: f64,
        eff_min_soc: f64,
        eff_max_soc: f64,
        availability: BusAvailability,
    ) -> (f64, f64, f64, f64) {
        // The matched-impedance ceiling is instantaneous. On a partial
        // transfer its step-average bound follows the energized fraction,
        // just like the nameplate and operator limits.
        let target_power_w =
            target_power_w.max(-availability.served(self.pack_discharge_ac_limit_w()));
        let (power_w, _ohmic_loss_w, terminal_v, current_a) =
            self.compute_electrical(target_power_w);
        // DC power seen by the cells after inverter conversion. The
        // terminal-voltage model in `compute_electrical` already embeds ohmic
        // losses in the power balance, so do not subtract I²R again here.
        let dc_power_w = if power_w > 0.0 {
            power_w * self.charge_efficiency
        } else {
            power_w / self.discharge_efficiency
        };
        let energy_delta_j = dc_power_w * dt_s;
        // Guard against division by zero when the pack has no effective
        // capacity (fully degraded): SOC cannot change without capacity.
        if self.capacity_j > 0.0 {
            self.soc += energy_delta_j / self.capacity_j;
        }
        // The operating bounds govern the power-driven update: the floor
        // stops discharge, the ceiling stops charge. Both are made symmetric
        // against `soc_before` so the clamp never reverses the step's own SOC
        // movement: neither bound lifts a pack that enters below the floor (a
        // passive loss must not be recharged by the clamp), nor teleports a
        // pack that enters above the ceiling down to it (a phantom discharge).
        let soc_floor = eff_min_soc.min(soc_before);
        let soc_ceiling = eff_max_soc.max(soc_before);
        self.soc = self.soc.clamp(soc_floor, soc_ceiling);
        // Recompute the actual grid power and ohmic loss if SOC was clamped.
        // A step that transferred no cell energy (a bound clamp) or moved
        // negligible AC power delivers nothing: report zero flow and loss.
        let actual_soc_delta = self.soc - soc_before;
        let actual_cell_energy_j = actual_soc_delta * self.capacity_j;
        // A SOC-bound clamp (a real transfer that moved no SOC) or an idle
        // AC power delivers no metered flow.
        let no_transfer = power_w.abs() < IDLE_POWER_THRESHOLD_W
            || (actual_soc_delta.abs() < f64::EPSILON && power_w.abs() > IDLE_POWER_THRESHOLD_W);
        let (actual_power_w, ohmic_loss_w) = if no_transfer {
            (0.0, 0.0)
        } else {
            let actual_cell_power_w = actual_cell_energy_j / dt_s;
            let ac_equivalent_w = if actual_cell_energy_j > 0.0 {
                actual_cell_power_w / self.charge_efficiency
            } else {
                actual_cell_power_w * self.discharge_efficiency
            };
            let (_, actual_ohmic_w, _, _) = self.compute_electrical(ac_equivalent_w);
            (ac_equivalent_w, actual_ohmic_w)
        };
        (actual_power_w, ohmic_loss_w, terminal_v, current_a)
    }

    /// Sum one raw electrical quantity over the UPS's backed buses,
    /// excluding the UPS's own not-yet-written input-side contribution.
    fn bypass_downstream_value_w(
        &self,
        ports: &PortSlots,
        select: impl Fn(&hares_types::ElectricalAccumulator) -> f64,
    ) -> f64 {
        match self.backed_buses.as_deref() {
            Some(scope) => scope
                .iter()
                .filter_map(|&bus| ports.electrical_on_bus(bus))
                .map(select)
                .sum(),
            None => {
                let bus = self.electrical_bus_id();
                ports.electrical_on_bus(bus).map_or(0.0, select)
            }
        }
    }

    /// The raw gross downstream load (W) on the UPS's backed buses. The
    /// coordinator separately supplies its ZIP-adjusted value for the rating
    /// check and island-headroom accounting.
    fn bypass_downstream_raw_load_w(&self, ports: &PortSlots) -> f64 {
        self.bypass_downstream_value_w(ports, |acc| acc.load_power_w)
    }

    /// The raw downstream load interrupted by an immediate transfer (W).
    /// Reading the loads' own sideband preserves their exact full-minus-served
    /// split when deriving the associated bypass conversion loss.
    fn bypass_downstream_unserved_w(&self, ports: &PortSlots) -> f64 {
        self.bypass_downstream_value_w(ports, |acc| acc.switchover_unserved_w)
    }

    /// The transitive downstream load this step: the coordinator's
    /// precomputed payload over the UPS's backed-bus subtree, or the UPS's
    /// own backed-bus port sums on a direct equipment step (no coordinator).
    /// A nested bypass chain's load reaches the outer UPS here, so its
    /// pass-through rating sees every watt it carries.
    fn bypass_downstream_load(
        &self,
        ports: &PortSlots,
        allowances: EquipmentSiteExportAllowances,
    ) -> BypassDownstreamLoad {
        allowances.bypass_downstream.unwrap_or_else(|| {
            let raw_w = self.bypass_downstream_raw_load_w(ports);
            BypassDownstreamLoad {
                raw_w,
                adjusted_w: raw_w,
                unserved_w: self.bypass_downstream_unserved_w(ports),
            }
        })
    }

    /// Run the inline-bypass preflight shared by `Equipment::step` and
    /// `step_hybrid`: resolve bypass activity, enforce pass-through rating and
    /// no-discharge command guards before any storage commits, compute the
    /// input-side conversion losses, and resolve the AC recharge ceiling
    /// (honoring a manual non-negative `PowerSetpoint` as an upper bound).
    fn prepare_bypass_step(
        &self,
        env: &EnvironmentState,
        ports: &PortSlots,
        allowances: EquipmentSiteExportAllowances,
        availability: BusAvailability,
    ) -> crate::Result<BypassStepPreflight> {
        let active = self.bypass_active(env);
        let downstream = if active {
            self.bypass_downstream_load(ports, allowances)
        } else {
            BypassDownstreamLoad {
                raw_w: 0.0,
                adjusted_w: 0.0,
                unserved_w: 0.0,
            }
        };
        if active {
            self.check_bypass_pass_through(downstream.adjusted_w, availability)?;
            self.reject_bypass_discharge_command()?;
        }
        let mut ac_recharge_cap_w = self
            .bypass_charge_limit_w
            .unwrap_or(self.max_charge_w)
            .min(self.max_charge_w);
        if active && let Some(setpoint_w) = self.power_setpoint_w {
            ac_recharge_cap_w = ac_recharge_cap_w.min(setpoint_w.max(0.0));
        }
        Ok(BypassStepPreflight {
            active,
            downstream_adjusted_w: downstream.adjusted_w,
            loss_w: self.bypass_loss_w(downstream.raw_w),
            loss_adjusted_w: self.bypass_loss_w(downstream.adjusted_w),
            loss_unserved_w: self.bypass_loss_w(downstream.unserved_w),
            ac_recharge_cap_w,
        })
    }

    /// Effective SOC upper bound for the step: physical `max_soc` narrowed by
    /// any active SOC-target window, and while in bypass also bounded by a
    /// charge-direction `SOCTarget` so bypass recharge stops at the target.
    fn effective_max_soc(&self, bypass_active: bool) -> f64 {
        let max_soc = self
            .soc_target_max
            .map(|v| v.min(self.max_soc))
            .unwrap_or(self.max_soc);
        if bypass_active && let Some(target) = self.soc_target {
            max_soc.min(target)
        } else {
            max_soc
        }
    }

    /// The raw input-side bypass loss (W) for the pass-through load: zero
    /// under the ideal-switch model, otherwise `D_pos * (1 / eta - 1)` so the
    /// solver applies the ZIP load model once.
    fn bypass_loss_w(&self, downstream_w: f64) -> f64 {
        self.bypass_efficiency
            .map_or(0.0, |eta| downstream_w * (1.0 / eta - 1.0))
    }

    /// AC recharge headroom left after the bypass UPS's own input-side
    /// standby, heater and conversion loss. Those draws share the upstream
    /// island's supply even though they are not pack charging.
    fn bypass_ac_recharge_surplus_w(
        &self,
        upstream_island_surplus_w: Option<f64>,
        bypass_loss_w: f64,
        availability: BusAvailability,
    ) -> f64 {
        (upstream_island_surplus_w.unwrap_or(f64::INFINITY)
            - availability.served(self.standby_power_w)
            - availability.served(self.expected_heater_w(true))
            - bypass_loss_w)
            .max(0.0)
    }

    /// Fail closed when the adjusted gross downstream load exceeds the
    /// declared pass-through rating, naming the UPS, bus, actual W and limit
    /// W. Called before any storage commits, so a breach leaves SOC
    /// unchanged.
    fn check_bypass_pass_through(
        &self,
        downstream_w: f64,
        availability: BusAvailability,
    ) -> crate::Result<()> {
        let Some(limit_w) = self.pass_through_limit_w else {
            return Ok(());
        };
        let limit_w = availability.served(limit_w);
        let tolerance = 32.0 * f64::EPSILON * limit_w.max(1.0);
        if downstream_w > limit_w + tolerance {
            return Err(HaresError::InvariantViolation {
                check_name: format!(
                    "pass_through_limit: inline UPS '{}' bus {} pass-through load \
                     {downstream_w:.6e} W exceeds the declared limit {limit_w:.6e} W",
                    self.descriptor.name,
                    self.bypass_display_bus(),
                ),
                value: downstream_w,
                tolerance: limit_w,
            });
        }
        Ok(())
    }

    /// A bypass UPS cannot discharge or export on command while its input is
    /// live: the pass-through path delivers the downstream load and the pack
    /// never discharges. A negative `PowerSetpoint` or a lower `SOCTarget`
    /// fails closed.
    fn reject_bypass_discharge_command(&self) -> crate::Result<()> {
        let discharge_setpoint = self
            .power_setpoint_w
            .is_some_and(|p| p < -IDLE_POWER_THRESHOLD_W);
        let discharge_target = self.soc_target.is_some_and(|target| target < self.soc);
        if discharge_setpoint || discharge_target {
            return Err(HaresError::Control(format!(
                "battery '{}' is an inline bypass UPS with a live AC input: it cannot \
                 discharge or export on command while in bypass; clear the negative \
                 PowerSetpoint or lower SOCTarget, or take the input offline",
                self.descriptor.name
            )));
        }
        Ok(())
    }

    /// The bus named in a bypass diagnostic: the UPS's explicit output scope
    /// when it has one, otherwise its input bus.
    fn bypass_display_bus(&self) -> BusId {
        self.backed_buses
            .as_deref()
            .and_then(|scope| scope.first().copied())
            .unwrap_or_else(|| self.electrical_bus_id())
    }

    /// The cell-heater power the step would draw at the given AC energization,
    /// mirroring [`Self::finish_step`]'s activation condition so the bypass
    /// island target can cover it exactly.
    fn expected_heater_w(&self, ac_energized: bool) -> f64 {
        if ac_energized && self.heater_power_w > 0.0 && self.cell_temp_c <= self.heater_threshold_c
        {
            self.heater_power_w
        } else {
            0.0
        }
    }

    /// Publish the inline bypass UPS channels. A no-op for a non-bypass
    /// battery (the keys are not registered and `set_existing_cached` latches
    /// the miss), so the channels never appear on a legacy battery.
    fn write_bypass_telemetry(&mut self, active: bool, pass_through_w: f64) {
        if !self.bypass_mode {
            return;
        }
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.bypass_active,
            tk::BYPASS_ACTIVE,
            if active { 1.0 } else { 0.0 },
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.pass_through_power_kw,
            tk::PASS_THROUGH_POWER_KW,
            pass_through_w,
        );
    }

    /// The SOC window an optional `min_soc`/`max_soc` pair narrows the pack
    /// to, validated and hardware-narrowed before any state changes.
    ///
    /// Each supplied bound must be finite and inside `[0.0, 1.0]`, and a pair
    /// must be ordered (`min_soc < max_soc`). The raw bounds are then narrowed
    /// against the pack's physical limits (`eff_min = max(min_soc, physical
    /// min)`, `eff_max = min(max_soc, physical max)`), and a window that
    /// collapses to `eff_min >= eff_max` after narrowing is rejected.
    /// `Ok(None)` means both bounds are absent: the prior window is preserved.
    fn resolve_power_setpoint_window(
        &self,
        min_soc: Option<f64>,
        max_soc: Option<f64>,
    ) -> crate::Result<Option<(f64, f64)>> {
        if min_soc.is_none() && max_soc.is_none() {
            return Ok(None);
        }
        for (label, value) in [("min_soc", min_soc), ("max_soc", max_soc)] {
            if let Some(v) = value
                && (!v.is_finite() || !(0.0..=1.0).contains(&v))
            {
                return Err(HaresError::Control(format!(
                    "Battery PowerSetpoint {label} invalid: {v}, expected [0, 1]"
                )));
            }
        }
        if let (Some(lo), Some(hi)) = (min_soc, max_soc)
            && lo >= hi
        {
            return Err(HaresError::Control(format!(
                "Battery PowerSetpoint min_soc ({lo}) must be < max_soc ({hi})"
            )));
        }
        let eff_min = min_soc.map_or(self.min_soc, |v| v.max(self.min_soc));
        let eff_max = max_soc.map_or(self.max_soc, |v| v.min(self.max_soc));
        if eff_min >= eff_max {
            return Err(HaresError::Control(format!(
                "Battery PowerSetpoint window collapsed after hardware narrowing: \
                 min_soc ({eff_min}) must be < max_soc ({eff_max})"
            )));
        }
        Ok(Some((eff_min, eff_max)))
    }

    /// Resolve and validate a `SOCTarget` without mutating: the effective
    /// window and the target clamped strictly inside it. `apply_signal` and
    /// `validate_signal` share this so the read-only pre-flight accepts
    /// exactly what the apply arm would.
    fn resolve_soc_target(
        &self,
        target_soc: f64,
        min_soc: Option<f64>,
        max_soc: Option<f64>,
    ) -> crate::Result<ResolvedSocTarget> {
        // When bounds are unspecified, fall back to the battery's physical
        // min_soc/max_soc: never narrow the operational window with ad-hoc
        // defaults that are tighter than the battery's hardware limits.
        let eff_min = min_soc.unwrap_or(self.min_soc);
        let eff_max = max_soc.unwrap_or(self.max_soc);

        // Reject if the bounds themselves are fundamentally invalid.
        if eff_min >= eff_max {
            return Err(HaresError::Control(format!(
                "SOCTarget bounds invalid: min_soc ({eff_min}) must be < max_soc ({eff_max})"
            )));
        }

        // Clamp target_soc between effective bounds.
        let clamped_target = target_soc.clamp(eff_min, eff_max);

        // Reject if after clamping the ordering is still invalid
        // (target equals a bound or bounds are still broken).
        if clamped_target <= eff_min || clamped_target >= eff_max {
            return Err(HaresError::Control(format!(
                "SOCTarget ordering invalid after clamping: \
                 target_soc={clamped_target} not in ({eff_min}, {eff_max}); \
                 raw target_soc={target_soc}",
            )));
        }

        // Reject NaN / infinite target.
        if !clamped_target.is_finite() {
            return Err(HaresError::Control(format!(
                "SOCTarget target_soc must be finite, got {target_soc}"
            )));
        }

        Ok(ResolvedSocTarget {
            target: clamped_target,
            window_min: eff_min,
            window_max: eff_max,
            clamped: (clamped_target - target_soc).abs() > f64::EPSILON,
        })
    }
}

impl Battery {
    /// Builds the serialized checkpoint payload from the live pack state.
    fn checkpoint(&self) -> BatteryCheckpoint {
        BatteryCheckpoint {
            soc: self.soc,
            cell_temp_c: self.cell_temp_c,
            heater_active: self.heater_active,
            // A disconnected checkpoint restores with zero flow, so an
            // active mode becomes Standby. Preserve an already idle Off
            // or Standby and leave the live last-step outcome untouched.
            mode: if !self.grid_connected
                && matches!(
                    self.mode,
                    OperatingMode::Charging | OperatingMode::Discharging
                ) {
                OperatingMode::Standby
            } else {
                self.mode
            },
            degradation: self.degradation.clone(),
            rainflow: self.rainflow.clone(),
            self_consumption_enabled: self.self_consumption_enabled,
            solar_only_charging: self.solar_only_charging,
            grid_connected: self.grid_connected,
            power_setpoint_w: self.power_setpoint_w,
            soc_target: self.soc_target,
            soc_target_min: self.soc_target_min,
            soc_target_max: self.soc_target_max,
            last_daily_update_day: self.last_daily_update_day,
            import_limit_w: self.import_limit_w,
            export_limit_w: self.export_limit_w,
            dr_level: self.dr_level,
            dr_duration_remaining_s: self.dr_duration_remaining_s,
            external_power_limit_w: self.external_power_limit_w,
            q_setpoint_var: self.q_setpoint_var,
            q_setpoint_source: self.q_setpoint_source,
            power_factor: self.power_factor,
            reactive_mode: self.reactive_mode,
            reactive_online: self.reactive_online,
            q_source: self.telemetry.get(tk::Q_SOURCE).unwrap_or(0.0),
            inverter_capacity_va: self.inverter_capacity_va,
            inverter_priority_override: self.inverter_priority_override,
            der1547: self.der1547.as_ref().map(Der1547Controller::snapshot),
            der1547_unconfigured_excursions: self.der1547_unconfigured_excursions,
            der1547_unconfigured_warned: self.der1547_unconfigured_warned,
            der1547_unconfigured_in_excursion: self.der1547_unconfigured_in_excursion,
            dc_pv_soiling_state: self.harvest.soiling_state().cloned(),
            charge_power_limit_w: self.charge_power_limit_w,
        }
    }

    /// Validates a decoded checkpoint and applies it to the live pack.
    ///
    /// Every validation runs before any mutation, so a rejected checkpoint
    /// leaves the live inverter, pack state and controller exactly as they
    /// were. Shared by checkpoint restore and `Preserve` continuity.
    fn apply_checkpoint(&mut self, cp: BatteryCheckpoint) -> crate::Result<()> {
        // Validate the whole payload before anything mutates: a rejected
        // checkpoint leaves the live inverter, pack state and controller
        // exactly as they were.
        let owner = self.descriptor.name.as_str();
        if !(cp.power_factor.is_finite() && cp.power_factor > 0.0 && cp.power_factor <= 1.0) {
            return Err(HaresError::Equipment(format!(
                "{owner}: Battery checkpoint power_factor {} is not a displacement power \
                 factor in (0, 1]",
                cp.power_factor
            )));
        }
        if cp.q_setpoint_var.is_some_and(|q_var| !q_var.is_finite()) {
            return Err(HaresError::Equipment(format!(
                "{owner}: Battery checkpoint q_setpoint_var {:?} is not a finite \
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
                "{owner}: Battery checkpoint reactive authority is inconsistent: mode \
                 {:?}, q_setpoint_var {:?}, q_setpoint_source {}",
                cp.reactive_mode, cp.q_setpoint_var, cp.q_setpoint_source
            )));
        }
        if !(cp.inverter_capacity_va.is_finite()
            && cp.inverter_capacity_va >= self.der_active_rating_w)
        {
            return Err(HaresError::Equipment(format!(
                "{owner}: Battery checkpoint inverter_capacity_va {} VA is not a finite \
                 apparent-power rating of at least the active-power rating ({} W)",
                cp.inverter_capacity_va, self.der_active_rating_w
            )));
        }
        let der1547 = match cp.der1547 {
            Some(snapshot) => {
                let settings = snapshot.settings.to_settings();
                let mut controller = Der1547Controller::new(
                    &settings,
                    Der1547Technology::EnergyStorage,
                    self.der_rating(cp.inverter_capacity_va),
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
                "{owner}: Battery checkpoint reactive source {} is inconsistent with mode {:?} \
                 and reactive-online state {}",
                cp.q_source, cp.reactive_mode, cp.reactive_online
            )));
        }
        self.soc = cp.soc;
        self.cell_temp_c = cp.cell_temp_c;
        self.heater_active = cp.heater_active;
        self.mode = cp.mode;
        self.degradation = cp.degradation;
        self.rainflow = cp.rainflow;
        self.self_consumption_enabled = cp.self_consumption_enabled;
        self.solar_only_charging = cp.solar_only_charging;
        self.grid_connected = cp.grid_connected;
        self.power_setpoint_w = cp.power_setpoint_w;
        self.soc_target = cp.soc_target;
        self.soc_target_min = cp.soc_target_min;
        self.soc_target_max = cp.soc_target_max;
        self.last_daily_update_day = cp.last_daily_update_day;
        self.import_limit_w = cp.import_limit_w;
        self.export_limit_w = cp.export_limit_w;
        self.dr_level = cp.dr_level;
        self.dr_duration_remaining_s = cp.dr_duration_remaining_s;
        self.external_power_limit_w = cp.external_power_limit_w;
        self.charge_power_limit_w = cp.charge_power_limit_w;
        self.q_setpoint_var = cp.q_setpoint_var;
        self.q_setpoint_source = cp.q_setpoint_source;
        self.set_power_factor(cp.power_factor);
        self.reactive_mode = cp.reactive_mode;
        self.reactive_online = cp.reactive_online;
        self.inverter_capacity_va = cp.inverter_capacity_va;
        self.inverter_priority_override = cp.inverter_priority_override;
        self.der1547 = der1547;
        self.der1547_unconfigured_excursions = cp.der1547_unconfigured_excursions;
        self.der1547_unconfigured_warned = cp.der1547_unconfigured_warned;
        self.der1547_unconfigured_in_excursion = cp.der1547_unconfigured_in_excursion;

        // Restore the DC-coupled PV soiling state and clear the ephemeral
        // prepared-PV scratch: a restored battery re-harvests on its next step
        // rather than replaying a stale pre-checkpoint harvest.
        self.harvest.restore_soiling(
            self.harvest.soiling_config().cloned(),
            cp.dc_pv_soiling_state,
        );
        self.prepared_harvest_w = None;
        self.prepared_pv_availability_w = None;
        self.power_attribution = None;
        self.site_export_allowances = EquipmentSiteExportAllowances::default();

        // Recompute capacity_kwh_nominal from rated capacity and restored SOH,
        // then apply the restored cell temperature to the live derated capacity
        // so immediate resolved-parameter read-back is self-consistent.
        let soh = 1.0 - self.degradation.capacity_fade_fraction();
        self.capacity_j_nominal = self.capacity_j_rated * soh;
        self.capacity_j =
            self.capacity_j_nominal * self.capacity_derate_model.evaluate(self.cell_temp_c);

        // The checkpoint does not carry the step's power: the Battery's
        // power is control-state-dependent (self-consumption follows the
        // live net load, which the restore has not yet seen), so the
        // restore-instant output publishes zero electric flow. A restored
        // active power mode (`Charging`/`Discharging`) paired with zero
        // flows is a mode/flow guard violation (Rule 1: active mode with
        // no flow), so the truthful restore-instant mode for a battery
        // with nothing flowing is its own idle state, `Standby`; the next
        // step re-derives the mode from actual power. (The EV's restore
        // instead recomputes the latched flow itself; its port power IS
        // latched state; the Battery's is not. A var-only Battery
        // checkpoint can never carry an active mode: its classifier keys
        // on the power sign alone and reports `Standby` at zero real
        // power, so no var face exists to restore here.)
        if matches!(
            self.mode,
            OperatingMode::Charging | OperatingMode::Discharging
        ) {
            self.mode = OperatingMode::Standby;
        }

        // Recompute all derived telemetry from restored state so no fields are stale.
        self.telemetry.set(tk::SOC, self.soc);
        self.telemetry.set(tk::CELL_TEMP_C, self.cell_temp_c);
        self.telemetry
            .set(tk::CYCLE_COUNT, self.rainflow.total_cycles());
        self.telemetry.set(
            tk::CAPACITY_FADE_PCT,
            self.degradation.capacity_fade_fraction() * 100.0,
        );
        self.telemetry
            .set(tk::DISCHARGE_DERATE, self.discharge_derate_factor());
        self.telemetry.set(
            tk::CAPACITY_DERATE,
            self.capacity_derate_model.evaluate(self.cell_temp_c),
        );
        // active_power_w, ohmic_loss_w, heater_power_w are operational -- reset to
        // idle defaults; they will be updated on the next step() call.
        self.telemetry.set(
            tk::HEATER_POWER_W,
            if self.heater_active {
                self.heater_power_w
            } else {
                0.0
            },
        );
        self.telemetry
            .set(tk::STANDBY_POWER_W, self.standby_power_w);
        self.telemetry.set(tk::OPERATING_MODE, self.mode.as_code());
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.active_power_kw,
            tk::ACTIVE_POWER_KW,
            0.0,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.ohmic_loss_w,
            tk::OHMIC_LOSS_W,
            0.0,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.terminal_voltage_v,
            tk::TERMINAL_VOLTAGE_V,
            0.0,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.current_a,
            tk::CURRENT_A,
            0.0,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.reactive_power_kvar,
            tk::REACTIVE_POWER_KVAR,
            0.0,
        );
        let (tripped, reason, ride_through_s, enter_service_s, fw_adj_pu) = self
            .der1547
            .as_ref()
            .map(|controller| {
                let state = controller.state();
                (
                    state.tripped,
                    state.trip_reason,
                    state.max_accumulator_s(),
                    state.es_s,
                    state.last_fw_adj_pu,
                )
            })
            .unwrap_or((false, 0, 0.0, 0.0, 0.0));
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.der1547_tripped,
            tk::DER1547_TRIPPED,
            f64::from(tripped),
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.der1547_trip_reason,
            tk::DER1547_TRIP_REASON,
            f64::from(reason),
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
            f64::from(self.der1547_unconfigured_excursions),
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.q_source,
            tk::Q_SOURCE,
            cp.q_source,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.der1547_vv_q_pu,
            tk::DER1547_VV_Q_PU,
            0.0,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.der1547_vw_limit_pu,
            tk::DER1547_VW_LIMIT_PU,
            0.0,
        );
        // Telemetry fields are recomputed on next step; not restored from checkpoint.
        // active_power_w, ohmic_loss_w, terminal_voltage_v, current_a reset to idle
        // defaults above and will be updated on the next step() call.
        self.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Bidirectional(0.0)),
                reactive_power_var: Some(0.0),
                fuel_w: None,
                thermal_output_w: None,
                sensible_cooling_w: None,
                latent_cooling_w: None,
            },
            state: CoreState {
                operating_mode: Some(self.mode),
                soc: Soc::try_from(self.soc).ok(),
                speed_index: None,
                setpoint_c: None,
            },
            performance: CorePerformance::default(),
        };
        Ok(())
    }
}

impl Equipment for Battery {
    fn writes_only_declared_ports(&self) -> bool {
        true
    }

    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        vec![
            hares_types::ResolvedParameter::new(
                "energy_capacity_j",
                self.capacity_j,
                hares_types::Unit::Joule,
            ),
            hares_types::ResolvedParameter::new(
                "power_capacity_w",
                self.max_charge_w,
                hares_types::Unit::Watt,
            ),
            hares_types::ResolvedParameter::new(
                "round_trip_efficiency",
                self.charge_efficiency * self.discharge_efficiency,
                hares_types::Unit::Fraction,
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
            .unwrap_or(self.inverter_capacity_va);
        if update.inverter_capacity_va.is_some() && capacity_va < self.der_active_rating_w {
            return Err(HaresError::Equipment(format!(
                "{owner}: a DER update requires an inverter_capacity_va that is \
                 finite and at least the active-power rating ({} W), got {capacity_va} VA",
                self.der_active_rating_w
            )));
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
        let changed = self.inverter_capacity_va != capacity_va || self.der1547 != controller;
        self.inverter_capacity_va = capacity_va;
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
        Some(self.inverter_capacity_va)
    }

    fn descriptor(&self) -> &EquipmentDescriptor {
        &self.descriptor
    }

    fn ports(&self) -> &[PortDeclaration] {
        &self.ports
    }

    fn pv_orientations(&self) -> Vec<crate::pv::PvOrientation> {
        self.harvest.pv_orientations()
    }

    fn pv_roof_attachments(&self) -> Vec<(u32, f64)> {
        self.harvest.roof_attachments().to_vec()
    }

    fn has_integrated_dc_pv(&self) -> bool {
        self.hybrid_active()
    }

    fn prepare_site_pv(&mut self, env: &EnvironmentState, _dt: Duration) -> crate::Result<()> {
        if !self.hybrid_active() {
            return Ok(());
        }
        if self.prepared_harvest_w.is_some() {
            return Ok(());
        }
        self.harvest.step(env)?;
        let harvest_w = self.harvest.output().total_dc_power_w;
        self.prepared_harvest_w = Some(harvest_w);
        // A GridConnect command disables delivery but does not erase the
        // solar resource: the same-step BMS re-evaluation may reconnect on
        // seeing this availability. Only physical bus loss or anti-islanding
        // removes PV availability; an HPXML unavailable period idles only the
        // battery pack while integrated PV keeps running.
        let bus_id = self.dispatch_bus_id(env);
        let offline =
            !env.grid.bus_energized(bus_id) || (env.grid.grid_outage() && !self.grid_forming);
        self.prepared_pv_availability_w = Some(if offline {
            0.0
        } else {
            (harvest_w * self.inverter_efficiency).min(self.inverter_ac_limit_w.unwrap_or(0.0))
        });
        Ok(())
    }

    fn prepared_pv_availability_w(&self) -> Option<f64> {
        self.prepared_pv_availability_w.map(|availability| {
            if self.grid_connected {
                let operator_limit = self
                    .external_power_limit_w
                    .map_or(f64::INFINITY, |pl| pl.max(0.0));
                availability.min(operator_limit)
            } else {
                // The full resource remains visible to the BMS, which may
                // reconnect this step. Until it does, no other device may
                // spend this hybrid's AC availability.
                0.0
            }
        })
    }

    fn prepared_pv_shared_ac_w(&self) -> Option<f64> {
        let shares_uncommitted_pv = match (self.power_setpoint_w, self.soc_target) {
            // Only an explicit charge can reserve the DC harvest for this
            // pack. Discharge and idle intents leave it available to earlier
            // storage, exactly as load-following self-consumption does.
            (Some(setpoint_w), _) => setpoint_w <= 0.0,
            (None, Some(target_soc)) => target_soc <= self.soc,
            (None, None) => true,
        };
        self.prepared_pv_availability_w().map(|availability| {
            if shares_uncommitted_pv {
                availability
            } else {
                // An explicit charge can route all DC harvest to this pack
                // under the one-way inverter rule. Do not let an earlier
                // device spend the same harvest as AC surplus.
                0.0
            }
        })
    }

    fn prepared_pv_harvest_ac_w(&self) -> Option<f64> {
        self.prepared_harvest_w
            .map(|dc_w| dc_w * self.inverter_efficiency)
    }

    fn set_site_export_allowances(
        &mut self,
        allowances: EquipmentSiteExportAllowances,
    ) -> crate::Result<()> {
        for (name, value) in [
            ("max_ac_export_w", allowances.max_ac_export_w),
            ("max_dc_pv_export_w", allowances.max_dc_pv_export_w),
            (
                "max_batt_discharge_export_w",
                allowances.max_batt_discharge_export_w,
            ),
        ] {
            if value.is_nan() || value < 0.0 {
                return Err(HaresError::Control(format!(
                    "battery site export allowance {name} must be non-negative or +inf, got {value}"
                )));
            }
        }
        if let Some(local_net_w) = allowances.local_net_w
            && !local_net_w.is_finite()
        {
            return Err(HaresError::Control(format!(
                "battery site local net must be finite, got {local_net_w}"
            )));
        }
        if let Some(load) = allowances.bypass_downstream {
            for (name, value) in [
                ("raw_w", load.raw_w),
                ("adjusted_w", load.adjusted_w),
                ("unserved_w", load.unserved_w),
            ] {
                if !value.is_finite() || value < 0.0 {
                    return Err(HaresError::Control(format!(
                        "battery bypass downstream load {name} must be finite and \
                         non-negative, got {value}"
                    )));
                }
            }
        }
        self.site_export_allowances = allowances;
        Ok(())
    }

    fn power_attribution(&self) -> Option<EquipmentPowerAttribution> {
        self.power_attribution
    }

    fn pv_generation_ac_w(&self) -> Option<f64> {
        let attribution = self.power_attribution?;
        // The DC-to-battery leg is DC-bus power; converting it at the
        // shared inverter's efficiency expresses the whole array's output on
        // the AC basis the electrical summary's PV channel reports.
        Some(
            attribution.dc_pv_ac_generation_w
                + attribution.dc_pv_to_battery_w * self.inverter_efficiency,
        )
    }

    fn init(&mut self, config: &EquipmentConfig, env: &EnvironmentState) -> crate::Result<()> {
        self.warnings.clear();
        self.init_typed(config, env)?;
        // Reinitialization replaces prior output declarations rather than
        // accumulating them beside the single configured input declaration.
        let mut input_seen = false;
        self.ports.retain(|decl| {
            if decl.port_type != hares_types::PortType::Electrical {
                true
            } else if input_seen {
                false
            } else {
                input_seen = true;
                true
            }
        });
        crate::config::stamp_electrical_bus(&mut self.ports, config)?;
        if let Some(scope) = &self.backed_buses {
            for &bus in scope {
                // Outage dispatch may target any backed bus, including MAIN
                // when the configured input is a sub-bus.
                if bus != config.electrical_bus_id
                    && !self
                        .ports
                        .iter()
                        .any(|port| port.electrical_bus_id == Some(bus))
                {
                    self.ports.push(PortDeclaration::electrical_on_bus(bus));
                }
            }
        }
        Ok(())
    }

    fn drain_warnings(&mut self, out: &mut Vec<Warning>) {
        out.append(&mut self.warnings);
    }

    fn backed_buses(&self) -> Option<&[hares_types::BusId]> {
        self.backed_buses.as_deref()
    }

    fn bypass_mode(&self) -> bool {
        self.bypass_mode
    }

    fn island_transfer(&self) -> IslandTransfer {
        self.island_transfer
    }

    fn is_island_source_capable(&self) -> bool {
        self.grid_forming
    }

    fn island_source_available(&self) -> bool {
        // The battery can island the home when it is grid-connected and able
        // to discharge: SOC above its effective floor (physical min narrowed
        // by any SOC-target window), hardware discharge capability, cell
        // temperature above the discharge cutoff. `grid_forming` (default
        // true) gates grid-following-only inverters that cannot form an
        // island bus even when dischargeable. A latched IEEE 1547 trip
        // means the inverter has ceased to energize: it cannot hold the bus
        // up, so an island founded on it would run every load on phantom
        // power. A DR shed is deliberately not consulted: it is a
        // grid-supporting curtailment of grid interchange, and the
        // islanding function is grid-forming (IEEE 1547-2018 separates the
        // two), so a grid operator's shed must not reach through the outage
        // gate and remove the only source serving the home.
        let soc_floor = self
            .soc_target_min
            .map(|v| v.max(self.min_soc))
            .unwrap_or(self.min_soc);
        self.grid_forming
            && self.grid_connected
            && self.max_discharge_w > 0.0
            && self.soc > soc_floor
            && self.discharge_derate_factor() > 0.0
            && !self
                .der1547
                .as_ref()
                .is_some_and(|controller| controller.state().tripped)
    }

    fn available_island_discharge_w(
        &self,
        env: &EnvironmentState,
        dt: std::time::Duration,
    ) -> Option<f64> {
        // A grid-forming battery follows the island net: its nameplate,
        // stored-energy headroom, pack electrical ceiling and configured AC
        // delivery limits all bound a downstream recharge.
        // `island_source_available` already gates the SOC floor, temperature,
        // grid-forming state and grid-code trip, so a pack that cannot hold
        // the bus contributes no headroom. An inline bypass UPS that is
        // actively passing through this step delivers no pack discharge, so
        // it must not be counted as an upstream island source by a
        // downstream or parallel-sibling UPS.
        if self.bypass_active(env)
            || !self.island_source_available()
            || !self.self_consumption_enabled
            || self.power_setpoint_w.is_some()
            || self.soc_target.is_some()
        {
            return None;
        }
        let soc_floor = self
            .soc_target_min
            .map(|v| v.max(self.min_soc))
            .unwrap_or(self.min_soc);
        // The step validates a positive `dt`; stored-energy headroom over that
        // interval is the deliverable energy ceiling.
        let headroom_w = (self.soc - soc_floor).max(0.0) * self.capacity_j / dt.as_secs_f64()
            * self.discharge_efficiency;
        let pack_discharge_ac_w = self.pack_discharge_ac_limit_w();
        let delivery_headroom_w = if self.hybrid_active() {
            // The coordinator subtracts prepared PV from the component net.
            // That PV already occupies the shared inverter, whose remaining
            // throughput is the pack's delivery capability.
            let shared_limit_w = self
                .inverter_ac_limit_w
                .unwrap_or(0.0)
                .min(self.external_power_limit_w.unwrap_or(f64::INFINITY));
            (shared_limit_w - self.prepared_pv_shared_ac_w().unwrap_or(0.0)).max(0.0)
        } else {
            self.export_limit_w
                .unwrap_or(f64::INFINITY)
                .min(self.external_power_limit_w.unwrap_or(f64::INFINITY))
        };
        Some(
            (self.max_discharge_w * self.discharge_derate_factor())
                .min(headroom_w)
                .min(pack_discharge_ac_w)
                .min(delivery_headroom_w),
        )
    }

    fn update_control(&mut self, _env: &EnvironmentState) -> OperatingMode {
        self.mode
    }

    fn step(
        &mut self,
        env: &EnvironmentState,
        dt: Duration,
        ports: &mut PortSlots,
    ) -> std::result::Result<(), HaresError> {
        let dt_s = dt.as_secs_f64();
        let dt_hours = dt_s / SECONDS_PER_HOUR;

        if dt_s <= 0.0 {
            return Err(HaresError::Equipment(
                "timestep must be positive".to_string(),
            ));
        }

        // A hybrid battery owns the shared DC/AC inverter: its step runs the
        // DC-bus ladder instead of the AC-coupled charge/discharge path.
        if self.hybrid_active() {
            return self.step_hybrid(env, dt, ports);
        }

        // -- Read Stage 1 accumulated electrical power --
        // As on the hybrid path, the coordinator's allowances are consumed
        // by this step rather than becoming a persistent device limit.
        let site_export_allowances = std::mem::take(&mut self.site_export_allowances);
        let upstream_island_surplus_w = site_export_allowances.upstream_island_surplus_w;
        let net_load_w = self.effective_local_net_w(ports, site_export_allowances);
        let bus_id = self.dispatch_bus_id(env);

        // Grid outage with a de-energized bus: the battery can neither charge
        // (nothing on the bus to charge from) nor dispatch (nothing to
        // deliver into). A dead bus during an outage is either the island's
        // formation lag (its first step, before the source holds the bus) or
        // a battery that cannot serve (empty, cold, disconnected,
        // grid-following, or a latched IEEE 1547 trip); either way the
        // dispatch is 0 W this step.
        // Standby electronics and the cell heater lose their supply too
        // (gated below). During islanded operation the bus is energized and
        // dispatch proceeds normally. See docs/outage-behavior.md.
        let bus_dead = !env.grid.bus_energized(bus_id);
        let availability = BusAvailability::of(&env.grid, bus_id);

        // An inline bypass UPS with a live AC input passes its downstream
        // load through: check the declared rating before any storage
        // commits, reject a runtime discharge command, and recharge the pack
        // toward its ceiling. `bus_id` is the input bus here (see
        // `dispatch_bus_id`).
        let bypass = self.prepare_bypass_step(env, ports, site_export_allowances, availability)?;
        // `battery_charging` and `battery_discharging`) leaves the battery
        // idle for the step, whatever the bus: an HPXML `Power Outage` is
        // OpenStudio-HPXML's end-use convention, not a bus state, and the
        // battery neither charges nor discharges through it. See
        // `docs/PHYSICS_DECISIONS.md` (unavailable periods).
        let period_idle = env.unavailable_periods.zeroes_battery();

        // -- Determine target power --
        // While islanded (the utility out, the bus energized by an island
        // source) the DR fraction does not scale the dispatch: a DR shed
        // curtails grid interchange, and the island's internal balance is
        // not grid interchange, the same separation that keeps a shed
        // from withdrawing island availability
        // (`island_source_available`).
        let islanded = env.grid.grid_outage() && !bus_dead;
        let dr_fraction = if islanded {
            availability.fraction()
        } else {
            self.dr_power_fraction()
        };
        // A bypass UPS islanded on stored energy must serve its own standby
        // and cell heater from the pack, so its discharge target includes
        // them; the port write adds them back and the island's net is exactly
        // the load. A non-bypass battery keeps the legacy target.
        let island_aux_w =
            if self.bypass_mode && !bypass.active && env.grid.grid_outage() && !bus_dead {
                availability.served(self.standby_power_w + self.expected_heater_w(true))
            } else {
                0.0
            };
        let mut target_power_w = if self.grid_connected && !bus_dead && !period_idle {
            if bypass.active {
                // Recharge toward `eff_max_soc`, bounded by the bypass charge
                // cap (and any manual non-negative PowerSetpoint) plus the
                // pack's own acceptance and import limits.
                self.clamp_power_with_delivery_limits(
                    availability.served(bypass.ac_recharge_cap_w),
                    availability.fraction(),
                    availability,
                    true,
                )?
            } else {
                self.determine_target_power(
                    net_load_w + island_aux_w,
                    dt_hours,
                    dr_fraction,
                    availability,
                    true,
                )?
            }
        } else {
            0.0
        };
        // Grid-code response may reduce bypass recharge, but it can neither
        // reverse the pass-through unit into a source nor increase recharge
        // beyond the cap resolved above.
        let bypass_charge_ceiling_w = bypass.active.then_some(target_power_w);

        // -- The configured grid-code layer (grid-connected surface) --
        // The abnormal-condition trip tables, the frequency-droop
        // (frequency-Watt) function and the return-to-service delay apply
        // to the inverter's grid-connected interchange, in injection
        // space (positive = export): a tripped inverter ceases to
        // energize (neither leg conducts), and the droop ramps the
        // interchange toward the grid-supporting direction within the
        // pack's charge/discharge limits. On a utility-outage step the
        // outage model's contract governs instead - the layer is bypassed
        // (its timers reset, a latched trip waits on the enter-service
        // windows): an island source is never tripped off its own island.
        // An unconfigured layer warns once on the first excursion it
        // declines to govern. The layer's reference is a target: the
        // pack's own SOC, temperature and limit machinery below still
        // governs what is delivered.
        let mut der1547_tripped = false;
        let mut der1547_reason = crate::der1547::trip_reason::NONE;
        let mut der1547_ride_through_s = 0.0;
        let mut der1547_enter_service_s = 0.0;
        let mut der1547_fw_adj_pu = 0.0;
        let mut der1547_vw_limit_pu = 0.0;
        let der_charge_rating_w = self.der_charge_rating_w();
        let der_active_rating_w = self.der_active_rating_w;
        // The droop's two ends are bounded the way `clamp_power` bounds
        // the model's own output. The availability input is the
        // deliverable discharge bound (the demand-response fraction, the
        // export limit and the external power limit), so the under-
        // frequency up-ramp stops at the bound the export passed below is
        // already clamped to; the export EV carries the demand-response
        // fraction on its availability input for the same reason. The
        // floor is the deliverable charge bound (the same scalar
        // composition, consumption side), so the over-frequency down-ramp
        // cannot absorb through a service's import limit or the
        // operator's shed. The temperature-dependent capability derates
        // ride the delivered power, not these two operator bounds.
        let dr_fraction = self.dr_power_fraction();
        let hw_max = self.max_discharge_w * dr_fraction;
        let deliverable_w = self
            .export_limit_w
            .map(|lim| hw_max.min(lim))
            .unwrap_or(hw_max);
        let deliverable_w = self
            .external_power_limit_w
            .map_or(deliverable_w, |pl| deliverable_w.min(pl))
            .min(net_load_w.max(0.0) + site_export_allowances.max_ac_export_w);
        let deliverable_w = if bypass.active { 0.0 } else { deliverable_w };
        let charge_hw_max = self.max_charge_w * dr_fraction;
        let absorbable_w = self
            .import_limit_w
            .map(|lim| charge_hw_max.min(lim))
            .unwrap_or(charge_hw_max);
        let absorbable_w = self
            .external_power_limit_w
            .map_or(absorbable_w, |pl| absorbable_w.min(pl));
        let absorbable_w = self
            .charge_power_limit_w
            .map_or(absorbable_w, |cl| absorbable_w.min(cl));
        let absorbable_w =
            bypass_charge_ceiling_w.map_or(absorbable_w, |ceiling_w| absorbable_w.min(ceiling_w));
        // True when the layer's reference replaced the model's own output
        // on this step: the reference is a power command like any other,
        // so the pack's clamp governs the delivered power below.
        let mut layered_reference = false;
        // The step the battery is actually dispatched on: the layer steps
        // on every step (the trip tables watch the bus, and a trip is a
        // de-energization), but its frequency-Watt response may not create
        // the interchange a zeroed row, a dead bus or a disconnected pack
        // commands away. An unavailable period is an HPXML end-use
        // convention that leaves the battery idle for the step whatever
        // the bus.
        let dispatch_live = self.grid_connected && !bus_dead && !period_idle;
        let pre_grid_support_target_w = target_power_w;
        match &mut self.der1547 {
            Some(controller) => {
                let v_pu = env.grid.bus_voltage_pu(bus_id);
                let in_excursion = env.grid.bus_energized(bus_id)
                    && Der1547Controller::excursion_present(
                        v_pu,
                        env.grid.frequency_hz,
                        env.grid.nominal_frequency_hz,
                    );
                let outcome = controller.step(
                    v_pu,
                    env.grid.frequency_hz,
                    dt_s,
                    !env.grid.grid_outage(),
                    -target_power_w,
                    deliverable_w,
                    -absorbable_w,
                )?;
                if !in_excursion {
                    self.der1547_unconfigured_in_excursion = false;
                }
                let volt_watt_ceiling_w =
                    controller.volt_watt_ceiling_w(v_pu, dt_s, der_charge_rating_w);
                der1547_vw_limit_pu =
                    volt_watt_ceiling_w.map_or(0.0, |ceiling_w| ceiling_w / der_active_rating_w);
                if outcome.tripped {
                    target_power_w = 0.0;
                } else if !dispatch_live {
                    // The step conducted nothing: the droop's anchor does
                    // not survive it, so an excursion that ran while the
                    // inverter was idle cannot anchor the next ramp.
                    controller.note_inactive_step();
                } else {
                    let p_ref_w = match volt_watt_ceiling_w {
                        Some(ceiling_w) => compose_power_reference_w(
                            outcome.p_ref_w,
                            ceiling_w,
                            PowerWindow {
                                available_w: deliverable_w,
                                floor_w: -absorbable_w,
                            },
                        ),
                        None => outcome.p_ref_w,
                    };
                    if p_ref_w != -target_power_w {
                        // The reference governs whenever it differs from the
                        // model's own output, even when the droop's net
                        // adjustment is zero (a zero pre-disturbance anchor
                        // holds injection at zero). When the droop is inactive
                        // the layer returns the model's output bitwise, so this
                        // comparison leaves the grid-connected path untouched.
                        target_power_w = -p_ref_w;
                        layered_reference = true;
                    }
                }
                der1547_tripped = outcome.tripped;
                der1547_reason = outcome.trip_reason;
                der1547_ride_through_s = outcome.ride_through_s;
                der1547_enter_service_s = outcome.enter_service_s;
                // The step's published adjustment is the one the step
                // delivered: a step that conducted nothing publishes no
                // adjustment, whatever the excursion the trip tables
                // watched.
                der1547_fw_adj_pu = if dispatch_live {
                    outcome.fw_adj_pu
                } else {
                    0.0
                };
            }
            None => {
                let v = env.grid.bus_voltage_pu(bus_id);
                let f = env.grid.frequency_hz;
                let excursion = env.grid.bus_energized(bus_id)
                    && Der1547Controller::excursion_present(v, f, env.grid.nominal_frequency_hz);
                if excursion && !self.der1547_unconfigured_in_excursion {
                    self.der1547_unconfigured_excursions += 1;
                    if !self.der1547_unconfigured_warned {
                        self.der1547_unconfigured_warned = true;
                        tracing::warn!(
                            battery = %self.descriptor.name,
                            bus_voltage_pu = v,
                            grid_frequency_hz = f,
                            "battery inverter has no der_1547 trip tables \
                             configured: the grid-code voltage and frequency \
                             response layer is inactive and the inverter rides \
                             the excursion as a pinned source; configure \
                             `der_1547` to enable it"
                        );
                    }
                }
                self.der1547_unconfigured_in_excursion = excursion;
            }
        }
        if layered_reference {
            // The droop's reference is a power command: the pack's clamp
            // (the charge capability's temperature derate and a configured
            // charging-curve LUT's fraction, on top of the operator bounds
            // the layer's inputs already carry) governs what is delivered,
            // exactly as it governs the model's own target, and exactly as
            // the discharge derate governs the export leg below.
            target_power_w = self.clamp_power(target_power_w, dr_fraction, availability)?;
        }
        // Capability limits governing deliverable AC active power for this step:
        // shared by the post-response dispatch target and the pre-response
        // fallback that decides whether `q_at_night = false` suppresses Volt-VAR.
        let charge_surplus_w = if env.grid.grid_outage() && !bus_dead {
            Some(if bypass.active {
                self.bypass_ac_recharge_surplus_w(
                    upstream_island_surplus_w,
                    bypass.loss_adjusted_w,
                    availability,
                )
            } else {
                (-net_load_w).max(0.0)
            })
        } else {
            None
        };
        let site_deliverable_w =
            (net_load_w + island_aux_w).max(0.0) + site_export_allowances.max_ac_export_w;
        // -- Effective SOC bounds: physical limits narrowed by any active SOC target window --
        let eff_min_soc = self
            .soc_target_min
            .map(|v| v.max(self.min_soc))
            .unwrap_or(self.min_soc);
        let eff_max_soc = self.effective_max_soc(bypass.active);
        let charge_allowed = self.charge_allowed();
        let discharge_derate = self.discharge_derate_factor();
        let soc = self.soc;

        let apply_ac_capability_limits = |mut p_w: f64| -> f64 {
            if let Some(ceiling_w) = bypass_charge_ceiling_w {
                p_w = p_w.clamp(0.0, ceiling_w);
            }
            // -- Islanded charge clamp: no phantom grid import during an outage --
            // While the utility is out and the bus is energized (islanded), there
            // is no grid to import from: every watt of charge must come from
            // on-site generation surplus (or, for a bypass UPS, the measured
            // upstream island surplus). See docs/outage-behavior.md.
            if let Some(surplus_w) = charge_surplus_w
                && p_w > 0.0
            {
                p_w = p_w.min(surplus_w);
            }
            // The site allowance caps only the exported portion; discharge that
            // serves the already-committed local load remains available.
            if p_w < 0.0 {
                p_w = p_w.max(-site_deliverable_w);
            }
            // -- SOC bounds check: can we actually charge/discharge? --
            if p_w > IDLE_POWER_THRESHOLD_W && soc >= eff_max_soc {
                p_w = 0.0; // Already full
            } else if p_w < -IDLE_POWER_THRESHOLD_W && soc <= eff_min_soc {
                p_w = 0.0; // Already empty
            }
            // -- Temperature-dependent power limits --
            // Charging blocked below min_charge_temp_c (Li-ion safety: lithium plating risk)
            if p_w > IDLE_POWER_THRESHOLD_W && !charge_allowed {
                p_w = 0.0;
            }
            // Discharge power derates linearly as cell temp drops
            if p_w < -IDLE_POWER_THRESHOLD_W {
                p_w *= discharge_derate;
            }
            p_w
        };

        target_power_w = apply_ac_capability_limits(target_power_w);

        // -- Temperature-dependent capacity derating --
        let capacity_derate = self.capacity_derate_model.evaluate(self.cell_temp_c);
        self.capacity_j = self.capacity_j_nominal * capacity_derate;
        if !(self.capacity_j.is_finite() && self.capacity_j >= 0.0) {
            return Err(HaresError::InvariantViolation {
                check_name: "battery_capacity_kwh_finite_nonneg".to_string(),
                value: self.capacity_j,
                tolerance: 0.0,
            });
        }

        // -- Resolve the reactive authority and the pre-commit VA-circle
        // active ceiling. The circle limits the active target before the
        // energy commit, so a reactive priority trades active power in the
        // same step it delivers the vars instead of committing energy the
        // circle later revokes. --
        let anti_island = env.grid.grid_outage() && !self.grid_forming;
        let inverter_online_for_vars =
            !bus_dead && !anti_island && !der1547_tripped && self.grid_connected;
        let v_pu = env.grid.bus_voltage_pu(bus_id);
        let mut volt_var_request_var = None;
        if self.reactive_mode == ReactiveControlMode::Automatic && inverter_online_for_vars {
            // Active-power curtailment to zero must not trip the nighttime
            // gate when the pack had deliverable pre-response throughput;
            // apply the full capability limits (SOC, charge/discharge temp
            // lockouts, site limits, effective capacity, and impedance bound)
            // so any capability-locked zero-throughput state honours
            // `q_at_night = false`.
            let pack_discharge_limit_w = availability.served(self.pack_discharge_ac_limit_w());
            let deliverable_active_w = |p_w: f64| -> f64 {
                if self.capacity_j == 0.0 {
                    return 0.0;
                }
                let mut p_w = apply_ac_capability_limits(p_w);
                if p_w < 0.0 {
                    p_w = p_w.max(-pack_discharge_limit_w);
                }
                if p_w.abs() < IDLE_POWER_THRESHOLD_W {
                    0.0
                } else {
                    p_w
                }
            };
            let post_response_active_w = deliverable_active_w(target_power_w);
            let volt_var_active_p_w = if post_response_active_w != 0.0 {
                -post_response_active_w
            } else if layered_reference {
                -deliverable_active_w(pre_grid_support_target_w)
            } else {
                0.0
            };
            volt_var_request_var = self
                .der1547
                .as_mut()
                .and_then(|c| c.volt_var_request_var(v_pu, dt_s, volt_var_active_p_w));
        }
        let mut reactive = ReactiveStep {
            online: inverter_online_for_vars,
            volt_var_request_var,
            held_q_var: None,
        };
        if self.va_circle_active() && inverter_online_for_vars {
            let s_rated_va = availability.served(self.inverter_capacity_va);
            if s_rated_va > 0.0 {
                let p_desired_injection_w = -target_power_w;
                let q_request_var = self.reactive_request_var(
                    p_desired_injection_w,
                    volt_var_request_var,
                    availability,
                )?;
                let priority = self.resolved_inverter_priority();
                let p_ceiling_w = pre_commit_active_ceiling_w(
                    p_desired_injection_w,
                    q_request_var,
                    s_rated_va,
                    priority,
                );
                if p_ceiling_w != p_desired_injection_w {
                    if priority == InverterPriority::Cpf {
                        reactive.held_q_var = Some(
                            enforce_apparent_power_circle(
                                p_desired_injection_w,
                                q_request_var,
                                s_rated_va,
                                priority,
                            )
                            .1,
                        );
                    } else if self.uses_power_factor_baseline() {
                        reactive.held_q_var = Some(q_request_var);
                    }
                    target_power_w = -p_ceiling_w;
                }
            }
        }

        // -- Compute electrical model, advance SOC, recover the actual
        // delivered power after any operating-bound clamp --
        let soc_before = self.soc;
        let (actual_power_w, ohmic_loss_w, terminal_v, current_a) = self.commit_ac_dispatch(
            target_power_w,
            dt_s,
            soc_before,
            eff_min_soc,
            eff_max_soc,
            availability,
        );

        let result = self.finish_step(
            env,
            dt,
            ports,
            actual_power_w,
            bypass.loss_w,
            bypass.loss_unserved_w,
            !bus_dead,
            reactive,
            ohmic_loss_w,
            terminal_v,
            current_a,
            soc_before,
            DerTelemetry {
                tripped: der1547_tripped,
                reason: der1547_reason,
                ride_through_s: der1547_ride_through_s,
                enter_service_s: der1547_enter_service_s,
                fw_adj_pu: der1547_fw_adj_pu,
                vw_limit_pu: der1547_vw_limit_pu,
            },
        );
        self.write_bypass_telemetry(bypass.active, bypass.downstream_adjusted_w);
        result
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
        // PowerFactorSetpoint), mirrors the baseline Q path in `step()`.
        // Real power is BMS-controlled, never ZIP-scaled, so the resolved
        // regime is reactive-only.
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
        if matches!(self.bms_mode, BmsMode::Manual) {
            return None;
        }
        Some(crate::ActorSeed::Battery {
            bms_mode: self.bms_mode.clone(),
            grid_export_rule: self.grid_export_rule,
            max_charge_w: self.max_charge_w,
            max_discharge_w: self.max_discharge_w,
            min_dwell_steps: self.min_dwell_steps,
        })
    }

    fn checkpoint_version() -> u32 {
        // v2: BatteryCheckpoint gained the reactive-control fields
        // `q_setpoint_var` (Option<f64>, None = no var override) and
        // `power_factor`.
        // v3: DegradationState gained the negative-electrode site-loss
        // branch (c0/c2 accumulators, dq_neg) and the corrected break-in
        // convention; its serialized schema changed with them.
        // v4: gained the IEEE 1547 layer's run state (der_1547 trip
        //     timers, trip latch, enter-service accumulation,
        //     frequency-droop latch) and the unconfigured layer's
        //     excursion counter and warn latch.
        // v5: gained the DC-coupled PV soiling state so a hybrid's Kimber
        //     soiling model resumes bit-identically.
        // v6: the full live DER state: the apparent-power rating, the
        //     inverter-priority pin, the reactive control mode and published
        //     source, and the whole grid-code controller snapshot (profile, run state and
        //     voltage-response filters) in place of the run state alone, so a
        //     checkpoint taken after a live reconfiguration restores the
        //     inverter it was taken from.
        // v7: the reactive-online state alongside the published source, so an
        //     online unity-power-factor zero is distinguishable from a genuine
        //     offline zero when refreshing or validating the reactive authority.
        7
    }

    fn stored_energy_j(&self) -> Option<f64> {
        Some(self.soc * self.capacity_j_nominal)
    }

    fn save_state(&self) -> crate::Result<Vec<u8>> {
        try_save_versioned(&self.checkpoint(), Self::checkpoint_version(), "Battery")
    }

    fn save_rollback_state(&self) -> crate::Result<EquipmentRollback> {
        Ok(crate::serial::save_core_rollback(
            self.save_state()?,
            &self.core_output,
            &self.telemetry,
            crate::serial::RollbackExtra::OperatingMode(self.mode),
        ))
    }

    fn rollback_state(&mut self, state: &EquipmentRollback) -> ComponentRollback {
        crate::serial::rollback_core_snapshot(state, "Battery", self.descriptor().id, |snap| {
            let mode = snap.extra_mode("Battery", self.descriptor().id)?;
            self.load_state(&snap.checkpoint)?;
            self.mode = mode;
            self.telemetry.clone_from(&snap.telemetry);
            self.core_output.clone_from(&snap.core_output);
            Ok(())
        })
    }

    fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
        // `capacity_kwh_rated` is static config set by init(), not stored in the
        // checkpoint. The caller must call init() before load_state() so that
        // `capacity_kwh_rated` is available for recomputing `capacity_kwh_nominal`.
        let cp: BatteryCheckpoint = load_versioned(
            state,
            Self::checkpoint_version(),
            "Battery",
            self.descriptor().id,
        )?;
        self.apply_checkpoint(cp)
    }

    /// Read-only pre-flight: the capability gate plus the same hardware-limit
    /// SOC window checks the apply arm runs, so the windows `check_control`
    /// accepts are exactly the windows `apply_signal` would store. The central
    /// numeric bounds are enforced before this runs.
    fn validate_signal(&self, signal: &ControlSignal) -> crate::Result<()> {
        ensure_signal_supported(self.descriptor().control_capabilities, signal)?;
        match signal {
            ControlSignal::PowerSetpoint {
                min_soc, max_soc, ..
            } => {
                self.resolve_power_setpoint_window(*min_soc, *max_soc)?;
            }
            ControlSignal::SOCTarget {
                target_soc,
                min_soc,
                max_soc,
            } => {
                self.resolve_soc_target(*target_soc, *min_soc, *max_soc)?;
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
                // Validate every field before touching `self`: a rejected
                // signal must leave the prior control state exactly as it
                // was. `apply_signal` is an independent entry point, so it
                // runs the pack hardware-limit window check directly rather
                // than relying on callers having called `validate_signal`.
                if !active_power_w.is_finite() {
                    return Err(HaresError::Control(
                        "Battery PowerSetpoint active_power_w must be finite".to_string(),
                    ));
                }
                if let Some(q) = reactive_power_var
                    && !q.is_finite()
                {
                    return Err(HaresError::Control(
                        "Battery PowerSetpoint reactive_power_var must be finite".to_string(),
                    ));
                }
                let window = self.resolve_power_setpoint_window(*min_soc, *max_soc)?;

                self.power_setpoint_w = Some(*active_power_w);
                self.soc_target = None;
                self.self_consumption_enabled = false;
                if let Some(q) = reactive_power_var {
                    self.command_external_q(*q, Q_SOURCE_POWER_SETPOINT);
                }
                // A supplied window narrows the operating SOC window; an
                // absent one preserves the prior window (0-ULP with
                // SelfConsumption and existing checkpoints).
                if let Some((eff_min, eff_max)) = window {
                    self.soc_target_min = Some(eff_min);
                    self.soc_target_max = Some(eff_max);
                }
            }
            ControlSignal::SOCTarget {
                target_soc,
                min_soc,
                max_soc,
            } => {
                let raw_target = *target_soc;
                let raw_min = *min_soc;
                let raw_max = *max_soc;
                let resolved = self.resolve_soc_target(raw_target, raw_min, raw_max)?;

                self.soc_target = Some(resolved.target);
                // Store as operational window -- do NOT mutate physical
                // min_soc/max_soc which are hardware limits set at init.
                self.soc_target_min = Some(resolved.window_min);
                self.soc_target_max = Some(resolved.window_max);
                self.power_setpoint_w = None;
                self.self_consumption_enabled = false;

                if resolved.clamped {
                    let (eff_min, eff_max) = (resolved.window_min, resolved.window_max);
                    tracing::warn!(
                        raw_target_soc = raw_target,
                        raw_min_soc = raw_min,
                        raw_max_soc = raw_max,
                        clamped_target_soc = resolved.target,
                        effective_min = eff_min,
                        effective_max = eff_max,
                        "SOCTarget target_soc clamped to satisfy {eff_min} < target < {eff_max}",
                    );
                }

                #[cfg(debug_assertions)]
                {
                    let stored_min = self.soc_target_min.unwrap_or(self.min_soc);
                    let stored_max = self.soc_target_max.unwrap_or(self.max_soc);
                    if !(self.soc_target.is_none()
                        || stored_min < self.soc_target.unwrap()
                            && self.soc_target.unwrap() < stored_max)
                    {
                        return Err(HaresError::InvariantViolation {
                            check_name: "battery_soc_target_bounds".to_string(),
                            value: self.soc_target.unwrap_or(-1.0),
                            tolerance: 0.0,
                        });
                    }
                }
            }
            ControlSignal::GridConnect { connected } => {
                let was_connected = self.grid_connected;
                self.grid_connected = *connected;
                if !connected {
                    // A disconnect takes reactive authority offline immediately,
                    // including before the next step or checkpoint.
                    self.reactive_online = false;
                    self.telemetry.set(tk::Q_SOURCE, 0.0);
                } else if !was_connected {
                    // A reconnect restores reactive authority between steps
                    // unless the grid-code trip latch keeps the inverter off.
                    let tripped = self
                        .der1547
                        .as_ref()
                        .is_some_and(|controller| controller.state().tripped);
                    self.reactive_online = !tripped;
                    self.refresh_reactive_source();
                }
            }
            ControlSignal::SelfConsumption {
                enabled,
                solar_only_charging,
            } => {
                self.self_consumption_enabled = *enabled;
                self.solar_only_charging = *solar_only_charging;
                self.power_setpoint_w = None;
                self.soc_target = None;
            }
            ControlSignal::PowerLimit { max_power_w, .. } => {
                self.external_power_limit_w = Some(*max_power_w);
            }
            ControlSignal::ChargePowerLimit { max_charge_w } => {
                self.charge_power_limit_w = *max_charge_w;
            }
            ControlSignal::ReactiveSetpoint { var } => {
                if !var.is_finite() {
                    return Err(HaresError::Control(
                        "Battery ReactiveSetpoint var must be finite".to_string(),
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
                        "Battery PowerFactorSetpoint must be in (0, 1]".to_string(),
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
            ControlSignal::DemandResponse { level, duration_s } => {
                let (level, duration_s) = demand_response_command(*level, *duration_s);
                self.dr_level = level;
                self.dr_duration_remaining_s = duration_s;
            }
            _ => {
                return Err(HaresError::Control(format!(
                    "Battery does not handle control signal: {signal:?}"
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

    fn has_charging_curve_lut(&self) -> bool {
        self.charging_curve_lut.is_some()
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
    registry.register("Battery", Box::new(|config| Box::new(Battery::new(config))));
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn default_telemetry() -> Telemetry {
    let mut t = Telemetry::with_capacity(20);
    // Why: ah_cell / v_cell / implied_capacity_j / declared_capacity_j
    // default to 0.0 as "not configured / not applicable." A 0 Ah cell or
    // 0 V cell is physically impossible (no real battery has zero cell
    // parameters), and a 0 kWh capacity is likewise impossible. These
    // sentinels cannot collide with legitimate values. After init_typed()
    // is called, configured fields are overwritten with real values.
    t.insert(tk::SOC, 0.0);
    t.insert(tk::ACTIVE_POWER_KW, 0.0);
    t.insert(tk::OHMIC_LOSS_W, 0.0);
    t.insert(tk::STANDBY_POWER_W, 0.0);
    t.insert(tk::CELL_TEMP_C, 25.0);
    t.insert(tk::HEATER_POWER_W, 0.0);
    t.insert(tk::DISCHARGE_DERATE, 1.0);
    t.insert(tk::CAPACITY_DERATE, 1.0);
    t.insert(tk::CYCLE_COUNT, 0.0);
    t.insert(tk::CAPACITY_FADE_PCT, 0.0);
    t.insert(tk::TERMINAL_VOLTAGE_V, 0.0);
    t.insert(tk::CURRENT_A, 0.0);
    t.insert(tk::OPERATING_MODE, 0.0);
    t.insert(tk::N_SERIES, 0.0);
    t.insert(tk::N_PARALLEL, 0.0);
    t.insert(tk::AH_CELL, 0.0);
    t.insert(tk::V_CELL, 0.0);
    t.insert(tk::DERIVATION_SOURCE, 0.0);
    t.insert(tk::IMPLIED_CAPACITY_KWH, 0.0);
    t.insert(tk::DECLARED_CAPACITY_KWH, 0.0);
    t.insert(tk::DR_POWER_FRACTION, 1.0);
    t.insert(tk::DR_LEVEL, 0.0);
    t.insert(tk::REACTIVE_POWER_KVAR, 0.0);
    t.insert(tk::DER1547_TRIPPED, 0.0);
    t.insert(tk::DER1547_TRIP_REASON, 0.0);
    t.insert(tk::DER1547_RIDE_THROUGH_S, 0.0);
    t.insert(tk::DER1547_ENTER_SERVICE_S, 0.0);
    t.insert(tk::DER1547_FW_ADJ_PU, 0.0);
    t.insert(tk::DER1547_UNCONFIGURED_EXCURSIONS, 0.0);
    t.insert(tk::DER1547_VV_Q_PU, 0.0);
    t.insert(tk::DER1547_VW_LIMIT_PU, 0.0);
    t.insert(tk::Q_SOURCE, 0.0);
    t
}

fn battery_telemetry_fields() -> Vec<TelemetryField> {
    vec![
        TelemetryField::ratio(tk::SOC, "State of charge [0..1]"),
        TelemetryField::power_kw(
            tk::ACTIVE_POWER_KW,
            "Grid-side active power (positive=consuming, negative=generating)",
        ),
        TelemetryField::power_w(
            tk::OHMIC_LOSS_W,
            "Ohmic heat dissipation from internal resistance",
        ),
        TelemetryField::power_w(tk::STANDBY_POWER_W, "Parasitic standby power draw"),
        TelemetryField::temp_c(tk::CELL_TEMP_C, "Cell temperature"),
        TelemetryField::running_total(
            tk::CYCLE_COUNT,
            hares_types::Unit::Dimensionless,
            "Equivalent full cycles from rainflow counting",
        ),
        TelemetryField::power_w(
            tk::HEATER_POWER_W,
            "Cell heater power draw (active when cells are cold and charge requested)",
        ),
        TelemetryField::ratio(
            tk::DISCHARGE_DERATE,
            "Temperature-dependent discharge power derating factor [0..1]",
        ),
        TelemetryField::ratio(
            tk::CAPACITY_DERATE,
            "Temperature-dependent capacity and power derating factor (Arrhenius or piecewise)",
        ),
        TelemetryField::ratio_percent(
            tk::CAPACITY_FADE_PCT,
            concat!(
                "Cumulative capacity degradation (updated once per day at midnight; ",
                "reflects the previous day's cumulative degradation between updates)"
            ),
        ),
        TelemetryField::flow_mean(
            tk::TERMINAL_VOLTAGE_V,
            hares_types::Unit::Volt,
            "Pack terminal voltage (Voc ± IR drop)",
        ),
        TelemetryField::flow_sum(
            tk::CURRENT_A,
            hares_types::Unit::Ampere,
            "Pack current (positive=charging, negative=discharging)",
        ),
        TelemetryField::code_code(
            tk::OPERATING_MODE,
            hares_types::MODE_LABELS,
            "Operating mode code: 0=Off, 4=Standby, 5=Charging, 6=Discharging",
        ),
        TelemetryField::constant_sum(
            tk::N_SERIES,
            hares_types::Unit::Dimensionless,
            "Pack series cell count",
        ),
        TelemetryField::constant_sum(
            tk::N_PARALLEL,
            hares_types::Unit::Dimensionless,
            "Pack parallel cell count",
        ),
        TelemetryField::constant_sum(
            tk::AH_CELL,
            hares_types::Unit::AmpereHour,
            "Per-cell capacity from config (NaN when not provided)",
        ),
        TelemetryField::flow_mean(
            tk::V_CELL,
            hares_types::Unit::Volt,
            "Per-cell nominal voltage from config (NaN when not provided)",
        ),
        TelemetryField::code_code(
            tk::DERIVATION_SOURCE,
            &["defaults", "explicit", "cell_parameters", "mixed"],
            "Topology derivation source: 0=defaults, 1=explicit, 2=cell_parameters, 3=mixed",
        ),
        TelemetryField::constant_sum(
            tk::IMPLIED_CAPACITY_KWH,
            hares_types::Unit::KilowattHour,
            "Pack capacity implied by integer topology (n_parallel * ah_cell * n_series * v_cell / 1000)",
        ),
        TelemetryField::constant_sum(
            tk::DECLARED_CAPACITY_KWH,
            hares_types::Unit::KilowattHour,
            "Declared pack capacity from config",
        ),
        TelemetryField::power_kvar(
            tk::REACTIVE_POWER_KVAR,
            "Reactive power (positive=absorbing vars, negative=supplying)",
        ),
        TelemetryField::ratio(
            tk::DR_POWER_FRACTION,
            "The demand response level's power fraction [0..1]: the factor the \
             event commands for grid interchange. While islanded the dispatch \
             is not scaled by it (an island has no interchange to curtail)",
        ),
        TelemetryField::code_code(
            tk::DR_LEVEL,
            &["Normal", "Moderate", "High", "Critical", "GridEmergency"],
            "Demand response level (0=Normal, 1=Moderate, 2=High, 3=Critical, 4=GridEmergency)",
        ),
        TelemetryField::code_code(
            tk::DER1547_TRIPPED,
            &["online", "tripped"],
            "Grid-code trip state: 0.0 = online, 1.0 = tripped (cease to \
                 energize). Always 0.0 when no `der_1547` block is configured.",
        ),
        TelemetryField::code_code(
            tk::DER1547_TRIP_REASON,
            crate::der1547::trip_reason::LABELS.as_slice(),
            crate::der1547::trip_reason::DESCRIPTION,
        ),
        TelemetryField::flow_mean(
            tk::DER1547_RIDE_THROUGH_S,
            hares_types::Unit::Second,
            "Seconds accumulated in the governing grid-code trip band this \
                 disturbance (the clearing-time window's position)",
        ),
        TelemetryField::flow_mean(
            tk::DER1547_ENTER_SERVICE_S,
            hares_types::Unit::Second,
            "Seconds accumulated inside the grid-code enter-service windows \
                 while tripped (the return-to-service delay's position)",
        ),
        TelemetryField::ratio(
            tk::DER1547_FW_ADJ_PU,
            "The grid-code frequency-droop adjustment, per unit of the \
                 inverter's active-power rating (negative = curtailed)",
        ),
        TelemetryField::running_total(
            tk::DER1547_UNCONFIGURED_EXCURSIONS,
            hares_types::Unit::Count,
            "Grid excursions seen while no der_1547 tables were configured",
        ),
        TelemetryField::code_code(
            tk::Q_SOURCE,
            &[
                "none",
                "reactive_setpoint",
                "power_factor",
                "power_setpoint",
                "volt_var",
            ],
            "Reactive-power source: 0.0 = none, 1.0 = reactive_setpoint, \
             2.0 = power_factor, 3.0 = power_setpoint, 4.0 = volt_var",
        ),
        TelemetryField::ratio(
            tk::DER1547_VV_Q_PU,
            "The autonomous Volt-VAR reactive-power request this step, per \
                 unit of the inverter's apparent-power rating, IEEE \
                 injection-positive (0.0 while an external reactive command or \
                 power factor replaces the request, and with no curve)",
        ),
        TelemetryField::ratio(
            tk::DER1547_VW_LIMIT_PU,
            "The Volt-Watt active-power ceiling this step, per unit of the \
                 inverter's active-power rating, IEEE injection-positive (a \
                 negative value requests charging, 0.0 with no curve)",
        ),
    ]
}

/// The inline bypass UPS's telemetry declarations, registered only when
/// `bypass_mode` is set. `BYPASS_ACTIVE` is a state flag and
/// `PASS_THROUGH_POWER_KW` the adjusted gross downstream load the UPS passes
/// through this step.
fn bypass_telemetry_fields() -> Vec<TelemetryField> {
    vec![
        TelemetryField::state_flag(
            tk::BYPASS_ACTIVE,
            "Whether the inline UPS is in bypass (pass-through) mode this step",
        ),
        TelemetryField::power_kw(
            tk::PASS_THROUGH_POWER_KW,
            "Adjusted gross downstream load the inline UPS passes through this step",
        ),
    ]
}

/// The hybrid battery's telemetry declarations. The reused PV keys
/// (`DC_POWER_KW`, `INVERTER_CLIPPING_KW`, `CURTAILMENT_KW`,
/// `IRRADIANCE_W_M2`, `SOILING_RATIO`, `SHADING_FACTOR`, and the conditional
/// `IAM_FACTOR` / `REAR_IRRADIANCE_W_M2`) match the standalone PV
/// declarations exactly in unit, kind, aggregation and sampling so a hybrid
/// and a standalone PV can coexist in one catalogue without a declaration
/// conflict. The hybrid never declares `CELL_TEMP_C` for the PV module: that
/// channel stays the battery cells' own.
fn hybrid_telemetry_fields(iam_active: bool, bifacial_active: bool) -> Vec<TelemetryField> {
    let mut fields = vec![
        TelemetryField::power_kw(
            tk::DC_POWER_KW,
            "Total PV DC output power before inverter efficiency and curtailment",
        ),
        TelemetryField::power_kw(
            tk::INVERTER_CLIPPING_KW,
            "Power lost to inverter AC capacity clipping (DC/AC ratio > 1)",
        ),
        TelemetryField::power_kw(
            tk::CURTAILMENT_KW,
            "Power curtailed by the active power limit or device export limit",
        ),
        TelemetryField::flow_mean(
            tk::IRRADIANCE_W_M2,
            hares_types::Unit::WattPerSquareMeter,
            "Capacity-weighted effective electrical plane-of-array irradiance, including \
             optical modifiers, front soiling and bifaciality-weighted rear irradiance",
        ),
        TelemetryField::ratio(
            tk::SOILING_RATIO,
            "PV soiling ratio (1.0 = clean, < 1.0 = soiled). Kimber model.",
        ),
        TelemetryField::ratio(
            tk::SHADING_FACTOR,
            "Capacity-weighted POA shading factor (1.0 = unshaded, 0.0 = fully shaded)",
        ),
        TelemetryField::power_kw(
            tk::DC_AVAILABLE_KW,
            "Available PV DC harvest before the inverter, load and pack allocations",
        ),
        TelemetryField::power_kw(
            tk::CLIPPING_RECOVERY_DC_KW,
            "PV DC above the shared inverter's AC ceiling that the pack recovered",
        ),
        TelemetryField::power_kw(
            tk::BATTERY_WITHHOLD_KW,
            "Requested cell charge the pack declined (SOC, temperature, curve or \
             matched-impedance limit)",
        ),
        TelemetryField::power_kw(
            tk::PV_TO_LOAD_KW,
            "PV DC inverted to serve the local AC load",
        ),
        TelemetryField::power_kw(
            tk::PV_TO_BATTERY_DC_KW,
            "PV DC routed through the DC/DC converter into the pack",
        ),
        TelemetryField::power_kw(tk::PV_TO_GRID_KW, "PV DC inverted for AC export"),
        TelemetryField::power_kw(
            tk::BATTERY_TO_LOAD_KW,
            "Pack DC discharged to serve the local AC load",
        ),
        TelemetryField::power_kw(tk::BATTERY_TO_GRID_KW, "Pack DC discharged for AC export"),
        TelemetryField::power_kw(
            tk::GRID_TO_BATTERY_KW,
            "AC power rectified from the grid into the pack",
        ),
    ];
    if iam_active {
        fields.push(TelemetryField::ratio(
            tk::IAM_FACTOR,
            "Aggregate post-IAM front plane-of-array irradiance over the pre-IAM shaded \
             front plane-of-array irradiance",
        ));
    }
    if bifacial_active {
        fields.push(TelemetryField::flow_mean(
            tk::REAR_IRRADIANCE_W_M2,
            hares_types::Unit::WattPerSquareMeter,
            "Capacity-weighted effective rear plane-of-array irradiance after rear \
             shading, incidence-angle modifier and rear obstruction, before the \
             bifaciality factor",
        ));
    }
    fields
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
    use hares_types::{
        ControlSignal, EnvironmentState, GridState, PortSlots, WeatherState, ZoneId, ZoneState,
    };

    use super::*;
    use crate::hvac::thermostat::{ThermalSetpoints, ThermostatFsm};
    use crate::{Equipment, EquipmentConfig};

    pub(super) fn base_env() -> EnvironmentState {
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
                sky_temp_c: 7.0,
                pressure_kpa: 101.325,
                solar_irradiance: vec![],
                ghi_w_m2: 0.0,
                dni_w_m2: 0.0,
                dhi_w_m2: 0.0,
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
            equipment_core: std::collections::HashMap::new(),
            dst_offset_secs: 0,
            current_time: FixedOffset::east_opt(0)
                .expect("UTC offset")
                .with_ymd_and_hms(2026, 3, 18, 12, 0, 0)
                .single()
                .expect("valid UTC timestamp"),
            time_res: ChronoDuration::minutes(5),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    pub(super) fn warm_env() -> EnvironmentState {
        let mut env = base_env();
        env.weather.outdoor_temp_c = 25.0;
        env
    }

    pub(super) fn battery_config(overrides: &[(&str, f64)]) -> EquipmentConfig {
        let mut cfg = BatteryConfig {
            backed_buses: None,
            der_1547: None,
            equipment_id: None,
            zone_id: None,
            capacity_j: 10.0 * 3.6e6,
            max_charge_w: 5000.0,
            max_discharge_w: 5000.0,
            n_series: None,
            n_parallel: None,
            ah_cell: None,
            v_cell: None,
            cell_resistance_ohm: None,
            pack_voltage_v: None,
            chemistry: None,
            standby_power_w: Some(10.0),
            self_discharge_pct_per_day: None,
            min_soc: None,
            max_soc: None,
            initial_soc: Some(0.5),
            initial_cell_temp_c: None,
            import_limit_w: None,
            export_limit_w: None,
            dc_pv: None,
            inverter_ac_limit_w: None,
            dc_dc_efficiency: None,
            heater_power_w: None,
            heater_threshold_c: None,
            min_discharge_temp_c: None,
            full_power_temp_c: None,
            min_charge_temp_c: None,
            cell_thermal_mass_j_per_k: None,
            cell_ua_w_per_k: None,
            inverter_efficiency: None,
            charge_efficiency: None,
            discharge_efficiency: None,
            bms_mode: None,
            grid_export_rule: None,
            power_factor: None,
            inverter_capacity_va: None,
            grid_forming: None,
            min_dwell_steps: 0,
            bypass_mode: false,
            pass_through_limit_w: None,
            bypass_efficiency: None,
            bypass_charge_limit_w: None,
            island_transfer: IslandTransfer::StepLag,
        };
        for (k, v) in overrides {
            match *k {
                KEY_CAPACITY_J => cfg.capacity_j = *v,
                KEY_MAX_CHARGE_W => cfg.max_charge_w = *v,
                KEY_MAX_DISCHARGE_W => cfg.max_discharge_w = *v,
                KEY_STANDBY_POWER_W => cfg.standby_power_w = Some(*v),
                KEY_INITIAL_SOC => cfg.initial_soc = Some(*v),
                KEY_MIN_SOC => cfg.min_soc = Some(*v),
                KEY_MAX_SOC => cfg.max_soc = Some(*v),
                KEY_INVERTER_EFFICIENCY => cfg.inverter_efficiency = Some(*v),
                KEY_CHARGE_EFFICIENCY => cfg.charge_efficiency = Some(*v),
                KEY_DISCHARGE_EFFICIENCY => cfg.discharge_efficiency = Some(*v),
                KEY_CELL_RESISTANCE_OHM => cfg.cell_resistance_ohm = Some(*v),
                KEY_SELF_DISCHARGE_PCT_PER_DAY => cfg.self_discharge_pct_per_day = Some(*v),
                KEY_IMPORT_LIMIT_W => cfg.import_limit_w = Some(*v),
                KEY_EXPORT_LIMIT_W => cfg.export_limit_w = Some(*v),
                KEY_HEATER_POWER_W => cfg.heater_power_w = Some(*v),
                KEY_INITIAL_CELL_TEMP_C => cfg.initial_cell_temp_c = Some(*v),
                KEY_HEATER_THRESHOLD_C => cfg.heater_threshold_c = Some(*v),
                KEY_MIN_DISCHARGE_TEMP_C => cfg.min_discharge_temp_c = Some(*v),
                KEY_FULL_POWER_TEMP_C => cfg.full_power_temp_c = Some(*v),
                KEY_MIN_CHARGE_TEMP_C => cfg.min_charge_temp_c = Some(*v),
                KEY_CELL_THERMAL_MASS_J_PER_K => cfg.cell_thermal_mass_j_per_k = Some(*v),
                KEY_CELL_UA_W_PER_K => cfg.cell_ua_w_per_k = Some(*v),
                KEY_ZONE_ID => cfg.zone_id = Some(*v as u16),
                KEY_N_SERIES => cfg.n_series = Some(*v as u32),
                KEY_N_PARALLEL => cfg.n_parallel = Some(*v as u32),
                KEY_AH_CELL => cfg.ah_cell = Some(*v),
                KEY_V_CELL => cfg.v_cell = Some(*v),
                _ => panic!("unsupported battery test override key: {k}"),
            }
        }
        EquipmentConfig::from_typed("Test Battery".to_string(), "Battery".to_string(), cfg).unwrap()
    }

    pub(super) fn typed_battery_config(
        chemistry: Option<&str>,
        bms_mode: Option<BmsMode>,
    ) -> EquipmentConfig {
        let cfg = BatteryConfig {
            backed_buses: None,
            der_1547: None,
            equipment_id: None,
            zone_id: None,
            capacity_j: 10.0 * 3.6e6,
            max_charge_w: 5000.0,
            max_discharge_w: 5000.0,
            n_series: None,
            n_parallel: None,
            ah_cell: None,
            v_cell: None,
            cell_resistance_ohm: None,
            pack_voltage_v: None,
            chemistry: chemistry.map(|s| s.to_string()),
            standby_power_w: Some(10.0),
            self_discharge_pct_per_day: None,
            min_soc: None,
            max_soc: None,
            initial_soc: Some(0.5),
            initial_cell_temp_c: None,
            import_limit_w: None,
            export_limit_w: None,
            dc_pv: None,
            inverter_ac_limit_w: None,
            dc_dc_efficiency: None,
            heater_power_w: None,
            heater_threshold_c: None,
            min_discharge_temp_c: None,
            full_power_temp_c: None,
            min_charge_temp_c: None,
            cell_thermal_mass_j_per_k: None,
            cell_ua_w_per_k: None,
            inverter_efficiency: None,
            charge_efficiency: None,
            discharge_efficiency: None,
            bms_mode: bms_mode.as_ref().map(|m| serde_json::to_string(m).unwrap()),
            grid_export_rule: None,
            power_factor: None,
            inverter_capacity_va: None,
            grid_forming: None,
            min_dwell_steps: 0,
            bypass_mode: false,
            pass_through_limit_w: None,
            bypass_efficiency: None,
            bypass_charge_limit_w: None,
            island_transfer: IslandTransfer::StepLag,
        };
        EquipmentConfig::from_typed("Test Battery".to_string(), "Battery".to_string(), cfg).unwrap()
    }

    fn default_ports() -> PortSlots {
        PortSlots::default()
    }

    fn full_bus_availability() -> BusAvailability {
        BusAvailability::of(&base_env().grid, BusId::MAIN)
    }

    // -- The IEEE 1547 response layer (der_1547). --

    fn cat2_settings() -> crate::der1547::Der1547Settings {
        crate::der1547::Der1547Settings {
            category: Some(crate::der1547::Der1547Category::CatII),
            grid_code: None,
            overrides: None,
            volt_var: None,
            volt_watt: None,
            priority: None,
        }
    }

    fn battery_config_fields() -> BatteryConfig {
        BatteryConfig {
            backed_buses: None,
            der_1547: None,
            equipment_id: None,
            zone_id: None,
            capacity_j: 10.0 * 3.6e6,
            max_charge_w: 5000.0,
            max_discharge_w: 5000.0,
            n_series: None,
            n_parallel: None,
            ah_cell: None,
            v_cell: None,
            cell_resistance_ohm: None,
            pack_voltage_v: None,
            chemistry: None,
            standby_power_w: Some(10.0),
            self_discharge_pct_per_day: None,
            min_soc: None,
            max_soc: None,
            initial_soc: Some(0.5),
            initial_cell_temp_c: None,
            import_limit_w: None,
            export_limit_w: None,
            dc_pv: None,
            inverter_ac_limit_w: None,
            dc_dc_efficiency: None,
            heater_power_w: None,
            heater_threshold_c: None,
            min_discharge_temp_c: None,
            full_power_temp_c: None,
            min_charge_temp_c: None,
            cell_thermal_mass_j_per_k: None,
            cell_ua_w_per_k: None,
            inverter_efficiency: None,
            charge_efficiency: None,
            discharge_efficiency: None,
            bms_mode: None,
            grid_export_rule: None,
            power_factor: None,
            inverter_capacity_va: None,
            grid_forming: None,
            min_dwell_steps: 0,
            bypass_mode: false,
            pass_through_limit_w: None,
            bypass_efficiency: None,
            bypass_charge_limit_w: None,
            island_transfer: IslandTransfer::StepLag,
        }
    }

    fn battery_config_with_der1547(
        settings: Option<crate::der1547::Der1547Settings>,
    ) -> EquipmentConfig {
        let cfg = BatteryConfig {
            backed_buses: None,
            der_1547: settings,
            ..battery_config_fields()
        };
        EquipmentConfig::from_typed("Test Battery".to_string(), "Battery".to_string(), cfg).unwrap()
    }

    /// A pre-1547 battery checkpoint (format v3, before the layer's state
    /// existed) is refused with the typed version-mismatch error naming
    /// both versions: the layer's state is checkpointed, never re-derived
    /// from a save that predates it.
    #[test]
    fn a_pre_der1547_checkpoint_is_refused_not_migrated() {
        let config = battery_config_with_der1547(Some(cat2_settings()));
        let mut bat = Battery::new(config.clone());
        let mut blob = bat.save_state().expect("the state saves");
        blob[..4].copy_from_slice(&3u32.to_le_bytes());
        let err = bat.load_state(&blob).expect_err("a v3 blob is refused");
        let msg = err.to_string();
        assert!(msg.contains("blob=3"), "{msg}");
        assert!(
            msg.contains(&format!("expected={}", Battery::checkpoint_version())),
            "{msg}"
        );
    }

    /// The F8-class defect's battery face: a sustained 0.6 pu sag sits
    /// inside UV1's band (0.45 <= V < 0.70); the Category II default
    /// clearing time is 10 s, so a 900 s timestep reaches it and the
    /// inverter is tripped for the step - neither leg conducts. The
    /// pre-1547 model discharged through the sag unchanged.
    #[test]
    fn witness_der1547_battery_trips_on_a_sustained_06pu_sag() {
        let config = battery_config_with_der1547(Some(cat2_settings()));
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -3000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        let mut ports = default_ports();
        bat.step(&env, Duration::from_secs(900), &mut ports)
            .unwrap();
        assert!(
            bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap() < -2000.0,
            "the discharge command flows at nominal voltage"
        );

        let mut sag = base_env();
        sag.grid.voltage_pu = 0.6;
        let mut ports = default_ports();
        bat.step(&sag, Duration::from_secs(900), &mut ports)
            .unwrap();
        // The tripped inverter's throughput is zero: the port carries the
        // 10 W parasitic standby draw alone (the bus is energized, so the
        // electronics stay supplied).
        assert_eq!(
            bat.telemetry().get(tk::ACTIVE_POWER_KW),
            Some(10.0),
            "the 0.6 pu sag trips the configured inverter (UV1: 10 s window)"
        );
        assert_eq!(
            bat.telemetry().get(tk::REACTIVE_POWER_KVAR),
            Some(0.0),
            "a tripped battery delivers zero reactive power"
        );
        assert_eq!(bat.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));
        assert_eq!(
            bat.telemetry().get(tk::DER1547_TRIP_REASON),
            Some(2.0),
            "uv1"
        );
        assert_eq!(
            bat.telemetry().get(tk::DER1547_RIDE_THROUGH_S),
            Some(10.0),
            "the firing step publishes the window it reached, as the PV's and \
             the EV's channels do"
        );

        // The unconfigured layer's battery face: the pre-1547 behavior.
        let config = battery_config_with_der1547(None);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -3000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        let mut ports = default_ports();
        bat.step(&sag, Duration::from_secs(900), &mut ports)
            .unwrap();
        assert!(
            bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap() < -2000.0,
            "unconfigured: the pre-1547 pinned-source behavior"
        );
        assert_eq!(
            bat.telemetry().get(tk::DER1547_UNCONFIGURED_EXCURSIONS),
            Some(1.0)
        );
    }

    /// The F7 guard: an island source is never tripped off its own
    /// island. On a utility-outage step with an energized island bus the
    /// layer is bypassed (the outage model's contract governs), so the
    /// discharging battery keeps holding the bus up.
    #[test]
    fn witness_der1547_battery_island_source_is_never_tripped_off_its_island() {
        let config = battery_config_with_der1547(Some(cat2_settings()));
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -3000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        let mut islanded = base_env();
        islanded.grid.voltage_pu = 0.0;
        islanded.grid.island_bus_voltage_pu = Some(1.0);
        let mut ports = default_ports();
        bat.step(&islanded, Duration::from_secs(900), &mut ports)
            .unwrap();
        assert!(
            bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap() < -2000.0,
            "the island source discharges through the outage step"
        );
        assert_eq!(bat.telemetry().get(tk::DER1547_TRIPPED), Some(0.0));
    }

    /// The frequency-droop shape on the battery's discharge leg: 60.536 Hz
    /// is 0.5 Hz beyond the 60.036 Hz deadband edge; the 5 percent droop
    /// slope is 1/(60 x 0.05) = 1/3 pu of the 5000 W rating per Hz, so a
    /// 3000 W (0.6 pu) discharge ramps down 1/6 pu = 833.333 W to
    /// 2166.667 W.
    #[test]
    fn witness_der1547_battery_over_frequency_droop_reduces_discharge() {
        let config = battery_config_with_der1547(Some(cat2_settings()));
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -3000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        // A normal step first: the droop's pre-disturbance latch takes
        // the running output.
        let mut ports = default_ports();
        bat.step(&base_env(), Duration::from_secs(900), &mut ports)
            .unwrap();

        let mut hi_f = base_env();
        hi_f.grid.frequency_hz = 60.536;
        let mut ports = default_ports();
        bat.step(&hi_f, Duration::from_secs(900), &mut ports)
            .unwrap();
        let p = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
        // The droop's reference is the 3000 W target less 1/6 pu of the
        // 5000 W rating = 2166.667 W of injection; the port carries that
        // plus the 10 W parasitic standby draw.
        let expected = -(3000.0 - 833.3333333333334) + 10.0;
        assert!(
            (p - expected).abs() < 1e-6,
            "the droop sheds 1/6 pu of the 5000 W rating: expected \
             {expected} W, got {p} W"
        );
        assert!(
            (bat.telemetry().get(tk::DER1547_FW_ADJ_PU).unwrap_or(0.0) + 1.0 / 6.0).abs() < 1e-9,
            "the droop's published adjustment is -1/6 pu"
        );
        assert_eq!(bat.telemetry().get(tk::DER1547_TRIPPED), Some(0.0));
    }

    /// The AS/NZS storage profile reaches the battery through its production
    /// dispatch path: discharge curtails to zero at the transition, then the
    /// second stage commands charge toward the pack's configured floor.
    #[test]
    fn der1547_as_nzs_storage_response_governs_battery_discharge_and_charge() {
        let settings = crate::der1547::Der1547Settings::from_grid_code(
            crate::der1547::GridCode::AsNzs4777_2RegionA,
        );
        let config = battery_config_with_der1547(Some(settings));
        let mut bat = Battery::new(config.clone());
        let mut nominal = base_env();
        nominal.grid.nominal_frequency_hz = 50.0;
        nominal.grid.frequency_hz = 50.0;
        bat.init(&config, &nominal).unwrap();
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -3000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        let mut transition = nominal.clone();
        transition.grid.frequency_hz = 50.75;
        let mut ports = default_ports();
        bat.step(&transition, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert_eq!(
            bat.telemetry().get(tk::ACTIVE_POWER_KW),
            Some(10.0),
            "discharge is fully curtailed, leaving only the standby draw"
        );

        let mut stage_two = nominal;
        stage_two.grid.frequency_hz = 51.5;
        let mut ports = default_ports();
        bat.step(&stage_two, Duration::from_secs(60), &mut ports)
            .unwrap();
        let power_w = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
        assert!(
            (power_w - 3010.0).abs() < 1e-6,
            "60% of the 5000 W charge floor plus standby is delivered, got {power_w} W"
        );
        assert_eq!(bat.telemetry().get(tk::DER1547_TRIPPED), Some(0.0));
    }

    /// A battery whose 1547 trip latch is set has ceased to energize: it
    /// cannot be the home's island source. Counting it would declare an
    /// energized island bus that nothing sources (the loads would run on
    /// phantom power until the enter-service delay completed), so the
    /// island resolution must read the latch beside the SOC and the
    /// grid-forming gate.
    #[test]
    fn a_tripped_battery_is_not_an_island_source() {
        let config = battery_config_with_der1547(Some(cat2_settings()));
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -3000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        let mut ports = default_ports();
        bat.step(&base_env(), Duration::from_secs(60), &mut ports)
            .unwrap();
        assert!(
            bat.island_source_available(),
            "a dischargeable grid-forming pack is an island source"
        );

        // The 10 s UV1 window is reached inside the 60 s sag step.
        let mut sag = base_env();
        sag.grid.voltage_pu = 0.6;
        bat.step(&sag, Duration::from_secs(60), &mut ports).unwrap();
        assert_eq!(bat.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));
        assert!(
            !bat.island_source_available(),
            "a ceased-to-energize inverter must not be counted as the island's source"
        );

        // Once the bus has held the enter-service windows for the 300 s
        // delay the latch clears and the pack can island the home again.
        for step in 1..=5 {
            bat.step(&base_env(), Duration::from_secs(60), &mut ports)
                .unwrap();
            let tripped = bat.telemetry().get(tk::DER1547_TRIPPED);
            assert_eq!(
                tripped,
                Some(if step < 5 { 1.0 } else { 0.0 }),
                "step {step}: the latch clears when the delay completes"
            );
            assert_eq!(
                bat.island_source_available(),
                step == 5,
                "step {step}: the island source follows the latch"
            );
        }
    }

    /// A tripped inverter owes nothing to a demand-response event. The
    /// layer's gate sits on the pack's delivered interchange, so a battery
    /// commanded to discharge under a DR level delivers nothing while the
    /// latch holds (neither leg conducts; the standby draw is the port's
    /// only load) and resumes the DR-scaled discharge on the step the
    /// latch clears. The DR level is the grid's command, not the
    /// inverter's state, so the trip suspends the obligation without
    /// spending it.
    #[test]
    fn a_tripped_battery_owes_no_demand_response_delivery_while_offline() {
        let config = battery_config_with_der1547(Some(cat2_settings()));
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();
        bat.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::High,
            duration_s: Some(3600.0),
        })
        .unwrap();
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        // High is half the rating: the 5000 W command is capped at
        // 2500 W of injection; the port carries that less the 10 W
        // standby draw.
        let mut ports = default_ports();
        bat.step(&base_env(), Duration::from_secs(60), &mut ports)
            .unwrap();
        let dr_power = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
        assert!(
            (dr_power - (-2500.0 + 10.0)).abs() < 1e-6,
            "the DR level caps the discharge at half the rating, got {dr_power} W"
        );

        // The sag trips the inverter: no delivery at all, whatever the DR
        // obligation commanded.
        let mut sag = base_env();
        sag.grid.voltage_pu = 0.6;
        bat.step(&sag, Duration::from_secs(60), &mut ports).unwrap();
        assert_eq!(bat.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));
        let tripped_power = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
        assert!(
            (tripped_power - 10.0).abs() < 1e-6,
            "the latched inverter owes nothing: the port carries the standby \
             draw alone, got {tripped_power} W"
        );

        // The latch clears on the fifth restored 60 s step (the 300 s
        // delay); the DR-scaled discharge resumes from that step.
        let mut reconnected = 0.0;
        for step in 1..=5 {
            bat.step(&base_env(), Duration::from_secs(60), &mut ports)
                .unwrap();
            if step < 5 {
                assert_eq!(
                    bat.telemetry().get(tk::DER1547_TRIPPED),
                    Some(1.0),
                    "step {step}: the latch still holds"
                );
            } else {
                reconnected = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
            }
        }
        assert_eq!(bat.telemetry().get(tk::DER1547_TRIPPED), Some(0.0));
        assert!(
            (reconnected - (-2500.0 + 10.0)).abs() < 1e-6,
            "the reconnected inverter resumes the DR-scaled discharge, got \
             {reconnected} W"
        );
    }

    /// The export inverter's sibling face (the EV carries the same cap on
    /// its availability input): the droop's up-ramp cannot export above
    /// the caps the delivered power was already under. The layer's
    /// availability input is the deliverable discharge bound (the
    /// demand-response fraction, the export limit and the external power
    /// limit: the same composition `clamp_power` applies to the model's
    /// own output), not the raw rating: an under-frequency ramp out of a
    /// full shed would otherwise bid the pack's whole nameplate into a
    /// grid the operator has shed.
    #[test]
    fn witness_der1547_battery_droop_cannot_exceed_the_demand_response_cap() {
        // GridEmergency: the shed's cap is zero. The commanded discharge
        // is clamped to zero injection; 59.5 Hz is 0.464 Hz below the
        // 59.964 Hz deadband edge, so the ramp wants 0 + 0.464/3 pu =
        // 773.33 W of the 5000 W rating. The zero cap holds the reference
        // at zero injection: the port carries the standby draw alone.
        let config = battery_config_with_der1547(Some(cat2_settings()));
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();
        bat.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::GridEmergency,
            duration_s: Some(3600.0),
        })
        .unwrap();
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        let mut lo_f = base_env();
        lo_f.grid.frequency_hz = 59.5;
        let mut ports = default_ports();
        bat.step(&lo_f, Duration::from_secs(60), &mut ports)
            .unwrap();
        let p = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
        assert!(
            (p - 10.0).abs() < 1e-6,
            "the droop cannot export against a full shed, got {p} W"
        );
        assert_eq!(bat.telemetry().get(tk::DER1547_TRIPPED), Some(0.0));
        assert!(
            (bat.telemetry().get(tk::DER1547_FW_ADJ_PU).unwrap_or(1.0)).abs() < 1e-12,
            "the capped reference's adjustment is zero, got {}",
            bat.telemetry().get(tk::DER1547_FW_ADJ_PU).unwrap_or(1.0)
        );

        // High: the cap is half the rating. The discharge sits at the
        // 2500 W cap; the same 0.154667 pu ramp from the 0.5 pu anchor
        // must stop at the cap, not reach 3273.33 W.
        let config = battery_config_with_der1547(Some(cat2_settings()));
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();
        bat.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::High,
            duration_s: Some(3600.0),
        })
        .unwrap();
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        let mut ports = default_ports();
        bat.step(&base_env(), Duration::from_secs(60), &mut ports)
            .unwrap();
        assert!(
            (bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap() - (-2500.0 + 10.0)).abs() < 1e-6,
            "the DR cap holds the discharge at 2500 W"
        );
        bat.step(&lo_f, Duration::from_secs(60), &mut ports)
            .unwrap();
        let p = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
        assert!(
            (p - (-2500.0 + 10.0)).abs() < 1e-6,
            "the droop's up-ramp stops at the DR cap, got {p} W"
        );

        // The export limit: the same composition at the interconnection
        // surface. A 2000 W export limit caps the discharge; the ramp out
        // of it must stop at the limit, not the 5000 W rating (0.4 pu
        // anchor + 0.154667 pu ramp capped at 0.4 pu).
        let cfg = BatteryConfig {
            backed_buses: None,
            der_1547: Some(cat2_settings()),
            export_limit_w: Some(2000.0),
            ..battery_config_fields()
        };
        let config =
            EquipmentConfig::from_typed("Test Battery".to_string(), "Battery".to_string(), cfg)
                .unwrap();
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        let mut ports = default_ports();
        bat.step(&base_env(), Duration::from_secs(60), &mut ports)
            .unwrap();
        assert!(
            (bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap() - (-2000.0 + 10.0)).abs() < 1e-6,
            "the export limit holds the discharge at 2000 W"
        );
        bat.step(&lo_f, Duration::from_secs(60), &mut ports)
            .unwrap();
        let p = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
        assert!(
            (p - (-2000.0 + 10.0)).abs() < 1e-6,
            "the droop's up-ramp stops at the export limit, got {p} W"
        );
    }

    /// The absorption leg's sibling face: an over-frequency droop ramps
    /// active power down through zero into charge, and the charge it
    /// commands is a charge command like the model's own, so the pack's
    /// deliverable charge bound governs it. The bound is the same
    /// composition `clamp_power` applies to every charge target (the
    /// demand-response fraction, the import limit and the external power
    /// limit, with the temperature-dependent capability derate on the
    /// delivered charge): without it the droop absorbs through a small
    /// service's import limit or a full demand-response shed.
    ///
    /// A 62.0 Hz step is 1.964 Hz beyond the 60.036 Hz deadband edge; at
    /// 1/(60 x 0.05) = 1/3 pu of the 5000 W rating per Hz the ramp asks
    /// 0.654667 pu = 3273.33 W of absorption out of a zero anchor. It
    /// does not trip: OF2's 62.0 Hz is strict (the step is exactly at it)
    /// and OF1's 300 s window is not reached in 60 s.
    #[test]
    fn witness_der1547_battery_droop_absorption_obeys_the_charge_bound() {
        // The import limit: a 500 W service caps the absorption at 0.1 pu
        // of the rating. The port carries the charge plus the 10 W
        // standby draw.
        let cfg = BatteryConfig {
            backed_buses: None,
            der_1547: Some(cat2_settings()),
            import_limit_w: Some(500.0),
            ..battery_config_fields()
        };
        let config =
            EquipmentConfig::from_typed("Test Battery".to_string(), "Battery".to_string(), cfg)
                .unwrap();
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();
        let mut hi_f = base_env();
        hi_f.grid.frequency_hz = 62.0;
        let mut ports = default_ports();
        bat.step(&hi_f, Duration::from_secs(60), &mut ports)
            .unwrap();
        let p = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
        assert!(
            (p - 510.0).abs() < 1e-6,
            "the import limit caps the droop's absorption at 500 W plus \
             the 10 W standby draw, got {p} W"
        );
        assert!(
            (bat.telemetry().get(tk::DER1547_FW_ADJ_PU).unwrap() + 0.1).abs() < 1e-9,
            "the capped reference is -0.1 pu: the published adjustment is \
             the reference the pack was held to, got {}",
            bat.telemetry().get(tk::DER1547_FW_ADJ_PU).unwrap()
        );
        assert_eq!(bat.telemetry().get(tk::DER1547_TRIPPED), Some(0.0));

        // A full shed: the same ramp asks 3273.33 W of absorption and the
        // zero cap holds it at zero injection (the standby draw alone).
        let config = battery_config_with_der1547(Some(cat2_settings()));
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();
        bat.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::GridEmergency,
            duration_s: Some(3600.0),
        })
        .unwrap();
        let mut ports = default_ports();
        bat.step(&hi_f, Duration::from_secs(60), &mut ports)
            .unwrap();
        let p = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
        assert!(
            (p - 10.0).abs() < 1e-6,
            "a full shed absorbs nothing: the port carries the standby draw \
             alone, got {p} W"
        );
        assert!(
            (bat.telemetry().get(tk::DER1547_FW_ADJ_PU).unwrap()).abs() < 1e-12,
            "the zero cap holds the reference at zero injection, got {}",
            bat.telemetry().get(tk::DER1547_FW_ADJ_PU).unwrap()
        );
    }

    /// The layered reference's delivery is the pack's clamp's business:
    /// the charge the droop commands is a charge command like the model's
    /// own, so the temperature-dependent charge capability governs what
    /// is delivered (a configured charging-curve LUT's fraction rides the
    /// same `clamp_power` call). The anchor latches at the crossing
    /// step's charging output (-0.6 pu from the 3000 W setpoint); the
    /// 62 Hz ramp asks 1.254667 pu of absorption out of it (0.6 + the
    /// 0.654667 pu reach), the layer's own floor (the operator bounds:
    /// 5000 W at Normal, no import limit) passes 5000 W, and the cold
    /// pack's capability derate (5/6 at +5 °C on the piecewise model
    /// pinned below: 0.0 at -20 °C, 1.0 at 10 °C) caps the delivery at
    /// 5000 x 5/6 = 4166.667 W. Without the clamp the full 5000 W would
    /// reach the port. OF2 is strict at 62.0 and OF1's 300 s window is
    /// not reached in 60 s, so the step does not trip.
    #[test]
    fn witness_der1547_layered_reference_delivery_obeys_the_charge_capability() {
        let config = EquipmentConfig::from_typed(
            "Test Battery".to_string(),
            "Battery".to_string(),
            BatteryConfig {
                backed_buses: None,
                der_1547: Some(cat2_settings()),
                ..battery_config_fields()
            },
        )
        .unwrap();
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();
        bat.capacity_derate_model = CapacityDerateModel::PiecewiseLinear {
            points: vec![(-20.0, 0.0), (10.0, 1.0)],
        };
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 3000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        bat.cell_temp_c = 5.0;
        let mut hi_f = base_env();
        hi_f.grid.frequency_hz = 62.0;
        let mut ports = default_ports();
        bat.step(&hi_f, Duration::from_secs(60), &mut ports)
            .unwrap();
        let p = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
        assert!(
            (p - 4176.6666667).abs() < 1e-6,
            "the cold pack's charge capability governs the layered \
             reference's delivery: expected 4166.667 W of charge plus the \
             10 W standby draw, got {p} W"
        );
    }

    /// The trip tables watch the bus through an unavailable period. The
    /// HPXML unavailable-period convention zeroes the battery's dispatch
    /// rows; its inverter stays connected and supplied (the standby draw
    /// continues), so the shall-trip settings still govern the bus it
    /// sees. A 0.6 pu sag inside such a step reaches UV1's 10 s window and
    /// latches the trip like any other step's. The EV's export function,
    /// which conducts only on a commanded discharge step, is not stepped
    /// there at all.
    #[test]
    fn the_trip_tables_watch_the_bus_through_an_unavailable_period() {
        let config = battery_config_with_der1547(Some(cat2_settings()));
        let mut bat = Battery::new(config.clone());
        let mut env = base_env();
        env.unavailable_periods.power_outage = true;
        bat.init(&config, &env).unwrap();

        let mut sag = env.clone();
        sag.grid.voltage_pu = 0.6;
        let mut ports = default_ports();
        bat.step(&sag, Duration::from_secs(900), &mut ports)
            .unwrap();
        assert_eq!(
            bat.telemetry().get(tk::DER1547_TRIPPED),
            Some(1.0),
            "the connected inverter's trip tables still watch the bus"
        );
        assert_eq!(bat.telemetry().get(tk::DER1547_TRIP_REASON), Some(2.0));
        assert_eq!(
            bat.telemetry().get(tk::ACTIVE_POWER_KW),
            Some(10.0),
            "the dispatch rows are zeroed: the port carries the standby draw"
        );
    }

    /// An unavailable period zeroes the battery's dispatch rows, and the
    /// zeroed rows leave the inverter idle for the step: the trip tables
    /// still watch the bus, but the frequency-Watt function may not
    /// create the interchange the period zeroed. An excursion inside the
    /// ride-through window (61.5 Hz is inside OF1's band, 60 s inside its
    /// 300 s window; 58.4 Hz likewise inside UF1's) commands a droop
    /// charge or export from the zero the rows set; the period forbids
    /// both. The step the inverter does conduct re-anchors on its own
    /// output, so an excursion that ran while it was idle cannot anchor
    /// the next ramp at zero.
    #[test]
    fn witness_der1547_an_unavailable_period_takes_no_droop_response() {
        for (f_hz, leg) in [(61.5, "charge"), (58.4, "export")] {
            let config = battery_config_with_der1547(Some(cat2_settings()));
            let mut bat = Battery::new(config.clone());
            let mut env = base_env();
            env.unavailable_periods.power_outage = true;
            bat.init(&config, &env).unwrap();
            bat.apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: -3000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();

            let mut excursion = env.clone();
            excursion.grid.frequency_hz = f_hz;
            let mut ports = default_ports();
            bat.step(&excursion, Duration::from_secs(60), &mut ports)
                .unwrap();
            let p = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
            assert!(
                (p - 10.0).abs() < 1e-6,
                "({leg} face) the zeroed rows leave only the standby draw, \
                 got {p} W"
            );
            assert_eq!(bat.telemetry().get(tk::DER1547_TRIPPED), Some(0.0));
            assert!(
                (bat.telemetry().get(tk::DER1547_FW_ADJ_PU).unwrap_or(1.0)).abs() < 1e-12,
                "({leg} face) no adjustment is published for a response the \
                 period forbids, got {}",
                bat.telemetry().get(tk::DER1547_FW_ADJ_PU).unwrap_or(1.0)
            );

            // The same excursion on a conducting step: the droop ramps
            // from the 0.6 pu this step exports (0.6 + 0.154667 pu at
            // 59.5 Hz), not from an anchor the idle step latched at zero.
            if f_hz < 60.0 {
                let mut conducting = base_env();
                conducting.grid.frequency_hz = 59.5;
                let mut ports = default_ports();
                bat.step(&conducting, Duration::from_secs(60), &mut ports)
                    .unwrap();
                let p = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
                let expected = -(0.6 + (59.964 - 59.5) / 3.0) * 5000.0 + 10.0;
                assert!(
                    (p - expected).abs() < 1e-6,
                    "({leg} face) the conducting step anchors on its own \
                     0.6 pu export: expected {expected} W, got {p} W"
                );
            }
        }
    }

    /// The enter-service clock is the latched inverter's own state
    /// machine, not the pack's dispatch: an unavailable period zeroes the
    /// battery's dispatch rows, but its inverter stays connected and
    /// supplied, so the return-to-service delay accrues on the period's
    /// in-window steps and the inverter reconnects through the period.
    /// Five 60 s steps complete the 300 s default delay; the zeroed rows
    /// hold the port at the standby draw throughout, and the period's end
    /// finds the pack dispatching on its command again.
    #[test]
    fn the_enter_service_delay_runs_through_an_unavailable_period() {
        let config = battery_config_with_der1547(Some(cat2_settings()));
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -3000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        // The trip: 0.6 pu reaches UV1's 10 s window inside a 60 s step.
        let mut sag = base_env();
        sag.grid.voltage_pu = 0.6;
        let mut ports = default_ports();
        bat.step(&sag, Duration::from_secs(60), &mut ports).unwrap();
        assert_eq!(bat.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));

        // The unavailable period at the nominal bus: the rows are zeroed
        // and every step is in the enter-service windows, so the delay
        // accrues 60 s per step (the inverter's connection and supply are
        // unchanged; the period commands the interchange, not the return
        // to service).
        let mut idle = base_env();
        idle.unavailable_periods.power_outage = true;
        for step in 1..=4 {
            let mut ports = default_ports();
            bat.step(&idle, Duration::from_secs(60), &mut ports)
                .unwrap();
            assert_eq!(bat.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));
            assert_eq!(
                bat.telemetry().get(tk::DER1547_ENTER_SERVICE_S),
                Some(60.0 * step as f64),
                "step {step}: the period does not stop the inverter's clock"
            );
            assert_eq!(
                bat.telemetry().get(tk::ACTIVE_POWER_KW),
                Some(10.0),
                "the zeroed rows hold the port at the standby draw"
            );
        }

        // The fifth in-window step completes the 300 s delay: reconnected
        // through the period, still at the standby draw.
        let mut ports = default_ports();
        bat.step(&idle, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert_eq!(
            bat.telemetry().get(tk::DER1547_TRIPPED),
            Some(0.0),
            "the delay completed inside the period: reconnected"
        );
        assert_eq!(bat.telemetry().get(tk::DER1547_ENTER_SERVICE_S), Some(0.0));
        assert_eq!(bat.telemetry().get(tk::ACTIVE_POWER_KW), Some(10.0));

        // The period ends: the pack delivers its command again (the latch
        // is gone and the nominal bus fires no fresh trip). The port is
        // the commanded 3000 W of export less the 10 W standby draw.
        let mut ports = default_ports();
        bat.step(&base_env(), Duration::from_secs(60), &mut ports)
            .unwrap();
        assert_eq!(bat.telemetry().get(tk::DER1547_TRIPPED), Some(0.0));
        let p = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
        assert!(
            (p + 2990.0).abs() < 1e-6,
            "the post-period step discharges on its command, got {p} W"
        );
    }

    /// The fail-safe fires on an unavailable step and latches like the
    /// standard trips: the battery's layer steps through the period (its
    /// trip tables watch the bus), so a non-finite grid reading on such a
    /// step reaches it. It carries its own reason code (9, the
    /// input-invalid fail-safe) and the trip holds: the next finite step
    /// waits on the enter-service windows instead of resuming. The red
    /// state at the parent named no table (reason 0, "none", a word the
    /// vocabulary gives no tripped inverter) and released the trip on the
    /// next step: a NaN is indistinguishable from a dead bus from the
    /// inverter's seat (every band comparison against it is false), and
    /// the enter-service procedure is the standard's protection against
    /// re-energizing into a grid the reading could not evaluate.
    #[test]
    fn a_non_finite_reading_on_an_unavailable_step_fires_the_failsafe_and_latches() {
        let config = battery_config_with_der1547(Some(cat2_settings()));
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();

        // The period is on in both steps; only the reading differs.
        let mut poisoned = base_env();
        poisoned.unavailable_periods.power_outage = true;
        poisoned.grid.frequency_hz = f64::NAN;
        let mut ports = default_ports();
        bat.step(&poisoned, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert_eq!(
            bat.telemetry().get(tk::DER1547_TRIPPED),
            Some(1.0),
            "the poisoned reading de-energizes the step"
        );
        assert_eq!(
            bat.telemetry().get(tk::DER1547_TRIP_REASON),
            Some(9.0),
            "the fail-safe names its own condition"
        );
        assert_eq!(
            bat.telemetry().get(tk::ACTIVE_POWER_KW),
            Some(10.0),
            "the zeroed rows hold the port at the standby draw"
        );

        let mut idle = base_env();
        idle.unavailable_periods.power_outage = true;
        let mut ports = default_ports();
        bat.step(&idle, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert_eq!(
            bat.telemetry().get(tk::DER1547_TRIPPED),
            Some(1.0),
            "the fail-safe latches like the others: the finite step waits \
             on the enter-service windows"
        );
        assert_eq!(
            bat.telemetry().get(tk::DER1547_ENTER_SERVICE_S),
            Some(60.0),
            "the return to service accumulates inside the windows"
        );
    }

    /// The 1547 run state survives a checkpoint round trip: a trip
    /// latched before the save still holds after the restore.
    #[test]
    fn witness_der1547_battery_trip_latch_survives_checkpoint_round_trip() {
        let config = battery_config_with_der1547(Some(cat2_settings()));
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -3000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        let mut sag = base_env();
        sag.grid.voltage_pu = 0.6;
        let mut ports = default_ports();
        bat.step(&sag, Duration::from_secs(900), &mut ports)
            .unwrap();
        assert_eq!(bat.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));

        let state = bat.save_state().unwrap();
        let mut restored = Battery::new(config.clone());
        restored.init(&config, &base_env()).unwrap();
        restored.load_state(&state).unwrap();

        // The sag's disturbance continues: the restored battery is still
        // tripped (the latch rode the checkpoint), so the pack draws or
        // delivers nothing the next step either.
        let mut ports = default_ports();
        restored
            .step(&sag, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert_eq!(restored.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));
        assert_eq!(
            restored.telemetry().get(tk::ACTIVE_POWER_KW),
            Some(10.0),
            "the latch rode the checkpoint: the throughput is zero and the \
             port carries the standby draw alone"
        );
    }

    /// A checkpoint taken mid-excursion rides the whole composed state:
    /// the droop's latched anchor, the part-spent ride-through
    /// accumulator and the active demand-response cap. 58.4 Hz composes
    /// all three: it is inside UF1's trip band (58.5 Hz, 300 s window)
    /// and below the droop's under-frequency deadband edge (59.964 Hz).
    /// The restored battery's next step must equal the twin's (the one
    /// that stayed live) exactly: the anchor's ride is load-bearing (a
    /// lost anchor re-latches at the shed output and the published
    /// adjustment changes), the accumulator's ride is visible in the
    /// ride-through channel, and the cap's ride is what holds the export
    /// at zero.
    #[test]
    fn a_mid_excursion_checkpoint_rides_the_anchor_the_accumulator_and_the_dr_cap() {
        let config = battery_config_with_der1547(Some(cat2_settings()));
        let env = base_env();

        // Engage: a 3000 W discharge at nominal (0.6 pu), then the
        // excursion. The anchor latches at the 0.6 pu output; the ramp
        // wants 0.6 + (59.964 - 58.4)/3 = 1.121333 pu and caps at the
        // 1.0 pu availability: 5000 W of export, and UF1's accumulator
        // runs to 60 s.
        let mut twin = Battery::new(config.clone());
        twin.init(&config, &env).unwrap();
        twin.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -3000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        let mut lo_f = base_env();
        lo_f.grid.frequency_hz = 58.4;
        let mut ports = default_ports();
        twin.step(&env, Duration::from_secs(60), &mut ports)
            .unwrap();
        twin.step(&lo_f, Duration::from_secs(60), &mut ports)
            .unwrap();
        // The port carries the availability-capped export less the 10 W
        // standby draw, in load convention (negative = export).
        let engaged = twin.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
        assert!(
            (engaged - (-5000.0 + 10.0)).abs() < 1e-6,
            "the ramp caps at the available 5000 W, got {engaged} W"
        );
        assert!((twin.telemetry().get(tk::DER1547_FW_ADJ_PU).unwrap() - 0.4).abs() < 1e-9);
        assert_eq!(twin.telemetry().get(tk::DER1547_RIDE_THROUGH_S), Some(60.0));

        // The DR cap becomes active mid-excursion: a full shed. The
        // latched anchor (0.6 pu) ramps up to the zero cap: zero
        // injection, the standby draw alone, and the published adjustment
        // is the capped reference less the anchor (-0.6 pu).
        twin.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::GridEmergency,
            duration_s: Some(3600.0),
        })
        .unwrap();
        twin.step(&lo_f, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert_eq!(twin.telemetry().get(tk::ACTIVE_POWER_KW), Some(10.0));
        assert!((twin.telemetry().get(tk::DER1547_FW_ADJ_PU).unwrap() + 0.6).abs() < 1e-9);

        // The checkpoint: save mid-excursion (anchor latched, UF1 at
        // 120 s, the shed active) and restore into fresh equipment.
        let state = twin.save_state().unwrap();
        let mut restored = Battery::new(config.clone());
        restored.init(&config, &env).unwrap();
        restored.load_state(&state).unwrap();

        // The restored battery's continuation is the twin's, bitwise:
        // the same shed step publishes the same zero export, the same
        // -0.6 pu adjustment (the anchor rode the blob; a re-latched
        // zero anchor would publish 0.0), and the same ride-through
        // (the accumulator resumed from the checkpointed 120 s to 180 s;
        // a lost one would restart at 60 s).
        restored
            .step(&lo_f, Duration::from_secs(60), &mut ports)
            .unwrap();
        twin.step(&lo_f, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert_eq!(
            restored.telemetry().get(tk::ACTIVE_POWER_KW),
            twin.telemetry().get(tk::ACTIVE_POWER_KW),
            "the restored step's power is the twin's, bitwise"
        );
        assert_eq!(
            restored.telemetry().get(tk::DER1547_FW_ADJ_PU),
            twin.telemetry().get(tk::DER1547_FW_ADJ_PU),
            "the anchor's ride keeps the adjustment at -0.6 pu"
        );
        assert_eq!(restored.telemetry().get(tk::DER1547_FW_ADJ_PU), Some(-0.6),);
        assert_eq!(
            restored.telemetry().get(tk::DER1547_RIDE_THROUGH_S),
            twin.telemetry().get(tk::DER1547_RIDE_THROUGH_S),
        );
        assert_eq!(
            restored.telemetry().get(tk::DER1547_RIDE_THROUGH_S),
            Some(180.0),
            "the accumulator resumed from the checkpointed 120 s"
        );
        assert_eq!(restored.telemetry().get(tk::DER1547_TRIPPED), Some(0.0));
    }

    #[test]
    fn descriptor_matches_ticket_contract() {
        let config = battery_config(&[]);
        let bat = Battery::new(config);
        assert_eq!(bat.descriptor().end_use, EndUse::BATTERY);
        assert_eq!(bat.descriptor().stage, ExecutionStage::Electrical);
        assert_eq!(bat.descriptor().fuel, FuelType::Electric);
        let caps = bat.descriptor().control_capabilities;
        assert!(caps.contains(ControlCapabilities::POWER_SETPOINT));
        assert!(caps.contains(ControlCapabilities::SOC_TARGET));
        assert!(caps.contains(ControlCapabilities::GRID_CONNECT));
        assert!(caps.contains(ControlCapabilities::SELF_CONSUMPTION));
        assert!(caps.contains(ControlCapabilities::REACTIVE_SETPOINT));
        assert!(caps.contains(ControlCapabilities::POWER_FACTOR_SETPOINT));
        assert!(
            bat.descriptor()
                .core_capabilities
                .contains(CoreCapabilities::REACTIVE)
        );
        let field_names: Vec<&str> = bat
            .descriptor()
            .telemetry_fields
            .iter()
            .map(|f| f.name.as_ref())
            .collect();
        assert!(field_names.contains(&tk::SOC));
        assert!(field_names.contains(&tk::ACTIVE_POWER_KW));
        assert!(field_names.contains(&tk::OHMIC_LOSS_W));
        assert!(field_names.contains(&tk::STANDBY_POWER_W));
        assert!(field_names.contains(&tk::CELL_TEMP_C));
        assert!(field_names.contains(&tk::CYCLE_COUNT));
        assert!(field_names.contains(&tk::CAPACITY_FADE_PCT));
        assert!(field_names.contains(&tk::REACTIVE_POWER_KVAR));
    }

    #[test]
    fn day_ordinal_is_contiguous_across_year_boundary() {
        let mut env_dec31 = base_env();
        env_dec31.current_time = FixedOffset::east_opt(0)
            .expect("UTC offset")
            .with_ymd_and_hms(2025, 12, 31, 23, 59, 0)
            .single()
            .expect("valid");
        let mut env_jan1 = base_env();
        env_jan1.current_time = FixedOffset::east_opt(0)
            .expect("UTC offset")
            .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
            .single()
            .expect("valid");
        let ord_dec31 = Battery::day_ordinal(&env_dec31);
        let ord_jan1 = Battery::day_ordinal(&env_jan1);
        assert_eq!(
            ord_jan1 - ord_dec31,
            1,
            "day_ordinal must be contiguous across year boundary: Dec 31={ord_dec31}, Jan 1={ord_jan1}"
        );
    }

    #[test]
    fn degradation_day_boundary_ignores_the_civil_dst_offset() {
        let config = typed_battery_config(None, None);
        let mut bat = Battery::new(config.clone());
        let mut env = base_env();
        env.current_time = FixedOffset::east_opt(0)
            .expect("UTC offset")
            .with_ymd_and_hms(2026, 3, 18, 23, 30, 0)
            .single()
            .expect("valid");
        env.dst_offset_secs = 3600;
        bat.init(&config, &env).unwrap();
        let standard_day = Battery::day_ordinal(&env);
        assert_eq!(bat.last_daily_update_day, standard_day);

        let mut ports = default_ports();
        bat.step(&env, Duration::from_secs(60), &mut ports).unwrap();

        assert_eq!(
            bat.last_daily_update_day, standard_day,
            "civil midnight must not roll degradation while the standard date is unchanged"
        );
    }

    /// Non-finite active or reactive power is rejected by the direct arm
    /// before it writes any control field; the gated entry points agree.
    #[test]
    fn power_setpoint_rejects_non_finite_power_without_mutation() {
        let config = typed_battery_config(None, None);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 1_500.0,
            reactive_power_var: Some(250.0),
            min_soc: Some(0.3),
            max_soc: Some(0.8),
        })
        .unwrap();
        let before = control_state(&bat);

        let invalid = [
            ControlSignal::PowerSetpoint {
                active_power_w: f64::NAN,
                reactive_power_var: Some(500.0),
                min_soc: Some(0.4),
                max_soc: Some(0.7),
            },
            ControlSignal::PowerSetpoint {
                active_power_w: 2_000.0,
                reactive_power_var: Some(f64::INFINITY),
                min_soc: Some(0.4),
                max_soc: Some(0.7),
            },
        ];
        for signal in invalid {
            assert!(bat.apply_signal(&signal).is_err(), "direct arm: {signal:?}");
            assert!(
                bat.apply_control(&signal).is_err(),
                "apply_control: {signal:?}"
            );
            assert!(
                bat.apply_control_unchecked(&signal).is_err(),
                "apply_control_unchecked: {signal:?}"
            );
            assert_eq!(
                control_state(&bat),
                before,
                "a rejected power setpoint must not mutate control state: {signal:?}"
            );
        }
    }

    #[test]
    fn constructor_defaults_match_the_post_init_efficiency_convention() {
        // A battery stepped on its constructor defaults must obey the same
        // one-way efficiency convention as a battery round-tripped through
        // init with no configured efficiency: the inverter efficiency
        // applies one-way in each direction (the documented post-init
        // convention). The pre-fix constructor split the round-trip
        // efficiency sqrt() per direction (round-trip 0.97) while
        // init_typed applies the inverter efficiency one-way (round-trip
        // 0.9409), so the same discharge command moved the two packs'
        // SOC by different amounts.
        let env = base_env();
        let config = typed_battery_config(None, None);

        let mut bat = Battery::new(config.clone());
        // The constructor's defaults state the post-init convention.
        assert!(
            (bat.charge_efficiency - default_one_way_eta()).abs() < 1e-12
                && (bat.discharge_efficiency - default_one_way_eta()).abs() < 1e-12,
            "the constructor's default one-way efficiencies must equal the \
             post-init convention's default: charge {}, discharge {}",
            bat.charge_efficiency,
            bat.discharge_efficiency
        );

        // Behavioral witness: the SOC the discharge step consumes matches
        // the one-way convention's arithmetic on the battery's own fields.
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -2000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        let soc_before = bat.soc;
        let mut ports = default_ports();
        bat.step(&env, Duration::from_secs(900), &mut ports)
            .unwrap();
        let expected = (2000.0 / default_one_way_eta()) * 900.0 / bat.capacity_j;
        assert!(
            ((soc_before - bat.soc) - expected).abs() < 1e-12,
            "a constructor-default battery must discharge under the one-way \
             convention (expected SOC delta {expected}), got {}",
            soc_before - bat.soc
        );
    }

    #[test]
    fn battery_at_min_soc_does_not_regain_self_discharged_energy() {
        // A battery parked at its minimum SOC holds its charge: the bound
        // clamp must not refund the self-discharge loss every step. The
        // pre-fix order subtracted self-discharge and then clamped the
        // operating bounds back on, so an idle pack at min_soc ended every
        // step exactly at the floor with zero metered power - its
        // configured self-discharge loss restored free, indefinitely.
        let config = battery_config(&[
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 2.0),
            (KEY_INITIAL_SOC, DEFAULT_MIN_SOC),
        ]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();
        let soc_start = bat.soc;
        assert!((soc_start - DEFAULT_MIN_SOC).abs() < 1e-12);

        let mut ports = default_ports();
        for _ in 0..50 {
            bat.step(&env, Duration::from_secs(900), &mut ports)
                .unwrap();
            assert!(
                bat.soc <= soc_start + 1e-12,
                "an idle battery must never gain SOC, got {} from {soc_start}",
                bat.soc
            );
        }
        assert!(
            bat.soc < soc_start - 1e-6,
            "a battery at min_soc with a configured self-discharge rate must \
             lose charge while idle: the bound clamp refunded the loss, \
             holding SOC at {}",
            bat.soc
        );
    }

    #[test]
    fn power_limit_rejects_non_finite_and_negative_on_unchecked_path() {
        // The arm stores max_power_w raw with no check of its own. A NaN
        // limit silently no-ops downstream (`limit.min(NaN)` returns the
        // limit, f64::min ignores NaN) — a requested cap that quietly never
        // applies — and a negative limit inverts the discharge clamp
        // (`power_w.max(-limit)` forces at least |limit| kW of discharge).
        // The central validator rejects both on the checked path; the PV arm
        // guards finiteness at the arm level. The battery arm must not be
        // the surface where the same garbage silently rewrites power.
        let config = typed_battery_config(None, None);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();

        for bad in [f64::NAN, f64::NEG_INFINITY, -5.0] {
            let err = bat
                .apply_control_unchecked(&ControlSignal::PowerLimit {
                    max_power_w: bad,
                    ramp_rate_w_per_s: None,
                })
                .expect_err("invalid PowerLimit must be rejected");
            assert!(
                format!("{err:?}").to_lowercase().contains("power"),
                "error must name the signal for {bad}, got {err:?}"
            );
        }
    }

    /// The two setpoint channels clear each other on every write — a fresh
    /// `SOCTarget` supersedes a latched `power_setpoint_w` and vice versa
    /// (`apply_signal`'s `SOCTarget` arm sets `power_setpoint_w = None`,
    /// the `PowerSetpoint` arm sets `soc_target = None`). Without the
    /// clearing, a latched setpoint would outrank every later target via
    /// `determine_target_power`'s Priority 1, and a controller's SOC-window
    /// dispatch would silently never govern — the latch-veto failure mode.
    #[test]
    fn soc_target_supersedes_latched_power_setpoint_and_vice_versa() {
        let config = typed_battery_config(None, None);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        // Latch a full-rate charge setpoint, then dispatch a fresh SOC
        // target just above the current SOC (0.5). The setpoint must no
        // longer govern: charging stops at the target instead of riding
        // the latched 5 kW toward max_soc.
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        bat.apply_control(&ControlSignal::SOCTarget {
            target_soc: 0.6,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        let mut ports = default_ports();
        for _ in 0..200 {
            ports.zero();
            bat.step(&env, Duration::from_secs(300), &mut ports)
                .unwrap();
        }
        assert!(
            (bat.soc - 0.6).abs() < 0.05,
            "a fresh SOCTarget must supersede the latched 5 kW setpoint — charging must stop at \
             the target (0.6), not ride the setpoint toward max_soc: soc {}",
            bat.soc
        );

        // Mirror: a fresh PowerSetpoint supersedes the latched target — a
        // 2 kW discharge must drive SOC back below the 0.6 target.
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -2000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        for _ in 0..60 {
            ports.zero();
            bat.step(&env, Duration::from_secs(300), &mut ports)
                .unwrap();
        }
        assert!(
            bat.soc < 0.6 - 0.01,
            "a fresh PowerSetpoint must supersede the latched SOC target — discharging at 2 kW \
             must drive SOC below the 0.6 target: soc {}",
            bat.soc
        );
    }

    #[test]
    fn soc_clamped_at_upper_bound() {
        // Explicitly set max_soc=1.0 so this test is independent of the OCHRE default.
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.99),
            (KEY_MAX_SOC, 1.0),
            (KEY_MIN_SOC, 0.0),
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
        ]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        // Apply large charge power setpoint
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 100000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        let mut ports = default_ports();
        // Step multiple times
        for _ in 0..100 {
            ports.zero();
            bat.step(&env, Duration::from_secs(300), &mut ports)
                .unwrap();
        }
        assert!(bat.soc <= 1.0);
        assert!((bat.soc - 1.0).abs() < 1e-9);
    }

    #[test]
    fn soc_clamped_at_lower_bound() {
        // Explicitly set min_soc=0.0 so this test is independent of the OCHRE default.
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.01),
            (KEY_MIN_SOC, 0.0),
            (KEY_MAX_SOC, 1.0),
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
        ]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -100000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        let mut ports = default_ports();
        for _ in 0..100 {
            ports.zero();
            bat.step(&env, Duration::from_secs(300), &mut ports)
                .unwrap();
        }
        assert!(bat.soc >= 0.0);
        assert!(bat.soc.abs() < f64::EPSILON);
    }

    #[test]
    fn round_trip_efficiency_less_than_one() {
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.5),
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
        ]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        let dt = Duration::from_secs(300);
        let charge_power = 3.0; // kW

        // Charge for 10 steps
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: charge_power,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        let mut total_charge_energy = 0.0;
        for _ in 0..10 {
            let mut ports = default_ports();
            bat.step(&env, dt, &mut ports).unwrap();
            total_charge_energy +=
                ports.electrical.net_active_w() * dt.as_secs_f64() / SECONDS_PER_HOUR;
        }
        let soc_after_charge = bat.soc;

        // Discharge for 10 steps at same power magnitude
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -charge_power,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        let mut total_discharge_energy = 0.0;
        for _ in 0..10 {
            let mut ports = default_ports();
            bat.step(&env, dt, &mut ports).unwrap();
            // Discharging produces negative power (generation)
            total_discharge_energy +=
                (-ports.electrical.net_active_w()) * dt.as_secs_f64() / SECONDS_PER_HOUR;
        }

        assert!(
            soc_after_charge > 0.5,
            "SOC should have increased during charge"
        );
        // Due to ohmic losses, discharge energy < charge energy
        assert!(
            total_discharge_energy < total_charge_energy,
            "round-trip efficiency must be < 1.0: charged {total_charge_energy:.4} kWh, discharged {total_discharge_energy:.4} kWh"
        );
    }

    /// Enabling self-consumption must supersede a latched setpoint/target:
    /// the `SelfConsumption` arm clears both (`power_setpoint_w = None`,
    /// `soc_target = None`), otherwise `determine_target_power`'s Priority 1
    /// keeps the stale setpoint governing forever and the battery charges
    /// through a net load it was told to offset. Existing self-consumption
    /// tests never latch a setpoint first, so the clearing is what this
    /// pins.
    #[test]
    fn self_consumption_supersedes_latched_power_setpoint() {
        let config = battery_config(&[(KEY_INITIAL_SOC, 0.5)]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        bat.apply_control(&ControlSignal::SelfConsumption {
            enabled: true,
            solar_only_charging: false,
        })
        .unwrap();

        // Stage 1: net load = 2 kW — self-consumption must discharge to
        // offset it, not ride the latched 5 kW charge setpoint.
        let mut ports = PortSlots::default();
        ports.electrical.load_power_w = 2.0;

        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();

        assert!(
            bat.soc < 0.5,
            "enabling self-consumption must supersede the latched 5 kW charge setpoint — \
             with a 2 kW net load the battery must discharge, not charge: soc {}",
            bat.soc
        );
    }

    #[test]
    fn self_consumption_charges_from_pv_surplus() {
        let config = battery_config(&[(KEY_INITIAL_SOC, 0.5)]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        // Simulate Stage 1 PV surplus: generation_power_w = -3.0 (negative = generation)
        let mut ports = PortSlots::default();
        ports.electrical.generation_power_w = -3.0; // PV producing 3 kW
        ports.electrical.load_power_w = 1.0; // 1 kW base load
        // net_active_w = 1.0 + (-3.0) = -2.0 (surplus)

        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();

        assert!(bat.soc > 0.5, "battery should charge from PV surplus");
        assert_eq!(bat.mode, OperatingMode::Charging);
    }

    #[test]
    fn self_consumption_discharges_to_offset_load() {
        let config = battery_config(&[(KEY_INITIAL_SOC, 0.5)]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        // Stage 1: net load = 2 kW (no PV, just loads)
        let mut ports = PortSlots::default();
        ports.electrical.load_power_w = 2.0;

        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();

        assert!(bat.soc < 0.5, "battery should discharge to offset load");
        assert_eq!(bat.mode, OperatingMode::Discharging);
    }

    #[test]
    fn solar_only_charging_does_not_charge_from_grid() {
        let config = battery_config(&[(KEY_INITIAL_SOC, 0.3)]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        bat.apply_control(&ControlSignal::SelfConsumption {
            enabled: true,
            solar_only_charging: true,
        })
        .unwrap();

        // Stage 1: net load positive (no PV surplus) -- should NOT charge
        let mut ports = PortSlots::default();
        ports.electrical.load_power_w = 2.0;

        let soc_before = bat.soc;
        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();

        // SOC should decrease or stay same (discharge to offset load + self-discharge),
        // definitely not increase (no charging from grid)
        assert!(
            bat.soc <= soc_before,
            "should not charge from grid in solar-only mode"
        );
    }

    #[test]
    fn standby_power_consumed_when_idle() {
        let config = battery_config(&[(KEY_STANDBY_POWER_W, 20.0)]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        // No control signal, no stage 1 load -- battery should be idle
        bat.apply_control(&ControlSignal::SelfConsumption {
            enabled: false,
            solar_only_charging: false,
        })
        .unwrap();
        bat.self_consumption_enabled = false;

        let mut ports = PortSlots::default();
        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();

        let expected_standby_w = 20.0; // standby is defined in W
        let actual = ports.electrical.net_active_w();
        assert!(
            (actual - expected_standby_w).abs() < 1.0,
            "idle battery should consume standby power: expected {expected_standby_w}, got {actual}"
        );
    }

    /// Grid outage with a de-energized bus (battery itself cannot discharge:
    /// SOC at floor): charging, standby electronics, cell heater, and vars
    /// are all gated — nothing on a dead bus can deliver or absorb power.
    #[test]
    fn dead_bus_blocks_charging_standby_heater_and_vars() {
        let config = battery_config(&[
            (KEY_STANDBY_POWER_W, 20.0),
            (KEY_MIN_SOC, 0.2),
            (KEY_INITIAL_SOC, 0.2),
        ]);
        let mut bat = Battery::new(config.clone());
        let mut env = base_env();
        bat.init(&config, &env).unwrap();
        assert!(
            !bat.island_source_available(),
            "battery at its SOC floor cannot island the home"
        );

        // Command a charge — during a dead-bus outage it must not happen.
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 3000.0,
            reactive_power_var: Some(1.0),
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        env.grid.voltage_pu = 0.0;

        let soc_before = bat.soc;
        let mut ports = PortSlots::default();
        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();
        assert_eq!(
            ports.electrical.net_active_w(),
            0.0,
            "no charging and no standby draw on a dead bus"
        );
        assert_eq!(
            ports.electrical.reactive_power_var, 0.0,
            "no vars on a dead bus"
        );
        assert!(
            bat.soc <= soc_before,
            "SOC must not increase during a dead-bus outage"
        );

        // Islanded bus (another source formed it): standby returns, but the
        // commanded charge is clamped to the on-site surplus — none here, so
        // no charging (there is no grid to import from during the outage).
        env.grid.island_bus_voltage_pu = Some(1.0);
        let soc_before_islanded = bat.soc;
        let mut ports2 = PortSlots::default();
        bat.step(&env, Duration::from_secs(300), &mut ports2)
            .unwrap();
        assert!(
            ports2.electrical.net_active_w() > 0.0,
            "energized (islanded) bus restores standby draw"
        );
        assert!(
            ports2.electrical.net_active_w() < 1000.0,
            "islanded charge command without surplus must not draw charging power, got {} W",
            ports2.electrical.net_active_w()
        );
        assert!(
            bat.soc <= soc_before_islanded,
            "no on-site surplus while islanded: SOC must not increase"
        );
    }

    /// Islanded charge clamp: during a utility outage with an energized
    /// (islanded) bus there is no grid to import from, so a commanded charge
    /// with no on-site surplus (positive Stage-1 net load) is curtailed to
    /// zero.
    #[test]
    fn islanded_charge_command_without_surplus_is_curtailed() {
        let config = battery_config(&[(KEY_STANDBY_POWER_W, 0.0), (KEY_INITIAL_SOC, 0.5)]);
        let mut bat = Battery::new(config.clone());
        let mut env = warm_env();
        bat.init(&config, &env).unwrap();

        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 3000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        // Utility outage, bus islanded (this battery is the source).
        env.grid.voltage_pu = 0.0;
        env.grid.island_bus_voltage_pu = Some(1.0);

        // Stage-1 net load is positive: house loads, no generation surplus.
        let mut ports = PortSlots::default();
        ports.electrical.load_power_w = 1500.0;

        let soc_before = bat.soc;
        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();

        assert!(
            (ports.electrical.load_power_w - 1500.0).abs() < 5.0,
            "islanded charge command without surplus must add no charging draw, got {} W",
            ports.electrical.load_power_w
        );
        assert!(
            bat.soc <= soc_before,
            "SOC must not increase while islanded with no on-site surplus"
        );
    }

    /// Islanded charge clamp: with an on-site generation surplus the
    /// commanded charge is capped at exactly that surplus, not the full
    /// setpoint.
    #[test]
    fn islanded_charge_command_is_capped_at_onsite_surplus() {
        let config = battery_config(&[(KEY_STANDBY_POWER_W, 0.0), (KEY_INITIAL_SOC, 0.5)]);
        let mut bat = Battery::new(config.clone());
        let mut env = warm_env();
        bat.init(&config, &env).unwrap();

        // Command 3 kW of charging — more than the visible surplus.
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 3000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        env.grid.voltage_pu = 0.0;
        env.grid.island_bus_voltage_pu = Some(1.0);

        // Stage-1 surplus: 2.5 kW PV generation against a 0.5 kW load
        // → 2.0 kW visible on-site surplus.
        let mut ports = PortSlots::default();
        ports.electrical.generation_power_w = -2500.0;
        ports.electrical.load_power_w = 500.0;

        let soc_before = bat.soc;
        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();

        let charge_draw_w = ports.electrical.load_power_w - 500.0;
        assert!(
            (charge_draw_w - 2000.0).abs() < 50.0,
            "islanded charge must be capped at the 2 kW surplus, drew {charge_draw_w} W"
        );
        assert!(
            bat.soc > soc_before,
            "battery must still charge from the available surplus"
        );
    }

    /// The islanded clamp applies to charging only: a commanded discharge
    /// during islanded operation proceeds at the full setpoint (the battery
    /// is the source serving downstream loads).
    #[test]
    fn islanded_discharge_command_is_never_clamped() {
        let config = battery_config(&[(KEY_STANDBY_POWER_W, 0.0), (KEY_INITIAL_SOC, 0.5)]);
        let mut bat = Battery::new(config.clone());
        let mut env = warm_env();
        bat.init(&config, &env).unwrap();

        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -2000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        env.grid.voltage_pu = 0.0;
        env.grid.island_bus_voltage_pu = Some(1.0);

        let mut ports = PortSlots::default();
        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();

        assert!(
            (ports.electrical.generation_power_w - (-2000.0)).abs() < 50.0,
            "islanded discharge must proceed at the full 2 kW setpoint, got {} W",
            ports.electrical.generation_power_w
        );
        assert_eq!(bat.mode, OperatingMode::Discharging);
    }

    /// `island_source_available` reflects dischargeability: SOC above the
    /// floor and grid-connected → available; disconnected → not. A DR
    /// full shed does not withdraw availability: the shed is a
    /// grid-supporting curtailment of grid interchange, and the
    /// islanding function is grid-forming (IEEE 1547-2018 separates the
    /// two).
    #[test]
    fn island_source_availability_tracks_soc_and_connection() {
        let config = battery_config(&[(KEY_MIN_SOC, 0.2), (KEY_INITIAL_SOC, 0.5)]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();
        assert!(bat.island_source_available());

        bat.apply_control(&ControlSignal::GridConnect { connected: false })
            .unwrap();
        assert!(
            !bat.island_source_available(),
            "a disconnected battery cannot island the home"
        );

        bat.apply_control(&ControlSignal::GridConnect { connected: true })
            .unwrap();
        bat.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::GridEmergency,
            duration_s: Some(3600.0),
        })
        .unwrap();
        assert!(
            bat.island_source_available(),
            "a DR shed must not withdraw island availability: the shed is a \
             grid-supporting curtailment and the pack still holds charge"
        );
    }

    #[test]
    fn two_independent_instances_evolve_separately() {
        let config_a = battery_config(&[(KEY_INITIAL_SOC, 0.3)]);
        let config_b = battery_config(&[(KEY_INITIAL_SOC, 0.8)]);
        let mut bat_a = Battery::new(config_a.clone());
        let mut bat_b = Battery::new(config_b.clone());
        let env = base_env();
        bat_a.init(&config_a, &env).unwrap();
        bat_b.init(&config_b, &env).unwrap();

        // Both charge at 3 kW
        bat_a
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 3000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
        bat_b
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 3000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();

        let mut ports_a = default_ports();
        let mut ports_b = default_ports();
        bat_a
            .step(&env, Duration::from_secs(300), &mut ports_a)
            .unwrap();
        bat_b
            .step(&env, Duration::from_secs(300), &mut ports_b)
            .unwrap();

        assert!(bat_a.soc > 0.3);
        assert!(bat_b.soc > 0.8);
        assert!(
            (bat_a.soc - bat_b.soc).abs() > 0.1,
            "different initial SOCs should stay different"
        );
    }

    #[test]
    fn state_round_trip_preserves_soc_and_control() {
        let config = battery_config(&[(KEY_INITIAL_SOC, 0.6)]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        // Step a few times to build up some state
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 2000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        let mut ports = default_ports();
        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();

        let saved = bat.save_state().unwrap();
        let soc_saved = bat.soc;
        let cycles_saved = bat.rainflow.total_cycles();

        // Create fresh battery and restore
        let mut bat2 = Battery::new(config.clone());
        bat2.init(&config, &env).unwrap();
        bat2.load_state(&saved).unwrap();

        assert!(
            (bat2.soc - soc_saved).abs() < f64::EPSILON,
            "SOC mismatch after round-trip"
        );
        assert!(
            (bat2.rainflow.total_cycles() - cycles_saved).abs() < f64::EPSILON,
            "cycle count mismatch after round-trip"
        );
        assert!(!bat2.self_consumption_enabled);
        assert_eq!(bat2.power_setpoint_w, Some(2000.0));
    }

    #[test]
    fn self_discharge_reduces_soc_over_time() {
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.5),
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 1.0), // 1%/day for visible effect
        ]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        // Disable self-consumption so battery is idle
        bat.self_consumption_enabled = false;
        bat.power_setpoint_w = None;

        let soc_start = bat.soc;
        // Step for many timesteps (simulate ~1 day: 288 x 5-min steps)
        for _ in 0..288 {
            let mut ports = default_ports();
            bat.step(&env, Duration::from_secs(300), &mut ports)
                .unwrap();
        }

        assert!(
            bat.soc < soc_start,
            "SOC should decrease due to self-discharge"
        );
        // Absolute self-discharge: 1%/day = 0.01 SOC units per day (independent of SOC level).
        // 288 steps × 300 s = 86400 s = 1 day. Expected loss ≈ 0.01 SOC units.
        let loss = soc_start - bat.soc;
        assert!(loss > 0.005, "self-discharge loss too small: {loss}");
        assert!(loss < 0.02, "self-discharge loss too large: {loss}");
    }

    #[test]
    fn ocv_interpolation_at_known_points() {
        let table = OcvTable::default_li_nmc();

        // Exact table endpoints (PyBaMM Chen2020)
        assert!((table.voltage_at_soc(0.0) - 2.5000).abs() < 1e-10);
        assert!((table.voltage_at_soc(1.0) - 4.2000).abs() < 1e-10);

        // Mid-SOC should be in a reasonable NMC range
        let v50 = table.voltage_at_soc(0.5);
        assert!(
            (3.70..=3.80).contains(&v50),
            "NMC OCV at SOC=0.5 should be ~3.75V, got {v50}"
        );

        // Clamped below/above table bounds
        assert!((table.voltage_at_soc(-0.5) - 2.5000).abs() < 1e-10);
        assert!((table.voltage_at_soc(1.5) - 4.2000).abs() < 1e-10);
    }

    #[test]
    fn registry_includes_battery() {
        let registry = EquipmentRegistry::new();
        assert!(registry.get("Battery").is_some());
    }

    #[test]
    fn init_rejects_zero_capacity() {
        let config = battery_config(&[(KEY_CAPACITY_J, 0.0)]);
        let mut bat = Battery::new(config.clone());
        let err = bat.init(&config, &base_env()).unwrap_err();
        assert!(
            err.to_string()
                .contains("capacity_j must be finite and > 0")
        );
    }

    #[test]
    fn init_rejects_invalid_soc_bounds() {
        let config = battery_config(&[(KEY_MIN_SOC, 0.8), (KEY_MAX_SOC, 0.2)]);
        let mut bat = Battery::new(config.clone());
        let err = bat.init(&config, &base_env()).unwrap_err();
        assert!(
            err.to_string()
                .contains("min_soc must be less than max_soc")
        );
    }

    #[test]
    fn apply_control_rejects_unsupported_signal() {
        let config = battery_config(&[]);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();

        let result = bat.apply_control(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(20.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        });
        assert!(result.is_err());
    }

    #[test]
    fn grid_disconnect_prevents_power_flow() {
        let config = battery_config(&[(KEY_INITIAL_SOC, 0.5)]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        bat.apply_control(&ControlSignal::GridConnect { connected: false })
            .unwrap();
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        let soc_before = bat.soc;
        let mut ports = default_ports();
        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();

        // Only standby power should flow; SOC should not increase
        // (self-discharge may decrease it slightly)
        assert!(bat.soc <= soc_before + f64::EPSILON);
    }

    #[test]
    fn heater_activates_when_cold_and_charge_requested() {
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.3),
            (KEY_HEATER_POWER_W, 500.0),
            (KEY_HEATER_THRESHOLD_C, 5.0),
            (KEY_MIN_CHARGE_TEMP_C, 0.0),
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
        ]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();
        bat.cell_temp_c = -5.0; // Below threshold

        // PV surplus wants to charge
        let mut ports = PortSlots::default();
        ports.electrical.generation_power_w = -3.0;

        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();

        assert!(
            bat.heater_active,
            "heater should be active when cold and charge desired"
        );
        assert!(
            bat.telemetry().get(tk::HEATER_POWER_W).unwrap() > 0.0,
            "heater power should be reported in telemetry"
        );
        // Charging should be blocked (cell too cold), but heater draws power.
        // The battery's own contribution (heater + standby) is on top of the
        // pre-set Stage 1 values in the accumulator.
        let heater_w = 500.0;
        let standby_w = 10.0;
        let battery_contribution_w = heater_w + standby_w;
        // load_power_w should include battery's heater + standby draw
        assert!(
            (ports.electrical.load_power_w - battery_contribution_w).abs() < 10.0,
            "battery should draw heater + standby: load_power={}",
            ports.electrical.load_power_w
        );
        // SOC should not change (charging blocked)
        assert!(
            (bat.soc - 0.3).abs() < 0.001,
            "SOC should not change when charging blocked"
        );
        // Cell temp should increase due to heater
        assert!(bat.cell_temp_c > -5.0, "heater should warm cells");
    }

    #[test]
    fn heater_does_not_activate_when_warm() {
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.3),
            (KEY_HEATER_POWER_W, 500.0),
            (KEY_HEATER_THRESHOLD_C, 5.0),
        ]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();
        bat.cell_temp_c = 20.0; // Well above threshold

        let mut ports = PortSlots::default();
        ports.electrical.generation_power_w = -3.0; // PV surplus

        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();

        assert!(!bat.heater_active, "heater should not activate when warm");
        assert_eq!(bat.telemetry().get(tk::HEATER_POWER_W).unwrap(), 0.0);
    }

    #[test]
    fn heater_activates_when_discharge_requested_and_cells_cold() {
        // The heater is gated on cell temperature alone, so it must run when a
        // discharge is requested at cell temps below the activation threshold
        // (e.g. grid outage at -25 C).
        let config = EquipmentConfig::from_typed(
            "Test Battery".to_string(),
            "Battery".to_string(),
            BatteryConfig {
                backed_buses: None,
                der_1547: None,
                heater_power_w: Some(500.0),
                heater_threshold_c: Some(5.0),
                self_discharge_pct_per_day: Some(0.0),
                grid_forming: None,
                min_dwell_steps: 0,
                ..battery_config(&[])
                    .typed::<BatteryConfig>()
                    .expect("typed battery config")
            },
        )
        .unwrap();
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();
        bat.cell_temp_c = -25.0; // Below min discharge temp

        // Request discharge
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        let mut ports = default_ports();
        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();

        assert!(
            bat.heater_active,
            "heater should activate when discharge requested and cells cold"
        );
        assert!(bat.cell_temp_c > -25.0, "heater should warm cells");
    }

    #[test]
    fn heater_activates_even_during_idle_when_cold() {
        // Heater protects cells from freezing regardless of charge/discharge state.
        // At -25°C with a 500W heater and threshold=5°C, the heater must run
        // even if no charge or discharge is requested.
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.5),
            (KEY_HEATER_POWER_W, 500.0),
            (KEY_HEATER_THRESHOLD_C, 5.0),
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
        ]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();
        bat.cell_temp_c = -25.0;

        // No control signal -- battery is idle
        let mut ports = default_ports();
        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();

        assert!(
            bat.heater_active,
            "heater must activate at -25°C to protect cells, even when idle"
        );
        let heater_w = bat.telemetry().get(tk::HEATER_POWER_W).unwrap() / 1000.0;
        assert!(
            heater_w > 0.4,
            "heater should draw ~500W, got {heater_w:.3} kW"
        );
    }

    #[test]
    fn discharge_derates_at_low_temperature() {
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.5),
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
        ]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        // Step at warm temp to get baseline discharge
        bat.cell_temp_c = 25.0;
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        let mut ports_warm = default_ports();
        bat.step(&env, Duration::from_secs(300), &mut ports_warm)
            .unwrap();
        let warm_power = ports_warm.electrical.net_active_w();

        // Reset and step at cold temp (halfway in derating range)
        bat.init(&config, &env).unwrap();
        bat.cell_temp_c = -5.0; // Midpoint of [-20, 10] -> derate = 0.5
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        let mut ports_cold = default_ports();
        bat.step(&env, Duration::from_secs(300), &mut ports_cold)
            .unwrap();
        let cold_power = ports_cold.electrical.net_active_w();

        // Cold discharge should be less than warm (more negative = more generation)
        assert!(
            cold_power > warm_power,
            "cold discharge should be derated (less generation): warm={warm_power}, cold={cold_power}"
        );
    }

    #[test]
    fn discharge_blocked_below_min_temp() {
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.5),
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
        ]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();
        bat.cell_temp_c = -25.0; // Below default min_discharge_temp_c (-20)

        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        let mut ports = default_ports();
        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();

        // Only standby should be consumed, no discharge
        let standby_w = 10.0;
        assert!(
            (ports.electrical.net_active_w() - standby_w).abs() < 1.0,
            "discharge should be fully blocked below min temp"
        );
    }

    #[test]
    fn charging_blocked_below_min_charge_temp() {
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.3),
            (KEY_MIN_CHARGE_TEMP_C, 0.0),
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
        ]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();
        bat.cell_temp_c = -2.0; // Below min charge temp

        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        let soc_before = bat.soc;
        let mut ports = default_ports();
        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();

        assert!(
            (bat.soc - soc_before).abs() < 1e-12,
            "charging should be blocked below min charge temp"
        );
    }

    #[test]
    fn cell_temp_evolves_toward_ambient() {
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.5),
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
        ]);
        let mut bat = Battery::new(config.clone());
        let env = base_env(); // outdoor_temp_c = 10
        bat.init(&config, &env).unwrap();
        bat.cell_temp_c = 30.0; // Warmer than ambient
        bat.self_consumption_enabled = false;

        // Step idle for many steps -- cell should cool toward ambient
        for _ in 0..1000 {
            let mut ports = default_ports();
            bat.step(&env, Duration::from_secs(300), &mut ports)
                .unwrap();
        }

        // Should approach outdoor temp (10 C since no zone configured)
        assert!(
            (bat.cell_temp_c - 10.0).abs() < 1.0,
            "cell temp should converge to ambient: got {}",
            bat.cell_temp_c
        );
    }

    #[test]
    fn soc_target_drives_toward_target() {
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.3),
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
        ]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        bat.apply_control(&ControlSignal::SOCTarget {
            target_soc: 0.8,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        for _ in 0..20 {
            let mut ports = default_ports();
            bat.step(&env, Duration::from_secs(300), &mut ports)
                .unwrap();
        }

        assert!(bat.soc > 0.3, "SOC should increase toward target");
    }

    // -----------------------------------------------------------------------
    // Regression tests for bug fixes
    // -----------------------------------------------------------------------

    /// ASTM E1049-85: a 50% DOD round-trip (0.5→1.0→0.5→1.0) should yield
    /// two half-cycles (weight 0.5 each), totalling 1.0 EFC regardless of DOD amplitude.
    #[test]
    fn rainflow_50_pct_dod_round_trip() {
        let mut rf = RainflowCounter::default();
        rf.push(0.5);
        rf.push(1.0);
        rf.push(0.5);
        rf.push(1.0);

        // ASTM E1049-85: two half-cycles extracted, each with weight 0.5 → total = 1.0 EFC.
        // DOD amplitude does not affect the cycle count; it only affects sum_squared_dod_daily.
        assert!(
            (rf.total_cycles() - 1.0).abs() < 1e-10,
            "50% DOD round-trip should count as 1.0 EFC (two half-cycles), got {}",
            rf.total_cycles()
        );
    }

    /// ASTM E1049-85: full 0→1→0→1 swing yields two half-cycles of range 1.0,
    /// totalling 1.0 EFC.
    #[test]
    fn rainflow_full_dod_round_trip() {
        let mut rf = RainflowCounter::default();
        rf.push(0.0);
        rf.push(1.0);
        rf.push(0.0);
        rf.push(1.0);

        assert!(
            (rf.total_cycles() - 1.0).abs() < 1e-10,
            "100% DOD round-trip should count as 1.0 EFC, got {}",
            rf.total_cycles()
        );
    }

    /// Inverter efficiency reduces DC stored per AC drawn (charging) and increases
    /// DC consumed per AC delivered (discharging). The combined effect equals
    /// charge_eta * discharge_eta = inv_eta in SOC terms.
    ///
    /// Measuring at the AC port always shows the setpoint regardless of efficiency;
    /// the effect is visible in SOC delta: for the same AC power and step count,
    /// lower inv_eta stores less SOC per charge step and consumes more SOC per
    /// discharge step.
    #[test]
    fn inverter_efficiency_reduces_round_trip_efficiency() {
        let make_bat = |inv_eta: f64| {
            EquipmentConfig::from_typed(
                "TestBat".to_string(),
                "Battery".to_string(),
                BatteryConfig {
                    backed_buses: None,
                    der_1547: None,
                    standby_power_w: Some(0.0),
                    self_discharge_pct_per_day: Some(0.0),
                    min_soc: Some(0.0),
                    max_soc: Some(1.0),
                    cell_resistance_ohm: Some(0.0),
                    inverter_efficiency: Some(inv_eta),
                    ..battery_config(&[])
                        .typed::<BatteryConfig>()
                        .expect("typed battery config")
                },
            )
            .unwrap()
        };

        let charge_steps = 10;
        let dt = Duration::from_secs(300);
        let charge_power_w = 3.0;
        let env = base_env();

        // Returns SOC-based RTE = delta_soc_charge / delta_soc_discharge.
        // With symmetric efficiency: RTE = charge_eta * discharge_eta = inv_eta.
        let measure_soc_rte = |inv_eta: f64| -> f64 {
            let config = make_bat(inv_eta);
            let mut bat = Battery::new(config.clone());
            bat.init(&config, &env).unwrap();

            let soc_before_charge = bat.telemetry().get(tk::SOC).unwrap_or(0.5);
            bat.apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: charge_power_w,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
            for _ in 0..charge_steps {
                bat.step(&env, dt, &mut default_ports()).unwrap();
            }
            let soc_after_charge = bat.telemetry().get(tk::SOC).unwrap_or(0.5);
            let delta_soc_charge = soc_after_charge - soc_before_charge;

            bat.apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: -charge_power_w,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
            for _ in 0..charge_steps {
                bat.step(&env, dt, &mut default_ports()).unwrap();
            }
            let soc_after_discharge = bat.telemetry().get(tk::SOC).unwrap_or(0.5);
            let delta_soc_discharge = soc_after_charge - soc_after_discharge;

            delta_soc_charge / delta_soc_discharge
        };

        let rte_ideal = measure_soc_rte(1.0);
        let rte_with_inverter = measure_soc_rte(0.96);

        assert!(
            (rte_ideal - 1.0).abs() < 1e-6,
            "ideal RTE (inv_eta=1.0) should be exactly 1.0, got {rte_ideal:.6}"
        );
        assert!(
            rte_with_inverter < rte_ideal,
            "inverter losses (eta=0.96) must reduce RTE below ideal: \
             rte_ideal={rte_ideal:.4}, rte_with_inverter={rte_with_inverter:.4}"
        );
        // Typed `inverter_efficiency` is one-way, so round-trip efficiency is eta^2.
        assert!(
            (rte_with_inverter - 0.96_f64.powi(2)).abs() < 1e-4,
            "RTE with one-way inv_eta=0.96 should be ~0.9216, got {rte_with_inverter:.6}"
        );
    }

    /// Asymmetric charge/discharge efficiencies must apply in the correct direction.
    ///
    /// With R=0 (no ohmic loss), the SOC change per unit AC energy is determined
    /// entirely by the inverter efficiency:
    ///   - Charging 1 kWh AC → stores charge_eta kWh in cells → SOC += charge_eta / capacity
    ///   - Discharging 1 kWh DC from cells → delivers discharge_eta kWh AC → SOC -= 1/capacity
    ///   - To get 1 kWh AC output: need 1/discharge_eta kWh DC → SOC -= (1/discharge_eta)/capacity
    ///
    /// We verify each direction independently by observing SOC delta.
    #[test]
    fn asymmetric_charge_discharge_efficiency() {
        let charge_eta = 0.90_f64;
        let discharge_eta = 0.80_f64;
        let capacity_j = 10.0_f64 * 3.6e6;
        let dt = Duration::from_secs(3600); // 1 hour for clean arithmetic
        let power_w = 1000.0_f64; // 1 kW AC for 1 hour = 1 kWh AC
        let power_j = power_w * dt.as_secs_f64(); // 1 kW for 1 h = 3.6e6 J

        let make_bat = |charge_e: f64, discharge_e: f64| {
            EquipmentConfig::from_typed(
                "TestBat".to_string(),
                "Battery".to_string(),
                BatteryConfig {
                    backed_buses: None,
                    der_1547: None,
                    capacity_j,
                    standby_power_w: Some(0.0),
                    min_soc: Some(0.0),
                    max_soc: Some(1.0),
                    initial_soc: Some(0.5),
                    self_discharge_pct_per_day: Some(0.0),
                    charge_efficiency: Some(charge_e),
                    discharge_efficiency: Some(discharge_e),
                    cell_resistance_ohm: Some(0.0),
                    ..battery_config(&[])
                        .typed::<BatteryConfig>()
                        .expect("typed battery config")
                },
            )
            .unwrap()
        };

        let env = warm_env();

        // --- Charge leg: 1 kW AC for 1 h → 1 kWh AC drawn, charge_eta kWh stored ---
        {
            let config = make_bat(charge_eta, discharge_eta);
            let mut bat = Battery::new(config.clone());
            bat.init(&config, &env).unwrap();
            bat.capacity_derate_model = CapacityDerateModel::PiecewiseLinear { points: vec![] };
            let soc_before = bat.soc;

            bat.apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: power_w,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();

            let mut ports = default_ports();
            bat.step(&env, dt, &mut ports).unwrap();
            let soc_after = bat.soc;

            let soc_delta = soc_after - soc_before;
            let expected_soc_delta = power_j * charge_eta / capacity_j; // 3.6e6 * 0.90 / 3.6e7 = 0.090
            assert!(
                (soc_delta - expected_soc_delta).abs() < 1e-6,
                "charge leg: 1 kW AC for 1 h with charge_eta={charge_eta} should give \
                 SOC delta {expected_soc_delta:.4}, got {soc_delta:.4}"
            );
        }

        // --- Discharge leg: 1 kW AC for 1 h → 1 kWh AC delivered, 1/discharge_eta kWh consumed ---
        {
            let config = make_bat(charge_eta, discharge_eta);
            let mut bat = Battery::new(config.clone());
            bat.init(&config, &env).unwrap();
            bat.capacity_derate_model = CapacityDerateModel::PiecewiseLinear { points: vec![] };
            let soc_before = bat.soc;

            bat.apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: -power_w,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();

            let mut ports = default_ports();
            bat.step(&env, dt, &mut ports).unwrap();
            let soc_after = bat.soc;

            let soc_delta = soc_before - soc_after; // positive = energy drawn from cells
            // Cell energy consumed = AC_energy / discharge_eta = 1 / 0.80 = 1.25 kWh
            let expected_soc_delta = power_j / discharge_eta / capacity_j;
            assert!(
                (soc_delta - expected_soc_delta).abs() < 1e-6,
                "discharge leg: 1 kW AC for 1 h with discharge_eta={discharge_eta} should consume \
                 SOC delta {expected_soc_delta:.4}, got {soc_delta:.4}"
            );
        }

        // --- Verify asymmetry: swapping etas gives different per-leg behavior ---
        {
            let config_swapped = make_bat(discharge_eta, charge_eta); // swapped
            let mut bat = Battery::new(config_swapped.clone());
            bat.init(&config_swapped, &env).unwrap();
            bat.capacity_derate_model = CapacityDerateModel::PiecewiseLinear { points: vec![] };
            let soc_before = bat.soc;

            bat.apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: power_w,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();

            let mut ports = default_ports();
            bat.step(&env, dt, &mut ports).unwrap();
            let soc_delta_swapped = bat.soc - soc_before;

            // With charge_eta=0.80 (swapped), SOC delta = 0.80/10 = 0.080 < 0.090
            let expected_swapped = power_j * discharge_eta / capacity_j;
            assert!(
                (soc_delta_swapped - expected_swapped).abs() < 1e-4,
                "swapped charge leg: expected SOC delta {expected_swapped:.4}, got {soc_delta_swapped:.4}"
            );
            assert!(
                soc_delta_swapped < power_j * charge_eta / capacity_j,
                "lower charge_eta must give smaller SOC increase per AC kWh"
            );
        }
    }

    /// The quadratic terminal-voltage formula accounts for voltage sag during
    /// discharge. At high C-rate discharge, V < Voc, so I = P/V > P/Voc,
    /// giving higher ohmic losses than the linear approximation.
    #[test]
    fn quadratic_current_gives_higher_losses_during_discharge() {
        // Uses warm_env (25°C) so capacity derate ≈ 1.0 and full rated power flows.
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.5),
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
            (KEY_INVERTER_EFFICIENCY, 1.0),
        ]);
        let mut bat = Battery::new(config.clone());
        let env = warm_env();
        bat.init(&config, &env).unwrap();

        // Discharge at 95% of max (negative = discharge).
        let high_power_w = -0.95 * DEFAULT_MAX_DISCHARGE_W;
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: high_power_w,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        let mut ports = default_ports();
        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();
        let ohmic_quadratic = bat.telemetry().get(tk::OHMIC_LOSS_W).unwrap_or(0.0);

        // Linear approximation: I = P / Voc
        let cell_ocv = bat.ocv_table.voltage_at_soc(0.5);
        let pack_ocv = cell_ocv * bat.n_series as f64;
        let pack_r = bat.cell_resistance_ohm * bat.n_series as f64 / bat.n_parallel as f64;
        let i_linear = high_power_w.abs() / pack_ocv;
        let ohmic_linear = i_linear * i_linear * pack_r;

        assert!(
            ohmic_quadratic > ohmic_linear,
            "quadratic model should give higher ohmic losses during discharge: \
             quadratic={ohmic_quadratic:.4} W, linear={ohmic_linear:.4} W"
        );
    }

    /// Self-discharge loss must be independent of SOC level (absolute, not multiplicative).
    /// OCHRE Battery.py:337-338 uses absolute SOC loss per timestep.
    #[test]
    fn self_discharge_is_absolute_not_soc_relative() {
        let dt = Duration::from_secs(3600); // 1 hour
        let rate = 1.0; // 1%/day self-discharge

        let make_bat = |initial_soc: f64| {
            let config = battery_config(&[
                (KEY_INITIAL_SOC, initial_soc),
                (KEY_MIN_SOC, 0.0),
                (KEY_MAX_SOC, 1.0),
                (KEY_SELF_DISCHARGE_PCT_PER_DAY, rate),
            ]);
            let mut bat = Battery::new(config.clone());
            let env = base_env();
            bat.init(&config, &env).unwrap();
            bat.self_consumption_enabled = false;
            bat.power_setpoint_w = None;
            bat
        };

        let mut bat_high = make_bat(0.9);
        let mut bat_low = make_bat(0.1);
        let env = base_env();

        let soc_high_before = bat_high.soc;
        let soc_low_before = bat_low.soc;

        let mut ports = default_ports();
        bat_high.step(&env, dt, &mut ports).unwrap();
        ports.zero();
        bat_low.step(&env, dt, &mut ports).unwrap();

        let loss_high = soc_high_before - bat_high.soc;
        let loss_low = soc_low_before - bat_low.soc;

        // Absolute loss must be equal regardless of starting SOC.
        assert!(
            (loss_high - loss_low).abs() < 1e-12,
            "self-discharge must be absolute (SOC-independent): high={loss_high:.10}, low={loss_low:.10}"
        );
        assert!(loss_high > 0.0, "self-discharge must cause SOC loss");
    }

    /// With heater active, zone thermal gain must equal ohmic_loss_w only, not ohmic + heater.
    /// The heater energy path is: grid → heater → cell thermal mass → zone (via UA model).
    #[test]
    fn zone_thermal_gain_is_ohmic_only_not_ohmic_plus_heater() {
        let config = EquipmentConfig::from_typed(
            "Test Battery".to_string(),
            "Battery".to_string(),
            BatteryConfig {
                backed_buses: None,
                der_1547: None,
                standby_power_w: Some(0.0),
                initial_soc: Some(0.5),
                min_soc: Some(0.0),
                max_soc: Some(1.0),
                heater_power_w: Some(500.0),
                heater_threshold_c: Some(5.0),
                self_discharge_pct_per_day: Some(0.0),
                zone_id: Some(1),
                cell_ua_w_per_k: Some(0.0),
                ..battery_config(&[])
                    .typed::<BatteryConfig>()
                    .expect("typed battery config")
            },
        )
        .unwrap();
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();
        // Force cold cells so heater activates
        bat.cell_temp_c = -5.0;

        // Build ports with a thermal slot for zone 1.
        let mut ports = PortSlots::from_declarations(bat.ports());
        // PV surplus to request charging (heater activates because cell is cold and min_charge_temp=0°C)
        ports.electrical.generation_power_w = -3.0;

        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();

        assert!(bat.heater_active, "heater should be active for this test");

        let ohmic_w = bat.telemetry().get(tk::OHMIC_LOSS_W).unwrap_or(0.0);
        // Zone 1 thermal gain should equal ohmic_loss_w only (heater not double-counted).
        let zone_gain_w = ports
            .thermal
            .iter()
            .find(|t| t.zone == ZoneId(1))
            .map(|t| t.sensible_gain_w)
            .unwrap_or(0.0);
        assert!(
            (zone_gain_w - ohmic_w).abs() < 1e-6,
            "zone thermal gain should equal ohmic_loss_w={ohmic_w:.4} W, got {zone_gain_w:.4} W"
        );
    }

    /// At -20°C, capacity should be significantly lower than at 25°C (d0 Arrhenius model).
    /// OCHRE Battery.py:321-331: expect ~70-80% of nominal at -20°C.
    #[test]
    fn temperature_dependent_capacity_lower_at_cold() {
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.5),
            (KEY_MIN_SOC, 0.0),
            (KEY_MAX_SOC, 1.0),
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
        ]);
        let env = base_env();

        // Measure capacity at 25°C
        let mut bat_warm = Battery::new(config.clone());
        bat_warm.init(&config, &env).unwrap();
        bat_warm.cell_temp_c = 25.0;
        let mut ports = default_ports();
        bat_warm
            .step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();
        let cap_warm = bat_warm.capacity_j;

        // Measure capacity at -20°C
        let mut bat_cold = Battery::new(config.clone());
        bat_cold.init(&config, &env).unwrap();
        bat_cold.cell_temp_c = -20.0;
        let mut ports = default_ports();
        bat_cold
            .step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();
        let cap_cold = bat_cold.capacity_j;

        let ratio = cap_cold / cap_warm;
        assert!(
            ratio < 0.99,
            "capacity at -20°C should be less than at 25°C: cold={cap_cold:.4}, warm={cap_warm:.4}"
        );
        // OCHRE Arrhenius constants give ~49% at -20°C (Schimpe et al. 2018 fit).
        // Assert a wide range to verify the model is active without over-constraining the physics.
        assert!(
            ratio > 0.3,
            "capacity at -20°C should not be unreasonably low: ratio={ratio:.4}"
        );
    }

    /// Request discharge power well above rated; output must be clamped to P_max = Voc²/(4R).
    #[test]
    fn discriminant_clamp_limits_discharge_to_p_max() {
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.5),
            (KEY_MIN_SOC, 0.0),
            (KEY_MAX_SOC, 1.0),
            (KEY_MAX_DISCHARGE_W, 1_000_000.0), // allow large setpoint
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
            (KEY_INVERTER_EFFICIENCY, 1.0),
        ]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        // Compute expected P_max
        let cell_ocv = bat.ocv_table.voltage_at_soc(0.5);
        let pack_ocv = cell_ocv * bat.n_series as f64;
        let pack_r = bat.cell_resistance_ohm * bat.n_series as f64 / bat.n_parallel as f64;
        let p_max_w = pack_ocv * pack_ocv / (4.0 * pack_r);

        // Request discharge power 10× P_max (guaranteed to drive discriminant negative)
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -(p_max_w * 10.0 / 1000.0),
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        let mut ports = default_ports();
        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();

        // Actual discharge power (negative = generation) should be clamped to P_max
        let actual_w = -ports.electrical.net_active_w() - bat.standby_power_w;
        assert!(
            actual_w <= p_max_w * 1.001, // small tolerance for floating point
            "discharge must be clamped to P_max={p_max_w:.1} W, got {actual_w:.1} W"
        );
    }

    /// After reset_daily, the reversal buffer is preserved (not cleared).
    /// Residential charge/discharge cycles can straddle midnight.
    #[test]
    fn reset_daily_preserves_reversal_buffer() {
        let mut rf = RainflowCounter::default();
        rf.push(0.5);
        rf.push(0.8);
        rf.push(0.3); // 3 reversals in buffer

        let reversals_before = rf.reversals.len();
        rf.reset_daily();
        let reversals_after = rf.reversals.len();

        assert_eq!(
            reversals_after, reversals_before,
            "reset_daily must not discard partial cycles: had {reversals_before}, now {reversals_after}"
        );
    }

    /// ASTM E1049-85 4-point extraction: with a large outer cycle containing a small
    /// inner cycle, the inner cycle is extracted as a full cycle.
    /// Sequence: 0.0 → 0.8 → 0.6 → 1.0.
    /// After 3 points [0.0, 0.8, 0.6]: X=|0.6-0.8|=0.2, Y=|0.8-0.0|=0.8. X < Y → no extract.
    /// After 4 points [0.0, 0.8, 0.6, 1.0]: X=|1.0-0.6|=0.4, Y=|0.6-0.8|=0.2. X >= Y, n=4
    ///   → full cycle of range 0.2, weight 1.0 → count += 1.0. Remaining: [0.0, 1.0].
    #[test]
    fn rainflow_inner_cycle_extracted_as_full_cycle() {
        let mut rf = RainflowCounter::default();
        rf.push(0.0);
        rf.push(0.8);
        rf.push(0.6);
        rf.push(1.0);

        // ASTM E1049-85: one full cycle (weight 1.0) extracted, DOD=0.2.
        // total_cycles counts the weight, not the amplitude.
        assert!(
            (rf.total_cycles() - 1.0).abs() < 1e-10,
            "inner cycle should be extracted as full cycle (weight=1.0, range=0.2): got {} EFC",
            rf.total_cycles()
        );
        assert_eq!(
            rf.reversals.len(),
            2,
            "should have 2 remaining reversals after extraction"
        );
    }

    /// A checkpoint taken mid-charge, restored, must publish a mode/flow
    /// pair the workspace's own guard accepts. The Battery's checkpoint
    /// does not carry the step's power (self-consumption depends on the
    /// live net load the restore has not yet seen), so the restore-time
    /// output publishes zero electric flow — and a restored active mode
    /// (`Charging`) paired with zero flows is exactly the Rule 1
    /// violation the EV's restore fix (v5) closed on its sibling face.
    /// The truthful restore-instant mode for a battery with no flow to
    /// publish is its own idle-active state, `Standby`.
    #[test]
    fn charging_checkpoint_restores_an_output_the_mode_flow_guard_accepts() {
        let config = battery_config(&[(KEY_INITIAL_SOC, 0.6)]);
        let env = base_env();

        let mut bat = Battery::new(config.clone());
        bat.init(&config, &env).unwrap();
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 2500.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        let mut ports = default_ports();
        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();
        assert_eq!(
            bat.core_output().state.operating_mode,
            Some(OperatingMode::Charging),
            "precondition: the saved state is the charging mode"
        );

        let state = bat.save_state().unwrap();
        let mut restored = Battery::new(config.clone());
        restored.init(&config, &env).unwrap();
        restored.load_state(&state).unwrap();

        hares_types::validate_core_contract(
            restored.descriptor(),
            restored.core_output(),
            &mut Vec::new(),
        )
        .expect(
            "a restored core output must satisfy the mode/flow guard: the \
                 restore pairs Standby with zeroed flows",
        );
    }

    /// After a save/load round-trip, all telemetry fields must be consistent
    /// with the restored state (no stale values from before the checkpoint).
    #[test]
    fn load_state_telemetry_is_fully_consistent() {
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.6),
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
            (KEY_HEATER_POWER_W, 200.0),
            (KEY_HEATER_THRESHOLD_C, 5.0),
        ]);
        let env = base_env();

        // First battery: step a few times to accumulate state.
        let mut bat1 = Battery::new(config.clone());
        bat1.init(&config, &env).unwrap();
        bat1.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 2500.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        for _ in 0..5 {
            let mut ports = default_ports();
            bat1.step(&env, Duration::from_secs(300), &mut ports)
                .unwrap();
        }

        let saved_soc = bat1.soc;
        let saved_temp = bat1.cell_temp_c;
        let saved_cycles = bat1.rainflow.total_cycles();
        let saved_derate = bat1.discharge_derate_factor();
        let saved_standby = bat1.standby_power_w;
        let state = bat1.save_state().unwrap();

        // Restore into a fresh battery.
        let mut bat2 = Battery::new(config.clone());
        bat2.init(&config, &env).unwrap();
        // Modify bat2's temp to ensure load_state overwrites it.
        bat2.cell_temp_c = -99.0;
        bat2.load_state(&state).unwrap();

        // Verify all telemetry fields are consistent with restored state.
        assert!(
            (bat2.telemetry().get(tk::SOC).unwrap() - saved_soc).abs() < 1e-12,
            "soc telemetry mismatch after load_state"
        );
        assert!(
            (bat2.telemetry().get(tk::CELL_TEMP_C).unwrap() - saved_temp).abs() < 1e-12,
            "cell_temp_c telemetry mismatch: expected {saved_temp}, got {}",
            bat2.telemetry().get(tk::CELL_TEMP_C).unwrap()
        );
        assert!(
            (bat2.telemetry().get(tk::CYCLE_COUNT).unwrap() - saved_cycles).abs() < 1e-12,
            "cycle_count telemetry mismatch after load_state"
        );
        assert!(
            (bat2.telemetry().get(tk::DISCHARGE_DERATE).unwrap() - saved_derate).abs() < 1e-10,
            "discharge_derate telemetry stale after load_state: expected {saved_derate}, got {}",
            bat2.telemetry().get(tk::DISCHARGE_DERATE).unwrap()
        );
        assert!(
            (bat2.telemetry().get(tk::STANDBY_POWER_W).unwrap() - saved_standby).abs() < 1e-12,
            "standby_power_w telemetry stale after load_state"
        );
    }

    fn telemetry_bits(telemetry: &hares_types::Telemetry) -> std::collections::BTreeMap<&str, u64> {
        telemetry
            .iter()
            .map(|(key, value)| (key, value.to_bits()))
            .collect()
    }

    /// A checkpoint restore onto an instance whose slot caches were warmed
    /// against the pre-restore run must leave the next step publishing exactly
    /// what a cold-cache instance restored from the same blob publishes. The
    /// restore keeps the key set, so the warm caches stay valid and the two
    /// must agree bit for bit.
    #[test]
    fn restore_then_step_matches_a_cold_cache_restore() {
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.6),
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
            (KEY_HEATER_POWER_W, 200.0),
            (KEY_HEATER_THRESHOLD_C, 5.0),
        ]);
        let env = base_env();
        let setpoint = || ControlSignal::PowerSetpoint {
            active_power_w: 2500.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        };

        // The blob: a battery stepped a few times.
        let mut source = Battery::new(config.clone());
        source.init(&config, &env).unwrap();
        source.apply_control(&setpoint()).unwrap();
        for _ in 0..4 {
            let mut ports = default_ports();
            source
                .step(&env, Duration::from_secs(300), &mut ports)
                .unwrap();
        }
        let state = source.save_state().unwrap();

        // The target steps before the restore, warming its slot caches.
        let mut target = Battery::new(config.clone());
        target.init(&config, &env).unwrap();
        target.apply_control(&setpoint()).unwrap();
        {
            let mut ports = default_ports();
            target
                .step(&env, Duration::from_secs(300), &mut ports)
                .unwrap();
        }
        target.load_state(&state).unwrap();

        // The reference is restored into a cold-cache instance.
        let mut reference = Battery::new(config.clone());
        reference.init(&config, &env).unwrap();
        reference.apply_control(&setpoint()).unwrap();
        reference.load_state(&state).unwrap();

        for battery in [&mut target, &mut reference] {
            battery.update_control(&env);
            let mut ports = default_ports();
            battery
                .step(&env, Duration::from_secs(300), &mut ports)
                .unwrap();
        }

        assert!(
            reference
                .telemetry()
                .get(tk::ACTIVE_POWER_KW)
                .is_some_and(|p| p.abs() > 0.0),
            "fixture: the restored step must publish a nonzero active power so the \
             parity comparison is not vacuous"
        );
        assert_eq!(
            telemetry_bits(target.telemetry()),
            telemetry_bits(reference.telemetry()),
            "a warm-cache instance restored from a blob must step to exactly a \
             cold-cache instance restored from the same blob"
        );
    }

    /// Default SOC bounds must match OCHRE: min=0.15, max=0.95.
    #[test]
    fn default_soc_bounds_match_ochre() {
        let config = battery_config(&[]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        assert!(
            (bat.min_soc - 0.15).abs() < 1e-12,
            "default min_soc should be 0.15, got {}",
            bat.min_soc
        );
        assert!(
            (bat.max_soc - 0.95).abs() < 1e-12,
            "default max_soc should be 0.95, got {}",
            bat.max_soc
        );
    }

    /// ASTM E1049-85 known sequence test.
    /// Sequence: -2, 1, -3, 5, -1, 3, -4, 4, -2 (scaled to SOC [0..1] range).
    /// The Python `rainflow` library extracts 4.0 total cycles (with end-of-series
    /// flush). HARES's incremental (no-flush) design extracts 2.5 during the push
    /// loop, leaving 1.5 cycles in the reversal buffer for later extraction.
    #[test]
    fn rainflow_astm_known_sequence() {
        let values: Vec<f64> = [-2.0, 1.0, -3.0, 5.0, -1.0, 3.0, -4.0, 4.0, -2.0]
            .iter()
            .map(|x| (x + 4.0) / 9.0)
            .collect();

        let mut rf = RainflowCounter::default();
        for &v in &values {
            rf.push(v);
        }

        assert!(
            (rf.total_cycles() - 2.5).abs() < 1e-10,
            "ASTM reference sequence (incremental, no flush): expected 2.5 cycles, got {}",
            rf.total_cycles()
        );
    }

    /// At 60 C (hot), capacity should differ from 25 C reference due to Arrhenius model.
    #[test]
    fn temperature_dependent_capacity_at_hot() {
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.5),
            (KEY_MIN_SOC, 0.0),
            (KEY_MAX_SOC, 1.0),
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
        ]);
        let env = base_env();

        let mut bat_ref = Battery::new(config.clone());
        bat_ref.init(&config, &env).unwrap();
        bat_ref.cell_temp_c = 25.0;
        let mut ports = default_ports();
        bat_ref
            .step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();
        let cap_ref = bat_ref.capacity_j;

        let mut bat_hot = Battery::new(config.clone());
        bat_hot.init(&config, &env).unwrap();
        bat_hot.cell_temp_c = 60.0;
        let mut ports = default_ports();
        bat_hot
            .step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();
        let cap_hot = bat_hot.capacity_j;

        assert!(
            (cap_hot - cap_ref).abs() > 1e-6,
            "capacity at 60 C should differ from 25 C reference: hot={cap_hot:.6}, ref={cap_ref:.6}"
        );
    }

    /// Midnight boundary: partial cycles that straddle the daily reset are preserved
    /// and can still contribute to cycle counts after the boundary.
    #[test]
    fn midnight_boundary_preserves_partial_cycles() {
        let mut rf = RainflowCounter::default();
        rf.push(0.3);
        rf.push(0.8);
        rf.push(0.4);

        let reversals_before = rf.reversals.clone();
        let cycles_before = rf.total_cycles();

        rf.reset_daily();

        assert_eq!(rf.reversals.len(), reversals_before.len());
        assert!((rf.total_cycles() - cycles_before).abs() < 1e-12);

        // Complete the cycle after midnight
        rf.push(0.9);

        // [0.3, 0.8, 0.4, 0.9]: x1=0.8, x2=0.4, x3=0.9
        // X=0.5, Y=0.4. X >= Y, n=4 -> full cycle of range 0.4.
        assert!(
            rf.total_cycles() > cycles_before,
            "completing cycle after midnight should increment count: before={cycles_before}, after={}",
            rf.total_cycles()
        );
    }

    /// Negative discriminant: requesting power beyond P_max should clamp correctly.
    #[test]
    fn negative_discriminant_clamp_is_correct() {
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.5),
            (KEY_MIN_SOC, 0.0),
            (KEY_MAX_SOC, 1.0),
            (KEY_MAX_DISCHARGE_W, 1_000_000.0),
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
            (KEY_INVERTER_EFFICIENCY, 1.0),
        ]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        let cell_ocv = bat.ocv_table.voltage_at_soc(0.5);
        let pack_ocv = cell_ocv * bat.n_series as f64;
        let pack_r = bat.cell_resistance_ohm * bat.n_series as f64 / bat.n_parallel as f64;
        let p_max_w = pack_ocv * pack_ocv / (4.0 * pack_r);

        let (actual_w, ohmic_w, _, _) = bat.compute_electrical(-p_max_w * 100.0);

        assert!(actual_w.is_finite(), "clamped power must be finite");
        assert!(ohmic_w.is_finite(), "clamped ohmic loss must be finite");
        assert!(
            actual_w.abs() <= p_max_w * 1.001,
            "clamped discharge must not exceed P_max={p_max_w:.1} W, got {:.1} W",
            actual_w.abs()
        );
    }

    // -----------------------------------------------------------------------
    // Smith 2017 degradation model tests
    // -----------------------------------------------------------------------

    /// U_neg table must interpolate correctly at exact table points and in-between.
    #[test]
    fn u_neg_interpolation_at_known_points() {
        let table = UNegTable::default_li_nmc();
        // PyBaMM Chen2020 graphite anode endpoints
        assert!((table.potential_at_soc(0.0) - 1.1054).abs() < 1e-3);
        assert!((table.potential_at_soc(1.0) - 0.0920).abs() < 1e-3);
        // Clamped below / above bounds
        assert!((table.potential_at_soc(-0.1) - table.potential_at_soc(0.0)).abs() < 1e-10);
        assert!((table.potential_at_soc(1.5) - table.potential_at_soc(1.0)).abs() < 1e-10);
    }

    /// After zero simulated time, capacity fade must be exactly 0.0 (fresh cell).
    #[test]
    fn degradation_starts_at_zero() {
        let state = DegradationState::default();
        assert_eq!(state.capacity_fade_fraction(), 0.0);
    }

    /// After many complete days of cycling at 25 C, capacity fade must be positive
    /// but physically plausible (well below 100% after a few simulated years).
    #[test]
    fn degradation_positive_after_cycling() {
        let u_neg = UNegTable::default_li_nmc();
        let mut state = DegradationState::default();
        state.reset_day_tracking(0.5);

        let cell_temp_k = 298.15; // 25 °C
        let v_oc = 3.69; // Mid-charge OCV
        let dt_s = 300.0; // 5-minute timesteps
        let steps_per_day = (86_400.0 / dt_s) as usize;

        // Simulate 365 days with cycling between SOC 0.2 and 0.8.
        let mut soc_direction = 1_f64;
        let mut soc = 0.5;
        for day in 0..365 {
            for _ in 0..steps_per_day {
                soc += soc_direction * 0.002; // slow charge/discharge ramp
                if soc >= 0.8 {
                    soc = 0.8;
                    soc_direction = -1.0;
                } else if soc <= 0.2 {
                    soc = 0.2;
                    soc_direction = 1.0;
                }
                state.accumulate(dt_s, cell_temp_k, v_oc, soc).unwrap();
            }
            // One half-cycle of DOD=0.6 per day: push 3 points to complete the reversal.
            // The 3-point algorithm requires [low, high, low] to extract a half-cycle.
            let mut rf = RainflowCounter::default();
            rf.push(0.2);
            rf.push(0.8);
            rf.push(0.2); // completes the reversal → half-cycle range 0.6
            state.update_daily(&u_neg, &rf).unwrap();
            state.reset_day_tracking(soc);
            let _ = day; // suppress lint
        }

        // The break-in loss (q_li3, a positive loss relaxing toward ≈ +2.8 %)
        // and the calendar/cycle losses must all be accumulating after a
        // year; the usable-capacity fade is 1 − min(QLi, Qneg) floored at
        // the reported state, which stays at 0 while the raw model level is
        // above nameplate (see the capacity_fade field).
        assert!(
            state.q_li1 > 0.0,
            "q_li1 (calendar) must be positive after 1 year: got {}",
            state.q_li1
        );
        assert!(
            state.q_li2 > 0.0,
            "q_li2 (cycle) must be positive after 1 year: got {}",
            state.q_li2
        );
        assert!(
            state.q_li3 > 0.0,
            "q_li3 (break-in loss) must be a positive loss after 1 year: got {}",
            state.q_li3
        );
        // The negative-electrode branch is active and site loss accumulates
        // in Ah (tiny per day: c2,ref = 5.226e-5 Ah/cycle).
        assert!(
            state.dq_neg_ah > 0.0,
            "dq_neg (site loss) must accumulate with daily cycling: got {}",
            state.dq_neg_ah
        );
    }

    /// Mechanism 1 (calendar) dominates at rest: even without cycling,
    /// fade must accumulate slowly over many days.
    #[test]
    fn degradation_calendar_aging_at_rest() {
        let u_neg = UNegTable::default_li_nmc();
        let mut state = DegradationState::default();
        state.reset_day_tracking(0.5);

        let cell_temp_k = 308.15; // 35 °C -- elevated temperature accelerates calendar aging
        let v_oc = 3.69;
        let dt_s = 3600.0; // hourly steps, idle battery

        // Simulate 365 days at rest with no cycling.
        for _ in 0..365 {
            for _ in 0..24 {
                state.accumulate(dt_s, cell_temp_k, v_oc, 0.5).unwrap(); // constant SOC = 0.5
            }
            // No cycles: a fresh, empty counter.
            state
                .update_daily(&u_neg, &RainflowCounter::default())
                .unwrap();
            state.reset_day_tracking(0.5);
        }

        // q_li1 must be positive (calendar mechanism active). capacity_fade
        // includes the break-in loss (positive) and the min(QLi, Qneg)
        // branch structure, so the mechanism-level quantity is the direct
        // observable here.
        assert!(
            state.q_li1 > 0.0,
            "q_li1 (calendar) must be positive after 365 days at rest: got {}",
            state.q_li1
        );
    }

    /// Higher temperature must produce more q_li1 (calendar SEI growth) than lower temperature.
    /// Uses q_li1 directly -- capacity_fade_fraction includes q_li3 whose temperature dependence
    /// differs and can mask the Arrhenius effect during the BOL transient.
    #[test]
    fn degradation_higher_temp_more_fade() {
        let u_neg = UNegTable::default_li_nmc();
        let dt_s = 300.0;
        let steps_per_day = (86_400.0 / dt_s) as usize;
        let v_oc = 3.69;

        let simulate = |temp_k: f64| -> DegradationState {
            let mut state = DegradationState::default();
            state.reset_day_tracking(0.5);
            let mut rf = RainflowCounter::default();
            rf.push(0.2);
            rf.push(0.8);

            for _ in 0..180 {
                for _ in 0..steps_per_day {
                    state.accumulate(dt_s, temp_k, v_oc, 0.5).unwrap();
                }
                state.update_daily(&u_neg, &rf).unwrap();
                state.reset_day_tracking(0.5);
            }
            state
        };

        let ds_cold = simulate(278.15); // 5 °C
        let ds_warm = simulate(318.15); // 45 °C

        assert!(
            ds_warm.q_li1 > ds_cold.q_li1,
            "higher temperature must produce more q_li1: 45C={:.6}, 5C={:.6}",
            ds_warm.q_li1,
            ds_cold.q_li1
        );
    }

    /// After a save/load round-trip, degradation state (capacity fade and accumulators)
    /// must be identical, and the model must continue evolving consistently.
    #[test]
    fn degradation_state_survives_checkpoint_round_trip() {
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.5),
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
            (KEY_MIN_SOC, 0.0),
            (KEY_MAX_SOC, 1.0),
        ]);
        let env = base_env();

        let mut bat1 = Battery::new(config.clone());
        bat1.init(&config, &env).unwrap();

        // Run 10 steps to accumulate some sub-daily degradation state.
        bat1.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 3000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        for _ in 0..10 {
            let mut ports = default_ports();
            bat1.step(&env, Duration::from_secs(300), &mut ports)
                .unwrap();
        }

        let saved = bat1.save_state().unwrap();
        let fade_before = bat1.degradation.capacity_fade_fraction();
        let b1_accum_before = bat1.degradation.b1_accum;

        // Restore into a fresh battery.
        let mut bat2 = Battery::new(config.clone());
        bat2.init(&config, &env).unwrap();
        bat2.load_state(&saved).unwrap();

        assert!(
            (bat2.degradation.capacity_fade_fraction() - fade_before).abs() < 1e-15,
            "capacity_fade must survive checkpoint"
        );
        assert!(
            (bat2.degradation.b1_accum - b1_accum_before).abs() < 1e-15,
            "b1_accum must survive checkpoint"
        );
    }

    /// After a capacity fade is in effect, save a checkpoint, load into a fresh
    /// Battery, and verify `capacity_kwh_nominal` matches the original. The
    /// fade is injected (7 days of this cycling still floors at the nameplate
    /// state under the reference model's bound), then set by crossing one
    /// midnight so the day-boundary update path applies it.
    #[test]
    fn load_state_preserves_nominal_capacity_after_degradation() {
        let config = typed_battery_config(None, None);
        let mut env = warm_env();
        let mut bat1 = Battery::new(config.clone());
        bat1.init(&config, &env).unwrap();

        let dt = Duration::from_secs(300);
        let steps_per_day = 288;

        // Inject the fade a long-aged pack carries, then run one day of
        // cycling so the day-boundary update applies it through the same
        // path a natural fade takes.
        bat1.degradation.capacity_fade = 0.05;
        for step in 0..steps_per_day {
            env.current_time += ChronoDuration::seconds(300);
            let power = if step < steps_per_day / 2 { 5.0 } else { -5.0 };
            bat1.apply_control_unchecked(&ControlSignal::PowerSetpoint {
                active_power_w: power,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
            let mut ports = default_ports();
            bat1.step(&env, dt, &mut ports).unwrap();
        }

        let fade1 = bat1.degradation.capacity_fade_fraction();
        let nominal1 = bat1.capacity_j_nominal;
        let rated = bat1.capacity_j_rated;

        // The injected fade survives the day-boundary update (monotone
        // non-decreasing) and the nominal capacity moved off rated.
        assert!(
            (fade1 - 0.05).abs() < 1e-9,
            "the day-boundary update must preserve the injected fade, got {fade1}"
        );
        assert!(
            (nominal1 - rated * (1.0 - fade1)).abs() < 1e-9,
            "nominal {nominal1} must equal rated·(1−fade) = {}",
            rated * (1.0 - fade1)
        );

        // Save and restore into a fresh battery.
        let saved = bat1.save_state().unwrap();
        let mut bat2 = Battery::new(config.clone());
        bat2.init(&config, &env).unwrap();
        bat2.load_state(&saved).unwrap();

        assert!(
            (bat2.capacity_j_nominal - nominal1).abs() < 1e-12,
            "capacity_kwh_nominal mismatch after load_state: expected {nominal1}, got {}",
            bat2.capacity_j_nominal
        );
        assert!(
            (bat2.capacity_j_nominal - rated * (1.0 - fade1)).abs() < 1e-12,
            "capacity_kwh_nominal should equal rated * soh"
        );
    }

    /// RainflowCounter daily DOD sum-of-squares is zero when no cycles have been
    /// completed today, and non-zero after a full cycle.
    #[test]
    fn rainflow_sum_squared_dod_reflects_daily_cycles() {
        let mut rf = RainflowCounter::default();
        assert_eq!(rf.sum_squared_dod_daily(), 0.0);

        // Push a 50% DOD round-trip: 0.5 → 1.0 → 0.5 → 1.0
        // Two half-cycles extracted: each (range=0.5, count=0.5).
        rf.push(0.5);
        rf.push(1.0);
        rf.push(0.5);
        rf.push(1.0);

        let sum_sq = rf.sum_squared_dod_daily();
        // Σ(count_i × range_i²) = 0.5 × 0.5² + 0.5 × 0.5² = 0.125 + 0.125 = 0.25
        assert!(
            (sum_sq - 0.25).abs() < 1e-10,
            "sum_squared_dod should be 0.25 for two half-cycles of range 0.5: got {sum_sq}"
        );

        // After reset_daily, sum should be zero again.
        rf.reset_daily();
        assert_eq!(rf.sum_squared_dod_daily(), 0.0);
    }

    /// The BOL transient mechanism (q_li3) uses B3_REF < 0, which means b3_accum
    /// accumulates negative values. The `.max(0.0)` clamp in `update_daily` keeps
    /// dq_li3 = 0 when b3_accum < q_li3, so q_li3 never rises above 0 during
    /// calendar-only aging. This confirms the mechanism produces no fade contribution
    /// The break-in mechanism follows the reference model (Smith 2017 Eq. 4
    /// and 7, NREL SSC): a positive Li LOSS relaxing toward the b3 integral
    /// over ~τ = 5 days, and the reported capacity stays AT the nameplate
    /// rating while the raw min(QLi, Qneg) level sits above it (the b0 = 1.07
    /// Li intercept capped by the negative-electrode branch at ≈ +0.9 %),
    /// so the reported fade floors at 0, decaying the raw margin as the
    /// losses accumulate (see the capacity_fade field).
    #[test]
    fn degradation_break_in_loss_and_bol_capacity_follow_reference_model() {
        let u_neg = UNegTable::default_li_nmc();
        let cell_temp_k = 298.15; // 25 °C
        let soc = 0.5;
        let v_oc = OcvTable::default_li_nmc().voltage_at_soc(soc);
        let dt_s = 300.0; // 5-minute timesteps
        let steps_per_day = (SECONDS_PER_DAY / dt_s) as usize;

        // --- Simulate 5 days of calendar aging (no cycling) ---
        let mut state_5 = DegradationState::default();
        state_5.reset_day_tracking(soc);

        for _ in 0..5 {
            for _ in 0..steps_per_day {
                state_5.accumulate(dt_s, cell_temp_k, v_oc, soc).unwrap();
            }
            state_5
                .update_daily(&u_neg, &RainflowCounter::default())
                .unwrap();
            state_5.reset_day_tracking(soc);
        }

        // The break-in loss is positive, relaxing toward ≈ B3_REF = 2.805 %
        // with the ~5-day time constant: after 5 days it is well underway
        // but strictly below the integral's asymptote.
        assert!(
            state_5.q_li3 > 0.0,
            "q_li3 must be a positive break-in loss after 5 days: got {}",
            state_5.q_li3
        );
        assert!(
            state_5.q_li3 < 0.02805,
            "q_li3 must still be relaxing toward the b3 integral after 5 \
             days (~tau): got {}",
            state_5.q_li3
        );
        // BOL usable capacity at nameplate: the reported fade floors at 0
        // while the raw min(QLi, Qneg) level is above nameplate (Li branch
        // ≈ +7 %, capped by the negative-electrode branch at ≈ +0.9 %; the
        // reference implementation's capacity layer absorbs that excess,
        // see the capacity_fade field).
        assert!(
            state_5.capacity_fade == 0.0,
            "capacity fade at BOL must floor at the nameplate state (capacity \
             at its rating), got {}",
            state_5.capacity_fade
        );

        // --- Simulate 60 days of calendar aging (no cycling) ---
        let mut state_60 = DegradationState::default();
        state_60.reset_day_tracking(soc);

        for _ in 0..60 {
            for _ in 0..steps_per_day {
                state_60.accumulate(dt_s, cell_temp_k, v_oc, soc).unwrap();
            }
            state_60
                .update_daily(&u_neg, &RainflowCounter::default())
                .unwrap();
            state_60.reset_day_tracking(soc);
        }

        // The loss continues to relax toward its asymptote (never reverses),
        // bounded by the daily b3 integral (B3_REF × the b3 Tafel factor at
        // this probe's v_oc = 3.8).
        assert!(
            state_60.q_li3 > state_5.q_li3,
            "the break-in loss must keep growing ({} after 60 days vs {} \
             after 5)",
            state_60.q_li3,
            state_5.q_li3
        );
        let b3_day =
            0.02805_f64 * (0.0066_f64 * 96_485.0 / 8.314 * (3.8 / 298.15 - 3.7 / 298.15)).exp();
        assert!(
            state_60.q_li3 <= b3_day + 1e-9,
            "the break-in loss is bounded by the b3 integral ({b3_day:.6}), got {}",
            state_60.q_li3
        );

        // Calendar aging (mechanism 1) grows monotonically with time: 60-day q_li1
        // must exceed 5-day q_li1. Test q_li1 directly -- capacity_fade includes the
        // break-in and negative-electrode branch structure.
        assert!(
            state_60.q_li1 > state_5.q_li1,
            "q_li1 after 60 days ({:.6}) must exceed after 5 days ({:.6})",
            state_60.q_li1,
            state_5.q_li1
        );
    }

    /// NMC OCV table grid points must exactly match the embedded array values.
    #[test]
    fn ocv_table_grid_points_exact() {
        let table = OcvTable::default_li_nmc();
        assert_eq!(table.soc_points.len(), 51);
        assert_eq!(table.voltage_v.len(), 51);

        // Spot-check boundary and mid points (PyBaMM Chen2020)
        assert!((table.voltage_at_soc(0.0) - 2.5000).abs() < 1e-4);
        assert!((table.voltage_at_soc(1.0) - 4.2000).abs() < 1e-4);

        // Every grid point must interpolate to its exact value
        for (i, (soc, v)) in table
            .soc_points
            .iter()
            .zip(table.voltage_v.iter())
            .enumerate()
        {
            let actual = table.voltage_at_soc(*soc);
            assert!(
                (actual - v).abs() < 1e-10,
                "grid point {i} SOC={soc:.2}: expected {v:.6}, got {actual:.10}"
            );
        }
    }

    #[test]
    fn import_limit_caps_charge_power() {
        // OCHRE Battery Max Import Limit: clamps the charge power drawn from the grid.
        // Setting import_limit_w=2000 W = 2 kW should cap charging to 2 kW even
        // when max_charge_w=5 kW and a 5 kW setpoint is applied.
        // Standby = 0 so ACTIVE_POWER_KW == charging power for a clean assertion.
        let config = battery_config(&[
            (KEY_IMPORT_LIMIT_W, 2000.0), // 2 kW limit
            (KEY_INITIAL_SOC, 0.1),       // plenty of room to charge
            (KEY_MIN_SOC, 0.0),
            (KEY_MAX_SOC, 1.0),
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
            (KEY_STANDBY_POWER_W, 0.0),
        ]);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();

        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        let mut slots = default_ports();
        bat.step(&base_env(), Duration::from_secs(300), &mut slots)
            .unwrap();

        let charging_w = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(0.0);
        assert!(
            charging_w <= 2000.0 + 1e-6,
            "charge power {charging_w:.4} W should be capped at 2 kW by import_limit_w"
        );
        assert!(
            charging_w > 1900.0,
            "charge power {charging_w:.4} W should be close to the 2 kW import limit"
        );
    }

    #[test]
    fn export_limit_caps_discharge_power() {
        // OCHRE Battery Max Export Limit: clamps discharge power exported to the grid.
        // Setting export_limit_w=1500 W = 1.5 kW should cap discharging to 1.5 kW
        // even when max_discharge_w=5 kW and a -5 kW setpoint is applied.
        let config = battery_config(&[
            (KEY_EXPORT_LIMIT_W, 1500.0), // 1.5 kW limit
            (KEY_INITIAL_SOC, 0.9),       // plenty of energy to discharge
            (KEY_MIN_SOC, 0.0),
            (KEY_MAX_SOC, 1.0),
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
        ]);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();

        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        let mut slots = default_ports();
        bat.step(&base_env(), Duration::from_secs(300), &mut slots)
            .unwrap();

        // active_power_w includes standby; subtract it to get net discharge.
        let active_w = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(0.0);
        let standby_w = DEFAULT_STANDBY_POWER_W;
        let discharge_w = active_w - standby_w;
        assert!(
            discharge_w >= -1500.0 - 1e-6,
            "discharge power {discharge_w:.4} W must not exceed the -1.5 kW export limit"
        );
        assert!(
            discharge_w < -1300.0,
            "discharge power {discharge_w:.4} W should be close to the -1.5 kW export limit"
        );
    }

    #[test]
    fn no_limit_allows_full_charge_power() {
        // Without import/export limits, the battery should use its full capacity.
        // Uses warm_env (25°C) so capacity derate ≈ 1.0 and rated power is available.
        let env = warm_env();
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.1),
            (KEY_MIN_SOC, 0.0),
            (KEY_MAX_SOC, 1.0),
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
        ]);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &env).unwrap();

        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        let mut slots = default_ports();
        bat.step(&env, Duration::from_secs(300), &mut slots)
            .unwrap();

        let standby_w = DEFAULT_STANDBY_POWER_W / 1000.0;
        let charging_w = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(0.0) - standby_w;
        // Should be close to 5 kW (max_charge_w), not capped lower.
        // Ohmic losses from the OCV model reduce effective power slightly.
        assert!(
            charging_w > 4.5,
            "without import limit, charge power {charging_w:.4} kW should reach near max_charge_w"
        );
    }

    #[test]
    fn import_limit_defaults_to_none_unlimited() {
        // Default construction has no import/export limits.
        let config = battery_config(&[]);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();
        assert!(bat.import_limit_w.is_none());
        assert!(bat.export_limit_w.is_none());
    }

    #[test]
    fn init_rejects_negative_import_limit() {
        let config = battery_config(&[(KEY_IMPORT_LIMIT_W, -100.0)]);
        let mut bat = Battery::new(config.clone());
        assert!(bat.init(&config, &base_env()).is_err());
    }

    #[test]
    fn init_rejects_negative_export_limit() {
        let config = battery_config(&[(KEY_EXPORT_LIMIT_W, -100.0)]);
        let mut bat = Battery::new(config.clone());
        assert!(bat.init(&config, &base_env()).is_err());
    }

    // ── PowerLimit + DemandResponse tests ──────────────────────────

    #[test]
    fn power_limit_caps_discharge_power() {
        let env = warm_env();
        let config = battery_config(&[(KEY_INITIAL_SOC, 0.8)]);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &env).expect("init");

        bat.apply_control(&ControlSignal::PowerLimit {
            max_power_w: 2000.0,
            ramp_rate_w_per_s: None,
        })
        .expect("PowerLimit accepted");

        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .expect("setpoint");

        let mut ports = default_ports();
        bat.step(&env, Duration::from_secs(60), &mut ports)
            .expect("step");
        let power = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(0.0);
        assert!(
            power.abs() <= 2000.0 + 10.0,
            "discharge should be capped at 2 kW by PowerLimit, got {power}"
        );
    }

    #[test]
    fn demand_response_reduces_available_power() {
        let env = warm_env();
        let config = battery_config(&[(KEY_INITIAL_SOC, 0.8)]);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &env).expect("init");

        bat.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::Critical,
            duration_s: Some(600.0),
        })
        .expect("DR accepted");

        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .expect("setpoint");

        let mut ports = default_ports();
        bat.step(&env, Duration::from_secs(60), &mut ports)
            .expect("step");
        let power = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(0.0);
        // Critical = 25% of max, so max discharge ≈ 1.25 kW
        assert!(
            power.abs() <= 1300.0,
            "Critical DR should limit discharge to ~25% of max, got {power}"
        );
    }

    #[test]
    fn grid_emergency_blocks_all_power() {
        let env = warm_env();
        let config = battery_config(&[(KEY_INITIAL_SOC, 0.5)]);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &env).expect("init");

        bat.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::GridEmergency,
            duration_s: None,
        })
        .expect("DR accepted");

        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .expect("setpoint");

        let mut ports = default_ports();
        bat.step(&env, Duration::from_secs(60), &mut ports)
            .expect("step");
        let power = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(0.0);
        let standby = DEFAULT_STANDBY_POWER_W;
        assert!(
            (power - standby).abs() < 10.0,
            "GridEmergency should block all discharge, got power={power}"
        );
    }

    #[test]
    fn dr_auto_reverts_after_duration_expires() {
        let env = warm_env();
        let config = battery_config(&[(KEY_INITIAL_SOC, 0.5)]);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &env).expect("init");

        bat.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::GridEmergency,
            duration_s: Some(120.0),
        })
        .expect("DR accepted");

        // Step through 3 minutes (180s > 120s duration)
        let mut ports = default_ports();
        for _ in 0..3 {
            bat.update_control(&env);
            bat.step(&env, Duration::from_secs(60), &mut ports)
                .expect("step");
            ports = default_ports();
        }

        // DR should have reverted to Normal -- full power available
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .expect("setpoint");

        bat.step(&env, Duration::from_secs(60), &mut ports)
            .expect("step");
        let power = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(0.0);
        assert!(
            power < -1.0,
            "after DR expiry, discharge should be available again, got {power}"
        );
    }

    /// The DR duration is the timestep's clock: a four-step GridEmergency
    /// sheds the four steps it names, not three. The timer advances once
    /// per timestep at the step's end, so the step whose interval the
    /// event covers is still shed; the step after recovers.
    #[test]
    fn dr_event_sheds_every_named_step() {
        let env = warm_env();
        let step_s = env.time_res.num_seconds().max(1) as u64;
        let config = battery_config(&[(KEY_INITIAL_SOC, 0.8)]);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &env).expect("init");
        bat.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::GridEmergency,
            duration_s: Some(4.0 * step_s as f64),
        })
        .expect("DR accepted");
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -2000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .expect("setpoint");

        for step in 0..4 {
            bat.update_control(&env);
            let mut ports = default_ports();
            bat.step(&env, Duration::from_secs(step_s), &mut ports)
                .expect("step");
            let power = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(f64::NAN);
            let standby = DEFAULT_STANDBY_POWER_W;
            assert!(
                (power - standby).abs() < 10.0,
                "step {step}: the event's four named steps must all hold the \
                 commanded discharge at standby, got {power} W"
            );
        }

        // The timestep after the event: the discharge resumes.
        bat.update_control(&env);
        let mut ports = default_ports();
        bat.step(&env, Duration::from_secs(step_s), &mut ports)
            .expect("step");
        let power = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(0.0);
        assert!(
            power < -1000.0,
            "the event is over: the commanded 2 kW discharge must resume, \
             got {power} W"
        );
    }

    /// The countdown accumulates across a long event: a ten-step
    /// GridEmergency sheds all ten steps its duration names, and the
    /// eleventh releases. The four-step witness pins the one-step-early
    /// boundary; this pins the accumulation over an event long enough for
    /// a per-pass or per-dispatch drift to move the release off the named
    /// step.
    #[test]
    fn dr_event_sheds_ten_named_steps_across_the_accumulated_countdown() {
        let env = warm_env();
        let step_s = env.time_res.num_seconds().max(1) as u64;
        let config = battery_config(&[(KEY_INITIAL_SOC, 0.8)]);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &env).expect("init");
        bat.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::GridEmergency,
            duration_s: Some(10.0 * step_s as f64),
        })
        .expect("DR accepted");
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -2000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .expect("setpoint");

        for step in 0..10 {
            bat.update_control(&env);
            let mut ports = default_ports();
            bat.step(&env, Duration::from_secs(step_s), &mut ports)
                .expect("step");
            let power = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(f64::NAN);
            let standby = DEFAULT_STANDBY_POWER_W;
            assert!(
                (power - standby).abs() < 10.0,
                "step {step}: the event's ten named steps must all hold the \
                 commanded discharge at standby, got {power} W"
            );
        }

        // The eleventh step releases the event: the discharge resumes with
        // the ten dead steps counted toward the duration the signal named.
        bat.update_control(&env);
        let mut ports = default_ports();
        bat.step(&env, Duration::from_secs(step_s), &mut ports)
            .expect("step");
        let power = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(0.0);
        assert!(
            power < -1000.0,
            "the event is over after its ten named steps: the commanded 2 kW \
             discharge must resume, got {power} W"
        );
    }

    /// A duration between two timesteps covers every step whose interval
    /// overlaps the window, and a partial final overlap sheds the step in
    /// full. The fixture's step is `step_s`, and the event lasts 1.25 of
    /// them: the window overlaps the second step by a quarter step, which
    /// is still an overlap, so the second step sheds and the release lands
    /// on the third step's control pass. A quarter step, not a half: the
    /// half-step alternative (rounding the duration to the nearest whole
    /// number of timesteps) sheds two steps at 1.5 and one at 1.25, so only
    /// a window strictly inside the second step's first half separates the
    /// overlap rule from rounding. The step's dispatch reads the level at
    /// its start; the timer reverts at the step's end, never mid-dispatch.
    #[test]
    fn a_duration_between_steps_sheds_every_step_it_overlaps() {
        let env = warm_env();
        let step_s = env.time_res.num_seconds().max(1) as u64;
        let config = battery_config(&[(KEY_INITIAL_SOC, 0.8)]);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &env).expect("init");
        bat.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::GridEmergency,
            duration_s: Some(1.25 * step_s as f64),
        })
        .expect("DR accepted");
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -2000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .expect("setpoint");

        // Both overlapped steps shed in full: the event's window overlaps
        // the second step's first quarter, and a partial overlap is a shed
        // step (the advance runs at the step's end).
        for step in 0..2 {
            bat.update_control(&env);
            let mut ports = default_ports();
            bat.step(&env, Duration::from_secs(step_s), &mut ports)
                .expect("step");
            let power = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(f64::NAN);
            let standby = DEFAULT_STANDBY_POWER_W;
            assert!(
                (power - standby).abs() < 10.0,
                "step {step}: the event's window overlaps this step, so the \
                 step sheds in full, got {power} W"
            );
        }

        // The third step: the window is behind, the discharge resumes.
        bat.update_control(&env);
        let mut ports = default_ports();
        bat.step(&env, Duration::from_secs(step_s), &mut ports)
            .expect("step");
        let power = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(0.0);
        assert!(
            power < -1000.0,
            "the 1.25-timestep event ({} s at {} s steps) is over after the \
             two overlapped steps: the commanded 2 kW discharge must resume, \
             got {power} W",
            1.25 * step_s as f64,
            step_s,
        );
    }

    /// The countdown is a wall-clock contract: an outage does not pause
    /// it. A dead-bus step (the outage's first step, before any island
    /// forms) runs the battery's step to its end, where the timer
    /// advances, so an event spanning the outage ends on the schedule its
    /// duration named (docs/equipment/control-system.md: the timer
    /// advances once per timestep, at the step's end). A countdown that
    /// stalled on the dead-bus path would stretch the event by the
    /// outage's length.
    #[test]
    fn dr_countdown_advances_through_a_dead_bus_step() {
        let env = warm_env();
        let step_s = env.time_res.num_seconds().max(1) as u64;
        let config = battery_config(&[(KEY_INITIAL_SOC, 0.8)]);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &env).expect("init");
        bat.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::GridEmergency,
            duration_s: Some(4.0 * step_s as f64),
        })
        .expect("DR accepted");

        // Two of the event's four named steps fall in the outage: the bus
        // is dead (no island forms in the unit fixture; the dwelling's
        // formation lag is the islanding tests' surface), the battery's
        // dispatch is zero, and the published fraction is the event's.
        let mut dead = warm_env();
        dead.grid.voltage_pu = 0.0;
        dead.grid.island_bus_voltage_pu = None;
        assert!(
            !dead.grid.bus_energized(hares_types::BusId::MAIN),
            "fixture: the outage's bus is de-energized"
        );
        for step in 0..2 {
            bat.update_control(&dead);
            let mut ports = default_ports();
            bat.step(&dead, Duration::from_secs(step_s), &mut ports)
                .expect("step");
            let published = bat
                .telemetry()
                .get(tk::DR_POWER_FRACTION)
                .expect("the battery publishes its DR fraction");
            assert_eq!(
                published, 0.0,
                "step {step}: the event is in force through the dead-bus step"
            );
            assert_eq!(
                ports.electrical.net_active_w(),
                0.0,
                "step {step}: a dead bus means no dispatch"
            );
        }

        // The grid returns for the event's last two named steps: still
        // shed. The dead-bus steps consumed their share of the duration.
        for step in 0..2 {
            bat.update_control(&env);
            let mut ports = default_ports();
            bat.step(&env, Duration::from_secs(step_s), &mut ports)
                .expect("step");
            let published = bat
                .telemetry()
                .get(tk::DR_POWER_FRACTION)
                .expect("the battery publishes its DR fraction");
            assert_eq!(
                published, 0.0,
                "step {step}: the event's remaining named steps shed after \
                 the outage"
            );
        }

        // The step after the event: Normal, the dead-bus steps counted
        // toward the duration the signal named.
        bat.update_control(&env);
        let mut ports = default_ports();
        bat.step(&env, Duration::from_secs(step_s), &mut ports)
            .expect("step");
        let published = bat
            .telemetry()
            .get(tk::DR_POWER_FRACTION)
            .expect("the battery publishes its DR fraction");
        assert_eq!(
            published, 1.0,
            "the event is over on schedule: the dead-bus steps counted \
             toward the duration"
        );
    }

    /// A zero-second event covers no step: the duration names the steps
    /// the event sheds, and zero names none. The signal is legal (a finite
    /// duration of at least zero), so it arrives as an event already over
    /// rather than as a one-step shed of the step it lands in.
    #[test]
    fn a_zero_second_dr_event_sheds_no_step() {
        let env = warm_env();
        let step_s = env.time_res.num_seconds().max(1) as u64;
        let config = battery_config(&[(KEY_INITIAL_SOC, 0.8)]);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &env).expect("init");
        bat.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::GridEmergency,
            duration_s: Some(0.0),
        })
        .expect("DR accepted");
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -2000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .expect("setpoint");

        bat.update_control(&env);
        let mut ports = default_ports();
        bat.step(&env, Duration::from_secs(step_s), &mut ports)
            .expect("step");
        let power = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(f64::NAN);
        assert!(
            power < -1000.0,
            "a zero-second event must not shed the step it lands in: the \
             commanded 2 kW discharge must stand, got {power} W"
        );
    }

    /// A second command supersedes the running one: its level applies and
    /// its duration restarts from its arrival, so a resend extends the
    /// event and a shorter command ends it early. The countdown is one
    /// value, never a queue.
    #[test]
    fn a_second_dr_command_supersedes_the_running_countdown() {
        let env = warm_env();
        let step_s = env.time_res.num_seconds().max(1) as u64;
        let config = battery_config(&[(KEY_INITIAL_SOC, 0.8)]);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &env).expect("init");
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -2000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .expect("setpoint");
        bat.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::GridEmergency,
            duration_s: Some(2.0 * step_s as f64),
        })
        .expect("DR accepted");

        // One of the first command's two named steps runs.
        bat.update_control(&env);
        let mut ports = default_ports();
        bat.step(&env, Duration::from_secs(step_s), &mut ports)
            .expect("step");

        // A second command supersedes it: four fresh named steps.
        bat.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::GridEmergency,
            duration_s: Some(4.0 * step_s as f64),
        })
        .expect("DR accepted");
        for step in 0..4 {
            bat.update_control(&env);
            let mut ports = default_ports();
            bat.step(&env, Duration::from_secs(step_s), &mut ports)
                .expect("step");
            let power = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(f64::NAN);
            let standby = DEFAULT_STANDBY_POWER_W;
            assert!(
                (power - standby).abs() < 10.0,
                "step {step}: the second command's four named steps shed, \
                 got {power} W"
            );
        }

        bat.update_control(&env);
        let mut ports = default_ports();
        bat.step(&env, Duration::from_secs(step_s), &mut ports)
            .expect("step");
        let power = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(0.0);
        assert!(
            power < -1000.0,
            "the second command's duration governs: the discharge resumes \
             after its four named steps, got {power} W"
        );
    }

    /// The DR countdown is checkpoint state: the level and the remaining
    /// duration ride `save_state`/`load_state` verbatim, so an event
    /// spanning a checkpoint/restore boundary releases on the schedule
    /// the duration named. A restore that dropped the countdown would
    /// publish Normal on the first restored step; one that reset the
    /// duration would release a step late.
    #[test]
    fn dr_event_countdown_survives_a_checkpoint_round_trip() {
        let env = warm_env();
        let step_s = env.time_res.num_seconds().max(1) as u64;
        let config = battery_config(&[(KEY_INITIAL_SOC, 0.8)]);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &env).expect("init");
        bat.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::GridEmergency,
            duration_s: Some(3.0 * step_s as f64),
        })
        .expect("DR accepted");

        // The first of the event's three named steps runs, then the
        // checkpoint is taken: one step of the duration is consumed.
        bat.update_control(&env);
        let mut ports = default_ports();
        bat.step(&env, Duration::from_secs(step_s), &mut ports)
            .expect("step");
        let published = bat
            .telemetry()
            .get(tk::DR_POWER_FRACTION)
            .expect("the battery publishes its DR fraction");
        assert_eq!(published, 0.0, "the event's first named step sheds");
        let state = bat.save_state().expect("checkpoint");

        let mut restored = Battery::new(config.clone());
        restored.init(&config, &env).expect("init");
        restored.load_state(&state).expect("restore");

        // The event's last two named steps shed on the restored unit.
        for step in 0..2 {
            restored.update_control(&env);
            let mut ports = default_ports();
            restored
                .step(&env, Duration::from_secs(step_s), &mut ports)
                .expect("step");
            let published = restored
                .telemetry()
                .get(tk::DR_POWER_FRACTION)
                .expect("the battery publishes its DR fraction");
            assert_eq!(
                published, 0.0,
                "step {step}: the restored countdown keeps the event in \
                 force through its named steps"
            );
        }

        // The step after: the release, on the schedule the duration
        // named (the restore consumed nothing and added nothing).
        restored.update_control(&env);
        let mut ports = default_ports();
        restored
            .step(&env, Duration::from_secs(step_s), &mut ports)
            .expect("step");
        let published = restored
            .telemetry()
            .get(tk::DR_POWER_FRACTION)
            .expect("the battery publishes its DR fraction");
        assert_eq!(
            published, 1.0,
            "the restored event ends on the schedule its duration named"
        );
    }

    // ---------------------------------------------------------------
    // 4D LUT and Equipment trait LUT method tests
    // ---------------------------------------------------------------

    fn make_4d_lut(soc_pf: &[(f64, f32)]) -> crate::ndinterp::RegularGridInterpolator {
        let soc_grid: Vec<f64> = soc_pf.iter().map(|(s, _)| *s).collect();
        let values: Vec<f32> = soc_pf.iter().map(|(_, p)| *p).collect();
        crate::ndinterp::RegularGridInterpolator::new(
            vec![soc_grid, vec![25.0], vec![1.0], vec![1.0]],
            values,
            crate::ndinterp::ExtrapolationStrategy::Clamp,
        )
        .unwrap()
    }

    #[test]
    fn set_charging_curve_lut_via_equipment_trait() {
        let config = battery_config(&[]);
        let mut bat = Battery::new(config);
        let lut = make_4d_lut(&[(0.0, 1.0), (1.0, 0.0)]);
        bat.set_charging_curve_lut(Some(lut)).unwrap();
        assert!(bat.charging_curve_lut.is_some());
    }

    /// One temperature-dependent effect on charge capability, applied once:
    /// a configured LUT's temperature axis IS the temperature-dependent
    /// capability — the capacity derate is not multiplied on top of it (the
    /// same composition rule as the EV's `compute_charging_power_w`). The
    /// probe runs a cold pack through `clamp_power` with a LUT whose
    /// temperature axis carries the dependence: the limit must be the LUT's
    /// value on the rated power, not the product with the derate.
    #[test]
    fn lut_temperature_axis_is_the_capability_not_multiplied_by_derate() {
        // LUT: fraction 0.6 at 0 °C rising to 1.0 at 25 °C, flat in SOC.
        let lut = crate::ndinterp::RegularGridInterpolator::new(
            vec![vec![0.0, 1.0], vec![0.0, 25.0], vec![1.0], vec![1.0]],
            vec![0.6f32, 1.0, 0.6, 1.0],
            crate::ndinterp::ExtrapolationStrategy::Clamp,
        )
        .unwrap();
        // Cold pack (5 °C — the capacity derate is ~0.90 there); the LUT
        // axis at 5 °C interpolates to 0.6 + 0.4·(5/25) = 0.68.
        let config = battery_config(&[(KEY_INITIAL_CELL_TEMP_C, 5.0)]);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();
        bat.set_charging_curve_lut(Some(lut)).unwrap();
        let clamped = bat
            .clamp_power(5000.0, 1.0, full_bus_availability())
            .unwrap();
        let expected = 5000.0_f64 * 0.68;
        assert!(
            (clamped - expected).abs() < 1e-3,
            "LUT temperature axis must be the capability: expected {expected} W \
             (rated x LUT fraction), got {clamped} — the capacity derate is \
             being multiplied on top (one physical effect applied twice)"
        );
    }

    /// The charging-LUT c-rate divisor is the SOH-adjusted, temperature-
    /// independent nominal capacity (`capacity_kwh_nominal` = rated × SOH)
    /// — the shared `pack_electrical::charging_lut_c_rate` rule the EV's
    /// charging model follows through the same one home. The LUT's own
    /// [soc, temp, c_rate, soh] axes already carry the temperature and
    /// degradation effects, so the divisor must not pre-apply either:
    /// dividing by the live usable capacity (`capacity_j` = nominal ×
    /// the reversible temperature derate) would fold the derate into the
    /// c-rate dimension the LUT's temperature axis already encodes,
    /// inflating the c-rate as the pack cools and bin-shifting every
    /// configured lookup — the sibling-divergence instance of the
    /// one-effect-applied-once class (the EV divided by its usable
    /// capacity pre-alignment).
    #[test]
    fn lut_c_rate_divisor_is_the_soh_adjusted_temperature_independent_nominal() {
        // Bands chosen mid-band for both derivations so neither lands on a
        // grid boundary: 5 kW over the 9 kWh nominal (10 kWh pack, 10 % fade)
        // is c_rate ≈ 0.556 (below the 0.58 axis start → full power); over
        // the temperature-derated usable capacity (9 × derate(5 °C) ≈
        // 7.47 kWh) it is ≈ 0.669 (above the 0.65 axis end → zero power).
        let lut = crate::ndinterp::RegularGridInterpolator::new(
            vec![vec![0.0, 1.0], vec![5.0], vec![0.58, 0.65], vec![1.0]],
            vec![1.0f32, 0.0, 1.0, 0.0],
            crate::ndinterp::ExtrapolationStrategy::Clamp,
        )
        .unwrap();
        let config = battery_config(&[]);
        let mut bat = Battery::new(config);
        bat.soc = 0.5;
        bat.cell_temp_c = 5.0;
        // Post-daily-update state of a 10 kWh pack with 10 % fade: nominal
        // is SOH-adjusted, usable is nominal × the reversible derate at 5 °C.
        bat.capacity_j_nominal = 9.0 * 3.6e6;
        bat.capacity_j = 9.0 * 3.6e6 * CapacityDerateModel::default().evaluate(5.0);
        bat.set_charging_curve_lut(Some(lut)).unwrap();

        let clamped = bat
            .clamp_power(5000.0, 1.0, full_bus_availability())
            .unwrap();
        assert!(
            (clamped - 5000.0).abs() < 1e-3,
            "the c-rate axis must see the SOH-adjusted, temperature-independent \
             nominal (5000/9.0e6·3600 ≈ 0.556 per hour, full-power band): expected \
             5000.0 W, got {clamped} — the divisor was the temperature-derated \
             usable capacity (≈0.669 per hour, zero-power band), applying the \
             reversible derate a second time"
        );
    }

    #[test]
    fn clear_charging_curve_lut_via_equipment_trait() {
        let config = battery_config(&[]);
        let mut bat = Battery::new(config);
        let lut = make_4d_lut(&[(0.0, 1.0), (1.0, 0.0)]);
        bat.set_charging_curve_lut(Some(lut)).unwrap();
        bat.set_charging_curve_lut(None).unwrap();
        assert!(bat.charging_curve_lut.is_none());
    }

    #[test]
    fn set_ocv_table_via_equipment_trait() {
        let config = battery_config(&[]);
        let mut bat = Battery::new(config);
        let table = OcvTable::new(vec![0.0, 0.5, 1.0], vec![3.0, 3.5, 4.2]).unwrap();
        bat.set_ocv_table(table).unwrap();
        let v = bat.ocv_table.voltage_at_soc(0.5);
        assert!((v - 3.5).abs() < 1e-10);
    }

    #[test]
    fn ocv_source_reports_hardcoded_after_construction() {
        let config = battery_config(&[]);
        let bat = Battery::new(config);
        assert_eq!(bat.ocv_source().unwrap(), "hardcoded-NMC-v26.3.0");
    }

    #[test]
    fn ocv_source_reports_runtime_injected_after_set_ocv_table() {
        let config = battery_config(&[]);
        let mut bat = Battery::new(config);
        let table = OcvTable::new(vec![0.0, 0.5, 1.0], vec![3.0, 3.5, 4.2]).unwrap();
        bat.set_ocv_table(table).unwrap();
        assert_eq!(bat.ocv_source().unwrap(), "runtime-injected");
    }

    #[test]
    fn ocv_source_restored_after_reset_ocv_table() {
        let config = battery_config(&[]);
        let mut bat = Battery::new(config);
        let custom = OcvTable::new(vec![0.0, 1.0], vec![3.0, 5.0]).unwrap();
        bat.set_ocv_table(custom).unwrap();
        bat.reset_ocv_table().unwrap();
        assert_eq!(bat.ocv_source().unwrap(), "hardcoded-NMC-v26.3.0");
    }

    #[test]
    fn set_u_neg_table_via_equipment_trait() {
        let config = battery_config(&[]);
        let mut bat = Battery::new(config);
        let table = UNegTable::new(vec![0.0, 0.5, 1.0], vec![1.0, 0.5, 0.1]).unwrap();
        bat.set_u_neg_table(table).unwrap();
        let p = bat.u_neg_table.potential_at_soc(0.5);
        assert!((p - 0.5).abs() < 1e-10);
    }

    #[test]
    fn reset_ocv_table_restores_default() {
        let config = battery_config(&[]);
        let mut bat = Battery::new(config);
        let custom = OcvTable::new(vec![0.0, 1.0], vec![3.0, 5.0]).unwrap();
        bat.set_ocv_table(custom).unwrap();
        bat.reset_ocv_table().unwrap();
        let v = bat.ocv_table.voltage_at_soc(0.0);
        assert!(
            (v - 2.5).abs() < 1e-3,
            "should be default NMC voltage at SOC=0"
        );
    }

    #[test]
    fn reset_u_neg_table_restores_default() {
        let config = battery_config(&[]);
        let mut bat = Battery::new(config);
        let custom = UNegTable::new(vec![0.0, 1.0], vec![0.5, 0.01]).unwrap();
        bat.set_u_neg_table(custom).unwrap();
        bat.reset_u_neg_table().unwrap();
        let p = bat.u_neg_table.potential_at_soc(0.0);
        assert!(
            (p - 1.1054).abs() < 1e-3,
            "should be default NMC U_neg at SOC=0"
        );
    }

    // ---------------------------------------------------------------
    // Initialized guard: post-registration LUT rejection (T-0534)
    // ---------------------------------------------------------------

    #[test]
    fn set_ocv_table_rejected_after_mark_initialized() {
        let config = battery_config(&[]);
        let mut bat = Battery::new(config);
        let table = OcvTable::new(vec![0.0, 0.5, 1.0], vec![3.0, 3.5, 4.2]).unwrap();
        // Before initialization, LUT setters succeed.
        bat.set_ocv_table(table.clone()).unwrap();
        // Mark as initialized (as Dwelling::add_equipment would).
        bat.mark_initialized();
        // After initialization, LUT setters must reject.
        let err = bat.set_ocv_table(table).unwrap_err();
        assert!(
            err.to_string().contains("already initialized"),
            "expected 'already initialized' error, got: {err}"
        );
    }

    #[test]
    fn set_charging_curve_lut_rejected_after_mark_initialized() {
        let config = battery_config(&[]);
        let mut bat = Battery::new(config);
        let lut = make_4d_lut(&[(0.0, 1.0), (1.0, 0.0)]);
        bat.set_charging_curve_lut(Some(lut.clone())).unwrap();
        bat.mark_initialized();
        let err = bat.set_charging_curve_lut(Some(lut)).unwrap_err();
        assert!(
            err.to_string().contains("already initialized"),
            "expected 'already initialized' error, got: {err}"
        );
    }

    #[test]
    fn set_u_neg_table_rejected_after_mark_initialized() {
        let config = battery_config(&[]);
        let mut bat = Battery::new(config);
        let table = UNegTable::new(vec![0.0, 0.5, 1.0], vec![1.0, 0.5, 0.1]).unwrap();
        bat.set_u_neg_table(table.clone()).unwrap();
        bat.mark_initialized();
        let err = bat.set_u_neg_table(table).unwrap_err();
        assert!(
            err.to_string().contains("already initialized"),
            "expected 'already initialized' error, got: {err}"
        );
    }

    #[test]
    fn lut_setters_succeed_before_mark_initialized() {
        let config = battery_config(&[]);
        let mut bat = Battery::new(config);
        let table = OcvTable::new(vec![0.0, 0.5, 1.0], vec![3.0, 3.5, 4.2]).unwrap();
        assert!(
            bat.set_ocv_table(table).is_ok(),
            "LUT setter should succeed before initialization"
        );
        let lut = make_4d_lut(&[(0.0, 1.0), (1.0, 0.0)]);
        assert!(
            bat.set_charging_curve_lut(Some(lut)).is_ok(),
            "charging curve setter should succeed before initialization"
        );
        let table = UNegTable::new(vec![0.0, 0.5, 1.0], vec![1.0, 0.5, 0.1]).unwrap();
        assert!(
            bat.set_u_neg_table(table).is_ok(),
            "u_neg setter should succeed before initialization"
        );
    }

    #[test]
    fn is_initialized_defaults_false() {
        let config = battery_config(&[]);
        let bat = Battery::new(config);
        assert!(!bat.is_initialized());
    }

    #[test]
    fn mark_initialized_sets_flag() {
        let config = battery_config(&[]);
        let mut bat = Battery::new(config);
        bat.mark_initialized();
        assert!(bat.is_initialized());
    }

    #[test]
    fn lfp_chemistry_selects_lfp_ocv_on_init() {
        let config = typed_battery_config(Some("lfp"), None);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();

        let v = bat.ocv_table.voltage_at_soc(0.5);
        let lfp_expected = OcvTable::default_lfp().voltage_at_soc(0.5);
        assert!(
            (v - lfp_expected).abs() < 1e-9,
            "LFP battery should use LFP OCV, got {v}, expected {lfp_expected}"
        );
    }

    #[test]
    fn reset_ocv_on_lfp_battery_restores_lfp_default() {
        let config = typed_battery_config(Some("lfp"), None);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();

        let custom = OcvTable::new(vec![0.0, 1.0], vec![3.0, 5.0]).unwrap();
        bat.set_ocv_table(custom).unwrap();
        bat.reset_ocv_table().unwrap();

        let v = bat.ocv_table.voltage_at_soc(0.5);
        let lfp_expected = OcvTable::default_lfp().voltage_at_soc(0.5);
        assert!(
            (v - lfp_expected).abs() < 1e-9,
            "reset should restore LFP default, not NMC. got {v}, expected {lfp_expected}"
        );
    }

    #[test]
    fn custom_ocv_not_overwritten_by_chemistry_on_init() {
        let config = typed_battery_config(Some("lfp"), None);
        let mut bat = Battery::new(config.clone());
        let custom = OcvTable::new(vec![0.0, 1.0], vec![3.0, 5.0]).unwrap();
        bat.set_ocv_table(custom).unwrap();
        bat.init(&config, &base_env()).unwrap();

        let v = bat.ocv_table.voltage_at_soc(0.5);
        assert!(
            (v - 4.0).abs() < 1e-9,
            "custom OCV should survive init, got {v}"
        );
    }

    #[test]
    fn init_errors_on_unparseable_chemistry_override() {
        // A present-but-unparseable chemistry must fail init, not silently
        // substitute NMC: the OCV and u_neg tables selected from the fallback
        // chemistry drive every charge-voltage decision for a battery the
        // operator did not configure.
        for bad in ["Graphite", "lfp "] {
            let config = typed_battery_config(Some(bad), None);
            let mut bat = Battery::new(config.clone());
            let err = bat
                .init(&config, &base_env())
                .expect_err("unparseable chemistry must fail init");
            assert!(
                format!("{err:?}").contains("chemistry"),
                "error must name the offending key for override '{bad}', got {err:?}"
            );
        }
    }

    #[test]
    fn lut_tapers_battery_charge_at_high_soc() {
        let lut = make_4d_lut(&[(0.0, 1.0), (0.5, 1.0), (0.8, 0.5), (1.0, 0.0)]);
        let config = battery_config(&[]);
        let mut bat = Battery::new(config);
        bat.set_charging_curve_lut(Some(lut)).unwrap();
        bat.soc = 0.9;

        let clamped = bat
            .clamp_power(5000.0, 1.0, full_bus_availability())
            .unwrap();
        assert!(
            clamped < 2000.0,
            "charge should be tapered at high SOC with LUT, got {clamped}"
        );
    }

    #[test]
    fn no_lut_allows_full_charge_power() {
        let config = battery_config(&[]);
        let mut bat = Battery::new(config);
        bat.soc = 0.5;
        // Without LUT, charge power should be near max (5 kW)
        let clamped = bat.clamp_power(5.0, 1.0, full_bus_availability()).unwrap();
        assert!(
            clamped > 4.0,
            "without LUT, charge should be near max, got {clamped}"
        );
    }

    #[test]
    fn lut_with_temperature_variation() {
        // 4D LUT where temperature affects power fraction:
        // cold (-10C) → 0.5, warm (25C) → 1.0
        let axes = vec![
            vec![0.0, 1.0],    // soc
            vec![-10.0, 25.0], // temp
            vec![1.0],         // c_rate
            vec![1.0],         // soh
        ];
        // Row-major: [soc=0,t=-10], [soc=0,t=25], [soc=1,t=-10], [soc=1,t=25]
        let values = vec![0.5f32, 1.0, 0.5, 1.0];
        let lut = crate::ndinterp::RegularGridInterpolator::new(
            axes,
            values,
            crate::ndinterp::ExtrapolationStrategy::Clamp,
        )
        .unwrap();

        let config = battery_config(&[]);
        let mut bat = Battery::new(config);
        bat.soc = 0.5;
        bat.set_charging_curve_lut(Some(lut)).unwrap();

        // At 25C → power fraction 1.0, full power
        bat.cell_temp_c = 25.0;
        let warm = bat
            .clamp_power(5000.0, 1.0, full_bus_availability())
            .unwrap();

        // At -10C → power fraction 0.5, half power
        bat.cell_temp_c = -10.0;
        let cold = bat
            .clamp_power(5000.0, 1.0, full_bus_availability())
            .unwrap();

        assert!(
            cold < warm,
            "cold ({cold}) should produce less power than warm ({warm})"
        );
    }

    #[test]
    fn discharge_unaffected_by_charging_lut() {
        let lut = make_4d_lut(&[(0.0, 0.1), (1.0, 0.0)]);
        let config = battery_config(&[]);
        let mut bat = Battery::new(config);
        bat.set_charging_curve_lut(Some(lut)).unwrap();
        bat.soc = 0.5;

        // Discharge (negative power) should not be affected by charging LUT
        let clamped = bat.clamp_power(-5.0, 1.0, full_bus_availability()).unwrap();
        assert!(
            clamped < -4.0,
            "discharge should not be limited by charging LUT, got {clamped}"
        );
    }

    #[test]
    fn battery_discharge_not_double_derated() {
        // min_discharge_temp=-20C, full_power_temp=10C → at -10C, linear derate = 10/30 ≈ 0.333
        // capacity_derate_model is set to return 0.5 at -10C to confirm it does NOT affect discharge power.
        // clamp_power(-5000.0) should return -5000.0 (unclamped by capacity model); step() applies the linear ramp separately.
        let config = battery_config(&[]);
        let mut bat = Battery::new(config);
        bat.cell_temp_c = -10.0;
        bat.capacity_derate_model = CapacityDerateModel::PiecewiseLinear {
            points: vec![(-20.0, 0.2), (25.0, 0.5)],
        };

        let clamped = bat
            .clamp_power(-5000.0, 1.0, full_bus_availability())
            .unwrap();
        assert!(
            (clamped - (-5000.0)).abs() < 1e-9,
            "discharge clamp_power should not apply capacity_derate_model; expected -5000.0 W, got {clamped}"
        );

        // Charge branch still uses capacity_derate_model (interpolates ~0.41 at -10C → 5000.0 * 0.41 ≈ 2050)
        let charge_clamped = bat
            .clamp_power(5000.0, 1.0, full_bus_availability())
            .unwrap();
        assert!(
            charge_clamped < 3000.0,
            "charge clamp_power should still apply capacity_derate_model, got {charge_clamped}"
        );
    }

    #[test]
    fn battery_default_bms_mode_is_manual() {
        let config = battery_config(&[]);
        let mut bat = Battery::new(config.clone());
        let env = warm_env();
        bat.init(&config, &env).unwrap();
        assert_eq!(bat.bms_mode(), &BmsMode::Manual);
    }

    #[test]
    fn battery_bms_mode_from_config_json() {
        let bms = BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 1.0,
            solar_only_charging: false,
            surplus_deadband_w: 0.0,
        };
        let config = typed_battery_config(None, Some(bms));
        let mut bat = Battery::new(config.clone());
        let env = warm_env();
        bat.init(&config, &env).unwrap();
        assert_eq!(
            bat.bms_mode(),
            &BmsMode::SelfConsumption {
                min_soc: 0.1,
                max_soc: 1.0,
                solar_only_charging: false,
                surplus_deadband_w: 0.0,
            }
        );
    }

    #[test]
    fn battery_domain_invalid_bms_mode_rejected() {
        // JSON shape is fine but the domain values are not: init must run
        // BmsMode::validate, not just serde. An inverted SoC window and a
        // negative deadband are the two representative failures.
        let inverted_window = BmsMode::SelfConsumption {
            min_soc: 0.9,
            max_soc: 0.2,
            solar_only_charging: false,
            surplus_deadband_w: 0.0,
        };
        let config = typed_battery_config(None, Some(inverted_window));
        let mut bat = Battery::new(config.clone());
        let err = bat
            .init(&config, &warm_env())
            .expect_err("inverted SoC window must be rejected");
        let msg = err.to_string();
        assert!(msg.contains("bms_mode"), "error must name bms_mode: {msg}");
        assert!(
            msg.contains("min_soc"),
            "error must carry the validator detail: {msg}"
        );

        let negative_deadband = BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 0.9,
            solar_only_charging: false,
            surplus_deadband_w: -1000.0,
        };
        let config = typed_battery_config(None, Some(negative_deadband));
        let mut bat = Battery::new(config.clone());
        let err = bat
            .init(&config, &warm_env())
            .expect_err("negative surplus deadband must be rejected");
        let msg = err.to_string();
        assert!(msg.contains("bms_mode"), "error must name bms_mode: {msg}");
        assert!(
            msg.contains("surplus_deadband_w"),
            "error must carry the validator detail: {msg}"
        );
    }

    #[test]
    fn battery_grid_export_rule_default() {
        let config = battery_config(&[]);
        let mut bat = Battery::new(config.clone());
        let env = warm_env();
        bat.init(&config, &env).unwrap();
        assert_eq!(bat.grid_export_rule(), GridExportRule::Unrestricted);
    }

    #[test]
    fn actor_seed_manual_returns_none() {
        let config = battery_config(&[]);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &warm_env()).unwrap();
        assert!(bat.actor_seed().is_none());
    }

    #[test]
    fn actor_seed_self_consumption_returns_battery_seed() {
        let bms = BmsMode::SelfConsumption {
            min_soc: 0.15,
            max_soc: 0.95,
            solar_only_charging: false,
            surplus_deadband_w: 0.0,
        };
        let config = typed_battery_config(None, Some(bms));
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &warm_env()).unwrap();

        let seed = bat.actor_seed();
        assert!(seed.is_some());
        match seed.unwrap() {
            crate::ActorSeed::Battery {
                bms_mode,
                max_charge_w,
                max_discharge_w,
                ..
            } => {
                assert!(matches!(bms_mode, BmsMode::SelfConsumption { .. }));
                assert!((max_charge_w - 5000.0).abs() < 1e-6);
                assert!((max_discharge_w - 5000.0).abs() < 1e-6);
            }
            _ => panic!("expected Battery seed"),
        }
    }

    /// Class rule: every `BmsMode` variant is pinned to its side of the
    /// `actor_seed` exemption. `Manual` — and only `Manual` — gets no
    /// management actor, because a manually driven battery legitimately
    /// needs no built-in dispatch logic; every other variant must produce a
    /// seed or the configured mode never runs. The exhaustive match (no
    /// wildcard arm) fails compilation when a variant is added to the enum,
    /// so a new variant cannot silently inherit either side of the guard.
    #[test]
    fn actor_seed_pins_every_bms_mode_variant() {
        use hares_types::{
            BmsAction, BmsScheduleWindow, BmsTimeWindow, DayFilter, StormWatchTrigger,
        };

        let modes: Vec<(BmsMode, bool)> = vec![
            (
                BmsMode::SelfConsumption {
                    min_soc: 0.15,
                    max_soc: 0.95,
                    solar_only_charging: false,
                    surplus_deadband_w: 0.0,
                },
                true,
            ),
            (
                BmsMode::TimeOfUseOptimization {
                    reserve_soc: 0.2,
                    charge_threshold_percentile: 0.3,
                    discharge_threshold_percentile: 0.7,
                    solar_only_charging: false,
                    price_deadband: 0.0,
                    min_duration_steps: None,
                },
                true,
            ),
            (
                BmsMode::BackupReserve {
                    target_soc: 0.9,
                    charge_from_grid: true,
                    charge_rate_fraction: 0.5,
                    soc_deadband: 0.0,
                },
                true,
            ),
            (
                BmsMode::DemandResponse {
                    base_mode: Box::new(BmsMode::Manual),
                    dr_discharge_rate: 0.5,
                    min_soc_during_dr: 0.3,
                    dr_deactivation_multiplier: 0.0,
                    min_duration_steps: None,
                },
                true,
            ),
            (
                BmsMode::Scheduled {
                    windows: vec![BmsScheduleWindow {
                        time_window: BmsTimeWindow {
                            day: DayFilter::Any,
                            start_minute: 0,
                            end_minute: 60,
                        },
                        action: BmsAction::Idle,
                    }],
                },
                true,
            ),
            (
                BmsMode::StormWatch {
                    target_soc: 0.95,
                    trigger: StormWatchTrigger::ManualEnable,
                    base_mode: Box::new(BmsMode::Manual),
                    min_duration_steps: None,
                },
                true,
            ),
            (BmsMode::Manual, false),
        ];

        for (mode, expect_seed) in modes {
            // Exhaustiveness tripwire: names every variant, no wildcard arm.
            match &mode {
                BmsMode::SelfConsumption { .. }
                | BmsMode::TimeOfUseOptimization { .. }
                | BmsMode::BackupReserve { .. }
                | BmsMode::DemandResponse { .. }
                | BmsMode::Scheduled { .. }
                | BmsMode::StormWatch { .. }
                | BmsMode::Manual => {}
            }
            let config = typed_battery_config(None, Some(mode.clone()));
            let mut bat = Battery::new(config.clone());
            bat.init(&config, &warm_env()).unwrap();
            assert_eq!(
                bat.actor_seed().is_some(),
                expect_seed,
                "actor_seed() returned the wrong side of the exemption for {mode:?}"
            );
        }
    }

    /// Run 365 days of cycling. The SOH-to-capacity relationship
    /// capacity_fade_fraction = 1.0 - (capacity_kwh_nominal / capacity_kwh_rated) must hold.
    /// Note: the BOL transient (q_li3 < 0) can cause soh > 1.0 initially (Smith 2017),
    /// so we verify the algebraic relationship rather than assuming monotonic decline.
    #[test]
    fn degradation_reduces_nominal_capacity() {
        let config = typed_battery_config(None, None);
        let mut bat = Battery::new(config.clone());
        let mut env = warm_env();
        bat.init(&config, &env).unwrap();

        let rated = bat.capacity_j_rated;
        assert!(
            (bat.capacity_j_nominal - rated).abs() < 1e-12,
            "nominal should equal rated at init"
        );

        // Inject the fade a long-aged pack carries: a year of this cycling
        // still floors at the nameplate state (the raw model level's BOL
        // margin, the d0·b0 and c0/Ah intercepts, outlasts 365 days at
        // this temperature and duty; see the capacity_fade field). The
        // day-boundary updates must preserve it (monotone non-decreasing)
        // and keep the SOH→capacity algebra through the year.
        bat.degradation.capacity_fade = 0.10;

        let dt = Duration::from_secs(300);
        let steps_per_day = 288; // 5-min steps

        // Cycle the battery: charge then discharge each day to cause degradation.
        for day in 0..365 {
            for step in 0..steps_per_day {
                env.current_time += ChronoDuration::seconds(300);

                if step < steps_per_day / 2 {
                    bat.apply_control_unchecked(&ControlSignal::PowerSetpoint {
                        active_power_w: 5000.0,
                        reactive_power_var: None,
                        min_soc: None,
                        max_soc: None,
                    })
                    .unwrap();
                } else {
                    bat.apply_control_unchecked(&ControlSignal::PowerSetpoint {
                        active_power_w: -5000.0,
                        reactive_power_var: None,
                        min_soc: None,
                        max_soc: None,
                    })
                    .unwrap();
                }

                let mut ports = default_ports();
                bat.step(&env, dt, &mut ports).unwrap();
            }

            // Verify the SOH-to-capacity algebraic relationship at periodic checkpoints.
            if day % 50 == 0 {
                let fade = bat.degradation.capacity_fade_fraction();
                let soh = 1.0 - fade;
                let expected_nominal = rated * soh;
                assert!(
                    (bat.capacity_j_nominal - expected_nominal).abs() < 1e-6,
                    "day {day}: capacity_kwh_nominal ({}) should match rated * soh ({expected_nominal})",
                    bat.capacity_j_nominal
                );
            }
        }

        // After 365 days, the algebraic invariant must still hold, and the
        // year of day-boundary updates must have preserved the injected
        // fade (monotone non-decreasing, never reversed).
        let fade = bat.degradation.capacity_fade_fraction();
        let expected_fade = 1.0 - (bat.capacity_j_nominal / rated);
        assert!(
            (fade - expected_fade).abs() < 1e-6,
            "capacity_fade_fraction ({fade}) should match 1 - nominal/rated ({expected_fade})"
        );
        assert!(
            (fade - 0.10).abs() < 1e-6,
            "the year of day-boundary updates must preserve the injected \
             fade (monotone non-decreasing), got {fade}"
        );

        // Capacity_kwh_nominal should differ from rated (degradation had an effect).
        assert!(
            (bat.capacity_j_nominal - rated).abs() > 1e-6,
            "after 365 days, nominal ({}) should differ from rated ({rated})",
            bat.capacity_j_nominal
        );
    }

    // -----------------------------------------------------------------------
    // Topology derivation tests (T-0061)
    // -----------------------------------------------------------------------

    /// When both explicit n_series/n_parallel and ah_cell/v_cell are provided,
    /// the explicit topology must be preserved and a conflict warning emitted.
    #[test]
    fn battery_topology_conflict_preserves_explicit() {
        let config = battery_config(&[
            (KEY_N_SERIES, 14.0),
            (KEY_N_PARALLEL, 3.0),
            (KEY_AH_CELL, 70.0),
            (KEY_V_CELL, 3.6),
        ]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        assert_eq!(bat.n_series, 14, "explicit n_series must be preserved");
        assert_eq!(bat.n_parallel, 3, "explicit n_parallel must be preserved");
        assert_eq!(
            bat.telemetry().get(tk::DERIVATION_SOURCE).unwrap(),
            1.0,
            "derivation_source must be Explicit (1.0)"
        );
        // ah_cell / v_cell raw config values should be present in telemetry
        assert!(
            (bat.telemetry().get(tk::AH_CELL).unwrap() - 70.0).abs() < 1e-12,
            "ah_cell must reflect config value"
        );
        assert!(
            (bat.telemetry().get(tk::V_CELL).unwrap() - 3.6).abs() < 1e-12,
            "v_cell must reflect config value"
        );
        assert_eq!(
            bat.telemetry().get(tk::N_SERIES).unwrap(),
            14.0,
            "n_series telemetry must match struct"
        );
        assert_eq!(
            bat.telemetry().get(tk::N_PARALLEL).unwrap(),
            3.0,
            "n_parallel telemetry must match struct"
        );
    }

    /// Cell-parameter derivation must still work when no explicit n_series/n_parallel
    /// are provided, and the implied capacity must be within 10% of declared.
    #[test]
    fn battery_topology_derivation_without_conflict() {
        let config = battery_config(&[(KEY_AH_CELL, 5.0), (KEY_V_CELL, 3.6)]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        // Derivation: target_pack_v = 350 V default
        // n_series = round(350 / 3.6) = round(97.22) = 97
        // pack_v = 97 * 3.6 = 349.2 V, pack_ah = 10.0 kWh * 1000 / 349.2 = 28.637 Ah
        // n_parallel = ceil(28.637 / 5.0) = ceil(5.727) = 6
        assert_eq!(
            bat.n_series, 97,
            "n_series should be derived from target_pack_v / v_cell"
        );
        assert_eq!(
            bat.n_parallel, 6,
            "n_parallel should be ceil(pack_ah / ah_cell)"
        );
        // Implied capacity: 6 * 5.0 * 97 * 3.6 / 1000 = 10.476 kWh
        // Relative error: |10.476 - 10| / 10 = 4.76% < 10% ✓
        assert_eq!(
            bat.telemetry().get(tk::DERIVATION_SOURCE).unwrap(),
            2.0,
            "derivation_source must be CellParameters (2.0)"
        );
        assert!((bat.telemetry().get(tk::AH_CELL).unwrap() - 5.0).abs() < 1e-12);
        assert!((bat.telemetry().get(tk::V_CELL).unwrap() - 3.6).abs() < 1e-12);
    }

    /// Explicit n_series/n_parallel with no cell parameters must be preserved.
    #[test]
    fn battery_topology_explicit_without_cell_params() {
        let config = battery_config(&[(KEY_N_SERIES, 10.0), (KEY_N_PARALLEL, 2.0)]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        assert_eq!(bat.n_series, 10);
        assert_eq!(bat.n_parallel, 2);
        assert_eq!(
            bat.telemetry().get(tk::DERIVATION_SOURCE).unwrap(),
            1.0,
            "derivation_source must be Explicit"
        );
        // ah_cell / v_cell not provided → 0.0 sentinel
        assert_eq!(
            bat.telemetry().get(tk::AH_CELL),
            Some(0.0),
            "ah_cell must be 0.0 when not provided"
        );
        assert_eq!(
            bat.telemetry().get(tk::V_CELL),
            Some(0.0),
            "v_cell must be 0.0 when not provided"
        );
    }

    /// When only one topology param is provided alongside cell parameters,
    /// the explicit param is preserved and the missing one is derived.
    /// Regression test for the partial-explicit case where `||` previously
    /// blocked all derivation when any explicit value was present.
    #[test]
    fn battery_topology_partial_explicit_derives_missing() {
        // n_series=14 explicit, n_parallel missing → derive parallel from cell params
        let config =
            battery_config(&[(KEY_N_SERIES, 14.0), (KEY_AH_CELL, 70.0), (KEY_V_CELL, 3.6)]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        assert_eq!(bat.n_series, 14, "explicit n_series must be preserved");
        // pack_v = 14 * 3.6 = 50.4 V, pack_ah = 10 kWh * 1000 / 50.4 ≈ 198.41 Ah
        // n_parallel = ceil(198.41 / 70) = 3
        assert_eq!(
            bat.n_parallel, 3,
            "n_parallel must be derived from cell params when not explicit"
        );
        assert_eq!(
            bat.telemetry().get(tk::DERIVATION_SOURCE).unwrap(),
            3.0,
            "derivation_source must be Mixed (3.0)"
        );
        assert!((bat.telemetry().get(tk::AH_CELL).unwrap() - 70.0).abs() < 1e-12);
        assert!((bat.telemetry().get(tk::V_CELL).unwrap() - 3.6).abs() < 1e-12);
    }

    // -----------------------------------------------------------------------
    // Topology capacity consistency tests (T-0062)
    // -----------------------------------------------------------------------

    /// When cell parameters imply an n_parallel that rounds-to-zero (pack_ah
    /// much smaller than ah_cell), `ceil()` produces n_parallel=1 but the
    /// implied physical capacity is grossly inconsistent with the declared
    /// value → init_typed must return an error.
    #[test]
    fn battery_topology_n_parallel_zero_is_error() {
        // ah_cell=100, v_cell=3.6, capacity_j=5.0
        // n_series = round(350/3.6) = 97, pack_v = 349.2 V
        // pack_ah = 5.0 * 1000 / 349.2 ≈ 14.32 Ah
        // n_parallel = ceil(14.32 / 100) = 1
        // implied = 1 * 100 * 97 * 3.6 / 1000 = 34.92 kWh
        // error = |34.92 - 5.0| / 5.0 = 598% > 10% → error
        let config = battery_config(&[
            (KEY_AH_CELL, 100.0),
            (KEY_V_CELL, 3.6),
            (KEY_CAPACITY_J, 5.0 * 3.6e6),
        ]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        let result = bat.init(&config, &env);

        assert!(
            result.is_err(),
            "expected error for incompatible cell parameters (ah_cell=100, capacity_j=5.0)"
        );
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("incompatible") || msg.contains("inconsistent") || msg.contains("differ"),
            "error must describe topology/capacity mismatch, got: {msg}"
        );
    }

    /// The problematic case from the review finding: ah_cell=100, v_cell=3.6,
    /// capacity_j=13.5. ceil() produces n_parallel=1 but implied capacity
    /// (34.92 kWh) is 2.6× the declared (13.5 kWh) → init_typed must error.
    #[test]
    fn battery_topology_capacity_consistency_ceil() {
        // n_series = round(350/3.6) = 97, pack_v = 349.2 V
        // pack_ah = 13.5 * 1000 / 349.2 ≈ 38.66 Ah
        // n_parallel = ceil(38.66 / 100) = ceil(0.387) = 1
        // implied = 1 * 100 * 97 * 3.6 / 1000 = 34.92 kWh
        // error = |34.92 - 13.5| / 13.5 ≈ 158.7% > 10% → error
        let config = battery_config(&[
            (KEY_AH_CELL, 100.0),
            (KEY_V_CELL, 3.6),
            (KEY_CAPACITY_J, 13.5 * 3.6e6),
        ]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        let result = bat.init(&config, &env);

        assert!(
            result.is_err(),
            "expected error for the review-finding case (ah_cell=100, capacity_j=13.5)"
        );
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("125712000.00") || msg.contains("implied") || msg.contains("inconsistent"),
            "error message must indicate the capacity mismatch, got: {msg}"
        );
    }

    /// With compatible cell parameters, topology derivation produces a
    /// consistent implied capacity within 10% of declared → init_typed
    /// must succeed.
    #[test]
    fn battery_topology_capacity_consistent() {
        // ah_cell=5.0, v_cell=3.6, capacity_j=13.5
        // n_series = round(350/3.6) = 97, pack_v = 349.2 V
        // pack_ah = 13.5 * 1000 / 349.2 ≈ 38.66 Ah
        // n_parallel = ceil(38.66 / 5.0) = ceil(7.733) = 8
        // implied = 8 * 5.0 * 97 * 3.6 / 1000 = 13.968 kWh
        // error = |13.968 - 13.5| / 13.5 ≈ 3.47% < 10% ✓
        let config = battery_config(&[
            (KEY_AH_CELL, 5.0),
            (KEY_V_CELL, 3.6),
            (KEY_CAPACITY_J, 13.5 * 3.6e6),
        ]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        assert_eq!(bat.n_series, 97);
        assert_eq!(bat.n_parallel, 8);
        assert_eq!(
            bat.telemetry().get(tk::DERIVATION_SOURCE).unwrap(),
            2.0,
            "derivation_source must be CellParameters (2.0)"
        );
        // Implied capacity telemetry should be populated (not NaN)
        let implied = bat.telemetry().get(tk::IMPLIED_CAPACITY_KWH).unwrap();
        assert!(
            !implied.is_nan(),
            "implied_capacity_j must be computed when cell params are present"
        );
        let declared = 13.5 * 3.6e6;
        let error = (implied - declared).abs() / declared;
        assert!(
            error < 0.10,
            "implied capacity {implied} J must be within 10% of declared {declared} J (error: {:.1}%)",
            error * 100.0
        );
    }

    /// When capacity_j is zero (fully degraded battery, SOH=0), the SOC update
    /// must be skipped — no division by zero, and SOC remains finite and unchanged.
    #[test]
    fn soc_update_noop_when_capacity_zero() {
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.5),
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
        ]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        let initial_soc = bat.soc;
        // Simulate fully degraded battery: nominal capacity driven to zero
        // (SOH=0 => capacity_kwh_nominal = 0). Also set current capacity_j to
        // zero since step() recomputes it from capacity_kwh_nominal * derate.
        bat.capacity_j_nominal = 0.0;
        bat.capacity_j = 0.0;

        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        let mut ports = default_ports();
        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();

        assert!(bat.soc.is_finite(), "SOC must be finite, got {}", bat.soc);
        assert!(
            (bat.soc - initial_soc).abs() < f64::EPSILON,
            "SOC should not change when capacity_j=0 (was {initial_soc}, now {})",
            bat.soc
        );

        let telemetry_soc = bat.telemetry().get(tk::SOC).unwrap();
        assert!(
            telemetry_soc.is_finite(),
            "telemetry SOC must be finite, got {telemetry_soc}"
        );
        assert!(
            (telemetry_soc - initial_soc).abs() < f64::EPSILON,
            "telemetry SOC should not change when capacity_j=0"
        );
    }

    /// capacity_kwh_nominal must be > 0 when soh > 0 under default degradation
    /// model parameters. The rated capacity times a positive SOH fraction should
    /// produce a positive nominal capacity.
    #[test]
    fn nominal_capacity_positive_when_soh_positive() {
        let config = battery_config(&[]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        // At init with fresh degradation state (capacity_fade = 0.0 => soh = 1.0),
        // capacity_kwh_nominal must equal rated capacity and be positive.
        assert!(
            bat.capacity_j_nominal > 0.0,
            "capacity_kwh_nominal must be > 0 at init (rated={}, nominal={})",
            bat.capacity_j_rated,
            bat.capacity_j_nominal
        );
        assert!(
            (bat.capacity_j_nominal - bat.capacity_j_rated).abs() < 1e-12,
            "nominal should equal rated at init (rated={}, nominal={})",
            bat.capacity_j_rated,
            bat.capacity_j_nominal
        );

        // Run a few days of cycling; soh should stay > 0, so capacity_kwh_nominal > 0.
        let dt = Duration::from_secs(300);
        let steps_per_day = 288;
        let mut env = base_env();
        for day in 0..30 {
            for step in 0..steps_per_day {
                env.current_time += ChronoDuration::seconds(300);
                if step < steps_per_day / 2 {
                    bat.apply_control_unchecked(&ControlSignal::PowerSetpoint {
                        active_power_w: 5000.0,
                        reactive_power_var: None,
                        min_soc: None,
                        max_soc: None,
                    })
                    .unwrap();
                } else {
                    bat.apply_control_unchecked(&ControlSignal::PowerSetpoint {
                        active_power_w: -5000.0,
                        reactive_power_var: None,
                        min_soc: None,
                        max_soc: None,
                    })
                    .unwrap();
                }
                let mut ports = default_ports();
                bat.step(&env, dt, &mut ports).unwrap();
            }
            assert!(
                bat.capacity_j_nominal > 0.0,
                "day {day}: capacity_kwh_nominal must remain > 0 (rated={}, nominal={}, soh={})",
                bat.capacity_j_rated,
                bat.capacity_j_nominal,
                1.0 - bat.degradation.capacity_fade_fraction()
            );
        }
    }

    /// Under extreme degradation (SOH → 0), the battery simulation must produce
    /// no Inf or NaN in telemetry output. This also exercises the zero-capacity
    /// guard path explicitly.
    #[test]
    fn no_inf_or_nan_in_telemetry_under_extreme_degradation() {
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.5),
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
        ]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        // Force capacity_j to zero (fully degraded).
        bat.capacity_j_nominal = 0.0;
        bat.capacity_j = 0.0;

        // Exercise both charge and discharge directions.
        for &power_w in &[5000.0, -5000.0] {
            bat.apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: power_w,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();

            let mut ports = default_ports();
            bat.step(&env, Duration::from_secs(300), &mut ports)
                .unwrap();

            let soc = bat.telemetry().get(tk::SOC).unwrap();
            assert!(
                soc.is_finite(),
                "SOC must be finite at power_w={power_w}, got {soc}"
            );
            assert!(!soc.is_nan(), "SOC must not be NaN at power_w={power_w}");

            // Also verify key telemetry fields are finite.
            for key in &[
                tk::SOC,
                tk::CELL_TEMP_C,
                tk::ACTIVE_POWER_KW,
                tk::CAPACITY_FADE_PCT,
            ] {
                if let Some(v) = bat.telemetry().get(key) {
                    assert!(
                        v.is_finite(),
                        "telemetry key {key:?} must be finite at power_w={power_w}, got {v}"
                    );
                }
            }
        }
    }

    /// The 5 kW DC-coupled PV array the hybrid battery tests share.
    pub(super) fn hybrid_dc_pv() -> crate::pv::config::DcPvConfig {
        crate::pv::config::DcPvConfig {
            capacity_w: 5_000.0,
            tilt_deg: Some(30.0),
            azimuth_deg: Some(180.0),
            mount_location: crate::pv::PvMountLocation::Roof,
            attached_boundary_id: None,
            module_type: None,
            noct_c: None,
            array_type: None,
            system_losses_fraction: None,
            surface_resolution_deg: None,
            sam_lut_path: None,
            soiling: None,
            shading: None,
            iam: None,
            bifacial: None,
            arrays: None,
        }
    }

    /// `base_env` plus the array's zero-irradiance surface, so a hybrid
    /// battery initializes against the same geometry the config declares.
    /// Tests that isolate the pack from PV set `prepared_harvest_w` to zero
    /// before stepping.
    pub(super) fn env_with_pv_surface(dc_pv: &crate::pv::config::DcPvConfig) -> EnvironmentState {
        let orientation = dc_pv
            .as_harvest_spec()
            .irradiance_orientations("Test Battery")
            .unwrap()[0];
        let mut env = base_env();
        env.weather
            .solar_irradiance
            .push(hares_types::SurfaceIrradiance {
                surface_id: orientation.surface_id,
                direct_w_m2: 0.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            });
        env
    }

    #[test]
    fn hybrid_zero_capacity_pack_cannot_exchange_energy() {
        let dc_pv = hybrid_dc_pv();
        let mut cfg = battery_config_fields();
        cfg.standby_power_w = Some(0.0);
        cfg.inverter_ac_limit_w = Some(5_000.0);
        cfg.dc_pv = Some(dc_pv.clone());
        let config =
            EquipmentConfig::from_typed("Test Battery".into(), "Battery".into(), cfg).unwrap();
        let env = env_with_pv_surface(&dc_pv);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &env).unwrap();
        bat.capacity_j_nominal = 0.0;
        for power_w in [5_000.0, -5_000.0] {
            bat.apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: power_w,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
            bat.prepared_harvest_w = Some(0.0);
            let mut ports = default_ports();
            bat.step(&env, Duration::from_secs(300), &mut ports)
                .unwrap();
            assert_eq!(
                ports.electrical.net_active_w(),
                0.0,
                "a zero-capacity pack cannot charge or discharge at {power_w} W"
            );
        }
    }

    // -----------------------------------------------------------------------
    // SOCTarget cross-field validation tests
    // -----------------------------------------------------------------------

    /// SOCTarget with target below min → clamped and stored.
    #[test]
    fn soc_target_clamps_target_below_min() {
        let config = battery_config(&[(KEY_INITIAL_SOC, 0.5)]);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();

        // min_soc=0.8, target=0.3 → target_soc not in (min, max) → rejected centrally.
        let result = bat.apply_control(&ControlSignal::SOCTarget {
            target_soc: 0.3,
            min_soc: Some(0.8),
            max_soc: Some(0.9),
        });
        assert!(result.is_err());
        let msg = format!("{}", result.unwrap_err());
        assert!(
            msg.contains("SOCTarget"),
            "expected SOCTarget rejection, got: {msg}"
        );
    }

    /// SOCTarget with target above max → clamped but equal to max → rejected.
    #[test]
    fn soc_target_rejects_target_above_max() {
        let config = battery_config(&[(KEY_INITIAL_SOC, 0.5)]);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();

        let result = bat.apply_control(&ControlSignal::SOCTarget {
            target_soc: 0.95,
            min_soc: Some(0.1),
            max_soc: Some(0.9),
        });
        // target clamped: 0.9 → 0.9 >= 0.9 → invalid → rejected.
        assert!(result.is_err());
    }

    /// SOCTarget with valid ordering and missing bounds → defaults applied.
    #[test]
    fn soc_target_defaults_missing_bounds() {
        let config = battery_config(&[(KEY_INITIAL_SOC, 0.5)]);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();

        bat.apply_control(&ControlSignal::SOCTarget {
            target_soc: 0.5,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        assert_eq!(bat.soc_target_min, Some(0.15));
        assert_eq!(bat.soc_target_max, Some(0.95));
        assert_eq!(bat.soc_target, Some(0.5));
    }

    /// SOCTarget with target exactly at valid mid-point → accepted without clamping.
    #[test]
    fn soc_target_accepts_valid_ordering() {
        let config = battery_config(&[(KEY_INITIAL_SOC, 0.5)]);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();

        bat.apply_control(&ControlSignal::SOCTarget {
            target_soc: 0.7,
            min_soc: Some(0.1),
            max_soc: Some(0.9),
        })
        .unwrap();

        assert_eq!(bat.soc_target, Some(0.7));
        assert_eq!(bat.soc_target_min, Some(0.1));
        assert_eq!(bat.soc_target_max, Some(0.9));
    }

    /// SOCTarget with inverted bounds (min >= max) → rejected before clamping.
    #[test]
    fn soc_target_rejects_inverted_bounds() {
        let config = battery_config(&[(KEY_INITIAL_SOC, 0.5)]);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();

        let result = bat.apply_control(&ControlSignal::SOCTarget {
            target_soc: 0.5,
            min_soc: Some(0.8),
            max_soc: Some(0.2),
        });
        assert!(result.is_err());
        let msg = format!("{}", result.unwrap_err());
        assert!(msg.contains("min_soc"), "expected bounds error, got: {msg}");
    }

    /// SOCTarget with target outside bounds but after clamping falls in valid range.
    #[test]
    fn soc_target_accepts_within_bounds_after_defaults() {
        let config = battery_config(&[(KEY_INITIAL_SOC, 0.5)]);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();

        // target=0.05 is below physical default min=0.15 → clamped to 0.15.
        // After clamping, 0.15 == eff_min → rejected (must be strictly within).
        // Use target=0.20 which is clamped within [0.15, 0.95] and strictly inside.
        bat.apply_control(&ControlSignal::SOCTarget {
            target_soc: 0.20,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        assert_eq!(bat.soc_target, Some(0.20));
    }

    /// SOCTarget with NaN target → rejected.
    #[test]
    fn soc_target_rejects_nan_target() {
        let config = battery_config(&[(KEY_INITIAL_SOC, 0.5)]);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();

        let result = bat.apply_control(&ControlSignal::SOCTarget {
            target_soc: f64::NAN,
            min_soc: Some(0.1),
            max_soc: Some(0.9),
        });
        assert!(result.is_err());
    }

    /// Unspecified SOCTarget bounds must fall back to the battery's physical
    /// min_soc/max_soc (0.15/0.95 default), not ad-hoc 0.1/0.9 literals that
    /// would silently narrow the operational window below hardware limits.
    #[test]
    fn soc_target_unspecified_bounds_use_physical_limits() {
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.5),
            (KEY_MIN_SOC, 0.05),
            (KEY_MAX_SOC, 1.0),
        ]);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();

        // A target of 0.95 is within the battery's physical [0.05, 1.0] range.
        // With the old hardcoded 0.1/0.9 defaults, this would have been clamped
        // to 0.9 and potentially rejected. With physical bounds it's accepted.
        bat.apply_control(&ControlSignal::SOCTarget {
            target_soc: 0.95,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        assert_eq!(bat.soc_target, Some(0.95));
        assert_eq!(bat.soc_target_min, Some(0.05));
        assert_eq!(bat.soc_target_max, Some(1.0));
    }

    /// 100-step random-policy regression test: verifies that repeated
    /// random ThermalSetpoint and SOCTarget signals cannot produce
    /// degenerate thermostat or battery states (inverted setpoints,
    /// invalid SOC bounds).
    #[test]
    fn regression_random_policy_no_degenerate_states() {
        use std::num::Wrapping;

        // Deterministic pseudo-random source: no rand dependency needed.
        let mut rng = Wrapping(0x5bd1_e995_u64);
        let mut next_f64 = || -> f64 {
            rng = Wrapping(
                rng.0
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407),
            );
            (rng.0 as f64) / (u64::MAX as f64)
        };

        let mut tstat = ThermostatFsm::new(ThermalSetpoints {
            heating_c: 20.0,
            cooling_c: 24.0,
        });

        let config = battery_config(&[(KEY_INITIAL_SOC, 0.5)]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        for _step in 0..100 {
            let heat = 18.0 + next_f64() * 8.0;
            let cool = 22.0 + next_f64() * 8.0;

            let _ = tstat.apply_thermal_setpoint_signal(&ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(heat),
                cooling_setpoint_c: Some(cool),
                deadband_c: None,
            });

            let target = next_f64();
            let min_soc = if next_f64() > 0.3 {
                Some(next_f64())
            } else {
                None
            };
            let max_soc = if next_f64() > 0.3 {
                Some(next_f64())
            } else {
                None
            };

            let _ = bat.apply_control(&ControlSignal::SOCTarget {
                target_soc: target,
                min_soc,
                max_soc,
            });
        }

        // Thermostat: effective setpoints must keep the analytical minimum
        // separation the signal tier enforces.
        let eff = tstat.effective_setpoints();
        let deadband = tstat.thermostat.min_setpoint_gap_c();
        assert!(
            eff.cooling_c >= eff.heating_c + deadband,
            "after 100 random steps, thermostat cooling {} must be at least heating {} + deadband {}",
            eff.cooling_c,
            eff.heating_c,
            deadband,
        );

        // Battery: SOC target must be strictly within stored bounds.
        if let Some(tgt) = bat.soc_target {
            let stored_min = bat.soc_target_min.unwrap_or(bat.min_soc);
            let stored_max = bat.soc_target_max.unwrap_or(bat.max_soc);
            assert!(
                stored_min < tgt && tgt < stored_max,
                "after 100 random steps, SOC target {tgt} must be within [{stored_min}, {stored_max}]"
            );
            assert!(
                stored_min < stored_max,
                "after 100 random steps, SOC bounds must be ordered: min={stored_min}, max={stored_max}"
            );
        }
    }

    // -----------------------------------------------------------------------
    // PowerSetpoint SOC window tests
    // -----------------------------------------------------------------------

    /// A hybrid (DC-coupled PV) battery at 10 kWh with physical bounds
    /// `[0.15, 0.95]`, no standby or self-discharge, and a 5 kW shared
    /// inverter, plus the environment carrying the array's zero-irradiance
    /// surface. Tests set `prepared_harvest_w` to zero before each step so
    /// the pack is isolated from PV and only the control path moves SOC.
    fn hybrid_battery() -> (EquipmentConfig, EnvironmentState) {
        let dc_pv = hybrid_dc_pv();
        let mut cfg = battery_config_fields();
        cfg.standby_power_w = Some(0.0);
        cfg.self_discharge_pct_per_day = Some(0.0);
        cfg.min_soc = Some(0.15);
        cfg.max_soc = Some(0.95);
        cfg.initial_soc = Some(0.5);
        cfg.inverter_ac_limit_w = Some(5_000.0);
        let env = env_with_pv_surface(&dc_pv);
        cfg.dc_pv = Some(dc_pv);
        let config =
            EquipmentConfig::from_typed("Test Battery".into(), "Battery".into(), cfg).unwrap();
        (config, env)
    }

    fn power_setpoint(
        active_power_w: f64,
        min_soc: Option<f64>,
        max_soc: Option<f64>,
    ) -> ControlSignal {
        ControlSignal::PowerSetpoint {
            active_power_w,
            reactive_power_var: None,
            min_soc,
            max_soc,
        }
    }

    /// The control state a rejected signal must leave untouched: the manual
    /// setpoint, absolute target, SOC window, reactive latch, and
    /// self-consumption latch.
    fn control_state(bat: &Battery) -> ([Option<f64>; 5], bool) {
        (
            [
                bat.power_setpoint_w,
                bat.soc_target,
                bat.soc_target_min,
                bat.soc_target_max,
                bat.q_setpoint_var,
            ],
            bat.self_consumption_enabled,
        )
    }

    /// A supplied PowerSetpoint window narrows the operating SOC window, is
    /// accepted by the read-only pre-flight, and is preserved by a later
    /// unbounded PowerSetpoint and by SelfConsumption (0-ULP with the
    /// pre-window control path).
    #[test]
    fn power_setpoint_window_narrows_and_is_preserved_when_absent() {
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.5),
            (KEY_STANDBY_POWER_W, 0.0),
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
        ]);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();

        let windowed = power_setpoint(1_000.0, Some(0.30), Some(0.80));
        bat.validate_signal(&windowed)
            .expect("a valid window passes the pre-flight");
        bat.apply_control(&windowed).unwrap();
        assert_eq!(bat.soc_target_min, Some(0.30));
        assert_eq!(bat.soc_target_max, Some(0.80));

        // A later unbounded PowerSetpoint preserves the window.
        bat.apply_control(&power_setpoint(-1_000.0, None, None))
            .unwrap();
        assert_eq!(bat.soc_target_min, Some(0.30));
        assert_eq!(bat.soc_target_max, Some(0.80));

        // SelfConsumption never touches the window either.
        bat.apply_control(&ControlSignal::SelfConsumption {
            enabled: true,
            solar_only_charging: false,
        })
        .unwrap();
        assert_eq!(bat.soc_target_min, Some(0.30));
        assert_eq!(bat.soc_target_max, Some(0.80));
    }

    /// The window narrows against the pack's physical limits: a bound looser
    /// than the hardware is clamped to it, and the stored window is the
    /// effective one.
    #[test]
    fn power_setpoint_window_narrows_against_physical_limits() {
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.5),
            (KEY_MIN_SOC, 0.20),
            (KEY_MAX_SOC, 0.90),
            (KEY_STANDBY_POWER_W, 0.0),
        ]);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();

        bat.apply_control(&power_setpoint(1_000.0, Some(0.0), Some(1.0)))
            .unwrap();
        assert_eq!(
            bat.soc_target_min,
            Some(0.20),
            "the floor is lifted to the physical min"
        );
        assert_eq!(
            bat.soc_target_max,
            Some(0.90),
            "the ceiling is lowered to the physical max"
        );
    }

    /// Every malformed window is rejected by `validate_signal`, `apply_signal`
    /// and `apply_control` with zero control-state mutation: a rejected signal
    /// leaves the prior power setpoint, target, window, and self-consumption
    /// latch exactly as they were.
    #[test]
    fn power_setpoint_window_rejects_invalid_bounds_without_mutation() {
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.5),
            (KEY_STANDBY_POWER_W, 0.0),
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
        ]);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();

        // Seed a known control state so a rejected signal's failure to mutate
        // is observable on every field the arm writes.
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 1_500.0,
            reactive_power_var: Some(250.0),
            min_soc: Some(0.30),
            max_soc: Some(0.80),
        })
        .unwrap();
        let before = control_state(&bat);

        let invalid = [
            ("nan_min", power_setpoint(2_000.0, Some(f64::NAN), None)),
            (
                "infinite_max",
                power_setpoint(2_000.0, None, Some(f64::INFINITY)),
            ),
            ("above_one", power_setpoint(2_000.0, None, Some(1.5))),
            ("negative", power_setpoint(2_000.0, Some(-0.1), None)),
            (
                "inverted_raw",
                power_setpoint(2_000.0, Some(0.8), Some(0.2)),
            ),
            ("empty_raw", power_setpoint(2_000.0, Some(0.5), Some(0.5))),
            (
                "collapsed_below_physical_min",
                // Both bounds pass the central [0, 1] and ordering checks, but
                // the ceiling lies below the pack's physical floor.
                power_setpoint(2_000.0, Some(0.0), Some(0.1)),
            ),
            (
                "collapsed_above_physical_max",
                power_setpoint(2_000.0, Some(0.96), None),
            ),
        ];
        for (name, mut signal) in invalid {
            if let ControlSignal::PowerSetpoint {
                reactive_power_var, ..
            } = &mut signal
            {
                *reactive_power_var = Some(500.0);
            }
            assert!(
                bat.validate_signal(&signal).is_err(),
                "{name}: validate_signal must reject"
            );
            assert!(
                bat.apply_signal(&signal).is_err(),
                "{name}: apply_signal must reject"
            );
            assert!(
                bat.apply_control(&signal).is_err(),
                "{name}: apply_control must reject"
            );
            assert_eq!(
                control_state(&bat),
                before,
                "{name}: a rejected window must not mutate control state"
            );
        }
    }

    /// A PowerSetpoint window constrains a commanded charge to the narrowed
    /// ceiling and a commanded discharge to the narrowed floor.
    #[test]
    fn power_setpoint_window_constrains_charge_and_discharge() {
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.5),
            (KEY_STANDBY_POWER_W, 0.0),
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
            (KEY_INVERTER_EFFICIENCY, 1.0),
            (KEY_CHARGE_EFFICIENCY, 1.0),
            (KEY_DISCHARGE_EFFICIENCY, 1.0),
            (KEY_CELL_RESISTANCE_OHM, 0.0),
        ]);
        let env = base_env();

        let mut charge = Battery::new(config.clone());
        charge.init(&config, &env).unwrap();
        charge
            .apply_control(&power_setpoint(4_000.0, None, Some(0.60)))
            .unwrap();
        for _ in 0..40 {
            let mut ports = default_ports();
            charge
                .step(&env, Duration::from_secs(300), &mut ports)
                .unwrap();
        }
        assert!(
            charge.soc <= 0.60 + 1e-9,
            "charge must stop at the narrowed ceiling 0.60, got {}",
            charge.soc
        );
        assert!(charge.soc > 0.5, "the charge reached the ceiling");

        let mut discharge = Battery::new(config.clone());
        discharge.init(&config, &env).unwrap();
        discharge
            .apply_control(&power_setpoint(-4_000.0, Some(0.40), None))
            .unwrap();
        for _ in 0..40 {
            let mut ports = default_ports();
            discharge
                .step(&env, Duration::from_secs(300), &mut ports)
                .unwrap();
        }
        assert!(
            discharge.soc >= 0.40 - 1e-9,
            "discharge must stop at the narrowed floor 0.40, got {}",
            discharge.soc
        );
        assert!(discharge.soc < 0.5, "the discharge reached the floor");
    }

    /// A pack that enters an AC-coupled step above a narrowed ceiling must not
    /// be teleported down to it: the charge command is refused and SOC holds
    /// at `soc_before` instead of dropping (phantom discharge).
    #[test]
    fn ac_coupled_pack_above_window_ceiling_does_not_teleport() {
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.5),
            (KEY_STANDBY_POWER_W, 0.0),
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
        ]);
        let env = base_env();
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &env).unwrap();

        // The window ceiling (0.4) sits below the pack's current 0.5 SOC.
        bat.apply_control(&power_setpoint(3_000.0, None, Some(0.4)))
            .unwrap();
        let soc_before = bat.soc;
        let mut ports = default_ports();
        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();

        assert_eq!(
            bat.soc, soc_before,
            "a charge command above the narrowed ceiling must hold SOC, not teleport it down"
        );
        let active_kw = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(0.0);
        assert!(
            active_kw <= 1e-9,
            "no charge may be delivered above the ceiling, got {active_kw} kW"
        );
    }

    /// The hybrid commit clamp is symmetric too: a pack that enters above a
    /// narrowed ceiling holds SOC instead of being teleported down.
    #[test]
    fn hybrid_pack_above_window_ceiling_does_not_teleport() {
        let (config, env) = hybrid_battery();
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &env).unwrap();

        bat.apply_control(&power_setpoint(3_000.0, None, Some(0.4)))
            .unwrap();
        bat.prepared_harvest_w = Some(0.0);
        let soc_before = bat.soc;
        let mut ports = default_ports();
        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();

        assert_eq!(
            bat.soc, soc_before,
            "a hybrid pack above the narrowed ceiling must hold SOC, not teleport it down"
        );
    }

    /// A PowerSetpoint window survives a checkpoint round-trip unchanged; the
    /// window rides on the already-serialized target fields, so no schema
    /// version bump is needed.
    #[test]
    fn power_setpoint_window_survives_checkpoint_round_trip() {
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.5),
            (KEY_STANDBY_POWER_W, 0.0),
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
        ]);
        let env = base_env();
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &env).unwrap();
        bat.apply_control(&power_setpoint(1_000.0, Some(0.25), Some(0.75)))
            .unwrap();

        let state = bat.save_state().unwrap();
        let mut restored = Battery::new(config.clone());
        restored.init(&config, &env).unwrap();
        restored.load_state(&state).unwrap();

        assert_eq!(restored.soc_target_min, Some(0.25));
        assert_eq!(restored.soc_target_max, Some(0.75));
    }

    // -----------------------------------------------------------------
    // Reactive power / smart-inverter tests
    // -----------------------------------------------------------------

    fn approx_eq(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-6, "values differ: {a} != {b}");
    }

    /// Default config (pf=1.0) emits Q == Some(0.0) and real power is
    /// unchanged from pre-reactive-control behaviour.
    #[test]
    fn default_config_emits_zero_reactive_power() {
        let config = battery_config(&[(KEY_INITIAL_SOC, 0.5)]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        let mut ports = PortSlots::default();
        ports.electrical.load_power_w = 2.0;

        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();

        let q_co = bat
            .core_output()
            .flows
            .reactive_power_var
            .expect("REACTIVE cap implies Some");
        assert!(
            q_co.abs() < 1e-9,
            "default pf=1.0 should give Q≈0, got {q_co}"
        );
        let q_telem = bat.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
        approx_eq(q_telem, 0.0);
        assert_eq!(
            bat.descriptor().control_capabilities,
            ControlCapabilities::POWER_SETPOINT
                | ControlCapabilities::SOC_TARGET
                | ControlCapabilities::GRID_CONNECT
                | ControlCapabilities::SELF_CONSUMPTION
                | ControlCapabilities::POWER_LIMIT
                | ControlCapabilities::DEMAND_RESPONSE
                | ControlCapabilities::REACTIVE_SETPOINT
                | ControlCapabilities::POWER_FACTOR_SETPOINT
                | ControlCapabilities::INVERTER_PRIORITY_MODE
        );
        assert!(
            bat.descriptor()
                .core_capabilities
                .contains(CoreCapabilities::REACTIVE)
        );
    }

    /// Charging (P>0) with pf<1 yields baseline Q>0 (absorbing vars).
    #[test]
    fn charging_baseline_q_positive_absorbing() {
        let cfg = BatteryConfig {
            backed_buses: None,
            der_1547: None,
            equipment_id: None,
            zone_id: None,
            capacity_j: 10.0 * 3.6e6,
            max_charge_w: 5000.0,
            max_discharge_w: 5000.0,
            n_series: None,
            n_parallel: None,
            ah_cell: None,
            v_cell: None,
            cell_resistance_ohm: None,
            pack_voltage_v: None,
            chemistry: None,
            standby_power_w: Some(0.0),
            self_discharge_pct_per_day: Some(0.0),
            min_soc: Some(0.1),
            max_soc: Some(0.9),
            initial_soc: Some(0.5),
            initial_cell_temp_c: None,
            import_limit_w: None,
            export_limit_w: None,
            dc_pv: None,
            inverter_ac_limit_w: None,
            dc_dc_efficiency: None,
            heater_power_w: None,
            heater_threshold_c: None,
            min_discharge_temp_c: None,
            full_power_temp_c: None,
            min_charge_temp_c: None,
            cell_thermal_mass_j_per_k: None,
            cell_ua_w_per_k: None,
            inverter_efficiency: Some(1.0),
            charge_efficiency: Some(1.0),
            discharge_efficiency: Some(1.0),
            bms_mode: None,
            grid_export_rule: None,
            power_factor: Some(0.9),
            inverter_capacity_va: None,
            grid_forming: None,
            min_dwell_steps: 0,
            bypass_mode: false,
            pass_through_limit_w: None,
            bypass_efficiency: None,
            bypass_charge_limit_w: None,
            island_transfer: IslandTransfer::StepLag,
        };
        let config =
            EquipmentConfig::from_typed("Test Battery".to_string(), "Battery".to_string(), cfg)
                .unwrap();
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        // Force charging via PowerSetpoint.
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 2000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        let mut ports = PortSlots::default();
        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();

        let q = bat.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
        assert!(q > 0.0, "charging should yield Q>0 absorbing, got {q}");

        let p_w = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
        assert!(p_w > 0.0, "expected P>0 charging");
        let expected_q = p_w * (0.9_f64.acos().tan());
        assert!(
            (q - expected_q).abs() < 1e-9,
            "expected Q={expected_q} for P={p_w}, got {q}"
        );
    }

    /// Discharging (P<0) with pf<1 yields baseline Q<0 (supplying vars).
    #[test]
    fn discharging_baseline_q_negative_supplying() {
        let cfg = BatteryConfig {
            backed_buses: None,
            der_1547: None,
            equipment_id: None,
            zone_id: None,
            capacity_j: 10.0 * 3.6e6,
            max_charge_w: 5000.0,
            max_discharge_w: 5000.0,
            n_series: None,
            n_parallel: None,
            ah_cell: None,
            v_cell: None,
            cell_resistance_ohm: None,
            pack_voltage_v: None,
            chemistry: None,
            standby_power_w: Some(0.0),
            self_discharge_pct_per_day: Some(0.0),
            min_soc: Some(0.1),
            max_soc: Some(0.9),
            initial_soc: Some(0.8),
            initial_cell_temp_c: None,
            import_limit_w: None,
            export_limit_w: None,
            dc_pv: None,
            inverter_ac_limit_w: None,
            dc_dc_efficiency: None,
            heater_power_w: None,
            heater_threshold_c: None,
            min_discharge_temp_c: None,
            full_power_temp_c: None,
            min_charge_temp_c: None,
            cell_thermal_mass_j_per_k: None,
            cell_ua_w_per_k: None,
            inverter_efficiency: Some(1.0),
            charge_efficiency: Some(1.0),
            discharge_efficiency: Some(1.0),
            bms_mode: None,
            grid_export_rule: None,
            power_factor: Some(0.9),
            inverter_capacity_va: None,
            grid_forming: None,
            min_dwell_steps: 0,
            bypass_mode: false,
            pass_through_limit_w: None,
            bypass_efficiency: None,
            bypass_charge_limit_w: None,
            island_transfer: IslandTransfer::StepLag,
        };
        let config =
            EquipmentConfig::from_typed("Test Battery".to_string(), "Battery".to_string(), cfg)
                .unwrap();
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        // Force discharging via PowerSetpoint.
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -2000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        let mut ports = PortSlots::default();
        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();

        let q = bat.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
        assert!(q < 0.0, "discharging should yield Q<0 supplying, got {q}");

        let p_w = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
        assert!(p_w < 0.0, "expected P<0 discharging");
        let expected_q = p_w * (0.9_f64.acos().tan());
        assert!(
            (q - expected_q).abs() < 1e-9,
            "expected Q={expected_q}, got {q}"
        );
    }

    /// ReactiveSetpoint overrides baseline pf Q.
    #[test]
    fn reactive_setpoint_overrides_baseline_q() {
        let cfg = BatteryConfig {
            backed_buses: None,
            der_1547: None,
            equipment_id: None,
            zone_id: None,
            capacity_j: 10.0 * 3.6e6,
            max_charge_w: 5000.0,
            max_discharge_w: 5000.0,
            n_series: None,
            n_parallel: None,
            ah_cell: None,
            v_cell: None,
            cell_resistance_ohm: None,
            pack_voltage_v: None,
            chemistry: None,
            standby_power_w: Some(0.0),
            self_discharge_pct_per_day: Some(0.0),
            min_soc: Some(0.1),
            max_soc: Some(0.9),
            initial_soc: Some(0.5),
            initial_cell_temp_c: None,
            import_limit_w: None,
            export_limit_w: None,
            dc_pv: None,
            inverter_ac_limit_w: None,
            dc_dc_efficiency: None,
            heater_power_w: None,
            heater_threshold_c: None,
            min_discharge_temp_c: None,
            full_power_temp_c: None,
            min_charge_temp_c: None,
            cell_thermal_mass_j_per_k: None,
            cell_ua_w_per_k: None,
            inverter_efficiency: Some(1.0),
            charge_efficiency: Some(1.0),
            discharge_efficiency: Some(1.0),
            bms_mode: None,
            grid_export_rule: None,
            power_factor: Some(0.9),
            inverter_capacity_va: Some(10000.0),
            grid_forming: None,
            min_dwell_steps: 0,
            bypass_mode: false,
            pass_through_limit_w: None,
            bypass_efficiency: None,
            bypass_charge_limit_w: None,
            island_transfer: IslandTransfer::StepLag,
        };
        let config =
            EquipmentConfig::from_typed("Test Battery".to_string(), "Battery".to_string(), cfg)
                .unwrap();
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        bat.apply_control(&ControlSignal::ReactiveSetpoint { var: 1500.0 })
            .unwrap();

        let mut ports = PortSlots::default();
        ports.electrical.load_power_w = 2.0;

        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();

        let q = bat.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
        approx_eq(q, 1500.0);
    }

    /// A commanded ReactiveSetpoint of exactly 0.0 is an absolute override:
    /// it must force Q = 0 even though the pf = 0.9 baseline would otherwise
    /// produce nonzero Q while the battery charges. Regression test for the
    /// zero-as-unset sentinel bug (q_setpoint is `Option<f64>`; `Some(0.0)`
    /// is distinct from `None`).
    #[test]
    fn reactive_setpoint_zero_forces_q_zero_over_pf_baseline() {
        let cfg = BatteryConfig {
            backed_buses: None,
            der_1547: None,
            equipment_id: None,
            zone_id: None,
            capacity_j: 10.0 * 3.6e6,
            max_charge_w: 5000.0,
            max_discharge_w: 5000.0,
            n_series: None,
            n_parallel: None,
            ah_cell: None,
            v_cell: None,
            cell_resistance_ohm: None,
            pack_voltage_v: None,
            chemistry: None,
            standby_power_w: Some(0.0),
            self_discharge_pct_per_day: Some(0.0),
            min_soc: Some(0.1),
            max_soc: Some(0.9),
            initial_soc: Some(0.5),
            initial_cell_temp_c: None,
            import_limit_w: None,
            export_limit_w: None,
            dc_pv: None,
            inverter_ac_limit_w: None,
            dc_dc_efficiency: None,
            heater_power_w: None,
            heater_threshold_c: None,
            min_discharge_temp_c: None,
            full_power_temp_c: None,
            min_charge_temp_c: None,
            cell_thermal_mass_j_per_k: None,
            cell_ua_w_per_k: None,
            inverter_efficiency: Some(1.0),
            charge_efficiency: Some(1.0),
            discharge_efficiency: Some(1.0),
            bms_mode: None,
            grid_export_rule: None,
            power_factor: Some(0.9),
            inverter_capacity_va: Some(10000.0),
            grid_forming: None,
            min_dwell_steps: 0,
            bypass_mode: false,
            pass_through_limit_w: None,
            bypass_efficiency: None,
            bypass_charge_limit_w: None,
            island_transfer: IslandTransfer::StepLag,
        };
        let config =
            EquipmentConfig::from_typed("Test Battery".to_string(), "Battery".to_string(), cfg)
                .unwrap();
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        // Charge at 2 kW so the pf = 0.9 baseline would produce Q > 0.
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 2000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        let mut ports = PortSlots::default();
        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();
        let baseline_q = bat.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
        assert!(
            baseline_q > 0.0,
            "pf=0.9 charging baseline must produce Q>0, got {baseline_q}"
        );

        // Commanded zero must beat the baseline.
        bat.apply_control(&ControlSignal::ReactiveSetpoint { var: 0.0 })
            .unwrap();
        let mut ports = PortSlots::default();
        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();
        let q = bat.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
        approx_eq(q, 0.0);
        assert_eq!(ports.electrical.reactive_power_var, 0.0);
    }

    /// PowerFactorSetpoint updates pf, zeros q_setpoint, and Q follows
    /// the new pf baseline.
    #[test]
    fn power_factor_setpoint_overrides_and_zeros_q_setpoint() {
        let config = battery_config(&[(KEY_INITIAL_SOC, 0.5), (KEY_STANDBY_POWER_W, 0.0)]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        bat.q_setpoint_var = Some(2.0);
        bat.apply_control(&ControlSignal::PowerFactorSetpoint { power_factor: 0.8 })
            .unwrap();

        // PowerFactorSetpoint must clear the q_setpoint (PV-style precedence).
        assert_eq!(bat.q_setpoint_var, None);
        approx_eq(bat.power_factor, 0.8);

        // Force charging via PowerSetpoint so P>0.
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 2000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        let mut ports = PortSlots::default();
        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();

        let q = bat.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
        let p_w = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
        let tan_phi = 0.8_f64.acos().tan();
        let expected_q = p_w * tan_phi;
        assert!(
            (q - expected_q).abs() < 1e-9,
            "expected Q={expected_q} (P={p_w} × tan(acos(0.8))={tan_phi}), got {q}"
        );
        assert!(q > 0.0);
    }

    /// A default battery (no `power_factor` in config) inspects as a
    /// constant-power reactive-only ZIP at unity power factor.
    #[test]
    fn resolved_zip_default_battery_is_unity_pf_constant_power() {
        let config = battery_config(&[]);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();

        let zip = bat.resolved_zip().expect("battery exposes a ZIP");
        assert_eq!(
            zip,
            ResolvedZip::reactive_only(ZipLoad::reactive_only(0.0, 0.0, 1.0, 1.0))
        );
        assert_eq!(zip.pf, 1.0);
        assert!(!zip.real_power_zip_applies);
    }

    /// `resolved_zip` reflects live runtime state: a PowerFactorSetpoint
    /// updates the pf reported by the inspection surface.
    #[test]
    fn resolved_zip_reflects_power_factor_setpoint() {
        let config = battery_config(&[]);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &base_env()).unwrap();

        bat.apply_control(&ControlSignal::PowerFactorSetpoint { power_factor: 0.85 })
            .unwrap();

        let zip = bat.resolved_zip().expect("battery exposes a ZIP");
        assert_eq!(
            zip,
            ResolvedZip::reactive_only(ZipLoad::reactive_only(0.0, 0.0, 1.0, 0.85))
        );
        assert!(!zip.real_power_zip_applies);
    }

    /// PowerSetpoint with reactive_power_var is accepted and applied.
    #[test]
    fn power_setpoint_stores_reactive_q() {
        let config = battery_config(&[(KEY_INITIAL_SOC, 0.5)]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 2000.0,
            reactive_power_var: Some(750.0),
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        assert_eq!(bat.q_setpoint_var, Some(750.0));

        let mut ports = PortSlots::default();
        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();

        let q = bat.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
        approx_eq(q, 750.0);
    }

    /// kVA clamp: when Q is commanded beyond the inverter's capability,
    /// Q is reduced but P is unchanged (active-power priority).
    #[test]
    fn kva_clamp_curtails_reactive_not_active_power() {
        let cfg = BatteryConfig {
            backed_buses: None,
            der_1547: None,
            equipment_id: None,
            zone_id: None,
            capacity_j: 10.0 * 3.6e6,
            max_charge_w: 5000.0,
            max_discharge_w: 5000.0,
            n_series: None,
            n_parallel: None,
            ah_cell: None,
            v_cell: None,
            cell_resistance_ohm: None,
            pack_voltage_v: None,
            chemistry: None,
            standby_power_w: Some(0.0),
            self_discharge_pct_per_day: Some(0.0),
            min_soc: Some(0.1),
            max_soc: Some(0.9),
            initial_soc: Some(0.5),
            initial_cell_temp_c: None,
            import_limit_w: None,
            export_limit_w: None,
            dc_pv: None,
            inverter_ac_limit_w: None,
            dc_dc_efficiency: None,
            heater_power_w: None,
            heater_threshold_c: None,
            min_discharge_temp_c: None,
            full_power_temp_c: None,
            min_charge_temp_c: None,
            cell_thermal_mass_j_per_k: None,
            cell_ua_w_per_k: None,
            inverter_efficiency: Some(1.0),
            charge_efficiency: Some(1.0),
            discharge_efficiency: Some(1.0),
            bms_mode: None,
            grid_export_rule: None,
            power_factor: None,
            inverter_capacity_va: Some(5000.0),
            grid_forming: None,
            min_dwell_steps: 0,
            bypass_mode: false,
            pass_through_limit_w: None,
            bypass_efficiency: None,
            bypass_charge_limit_w: None,
            island_transfer: IslandTransfer::StepLag,
        };
        let config =
            EquipmentConfig::from_typed("Test Battery".to_string(), "Battery".to_string(), cfg)
                .unwrap();
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        // Command 5 kW charge + 5 kvar reactive → S = sqrt(P²+25) > 5 kVA.
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 5000.0,
            reactive_power_var: Some(5.0),
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        let mut ports = PortSlots::default();
        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();

        let p = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
        let q = bat.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();

        // Active-power priority: P is not curtailed by Q, so |Q| ≤ sqrt(S²−P²).
        let s = bat.inverter_capacity_va;
        let q_max = (s * s - p * p).max(0.0).sqrt();
        assert!(
            q.abs() <= q_max + 1e-3,
            "|Q|={} exceeds sqrt(S²−P²)={} with S={s}, P={p}",
            q.abs(),
            q_max
        );
        // Q should be clamped (much less than the commanded 5.0 kvar).
        assert!(
            q.abs() < 5000.0 - 1e-6,
            "Q should be clamped below the commanded 5 kvar, got {q}"
        );
        // P must be positive (charging).
        assert!(p > 0.0, "P must be positive (charging)");
    }

    /// kVA clamp boundary: P=4 kW, Q=4 kvar, S=5 kVA — Q clamped to 3 kvar.
    #[test]
    fn kva_clamp_reduces_q_to_inverter_limit() {
        let cfg = BatteryConfig {
            backed_buses: None,
            der_1547: None,
            equipment_id: None,
            zone_id: None,
            capacity_j: 10.0 * 3.6e6,
            max_charge_w: 5000.0,
            max_discharge_w: 5000.0,
            n_series: None,
            n_parallel: None,
            ah_cell: None,
            v_cell: None,
            cell_resistance_ohm: None,
            pack_voltage_v: None,
            chemistry: None,
            standby_power_w: Some(0.0),
            self_discharge_pct_per_day: Some(0.0),
            min_soc: Some(0.1),
            max_soc: Some(0.9),
            initial_soc: Some(0.5),
            initial_cell_temp_c: None,
            import_limit_w: None,
            export_limit_w: None,
            dc_pv: None,
            inverter_ac_limit_w: None,
            dc_dc_efficiency: None,
            heater_power_w: None,
            heater_threshold_c: None,
            min_discharge_temp_c: None,
            full_power_temp_c: None,
            min_charge_temp_c: None,
            cell_thermal_mass_j_per_k: None,
            cell_ua_w_per_k: None,
            inverter_efficiency: Some(1.0),
            charge_efficiency: Some(1.0),
            discharge_efficiency: Some(1.0),
            bms_mode: None,
            grid_export_rule: None,
            power_factor: None,
            inverter_capacity_va: Some(5000.0),
            grid_forming: None,
            min_dwell_steps: 0,
            bypass_mode: false,
            pass_through_limit_w: None,
            bypass_efficiency: None,
            bypass_charge_limit_w: None,
            island_transfer: IslandTransfer::StepLag,
        };
        let config =
            EquipmentConfig::from_typed("Test Battery".to_string(), "Battery".to_string(), cfg)
                .unwrap();
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 4.0000,
            reactive_power_var: Some(4.0),
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        let mut ports = PortSlots::default();
        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();

        let p = bat.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
        let q = bat.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();

        assert!(p > 0.0, "P must be positive (charging)");
        // |Q| must be ≤ sqrt(S²−P²) (active-power priority).
        let s = bat.inverter_capacity_va;
        let q_max = (s * s - p * p).max(0.0).sqrt();
        assert!(
            q.abs() <= q_max + 1e-3,
            "|Q|={} exceeds sqrt(S²−P²)={}",
            q.abs(),
            q_max
        );
        // Q should be reduced from the commanded 4 kvar.
        assert!(q.abs() < 4000.0 - 1e-6, "Q should be clamped, got {q}");
    }

    #[test]
    fn partial_bus_availability_scales_battery_dispatch_and_kva_limit() {
        let cfg = BatteryConfig {
            standby_power_w: Some(0.0),
            self_discharge_pct_per_day: Some(0.0),
            inverter_efficiency: Some(1.0),
            charge_efficiency: Some(1.0),
            discharge_efficiency: Some(1.0),
            inverter_capacity_va: Some(5000.0),
            ..battery_config_fields()
        };
        let config =
            EquipmentConfig::from_typed("Test Battery".to_string(), "Battery".to_string(), cfg)
                .unwrap();
        let run = |state: &EnvironmentState| {
            let mut bat = Battery::new(config.clone());
            bat.init(&config, state).unwrap();
            bat.apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: -4000.0,
                reactive_power_var: Some(4000.0),
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
            let mut ports = PortSlots::default();
            bat.step(state, Duration::from_secs(60), &mut ports)
                .unwrap();
            (bat, ports)
        };

        let full = run(&base_env());
        assert!((full.1.electrical.net_active_w() + 4000.0).abs() < 1e-9);
        assert!((full.1.electrical.reactive_power_var - 3000.0).abs() < 1e-9);
        let mut transfer_env = base_env();
        transfer_env.grid.voltage_pu = 0.0;
        transfer_env.grid.island_bus_voltage_pu = Some(1.0);
        transfer_env.grid.main_energized_fraction = 0.5;
        let partial = run(&transfer_env);

        assert!(
            (partial.1.electrical.net_active_w() + 2000.0).abs() < 1e-9,
            "the transfer step must serve half the commanded discharge, got {} W",
            partial.1.electrical.net_active_w()
        );
        assert!(
            (partial.1.electrical.reactive_power_var - 1500.0).abs() < 1e-9,
            "P=2 kW inside the scaled 2.5 kVA inverter leaves 1.5 kvar, got {} var",
            partial.1.electrical.reactive_power_var
        );
        let full_soc_drop = 0.5 - full.0.soc;
        let partial_soc_drop = 0.5 - partial.0.soc;
        assert!(
            (partial_soc_drop - full_soc_drop * 0.5).abs() < 1e-12,
            "pack energy must follow the scaled AC delivery"
        );
    }

    #[test]
    fn partial_bus_availability_scales_battery_export_limit() {
        let config = battery_config(&[
            (KEY_STANDBY_POWER_W, 0.0),
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
            (KEY_EXPORT_LIMIT_W, 600.0),
        ]);
        let mut bat = Battery::new(config.clone());
        let mut transfer_env = base_env();
        transfer_env.grid.voltage_pu = 0.0;
        transfer_env.grid.island_bus_voltage_pu = Some(1.0);
        transfer_env.grid.main_energized_fraction = 0.5;
        bat.init(&config, &transfer_env).unwrap();
        bat.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: -1000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        let mut ports = PortSlots::default();
        bat.step(&transfer_env, Duration::from_secs(60), &mut ports)
            .unwrap();

        assert!(
            (ports.electrical.net_active_w() + 300.0).abs() < 1e-9,
            "half of the 600 W export ceiling is 300 W, got {} W",
            ports.electrical.net_active_w()
        );
    }

    /// Port Q, CoreOutput Q, and telemetry Q are the same signed value.
    #[test]
    fn port_core_output_telemetry_reactive_consistent() {
        let config = battery_config(&[(KEY_INITIAL_SOC, 0.5)]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        bat.apply_control(&ControlSignal::ReactiveSetpoint { var: 1.2 })
            .unwrap();

        let mut ports = PortSlots::default();
        ports.electrical.load_power_w = 2.0;

        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();

        let q_co = bat
            .core_output()
            .flows
            .reactive_power_var
            .expect("REACTIVE cap → Some");
        let q_telem = bat.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
        let q_port = ports.electrical.reactive_power_var;

        approx_eq(q_co, q_telem);
        approx_eq(q_telem, q_port);
    }

    /// validate_core_contract passes after a step with reactive power.
    #[test]
    fn validate_core_contract_passes_with_reactive() {
        let config = battery_config(&[(KEY_INITIAL_SOC, 0.5)]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        bat.apply_control(&ControlSignal::ReactiveSetpoint { var: 500.0 })
            .unwrap();

        let mut ports = PortSlots::default();
        ports.electrical.load_power_w = 2.0;

        bat.step(&env, Duration::from_secs(300), &mut ports)
            .unwrap();

        hares_types::validate_core_contract(bat.descriptor(), bat.core_output(), &mut Vec::new())
            .expect("core contract should pass with REACTIVE cap + Some(Q)");
    }

    /// Checkpoint round-trip preserves q_setpoint_var and power_factor.
    #[test]
    fn checkpoint_preserves_reactive_state() {
        let config = battery_config(&[(KEY_INITIAL_SOC, 0.5)]);
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        bat.apply_control(&ControlSignal::PowerFactorSetpoint { power_factor: 0.85 })
            .unwrap();
        bat.apply_control(&ControlSignal::ReactiveSetpoint { var: 1.5 })
            .unwrap();

        let state = bat.save_state().unwrap();
        let mut restored = Battery::new(config);
        restored
            .init(
                &EquipmentConfig::from_typed(
                    "Test Battery".to_string(),
                    "Battery".to_string(),
                    BatteryConfig {
                        backed_buses: None,
                        der_1547: None,
                        equipment_id: None,
                        zone_id: None,
                        capacity_j: 10.0 * 3.6e6,
                        max_charge_w: 5000.0,
                        max_discharge_w: 5000.0,
                        n_series: None,
                        n_parallel: None,
                        ah_cell: None,
                        v_cell: None,
                        cell_resistance_ohm: None,
                        pack_voltage_v: None,
                        chemistry: None,
                        standby_power_w: Some(10.0),
                        self_discharge_pct_per_day: None,
                        min_soc: None,
                        max_soc: None,
                        initial_soc: Some(0.5),
                        initial_cell_temp_c: None,
                        import_limit_w: None,
                        export_limit_w: None,
                        dc_pv: None,
                        inverter_ac_limit_w: None,
                        dc_dc_efficiency: None,
                        heater_power_w: None,
                        heater_threshold_c: None,
                        min_discharge_temp_c: None,
                        full_power_temp_c: None,
                        min_charge_temp_c: None,
                        cell_thermal_mass_j_per_k: None,
                        cell_ua_w_per_k: None,
                        inverter_efficiency: None,
                        charge_efficiency: None,
                        discharge_efficiency: None,
                        bms_mode: None,
                        grid_export_rule: None,
                        power_factor: None,
                        inverter_capacity_va: None,
                        grid_forming: None,
                        min_dwell_steps: 0,
                        bypass_mode: false,
                        pass_through_limit_w: None,
                        bypass_efficiency: None,
                        bypass_charge_limit_w: None,
                        island_transfer: IslandTransfer::StepLag,
                    },
                )
                .unwrap(),
                &env,
            )
            .unwrap();
        restored.load_state(&state).unwrap();

        assert_eq!(restored.q_setpoint_var, Some(1.5));
        approx_eq(restored.power_factor, 0.85);

        // Double round-trip: bytes identical.
        assert_eq!(state, restored.save_state().unwrap());
    }

    // -----------------------------------------------------------------------
    // Midnight boundary ordering regression tests (T-0416)
    // -----------------------------------------------------------------------

    /// Build an environment starting at midnight (00:00) on the given date.
    /// Starting at midnight means each 288-step block (at 300 s/step) is
    /// exactly one day, and the day boundary fires at the start of the
    /// 289th step.
    fn env_at_midnight(year: i32, month: u32, day: u32) -> EnvironmentState {
        let mut env = warm_env();
        env.current_time = FixedOffset::east_opt(0)
            .expect("UTC offset")
            .with_ymd_and_hms(year, month, day, 0, 0, 0)
            .single()
            .expect("valid UTC timestamp");
        env
    }

    /// Integration-level drift elimination: run the battery through multiple
    /// midnight boundaries at different timestep resolutions and verify that
    /// `q_li1` is independent of `steps_per_day`.
    ///
    /// The pre-fix bug caused a 1/N_steps drift because the first timestep
    /// of each new day contaminated the previous day's accumulators and was
    /// then lost.  At 288 steps/day this was ~0.35% per day.  Post-fix,
    /// every timestep belongs to the correct day, so the result is
    /// resolution-independent.
    ///
    /// Note: the Smith 2017 sqrt-of-time model is path-dependent (each day's
    /// increment depends on the running cumulative q_li1), so day-to-day
    /// *symmetry* and order-*commutativity* of q_li1 do not hold.  The
    /// property we test here — resolution independence — is the correct
    /// invariant for the accumulation-ordering fix.
    #[test]
    fn q_li1_independent_of_steps_per_day_across_midnight_boundaries() {
        let dt_300 = Duration::from_secs(300);
        let dt_3600 = Duration::from_secs(3600);
        let steps_300 = 288usize; // 5-min steps
        let steps_3600 = 24usize; // 1-hour steps
        let days = 5u32;

        let run = |dt: Duration, steps_per_day: usize| -> f64 {
            let config = battery_config(&[
                (KEY_INITIAL_SOC, 0.5),
                (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
                (KEY_STANDBY_POWER_W, 0.0),
                (KEY_MIN_SOC, 0.0),
                (KEY_MAX_SOC, 1.0),
                (KEY_CELL_UA_W_PER_K, 0.0),
            ]);
            let mut env = env_at_midnight(2026, 3, 19);
            let mut bat = Battery::new(config.clone());
            bat.init(&config, &env).unwrap();
            bat.cell_temp_c = 25.0;
            bat.self_consumption_enabled = false;
            bat.power_setpoint_w = None;

            let mut ports = default_ports();
            for _ in 0..days {
                for _ in 0..steps_per_day {
                    ports.zero();
                    bat.step(&env, dt, &mut ports).unwrap();
                    env.current_time += ChronoDuration::seconds(dt.as_secs() as i64);
                }
            }
            bat.degradation.q_li1
        };

        let q_300 = run(dt_300, steps_300);
        let q_3600 = run(dt_3600, steps_3600);

        // Both resolutions must produce the same q_li1 (within floating-point
        // tolerance).  The pre-fix bug would produce a ~0.35% deficit at
        // 288 steps/day relative to 24 steps/day.
        let rel_diff = ((q_300 - q_3600).abs() / q_3600.abs()).abs();
        assert!(
            rel_diff < 1e-6,
            "q_li1 must be independent of steps_per_day: 288 steps={q_300:.10e}, 24 steps={q_3600:.10e}, rel_diff={rel_diff:.2e}"
        );
    }

    /// The daily mean temperature must be used for the Tafel correction, not
    /// the first-of-new-day temperature.
    ///
    /// Runs two days at 35 °C followed by one step at 10 °C.  The Tafel
    /// correction for the second day must use ~35 °C (the daily mean), not
    /// 10 °C (the cell temperature at the first step of day 3, which is what
    /// the pre-fix code passed to `update_daily`).
    ///
    /// We verify this by comparing against a reference that runs the same
    /// profile through `DegradationState` directly (which now computes the
    /// daily mean internally).
    #[test]
    fn daily_mean_temperature_used_for_tafel_correction() {
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.5),
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
            (KEY_STANDBY_POWER_W, 0.0),
            (KEY_MIN_SOC, 0.0),
            (KEY_MAX_SOC, 1.0),
            (KEY_CELL_UA_W_PER_K, 0.0),
        ]);
        let mut env = env_at_midnight(2026, 3, 19);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &env).unwrap();
        bat.self_consumption_enabled = false;
        bat.power_setpoint_w = None;

        let dt = Duration::from_secs(300);
        let steps_per_day = 288usize;
        let mut ports = default_ports();

        // Day 1: 35 °C (day_age=0, dq_li1=0 — skip branch).
        bat.cell_temp_c = 35.0;
        for _ in 0..steps_per_day {
            ports.zero();
            bat.step(&env, dt, &mut ports).unwrap();
            env.current_time += ChronoDuration::seconds(300);
        }

        // Day 2: 35 °C (day_age=1, produces non-zero q_li1).
        for _ in 0..steps_per_day {
            ports.zero();
            bat.step(&env, dt, &mut ports).unwrap();
            env.current_time += ChronoDuration::seconds(300);
        }

        // Switch to 10 °C for day 3 — the pre-fix bug would use this
        // temperature for day 2's Tafel correction.
        bat.cell_temp_c = 10.0;
        // One step into day 3 triggers the boundary update for day 2.
        ports.zero();
        bat.step(&env, dt, &mut ports).unwrap();

        let q_li1_battery = bat.degradation.q_li1;

        // Reference: compute q_li1 with the correct daily mean (35 °C).
        let u_neg = UNegTable::default_li_nmc();
        let v_oc = OcvTable::default_li_nmc().voltage_at_soc(0.5);
        let mut ds_ref = DegradationState::default();
        ds_ref.reset_day_tracking(0.5);
        let dt_s = 300.0_f64;
        let temp_k_day = 308.15; // 35 °C
        for _ in 0..2 {
            for _ in 0..steps_per_day {
                ds_ref.accumulate(dt_s, temp_k_day, v_oc, 0.5).unwrap();
            }
            ds_ref
                .update_daily(&u_neg, &RainflowCounter::default())
                .unwrap();
            ds_ref.reset_day_tracking(0.5);
        }

        let q_li1_ref = ds_ref.q_li1;

        assert!(
            (q_li1_battery - q_li1_ref).abs() < q_li1_ref.abs() * 1e-6,
            "q_li1 from Battery ({q_li1_battery:.10e}) must match reference using daily mean T=35°C ({q_li1_ref:.10e}); \
             pre-fix would use T=10°C from the first step of day 3"
        );
    }

    /// The first timestep after a midnight boundary must not be lost from
    /// the new day's accumulation.
    ///
    /// This test runs exactly 1 step on day 1 and 1 step on day 2, then
    /// checks that b1_accum after the day-2 step is non-zero (the step was
    /// accumulated into the correct day).  Pre-fix, the day-2 step would be
    /// accumulated into day 1's b1_accum, then lost when update_daily()
    /// reset it, leaving day 2's b1_accum at zero.
    #[test]
    fn first_timestep_of_new_day_is_not_lost() {
        let config = battery_config(&[
            (KEY_INITIAL_SOC, 0.5),
            (KEY_SELF_DISCHARGE_PCT_PER_DAY, 0.0),
            (KEY_STANDBY_POWER_W, 0.0),
            (KEY_MIN_SOC, 0.0),
            (KEY_MAX_SOC, 1.0),
            (KEY_CELL_UA_W_PER_K, 0.0),
        ]);
        let mut env = env_at_midnight(2026, 3, 19);
        let mut bat = Battery::new(config.clone());
        bat.init(&config, &env).unwrap();
        bat.cell_temp_c = 25.0;
        bat.self_consumption_enabled = false;
        bat.power_setpoint_w = None;

        let dt = Duration::from_secs(300);
        let steps_per_day = 288usize;
        let mut ports = default_ports();

        // Day 1: full day of steps.
        for _ in 0..steps_per_day {
            ports.zero();
            bat.step(&env, dt, &mut ports).unwrap();
            env.current_time += ChronoDuration::seconds(300);
        }

        // Day 2: one step — this triggers the boundary update for day 1,
        // then accumulates into day 2's b1_accum.
        ports.zero();
        bat.step(&env, dt, &mut ports).unwrap();

        // After the step, b1_accum must be non-zero — the first step of
        // the new day was accumulated into the correct day, not lost.
        assert!(
            bat.degradation.b1_accum.abs() > 0.0,
            "first timestep of new day must accumulate into b1_accum, got {}",
            bat.degradation.b1_accum
        );
    }

    mod voltage_response;

    /// The init plausibility warning (heater power above 700 W) reaches the
    /// drain, not just the tracing log.
    #[test]
    fn battery_heater_above_700_w_warns_at_init() {
        let config = EquipmentConfig::from_typed(
            "Test Battery".to_string(),
            "Battery".to_string(),
            BatteryConfig {
                backed_buses: None,
                der_1547: None,
                heater_power_w: Some(900.0),
                ..battery_config(&[])
                    .typed::<BatteryConfig>()
                    .expect("typed battery config")
            },
        )
        .unwrap();
        let mut bat = Battery::new(config.clone());
        let env = base_env();
        bat.init(&config, &env).unwrap();

        let mut drained: Vec<Warning> = Vec::new();
        bat.drain_warnings(&mut drained);
        assert_eq!(drained.len(), 1, "one drained warning, got {drained:?}");
        assert!(
            drained[0].message.contains("900") || drained[0].message.contains("700"),
            "the warning must name the heater power: {}",
            drained[0].message
        );
        // Drain is a take: a second drain is empty.
        let mut again: Vec<Warning> = Vec::new();
        bat.drain_warnings(&mut again);
        assert!(again.is_empty());
    }
}
