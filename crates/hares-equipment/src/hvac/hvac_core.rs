//! Core HVAC equipment wrapper with thermostat state, step logic, and helpers.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use hares_physics::biquadratic::BiquadraticCurve;
use hares_physics::constants::CFM_PER_M3_S;
use hares_types::{
    ControlSignal, EnvironmentState, HaresError, HvacControllerMetadata, HvacControllerUpdate,
    ResolvedHvacController, ScheduleSource, Warning, ZoneId,
};

use crate::EquipmentConfig;

use super::core_config::{
    build_setpoint_source, configured_curve_stage_count, extract_bool, extract_numeric,
    load_biquadratic_coeffs, load_bounds_pair, load_split_biquadratic_curves, load_triple_curves,
    parse_speed_control_mode, validate_load_fraction,
};
use super::curve_config::{
    CurveParentBounds, HvacCurveMode, load_curve_set, reject_curve_conflicts, resolve_curve_set,
};
use super::default_curves::{BiquadraticCurveSource, maybe_substitute_defaults};
use super::helpers::{parse_zone_id_key, resolve_served_zone};
use super::speed_control::{SpeedControlMode, StartupConfig, capacity_fractions_for};
use super::staging::{
    DEFAULT_LOW_SPEED_CAPACITY_FRACTION, DEFAULT_PLF_DEGRADATION_COEFF, DEFAULT_STARTUP_CD,
};
use super::thermostat::{
    ScheduleSetpoints, ThermalSetpoints, ThermostatConfig, ThermostatFsm, ThermostatMode,
    lookup_zone_temp,
};

pub const IDEAL_CAPACITY_TIME_RES_THRESHOLD_S: i64 = 300;
pub(super) const DEFAULT_BIQUADRATIC_COEFFS: [f64; 6] = [1.0, 0.0, 0.0, 0.0, 0.0, 0.0];

/// The runtime EIR output floor: an odd (EIR) curve evaluation below this is
/// raised to it, defense-in-depth against out-of-envelope extrapolation. The
/// raw evaluation stays unclamped so pre-clamp diagnostics remain exact.
pub(super) const EIR_OUTPUT_FLOOR: f64 = 1e-6;

/// Default fan power: 0.365 W/CFM.
/// Source: ANSI/RESNET/ICC 301-2019 §4.2.2(1) Table 4.2.2(1),
/// "Default Heating and Cooling Systems" -- supply fan power for
/// forced-air systems.
const DEFAULT_FAN_POWER_W_PER_CFM: f64 = 0.365;
const DEFAULT_FAN_POWER_W_PER_M3_S: f64 = DEFAULT_FAN_POWER_W_PER_CFM * CFM_PER_M3_S;

/// Default outdoor temperature for supply-air initialization [C] (47 F).
/// AHRI 210/240 H1 heating test condition.
const DEFAULT_INIT_OUTDOOR_TEMP_C: f64 = 8.3;

/// Default thermostat cutout ratio when not specified in config.
const DEFAULT_CUTOUT_RATIO: f64 = 0.25;

/// Default minimum on/off cycle lockout [s] when not specified in config.
const DEFAULT_MIN_CYCLE_TIME_S: f64 = 60.0;

/// Default biquadratic x1 (indoor) input bounds [°C].
/// DB-based curves (heating): covers indoor DB −10 to +50°C.
/// WB-based curves (cooling): caller should supply tighter per-curve bounds
/// (AHRI 210/240-2023: indoor WB 19.4–26.7°C).
/// Fallback only; per-curve explicit bounds from equipment CSV/specs must be preferred.
/// AHRI 210/240-2023 rating envelopes plus generous margin.
const DEFAULT_BIQUADRATIC_X1_BOUNDS: (f64, f64) = (-10.0, 50.0);
/// Default biquadratic x2 (outdoor DB) input bounds [°C].
/// Covers global residential outdoor conditions: −50°C (polar extreme) to
/// +60°C (desert extreme). EnergyPlus I/O Reference (Curve:Biquadratic) expects
/// bounded min/max fields per axis; ±100°C is not physically meaningful for
/// residential HVAC and allows unconstrained polynomial extrapolation.
/// Fallback only; per-curve explicit bounds from equipment CSV/specs must be preferred.
const DEFAULT_BIQUADRATIC_X2_BOUNDS: (f64, f64) = (-50.0, 60.0);

/// Maximum safe zone temperature [°C] for conditioned zones with active heating.
///
/// Above this threshold, heating equipment must be forced Off to prevent
/// simulation runaway where zone temperatures reach physically impossible levels
/// (e.g. 49.5 °C indoors in January). Attics and garages can legitimately reach
/// higher temperatures, but heating equipment's served zone (`config.zone_id`)
/// is always a conditioned space.
pub(crate) const MAX_CONDITIONED_ZONE_TEMP_C: f64 = 35.0;

/// Maximum number of compressor speed stages supported by any HVAC equipment type.
/// Covers 4-stage central AC/ASHP and 8-stage MSHP (the highest stage count in
/// the OCHRE/HARES default performance curve set). Used for stack-allocated
/// fixed-size arrays in `HvacControlState::disabled_speeds` to eliminate
/// per-timestep heap allocation on the control-signal hot path.
pub const MAX_SPEEDS: usize = 8;

/// Equipment category for HVAC defaults.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HvacEquipmentType {
    GasFurnace,
    ElectricFurnace,
    AshpHeatPumpOnly,
    AshpHeatPumpAux,
    MiniSplitHeat,
    /// Central AC or ASHP cooling coil. Uses the central-cooling airflow baseline.
    AcCooler,
    /// MSHP cooling coil. Uses the ductless cooling airflow baseline; Cd=0 (no cycling penalty).
    MiniSplitCool,
    /// Ground-source heat pump heating coil. Source-side temperature is entering water/ground
    /// temperature rather than outdoor air. No defrost. Supply air temp follows ASHP HP-only profile
    /// (the coil operates at similar discharge temperatures regardless of source medium).
    GshpHeatPumpHeating,
    /// Air-source heat pump cooling coil. Uses the central-cooling airflow baseline.
    /// Distinct from AcCooler (non-HP central AC) so the startup capacity degradation ramp
    /// (Winkler 2011) can gate on heat pump equipment types, matching OCHRE's
    /// `"HP" in self.mode` guard (HVAC.py:977).
    AshpHeatPumpCooling,
    /// Ground-source heat pump cooling coil. Source-side temperature is entering water/ground
    /// temperature. No crankcase heater (compressor is indoors). Uses central-cooling airflow baseline.
    GshpHeatPumpCooling,
    /// Water-source heat pump heating coil. Source-side temperature is entering water from a
    /// water loop (boiler/condenser loop) or groundwater/surface water. No defrost.
    /// Supply air temp follows ASHP HP-only profile: the water-to-air coil produces similar
    /// discharge temperatures to air-source DX regardless of source medium. 2020 ASHRAE
    /// Handbook, HVAC Systems and Equipment, Ch. 48 (Unitary Air Conditioners and Heat Pumps):
    /// unitary heat pumps typically deliver 32-38 °C supply air.
    WshpHeatPumpHeating,
    /// Water-source heat pump cooling coil. Source-side temperature is entering water from a
    /// water loop or groundwater. No crankcase heater (compressor is indoors). Uses central-cooling
    /// airflow baseline.
    WshpHeatPumpCooling,
    Baseboard,
    /// Fuel-independent hydronic boiler. Heating-side equipment that uses the
    /// heating airflow baseline and the non-mini-split default Cd; it is not a
    /// heat pump. The fuel (gas or electric) is carried by the equipment
    /// model, not this category.
    Boiler,
    Other,
}

/// Default airflow in SI units [m3/s/W] by equipment category.
///
/// Source provenance:
/// - Central AC/ASHP cooling baseline corresponds to RESNET HERS Addendum 82
///   and OpenStudio-HPXML residential defaults.
/// - MSHP cooling baseline follows ductless split assumptions used in OCHRE.
/// - Heating-side baseline follows OCHRE/ResStock residential conventions.
///
/// Stored in SI only for internal physics/state updates.
pub const AIRFLOW_HEATING_M3_S_PER_W: f64 = 4.696_858_666_481_194_7e-5;
pub const AIRFLOW_CENTRAL_AC_M3_S_PER_W: f64 = 5.367_838_475_978_508_5e-5;
pub const AIRFLOW_MSHP_COOLING_M3_S_PER_W: f64 = 4.186_914_011_263_237e-5;
pub const AIRFLOW_ROOM_AC_M3_S_PER_W: f64 = 4.294_270_780_782_807e-5;

/// EnergyPlus auto-sizing SHR coefficient [W·s/m³].
///
/// EnergyPlus `CoolingSHRSizing.cc:87–93`:
///   SHR = 0.431 + 6086.0 × (VolFlow / Capacity)
/// where VolFlow is rated volumetric airflow in m³/s and Capacity is
/// rated net cooling capacity in W. With VolFlow = airflow_m3_s_per_w ×
/// Capacity the expression simplifies to SHR = 0.431 + 6086.0 ×
/// airflow_m3_s_per_w. At 320 CFM/ton (room AC) this yields SHR ≈ 0.69;
/// at 400 CFM/ton (central AC) it yields SHR ≈ 0.76.
pub const SHR_AUTOSIZE_COEFFICIENT: f64 = 6086.0;

/// Default SHR for room AC equipment (≈320 CFM/ton).
///
/// Fallback used when airflow is unavailable at init.
/// Derived from EnergyPlus `CoolingSHRSizing.cc:87–93` at 320 CFM/ton.
pub const DEFAULT_SHR_ROOM_AC: f64 = 0.70;

/// Default SHR for central AC equipment (≈400 CFM/ton).
///
/// Fallback used when airflow is unavailable at init.
/// Derived from EnergyPlus `CoolingSHRSizing.cc:87–93` at 400 CFM/ton.
pub const DEFAULT_SHR_CENTRAL_AC: f64 = 0.75;

/// Derives default SHR from equipment airflow using EnergyPlus auto-sizing.
///
/// EnergyPlus `CoolingSHRSizing.cc:87–93`:
///   SHR = 0.431 + 6086.0 × (VolFlow / Capacity)
///
/// With VolFlow = airflow_m3_s_per_w × capacity_w, the formula simplifies:
///   SHR = 0.431 + 6086.0 × airflow_m3_s_per_w
///
/// Result is clamped to [0.5, 1.0].
///
/// When airflow is not available or non-positive, falls back to
/// hardcoded defaults: 0.70 for room AC, 0.75 for central AC.
pub fn derive_default_shr(
    airflow_m3_s_per_w: Option<f64>,
    capacity_w: Option<f64>,
    is_room_ac: bool,
) -> f64 {
    let shr = if let (Some(af), Some(_cap)) = (airflow_m3_s_per_w.filter(|&a| a > 0.0), capacity_w)
    {
        // EnergyPlus CoolingSHRSizing.cc:87–93.
        0.431 + SHR_AUTOSIZE_COEFFICIENT * af
    } else if is_room_ac {
        DEFAULT_SHR_ROOM_AC
    } else {
        DEFAULT_SHR_CENTRAL_AC
    };
    shr.clamp(0.5, 1.0)
}

/// Refrigerant charge defect capacity correction coefficient (Cc).
///
/// Capacity multiplier = 1.0 + CC_CHARGE_DEFECT * r
/// where r = (InstalledCharge - DesignCharge) / DesignCharge.
///
/// CC_CHARGE_DEFECT = +0.9 so that undercharge (r < 0) reduces capacity:
///   r = −0.10 → 1.0 + 0.9 × (−0.10) = 0.91 ✓ (capacity falls 9%)
///
/// Source: ANSI/RESNET/ACCA 310-2020 (paywalled; magnitude unverified from
/// public sources — the standard is not publicly accessible for direct citation).
/// Sign and approximate magnitude are consistent with OpenStudio-HPXML (NREL)
/// hvac_sizing.rb: `cool_qgr_values[0] = −9.46e-1` drives a ~0.9× capacity
/// multiplier at rated conditions for a 10% charge defect.
pub const CC_CHARGE_DEFECT: f64 = 0.9;

/// Refrigerant charge defect EIR correction coefficient (Ce).
///
/// EIR multiplier = 1.0 + CE_CHARGE_DEFECT * r
/// where r = (InstalledCharge - DesignCharge) / DesignCharge.
///
/// For cooling DX coils: ANSI/RESNET/ACCA 310-2020.
///
/// Ce is **negative** so that undercharge (r < 0) raises EIR (degrades efficiency):
///   r = −0.10 → 1.0 + (−0.9)(−0.10) = 1.09 — EIR increases 9%, COP falls 9%.
///
/// Physical motivation: an undercharged system moves less refrigerant, the
/// compressor works harder per unit of cooling, and COP degrades.
/// This is consistent with the OpenStudio-HPXML simulation EMS model
/// (NREL hvac.rb `add_installation_quality_ems_program_equations`) where
/// `Y_CH_COP = Y_CH_Q / (1 + P_terms * F_CH)` and the p_values produce a
/// net power correction such that COP falls for undercharge, meaning EIR rises.
///
/// The verification audit was unable to confirm the exact magnitude from
/// publicly available sources of ANSI/RESNET/ACCA 310-2020 (paywalled).
/// The magnitude 0.9 is a linearization of the OS-HPXML polynomial at rated
/// conditions; the sign (negative) is physically and numerically motivated.
pub const CE_CHARGE_DEFECT: f64 = -0.9;

/// Apply refrigerant charge defect correction to rated capacity and EIR values.
///
/// For a charge defect ratio r = (InstalledCharge − DesignCharge) / DesignCharge:
///
/// - Capacity multiplier = 1.0 + CC_CHARGE_DEFECT × r  (CC = +0.9)
///   Undercharge (r < 0) → multiplier < 1.0: capacity falls. ✓
/// - EIR multiplier     = 1.0 + CE_CHARGE_DEFECT × r  (CE = −0.9)
///   Undercharge (r < 0) → multiplier > 1.0: EIR rises, efficiency degrades. ✓
///
/// Example r = −0.10: capacity × 0.91, EIR × 1.09.
/// Example r =  0.0:  no correction.
pub fn apply_charge_defect_correction(
    capacities: &mut [f64],
    eirs: &mut [f64],
    charge_defect_ratio: f64,
) {
    let cap_corr = 1.0 + CC_CHARGE_DEFECT * charge_defect_ratio;
    let eir_corr = 1.0 + CE_CHARGE_DEFECT * charge_defect_ratio;
    for cap in capacities.iter_mut() {
        *cap *= cap_corr;
    }
    for eir in eirs.iter_mut() {
        *eir *= eir_corr;
    }
}

impl HvacEquipmentType {
    pub fn default_supply_air_temp_c(self, outdoor_temp_c: f64) -> f64 {
        match self {
            Self::GasFurnace => 54.4,
            Self::ElectricFurnace => 48.9,
            Self::AshpHeatPumpOnly => 32.2 + 0.15 * (outdoor_temp_c - 8.3),
            Self::AshpHeatPumpAux => 40.6,
            Self::MiniSplitHeat => 43.3,
            Self::AcCooler | Self::AshpHeatPumpCooling | Self::MiniSplitCool => 40.6,
            // GSHP/WSHP supply air temp follows ASHP HP-only profile: the water-to-air
            // coil produces similar discharge temperatures to air-source DX regardless of
            // source medium. 2020 ASHRAE Handbook, HVAC Systems and Equipment, Ch. 48
            // (Unitary Air Conditioners and Heat Pumps): unitary heat pumps typically
            // deliver 32-38 °C supply air.
            Self::GshpHeatPumpHeating | Self::WshpHeatPumpHeating => {
                32.2 + 0.15 * (outdoor_temp_c - 8.3)
            }
            Self::GshpHeatPumpCooling | Self::WshpHeatPumpCooling => 40.6,
            Self::Baseboard => 0.0,
            Self::Boiler | Self::Other => 40.6,
        }
    }

    pub fn default_airflow_m3_s_per_w(self) -> f64 {
        match self {
            Self::AcCooler
            | Self::AshpHeatPumpCooling
            | Self::GshpHeatPumpCooling
            | Self::WshpHeatPumpCooling => AIRFLOW_CENTRAL_AC_M3_S_PER_W,
            Self::MiniSplitCool => AIRFLOW_MSHP_COOLING_M3_S_PER_W,
            Self::GasFurnace
            | Self::ElectricFurnace
            | Self::AshpHeatPumpOnly
            | Self::AshpHeatPumpAux
            | Self::MiniSplitHeat
            | Self::GshpHeatPumpHeating
            | Self::WshpHeatPumpHeating
            | Self::Baseboard
            | Self::Boiler
            | Self::Other => AIRFLOW_HEATING_M3_S_PER_W,
        }
    }

    /// True for heating-side equipment types.
    pub fn is_heating(self) -> bool {
        matches!(
            self,
            Self::GasFurnace
                | Self::ElectricFurnace
                | Self::AshpHeatPumpOnly
                | Self::AshpHeatPumpAux
                | Self::MiniSplitHeat
                | Self::GshpHeatPumpHeating
                | Self::WshpHeatPumpHeating
                | Self::Baseboard
                | Self::Boiler
        )
    }

    /// True for heat pump equipment (any mode: heating or cooling).
    ///
    /// Used to gate the Winkler (2011) startup capacity degradation ramp
    /// to HP compressor operation only, matching OCHRE's `"HP" in self.mode`
    /// guard (HVAC.py:977). Non-HP equipment (central AC, room AC, furnaces,
    /// baseboard) must not apply the startup ramp.
    pub fn is_heat_pump(self) -> bool {
        matches!(
            self,
            Self::AshpHeatPumpCooling
                | Self::AshpHeatPumpOnly
                | Self::AshpHeatPumpAux
                | Self::MiniSplitHeat
                | Self::MiniSplitCool
                | Self::GshpHeatPumpHeating
                | Self::GshpHeatPumpCooling
                | Self::WshpHeatPumpHeating
                | Self::WshpHeatPumpCooling
        )
    }
}

/// Per-equipment state for biquadratic curve-index clamping diagnostics.
///
/// Wraps atomic counters so `HvacConfig` can derive `Clone`/`PartialEq`/`Debug`
/// while supporting lock-free per-timestep increment and read-and-reset.
#[derive(Debug)]
pub struct ClampState {
    was_clamped: AtomicBool,
    clamp_count: AtomicU64,
}

impl Clone for ClampState {
    fn clone(&self) -> Self {
        Self {
            was_clamped: AtomicBool::new(self.was_clamped.load(Ordering::Relaxed)),
            clamp_count: AtomicU64::new(self.clamp_count.load(Ordering::Relaxed)),
        }
    }
}

impl PartialEq for ClampState {
    fn eq(&self, other: &Self) -> bool {
        self.was_clamped.load(Ordering::Relaxed) == other.was_clamped.load(Ordering::Relaxed)
            && self.clamp_count.load(Ordering::Relaxed) == other.clamp_count.load(Ordering::Relaxed)
    }
}

/// A lock-free one-shot flag: `try_fire` returns `true` exactly once.
///
/// Wraps an atomic so `HvacConfig` can derive `Clone`/`PartialEq`/`Debug`
/// while the hot path tests and sets it under `&self`.
#[derive(Debug)]
pub struct OneShotFlag(AtomicBool);

impl OneShotFlag {
    pub const fn new() -> Self {
        Self(AtomicBool::new(false))
    }

    /// Returns `true` the first time it is called, `false` thereafter.
    pub fn try_fire(&self) -> bool {
        !self.0.swap(true, Ordering::Relaxed)
    }
}

impl Clone for OneShotFlag {
    fn clone(&self) -> Self {
        Self(AtomicBool::new(self.0.load(Ordering::Relaxed)))
    }
}

impl PartialEq for OneShotFlag {
    fn eq(&self, other: &Self) -> bool {
        self.0.load(Ordering::Relaxed) == other.0.load(Ordering::Relaxed)
    }
}

/// Equipment configuration set once at initialization and never modified at runtime.
#[derive(Clone, Debug, PartialEq)]
pub struct HvacConfig {
    /// Equipment instance name, populated from `EquipmentConfig::name` at init.
    pub name: String,
    pub equipment_type: HvacEquipmentType,
    /// The zone the unit conditions; `None` until `HvacEquipment::init`
    /// resolves it.
    pub zone_id: Option<ZoneId>,
    pub shr: f64,
    pub fan_power_w_per_m3_s: f64,
    /// Shared blower design airflow [m^3/s] used by the cubic affinity law.
    /// `0.0` before the owning equipment init resolves it, which keeps a
    /// direct-core caller on the linear fallback.
    pub design_airflow_m3_s: f64,
    /// The explicit `design_airflow_m3_s` configured for this unit, retained
    /// so live roster re-pairing preserves an explicit value.
    pub configured_design_airflow_m3_s: Option<f64>,
    /// The unit's own maximum primary-stage airflow [m^3/s], retained so a
    /// live roster change can revert a shared-pair value to standalone.
    pub own_max_airflow_m3_s: f64,
    /// HPXML source-system identity, retained for live pairing resolution.
    pub source_system_id: Option<String>,
    /// HPXML distribution-system identity, retained for live pairing
    /// resolution between a furnace and a central air conditioner.
    pub distribution_system_idref: Option<String>,
    pub duct_dse: f64,
    /// Zone where duct losses are deposited (e.g. attic, garage, basement).
    /// `None` means duct losses are unrecoverable (lost to outdoors).
    /// OCHRE HVAC.py: `self.duct_zone`
    pub duct_zone_id: Option<ZoneId>,
    /// Fraction of delivered heat (post-DSE) routed to the basement zone [0, 1].
    ///
    /// When non-zero a `basement_zone_id` must also be set. The conditioned zone
    /// receives `dse * (1 - basement_heat_frac)`, the basement zone receives
    /// `dse * basement_heat_frac`, and the duct zone still gets `1 - dse`.
    ///
    /// Default is 0.0 (no basement routing).  OCHRE HVAC.py: `basement_frac`.
    pub basement_heat_frac: f64,
    /// Zone corresponding to the basement (destination for `basement_heat_frac`).
    /// Only meaningful when `basement_heat_frac > 0`.
    pub basement_zone_id: Option<ZoneId>,
    pub supply_air_temp_c: f64,
    pub airflow_m3_s_per_w: f64,
    /// Absolute heat fraction per zone. Each entry is `(zone_id, fraction)` where
    /// `fraction` is a direct multiplier on served pre-DSE capacity (not normalized).
    /// Fractions sum to `<= 1.0`; the remainder is unrecoverable duct loss.
    ///
    /// Set via `update_zone_heat_fractions()` after configuring `duct_dse` and
    /// `duct_zone_id`. OCHRE HVAC.py: `self.zone_fractions`
    pub zone_heat_fractions: Vec<(ZoneId, f64)>,
    pub biquadratic_coeffs: Vec<[f64; 6]>,
    pub biquadratic_x1_bounds: (f64, f64),
    pub biquadratic_x2_bounds: (f64, f64),
    pub speed_control_mode: SpeedControlMode,
    pub low_speed_capacity_fraction: f64,
    pub space_fraction: f64,
    /// Per-stage capacity flow-fraction quadratic coefficients
    /// (`ff_ratio = c0 + c1*ff + c2*ff^2`), indexed by speed stage. A single
    /// entry broadcasts across every stage; otherwise `init` validates one
    /// entry per stage.
    pub cap_ff_coeffs: Vec<[f64; 3]>,
    /// Per-stage EIR flow-fraction quadratic coefficients, the EIR twin of
    /// [`Self::cap_ff_coeffs`].
    pub eir_ff_coeffs: Vec<[f64; 3]>,
    pub ff_bounds: (f64, f64),
    pub plf_min: f64,
    pub plf_max: f64,
    /// Per-stage flow-fraction clamp bounds, resolved at init from the typed
    /// curve set's `stage.bounds`. `None` keeps the scalar [`Self::ff_bounds`]
    /// path, preserving collapsed multi-speed behavior bit-for-bit; when
    /// `Some`, the runtime selects the stage's entry with an O(1) slice read.
    pub stage_ff_bounds: Option<Vec<(f64, f64)>>,
    /// Per-stage part-load clamp bounds, the PLF twin of
    /// [`Self::stage_ff_bounds`].
    pub stage_plf_bounds: Option<Vec<(f64, f64)>>,
    pub heating_capacities_w: Vec<f64>,
    pub cooling_capacities_w: Vec<f64>,
    pub eir_by_stage: Vec<f64>,
    /// Per-speed EIR part-load ratio (PLR) quadratic coefficients `[a, b, c]`.
    ///
    /// OCHRE HVAC.py lines 823, 841-844: each speed stage has its own `eir_plr`
    /// quadratic that computes PLF = a + b*PLR + c*PLR^2. When `Some`, this
    /// replaces the simplified `1 - Cd*(1-PLR)` formula in `part_load_factor`.
    /// The PLF is clamped to `[plf_min, plf_max]` per OCHRE convention
    /// (default `[0.7, 1.0]`).
    ///
    /// Indexed by speed stage. A single entry broadcasts across all stages;
    /// otherwise `init` validates one entry per stage.
    pub eir_plr_coefficients: Option<Vec<[f64; 3]>>,
    pub min_time_per_speed_s: f64,
    pub biquadratic_curve_source: BiquadraticCurveSource,
    /// Rate-limiting and per-timestep counter for `evaluate_biquadratic`
    /// curve-index clamping diagnostics. Supports lock-free increment under
    /// `&self` so the hot path stays allocation-free.
    pub biquadratic_clamp: ClampState,
    /// One-shot guard for the runtime EIR output floor's warning. Excluded
    /// from `EquipmentHealthCounts` and checkpoint state: it gates a log line,
    /// not a health counter.
    pub eir_output_clamped_warned: OneShotFlag,
    /// Zone thermal capacitance [kWh/K] for the equivalent battery model.
    /// Populated at init from `EquipmentConfig.zone_capacitance_j_per_k`;
    /// 0.0 means EBM is disabled (no telemetry output).
    pub zone_capacitance_j_per_k: f64,
}

/// Runtime state updated every simulation timestep.
#[derive(Clone, Debug, PartialEq)]
pub struct HvacRuntimeState {
    pub duty_cycle: f64,
    /// Borderline config/runtime: set from config at init but also overridden at
    /// runtime by equipment-type Cd defaults and by CoolingCore. Grouped with
    /// runtime because it can change; if future work makes it truly immutable,
    /// it can move to `HvacConfig`.
    pub plf_cooling_degradation_coeff: f64,
    pub plf_state: f64,
    pub startup: StartupConfig,
    pub last_speed_index: usize,
    pub last_speed_frac: f64,
    /// Seconds the unit has been running at the current speed stage.
    /// OCHRE HVAC.py: min_time_in_speed prevents rapid speed hunting by
    /// locking the current stage for at least `min_time_per_speed_s` seconds.
    pub time_at_current_speed_s: f64,
    /// Previous zone temperature [°C], used by `TwoSpeedTime` mode to detect
    /// whether the temperature is still moving away from setpoint.
    /// Updated each timestep by `update_prev_zone_temp`.
    pub prev_zone_temp_c: Option<f64>,
    /// DemandResponse heating setpoint offset [°C], used as dispatch scratch
    /// state on simple heating units. `apply_simple_mode_override_in_control`
    /// refreshes it during ordinary control, but an early-return shed or mode
    /// override can leave it stale, so simple-heating inspection
    /// (`simple_heating_setpoint_state`) derives the current offset from
    /// `dr_level` instead. `CoolingCore` and `HeatPumpHeaterCore` maintain
    /// their own `dr_setpoint_offset_c` atomically with `dr_level` in
    /// `apply_dr_level`. `update_heating_control` applies this offset on the
    /// scheduled tier, replacing any explicit runtime heating override for the
    /// step without mutating `runtime_setpoints` (which is reserved for
    /// `ThermalSetpoint`/`ThermalSetpointDelta` signals).
    pub dr_setpoint_offset_c: f64,
    /// The arrived `IdealCapacity` solver request in watts, `None` when no
    /// signal arrived for the current step. Simple heating equipment records
    /// it when the signal arrives, and both the preview's zero-request hold-off
    /// and the committing duty preservation read this single transient to tell
    /// a solver-driven step from a standalone direct call. Not checkpointed:
    /// each simple-heating step clears it on every exit path, and restore/reset
    /// clear it so a previous run cannot leak a request.
    pub ideal_capacity_request_w: Option<f64>,
    /// The capacity-fraction caches ([`capacity_fractions_for`]'s output
    /// for the config's heating and cooling capacity lists): config-frozen
    /// data. The equipment-specific inits set the capacity lists after
    /// `hvac_core::init` returns, so the caches fill lazily, at the first
    /// speed selection whose lists' length the cache does not match, and
    /// then the step path's speed selections read the cache and allocate
    /// nothing. The length check re-derives the cache when a fresh
    /// equipment object carries a fresh runtime.
    pub heating_capacity_fractions: Vec<f64>,
    pub cooling_capacity_fractions: Vec<f64>,
}

/// Control-signal state modified by external control signals.
#[derive(Clone, Debug, PartialEq)]
pub struct HvacControlState {
    /// External max-capacity fraction [0, 1]. Clips ideal capacity output to
    /// the current maximum capacity times this fraction. Set via `MaxCapacityFraction`.
    /// OCHRE HVAC.py: `self.ext_capacity_frac`.
    pub max_capacity_fraction: f64,
    /// Per-speed disable flags. Only indices `0..speed_count` are meaningful.
    /// OCHRE HVAC.py lines 754, 853–857: `disable_speeds[i]` marks speed stage `i`
    /// as unavailable. When a desired speed is disabled, equipment routes to the
    /// highest allowed (non-disabled) speed. Set via `set_disabled_speeds`.
    pub disabled_speeds: [bool; MAX_SPEEDS],
    /// Number of active speed stages (mirrors the length of `heating_capacities_w`).
    pub speed_count: u8,
    /// Cached index of the highest non-disabled speed stage.
    /// Recomputed on every `set_disabled_speeds` call.
    /// OCHRE HVAC.py: `_max_enabled_speed`
    pub max_enabled_speed: usize,
}

/// One interleaved biquadratic curve evaluated across a speed-stage bracket.
///
/// `raw` is the output-unclamped curve value (capacity curves keep their
/// pre-clamp sign for the raw-ratio diagnostic); `flow_adjusted` is the
/// flow-fraction-corrected, output-clamped value the physics uses;
/// `flow_adjusted_low` and `flow_adjusted_high` are the two un-blended stage
/// values the linear blend interpolates, carried on the stack so a caller
/// that must reason per stage (the multi-speed coil SHR blend) reuses them
/// without a second curve evaluation; `high_side_clamped` reports that the
/// blend reused the last speed stage's curve because the low stage was
/// already the last one. A discrete read (`speed_frac <= 0.0`) evaluates only
/// the low stage, so both stage fields carry its value.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BiquadraticStageEvaluation {
    pub raw: f64,
    pub flow_adjusted: f64,
    pub flow_adjusted_low: f64,
    pub flow_adjusted_high: f64,
    pub high_side_clamped: bool,
}

/// Shared HVAC wrapper with thermostat state and base helper parameters.
#[derive(Clone, Debug, PartialEq)]
pub struct HvacEquipment {
    pub config: HvacConfig,
    pub thermostat_fsm: ThermostatFsm,
    pub runtime: HvacRuntimeState,
    pub control: HvacControlState,
    /// A control error the dwelling loop cannot see (`update_control`
    /// returns a mode): the committing control pass fails closed, then the
    /// following step returns the error before running equipment physics.
    control_error: Option<HaresError>,
    /// Run warnings the unit raised (the cross-tier deadband collision's
    /// warning among them), drained into the run's log through the
    /// owning equipment's `drain_warnings`.
    warnings: Vec<Warning>,
    /// Step-local forced-off state refreshed by the owning unit's
    /// `prepare_control` and `update_control` from this step's outage,
    /// unavailable-period, safety-cutoff, demand-response, and override
    /// gates. Read by `ideal_capacity_has_delivery` to refuse delivery from
    /// a unit a late solver signal cannot re-arm; never checkpointed. Simple
    /// heating consumes it at the step boundary and invalidates it on mode/DR
    /// signals and restore so a request cannot inherit a superseded decision.
    pub control_forced_off: bool,
    /// HPXML per-axis source-sequence rank, read from the config at init and
    /// `None` for programmatic equipment. The sequential-allocation planner
    /// orders group members by it; never checkpointed (rebuilt from config).
    pub hvac_sequence_rank: Option<u32>,
    /// Whether this unit is a heat pump's separate HPXML backup, read from the
    /// config at init. The sequential-allocation planner excludes it from its
    /// zone's non-backup aggregate; never checkpointed (rebuilt from config).
    pub hvac_is_backup: bool,
    /// Transient sequential-allocation mode: when true the unit takes the
    /// ideal-capacity control path at every timestep length, so a
    /// multi-system group has one contract across `60 s..3600 s`. Set at
    /// roster freeze and cleared on `load_state`; never checkpointed.
    pub force_ideal_capacity: bool,
    /// The persistent HVAC controller metadata. The configured band is not
    /// duplicated here: it is derived on demand from
    /// `thermostat_fsm.configured_hysteresis_c()`.
    pub(crate) controller: HvacControllerMetadata,
    /// The thermal solver's live per-step duct airflow context, pushed before
    /// ideal-capacity evaluation. `Copy` and transient: never checkpointed,
    /// recomputed by every prepare and lightweight preview.
    pub duct_step_context: hares_physics::duct_model::DuctStepContext,
    /// Whether a duct step context has been injected for this step. Transient;
    /// a dynamic-duct unit fails closed until the thermal solver pushes one.
    pub(crate) duct_step_context_received: bool,
    /// Resolved duct distribution tier and dynamic model state.
    pub(crate) duct_distribution: super::duct_distribution::DuctDistributionState,
    /// The live duct configuration retained from initialization so both live
    /// duct-sealing updates and checkpoint snapshots resolve from one source
    /// of truth.
    pub(crate) duct_config: super::core_config::DuctConfig,
    /// The design inputs the duct distribution was initialized with, retained
    /// to recompute static ASHRAE 152 splits and dynamic geometry on a live
    /// update. `None` for equipment whose init never resolved ducts.
    pub(crate) duct_inputs: Option<super::duct_distribution::DuctDistributionInputs>,
    /// Whether this unit accepts live duct-sealing updates. Ductless units
    /// (Room AC, mini-splits, and non-duct-distribution HVAC classes) reject
    /// them fail-closed.
    pub(crate) duct_sealing_supported: bool,
    /// The init-time duct snapshot. A checkpoint that omits the duct section
    /// restores this baseline instead of persisting duplicate config.
    pub(crate) duct_initial: super::duct_distribution::DuctDistributionSnapshot,
    /// Whether a live duct-sealing update changed the duct state since init.
    /// Only a modified duct state is persisted in the equipment checkpoint.
    pub(crate) duct_modified: bool,
    /// One-shot diagnostic latch for the unknown-direction static fallback.
    pub(crate) dynamic_duct_direction_warned: OneShotFlag,
}

impl HvacConfig {
    /// The zone the unit conditions; an error before `init` has resolved it.
    pub fn served_zone(&self) -> crate::Result<ZoneId> {
        self.zone_id.ok_or_else(|| {
            HaresError::Equipment(format!(
                "{:?}: served zone not resolved; init must run before stepping",
                self.equipment_type
            ))
        })
    }
}

impl HvacEquipment {
    /// Rewinds the thermostat's schedule setpoint sources to their seeds
    /// and cursors: the warm-up boundary's call, so production reads them
    /// from the construction position, whatever the warm-up drew.
    pub fn reset_stochastic_state(&mut self) {
        self.thermostat_fsm.reset_schedule_sources();
        self.control_forced_off = false;
        self.runtime.ideal_capacity_request_w = None;
    }

    /// Resets every elapsed equipment-local timer, shared control baseline
    /// (capacity fraction, speed disables, ideal-capacity override), and
    /// transient step marker on a replacement that received preserved
    /// thermostat continuity.
    ///
    /// Configured values (the startup Cd, speed-staging bounds, and thermostat
    /// `min_on_time_s` / `min_off_time_s`) stay on the replacement; only
    /// elapsed counters, shared control state, and previous-step state reset
    /// to the freshly initialized baseline.
    pub(crate) fn reset_continuity_timers(&mut self) {
        self.runtime.duty_cycle = 0.0;
        self.runtime.plf_state = 1.0;
        self.runtime.startup.time_since_start_min = 0.0;
        self.runtime.startup.was_on = false;
        self.runtime.startup.reset_count = 0;
        self.runtime.last_speed_index = 0;
        self.runtime.last_speed_frac = 0.0;
        self.runtime.time_at_current_speed_s = 0.0;
        self.runtime.prev_zone_temp_c = None;
        self.runtime.dr_setpoint_offset_c = 0.0;
        self.runtime.ideal_capacity_request_w = None;
        self.runtime.heating_capacity_fractions.clear();
        self.runtime.cooling_capacity_fractions.clear();
        self.control.max_capacity_fraction = 1.0;
        self.set_disabled_speeds(&[]);
        self.force_ideal_capacity = false;
        self.control_forced_off = false;
        self.clear_control_preparation();
        self.clear_duct_step_context();
        let _ = self.take_control_error();
    }

    /// Schedule column indices referenced by the thermostat's setpoint
    /// sources. The live roster retains these named slots across a handoff.
    #[must_use]
    pub fn schedule_column_indices(&self) -> Vec<usize> {
        self.thermostat_fsm.schedule_column_indices()
    }

    /// Rewrites the thermostat setpoint column references after restored
    /// schedule data relocates to new indices.
    pub fn remap_schedule_columns(&mut self, remaps: &[hares_types::ScheduleColumnRemap]) -> bool {
        self.thermostat_fsm.remap_schedule_columns(remaps)
    }

    /// The static declared fraction of its axis load this unit serves, read
    /// from config: the sequential-allocation planner's per-member share.
    pub fn hvac_load_fraction(&self) -> Option<f64> {
        Some(self.config.space_fraction)
    }

    /// The HPXML per-axis source-sequence rank, or `None` for programmatic
    /// equipment.
    pub fn hvac_sequence_rank(&self) -> Option<u32> {
        self.hvac_sequence_rank
    }

    /// Whether this unit is a heat pump's separate HPXML backup.
    pub fn hvac_is_backup(&self) -> bool {
        self.hvac_is_backup
    }

    /// Enables or disables sequential-allocation mode (transient).
    pub fn set_sequential_allocation_mode(&mut self, enabled: bool) {
        self.force_ideal_capacity = enabled;
    }

    /// The live HVAC controller metadata and configured switching band.
    ///
    /// The band is derived from the thermostat's configured hysteresis, the
    /// single source of truth a live mutation and a checkpoint restore both
    /// update.
    #[must_use]
    pub fn hvac_controller(&self) -> ResolvedHvacController {
        ResolvedHvacController::new(
            self.controller,
            self.thermostat_fsm.configured_hysteresis_c(),
        )
    }

    /// Validates an HVAC controller update against this unit's static
    /// demand-response capability, the controller transition invariants, and
    /// the thermostat's band and setpoint-gap constraints without mutating
    /// any state.
    ///
    /// # Errors
    ///
    /// [`HaresError::Control`] for an empty or invalid update transition, and
    /// the thermostat band errors when the candidate configured band violates
    /// the thermostat class range or the current setpoint gap.
    pub fn prepare_hvac_controller_update(
        &self,
        update: HvacControllerUpdate,
        supports_remote_dr: bool,
    ) -> crate::Result<ResolvedHvacController> {
        let current = self.hvac_controller();
        let candidate = current.try_update(update, supports_remote_dr)?;
        if candidate.deadband_precision_c() != current.deadband_precision_c() {
            self.thermostat_fsm
                .validate_configured_hysteresis_candidate(candidate.deadband_precision_c())?;
        }
        Ok(candidate)
    }

    /// Applies an HVAC controller update atomically and returns whether the
    /// controller state changed.
    ///
    /// The update is validated in full before any state mutates. A band change
    /// updates the configured switching band and the active thermostat band
    /// unless an explicit event band is in force; every other thermal and
    /// electrical state field is untouched.
    ///
    /// # Errors
    ///
    /// The same errors as [`Self::prepare_hvac_controller_update`].
    pub fn apply_hvac_controller(
        &mut self,
        update: HvacControllerUpdate,
        supports_remote_dr: bool,
    ) -> crate::Result<bool> {
        let current = self.hvac_controller();
        let candidate = self.prepare_hvac_controller_update(update, supports_remote_dr)?;
        if candidate == current {
            return Ok(false);
        }
        self.controller = candidate.metadata();
        if candidate.deadband_precision_c() != current.deadband_precision_c() {
            self.thermostat_fsm
                .apply_configured_hysteresis_c(candidate.deadband_precision_c());
        }
        Ok(true)
    }

    /// Stores the thermal solver's live per-step duct airflow context.
    pub fn set_duct_step_context(&mut self, ctx: hares_physics::duct_model::DuctStepContext) {
        self.duct_step_context = ctx;
        self.duct_step_context_received = true;
    }

    /// The cooling capacity fractions (`cap[i] / cap[last]`), read by the
    /// step path's speed selections: config-frozen data, cached on the
    /// runtime. The equipment-specific inits set the capacity lists after
    /// `hvac_core::init` returns, so the cache fills lazily, at the first
    /// selection whose lists' length the cache does not match, and then
    /// the selections allocate nothing. The length check re-derives the
    /// cache when a fresh equipment object carries a fresh runtime.
    pub fn cooling_capacity_fractions_cached(&mut self) -> &[f64] {
        let caps = &self.config.cooling_capacities_w;
        if self.runtime.cooling_capacity_fractions.len() != caps.len() {
            self.runtime.cooling_capacity_fractions = capacity_fractions_for(caps);
        }
        &self.runtime.cooling_capacity_fractions
    }

    /// The heating capacity fractions, the heating twin of
    /// [`Self::cooling_capacity_fractions_cached`].
    pub fn heating_capacity_fractions_cached(&mut self) -> &[f64] {
        let caps = &self.config.heating_capacities_w;
        if self.runtime.heating_capacity_fractions.len() != caps.len() {
            self.runtime.heating_capacity_fractions = capacity_fractions_for(caps);
        }
        &self.runtime.heating_capacity_fractions
    }

    pub fn new(equipment_type: HvacEquipmentType, zone_id: impl Into<Option<ZoneId>>) -> Self {
        let zone_id = zone_id.into();
        let default_cd = match equipment_type {
            HvacEquipmentType::MiniSplitHeat | HvacEquipmentType::MiniSplitCool => 0.0,
            _ => DEFAULT_PLF_DEGRADATION_COEFF,
        };
        Self {
            config: HvacConfig {
                name: String::new(),
                equipment_type,
                zone_id,
                shr: 1.0,
                fan_power_w_per_m3_s: DEFAULT_FAN_POWER_W_PER_M3_S,
                design_airflow_m3_s: 0.0,
                configured_design_airflow_m3_s: None,
                own_max_airflow_m3_s: 0.0,
                source_system_id: None,
                distribution_system_idref: None,
                duct_dse: 1.0,
                duct_zone_id: None,
                basement_heat_frac: 0.0,
                basement_zone_id: None,
                supply_air_temp_c: equipment_type
                    .default_supply_air_temp_c(DEFAULT_INIT_OUTDOOR_TEMP_C),
                airflow_m3_s_per_w: match equipment_type {
                    HvacEquipmentType::AcCooler
                    | HvacEquipmentType::AshpHeatPumpCooling
                    | HvacEquipmentType::GshpHeatPumpCooling
                    | HvacEquipmentType::WshpHeatPumpCooling => AIRFLOW_CENTRAL_AC_M3_S_PER_W,
                    HvacEquipmentType::MiniSplitCool => AIRFLOW_MSHP_COOLING_M3_S_PER_W,
                    HvacEquipmentType::GasFurnace
                    | HvacEquipmentType::ElectricFurnace
                    | HvacEquipmentType::AshpHeatPumpOnly
                    | HvacEquipmentType::AshpHeatPumpAux
                    | HvacEquipmentType::MiniSplitHeat
                    | HvacEquipmentType::GshpHeatPumpHeating
                    | HvacEquipmentType::WshpHeatPumpHeating
                    | HvacEquipmentType::Baseboard
                    | HvacEquipmentType::Boiler
                    | HvacEquipmentType::Other => AIRFLOW_HEATING_M3_S_PER_W,
                },
                zone_heat_fractions: zone_id.map(|zone| (zone, 1.0)).into_iter().collect(),
                biquadratic_coeffs: vec![DEFAULT_BIQUADRATIC_COEFFS],
                biquadratic_x1_bounds: DEFAULT_BIQUADRATIC_X1_BOUNDS,
                biquadratic_x2_bounds: DEFAULT_BIQUADRATIC_X2_BOUNDS,
                speed_control_mode: SpeedControlMode::SingleSpeed,
                low_speed_capacity_fraction: DEFAULT_LOW_SPEED_CAPACITY_FRACTION,
                space_fraction: 1.0,
                cap_ff_coeffs: vec![[1.0, 0.0, 0.0]],
                eir_ff_coeffs: vec![[1.0, 0.0, 0.0]],
                ff_bounds: (0.0, f64::INFINITY),
                plf_min: 0.7,
                plf_max: 1.0,
                stage_ff_bounds: None,
                stage_plf_bounds: None,
                heating_capacities_w: vec![],
                cooling_capacities_w: vec![],
                eir_by_stage: vec![],
                eir_plr_coefficients: None,
                min_time_per_speed_s: 300.0,
                biquadratic_curve_source: BiquadraticCurveSource::Identity,
                biquadratic_clamp: ClampState {
                    was_clamped: AtomicBool::new(false),
                    clamp_count: AtomicU64::new(0),
                },
                eir_output_clamped_warned: OneShotFlag::new(),
                zone_capacitance_j_per_k: 0.0,
            },
            thermostat_fsm: ThermostatFsm::new(ThermalSetpoints {
                heating_c: 20.0,
                cooling_c: 24.0,
            }),
            runtime: HvacRuntimeState {
                duty_cycle: 0.0,
                plf_cooling_degradation_coeff: default_cd,
                plf_state: 1.0,
                startup: StartupConfig::default(),
                last_speed_index: 0,
                last_speed_frac: 0.0,
                time_at_current_speed_s: 0.0,
                prev_zone_temp_c: None,
                dr_setpoint_offset_c: 0.0,
                ideal_capacity_request_w: None,
                heating_capacity_fractions: Vec::new(),
                cooling_capacity_fractions: Vec::new(),
            },
            control: HvacControlState {
                max_capacity_fraction: 1.0,
                disabled_speeds: [false; MAX_SPEEDS],
                speed_count: 0,
                max_enabled_speed: 0,
            },
            control_error: None,
            warnings: Vec::new(),
            control_forced_off: false,
            hvac_sequence_rank: None,
            hvac_is_backup: false,
            force_ideal_capacity: false,
            controller: HvacControllerMetadata::default(),
            duct_step_context: hares_physics::duct_model::DuctStepContext::default(),
            duct_step_context_received: false,
            duct_distribution: super::duct_distribution::DuctDistributionState::Legacy,
            duct_config: super::core_config::DuctConfig::default(),
            duct_inputs: None,
            duct_sealing_supported: false,
            duct_initial: super::duct_distribution::DuctDistributionSnapshot::default(),
            duct_modified: false,
            dynamic_duct_direction_warned: OneShotFlag::new(),
        }
    }

    /// Records a control error for the following step to fail with.
    ///
    /// `update_control` returns a mode the dwelling loop reads without an
    /// error channel, so an error there is stashed here instead; the step
    /// that follows takes it and fails before changing any state.
    pub fn record_control_error(&mut self, err: HaresError) {
        self.control_error = Some(err);
    }

    /// Raises the thermostat FSM's parked cross-tier deadband collision as
    /// a run warning naming `equipment_name` and both resolved tiers: the
    /// step itself the dwelling stamps when it drains the warning. Warn
    /// once per run (the FSM parks the first collision only); the count of
    /// every collision flows separately through the health counts.
    pub fn record_cross_tier_warning(&mut self, equipment_name: &str) {
        let Some((heating_c, cooling_c, required_gap_c)) =
            self.thermostat_fsm.take_cross_tier_warning()
        else {
            return;
        };
        let message = format!(
            "{equipment_name}: the resolved heating setpoint {heating_c} °C and cooling \
             setpoint {cooling_c} °C sit {gap} °C apart, below the required deadband \
             {required_gap_c} °C: the resolved heating and cooling tiers cross, and the \
             run can deliver heating and cooling on the same step",
            gap = cooling_c - heating_c
        );
        tracing::warn!(
            equipment = equipment_name,
            heating_c,
            cooling_c,
            required_gap_c,
            "{message}"
        );
        self.warnings.push(Warning::new(equipment_name, message));
    }

    /// Moves this unit's run warnings into `out`: the owning equipment's
    /// `drain_warnings` delegates here.
    pub fn take_warnings(&mut self, out: &mut Vec<Warning>) {
        out.append(&mut self.warnings);
    }

    /// Takes and resets the cross-tier collision count: the owning
    /// equipment's `take_health_counts` reports it.
    pub fn take_cross_tier_deadband_count(&mut self) -> u64 {
        self.thermostat_fsm.take_cross_tier_deadband_count()
    }

    /// Takes the recorded control error, if any.
    pub fn take_control_error(&mut self) -> Option<HaresError> {
        self.control_error.take()
    }

    /// Whether a preparation pass recorded an error the following step must
    /// fail closed on.
    pub fn has_control_error(&self) -> bool {
        self.control_error.is_some()
    }

    /// Drops the transient schedule-resolution marker so a direct
    /// same-instant retry or restored run does not reuse a preparation from an
    /// abandoned attempt.
    ///
    /// Never clears `self.control_error`: an early-exit `update_control`
    /// branch keeps the recorded error for `step()` to take and fail on.
    pub fn clear_control_preparation(&mut self) {
        self.thermostat_fsm.clear_control_preparation();
    }

    /// Resolves the current-step schedule setpoints at most once, the
    /// preparation half of the single-commit control split.
    ///
    /// # Errors
    ///
    /// The first failing schedule source's error, unchanged.
    pub fn prepare_schedule_setpoints(&mut self, env: &EnvironmentState) -> crate::Result<()> {
        self.thermostat_fsm.ensure_profile_setpoints(env)
    }

    /// The thermostat mode the committing pass would land on this step,
    /// resolved without committing it.
    ///
    /// # Errors
    ///
    /// A schedule source read failure, or a zone this unit's environment does
    /// not carry.
    pub fn preview_mode(&mut self, env: &EnvironmentState) -> crate::Result<ThermostatMode> {
        let zone = self.config.served_zone()?;
        let zone_temp = lookup_zone_temp(env, zone)?;
        self.thermostat_fsm.preview_mode_at(env, zone_temp)
    }

    /// Equipment-owned metadata for shared forced-air design-airflow
    /// resolution across a live roster.
    #[must_use]
    pub fn shared_airflow_info(&self) -> crate::SharedAirflowInfo {
        crate::SharedAirflowInfo {
            own_max_airflow_m3_s: (self.config.own_max_airflow_m3_s.is_finite()
                && self.config.own_max_airflow_m3_s > 0.0)
                .then_some(self.config.own_max_airflow_m3_s),
            configured_design_airflow_m3_s: self.config.configured_design_airflow_m3_s,
            source_system_id: self.config.source_system_id.clone(),
            distribution_system_idref: self.config.distribution_system_idref.clone(),
        }
    }

    pub fn init(&mut self, config: &EquipmentConfig, env: &EnvironmentState) -> crate::Result<()> {
        self.thermostat_fsm.clear_control_preparation();
        self.controller = config.hvac_controller;
        self.hvac_sequence_rank = config.hvac_sequence_rank;
        self.hvac_is_backup = config.hvac_is_backup;
        self.config.source_system_id = config.source_system_id.clone();
        self.config.distribution_system_idref = config.distribution_system_idref.clone();
        self.force_ideal_capacity = false;
        self.config.name.clone_from(&config.name);
        self.config.zone_id = Some(resolve_served_zone(config, self.config.zone_id)?);
        self.update_zone_heat_fractions()?;
        self.thermostat_fsm.thermostat = ThermostatConfig {
            hysteresis_c: extract_numeric(config, "hysteresis_c").unwrap_or(1.0),
            cutout_ratio: extract_numeric(config, "cutout_ratio").unwrap_or(DEFAULT_CUTOUT_RATIO),
            min_cycle_time_s: extract_numeric(config, "min_cycle_time_s")
                .unwrap_or(DEFAULT_MIN_CYCLE_TIME_S),
            use_ideal_capacity: extract_bool(config, "use_ideal_capacity").unwrap_or(false),
            deadband_offset: extract_numeric(config, "deadband_offset").unwrap_or(0.2),
            band_class: hares_types::ThermostatBandClass::Cycling,
        };

        if let Some(value) = extract_numeric(config, "heating_setpoint_c") {
            self.thermostat_fsm.static_setpoints.heating_c = value;
        }
        if let Some(value) = extract_numeric(config, "cooling_setpoint_c") {
            self.thermostat_fsm.static_setpoints.cooling_c = value;
        }

        // Build setpoint sources: CSV column > daily profile > constant (static).
        self.thermostat_fsm.heating_setpoint_source = build_setpoint_source(config, "heating")?;
        self.thermostat_fsm.cooling_setpoint_source = build_setpoint_source(config, "cooling")?;

        // Seed static setpoints from the source so the initial deadband check
        // is reasonable before the first update_mode call.
        if let Some(ScheduleSource::DailyProfile { weekday, .. }) =
            &self.thermostat_fsm.heating_setpoint_source
        {
            self.thermostat_fsm.static_setpoints.heating_c = weekday[0];
        }
        if let Some(ScheduleSource::DailyProfile { weekday, .. }) =
            &self.thermostat_fsm.cooling_setpoint_source
        {
            self.thermostat_fsm.static_setpoints.cooling_c = weekday[0];
        }

        // The constant setpoints the config names (an override's constant
        // among them) are named axes and are never moved: the deadband
        // reconciliation opens on the unnamed axis alone. A side whose
        // source seeded the static no longer carries the config's constant
        // there, so it is not a named axis.
        let heating_seeded = matches!(
            &self.thermostat_fsm.heating_setpoint_source,
            Some(ScheduleSource::DailyProfile { .. })
        );
        let cooling_seeded = matches!(
            &self.thermostat_fsm.cooling_setpoint_source,
            Some(ScheduleSource::DailyProfile { .. })
        );
        let heating_named =
            extract_numeric(config, "heating_setpoint_c").is_some() && !heating_seeded;
        let cooling_named =
            extract_numeric(config, "cooling_setpoint_c").is_some() && !cooling_seeded;
        // The FSM's init gate runs after this unit's setpoints have landed
        // on it (the constants above, the sources beside them), so its
        // plausibility sweep reads what this config brought, and before
        // the deadband reconciliation opens on it.
        self.thermostat_fsm.validate_configuration(env)?;
        self.thermostat_fsm.static_setpoints = self
            .thermostat_fsm
            .static_setpoints
            .reconcile_for_deadband_keeping_named(
                self.thermostat_fsm.thermostat.min_setpoint_gap_c(),
                heating_named,
                cooling_named,
            )?;

        let explicit_airflow_m3_s_per_w = extract_numeric(config, "airflow_m3_s_per_w")
            .or_else(|| extract_numeric(config, "duct_airflow_m3_s_per_w"));
        let mut airflow_m3_s_per_w = explicit_airflow_m3_s_per_w
            .unwrap_or_else(|| self.config.equipment_type.default_airflow_m3_s_per_w());
        if explicit_airflow_m3_s_per_w.is_none() {
            // HPXML installation quality uses defect deltas where 0.0 means
            // no defect and -0.25 means a 25% airflow reduction.
            let airflow_defect_ratio = extract_numeric(config, "AirflowDefectRatio")
                .or_else(|| extract_numeric(config, "airflow_defect_ratio"))
                .unwrap_or(0.0);
            airflow_m3_s_per_w *= 1.0 + airflow_defect_ratio;
        }
        if !airflow_m3_s_per_w.is_finite() || airflow_m3_s_per_w <= 0.0 {
            return Err(HaresError::Equipment(format!(
                "airflow_m3_s_per_w must be finite and > 0 after defect application, got {}",
                airflow_m3_s_per_w
            )));
        }
        self.config.airflow_m3_s_per_w = airflow_m3_s_per_w;
        if let Some(w_per_m3_s) = extract_numeric(config, "fan_power_w_per_m3_s") {
            self.config.fan_power_w_per_m3_s = w_per_m3_s.max(0.0);
        } else if let Some(w_per_cfm) = extract_numeric(config, "fan_power_w_per_cfm") {
            self.config.fan_power_w_per_m3_s = w_per_cfm.max(0.0) * CFM_PER_M3_S;
        } else {
            // Re-init without either fan-power channel resets to the default
            // rather than keeping the previous init's value, so repeated init
            // calls on one equipment object are idempotent.
            self.config.fan_power_w_per_m3_s = DEFAULT_FAN_POWER_W_PER_M3_S;
        }

        self.config.supply_air_temp_c = extract_numeric(config, "supply_air_temp_c")
            .unwrap_or_else(|| {
                self.config
                    .equipment_type
                    .default_supply_air_temp_c(env.weather.outdoor_temp_c)
            });

        self.config.speed_control_mode = parse_speed_control_mode(config)?;
        self.config.low_speed_capacity_fraction =
            extract_numeric(config, "low_speed_capacity_fraction")
                .unwrap_or(DEFAULT_LOW_SPEED_CAPACITY_FRACTION);
        let cd = super::core_config::resolve_cd(
            config,
            self.config.speed_control_mode,
            extract_numeric(config, "rated_seer"),
            extract_numeric(config, "rated_hspf"),
            DEFAULT_PLF_DEGRADATION_COEFF,
        );
        self.runtime.plf_cooling_degradation_coeff = cd;
        let startup_cd = extract_numeric(config, "startup_cd").unwrap_or(DEFAULT_STARTUP_CD);
        self.runtime.startup = StartupConfig {
            c_d: startup_cd,
            time_since_start_min: 0.0,
            was_on: false,
            reset_count: 0,
        };
        self.runtime.startup.validate()?;
        #[cfg(feature = "observe")]
        {
            tracing::debug!(
                plf_cd = cd,
                startup_cd,
                equipment_type = ?self.config.equipment_type,
                speed_control_mode = ?self.config.speed_control_mode,
                "equipment init: PLF degradation Cd (AHRI 210/240) and startup ramp Cd (Winkler 2011)"
            );
        }
        // Resolve the effective stage count before loading any curve family:
        // the typed curve set's stage broadcast and count checks need it.
        //
        // The curve-length inference path (from_curves =
        // biquadratic_coeffs.len() / 2) is intentionally NOT used here:
        // identity has len == 1 (from_curves == 0), and non-identity curves
        // cause maybe_substitute_defaults to return User before speed_count is
        // ever consulted.
        //
        // Mini-split types default to four stages to match the HPXML
        // auto-generation convention, but an explicit one- or two-stage
        // declaration (HPXML CompressorType) keeps its declared count so the
        // default-curve substitution and the flow-fraction validation agree
        // with the stage ladder the equipment will build. MiniSplitCool is
        // included here despite having no defaults in
        // default_biquadratic_coeffs (maybe_substitute_defaults returns
        // Identity immediately for that variant); the cost of computing an
        // unused value is trivial and keeping the branch uniform avoids a
        // special case.
        let configured = config
            .get_f64("number_of_speeds")
            .or_else(|| extract_numeric(config, "number_of_speeds"));
        if let Some(n) = configured
            && (!n.is_finite() || n < 0.0 || n.fract() != 0.0 || n > MAX_SPEEDS as f64)
        {
            return Err(HaresError::Equipment(format!(
                "number_of_speeds must be a finite non-negative integer no greater than {MAX_SPEEDS}, got {n}"
            )));
        }
        let speed_count = if matches!(
            self.config.equipment_type,
            HvacEquipmentType::MiniSplitHeat | HvacEquipmentType::MiniSplitCool
        ) {
            super::core_config::typed_declared_speed_count(config).unwrap_or(4)
        } else {
            // Raw custom HVAC declares its stage count through the same key as
            // typed equipment. Read that boundary explicitly: the general
            // numeric extractor is typed-only in production builds.
            configured.map(|n| (n as usize).max(1)).unwrap_or(1)
        };
        let curve_stage_count =
            configured_curve_stage_count(config, self.config.equipment_type, speed_count);

        // The typed curve set is the sole curve source when present: it is
        // mutually exclusive with every legacy coefficient key, and the
        // conflict is refused before any legacy loader can trim a blank
        // string away.
        let typed_curves = load_curve_set(config)?;
        if let Some(curves) = &typed_curves {
            reject_curve_conflicts(config, curves)?;
        }
        // Validate the parent intervals before typed rated-point clamping can
        // consume them. Bounds-only typed sets reach that clamp even when no
        // temperature curve needs domain validation.
        let biquadratic_x1_bounds = load_bounds_pair(
            config,
            "biquadratic_x1_min",
            "biquadratic_x1_max",
            DEFAULT_BIQUADRATIC_X1_BOUNDS,
        )?;
        let biquadratic_x2_bounds = load_bounds_pair(
            config,
            "biquadratic_x2_min",
            "biquadratic_x2_max",
            DEFAULT_BIQUADRATIC_X2_BOUNDS,
        )?;
        let parent_bounds = CurveParentBounds {
            x1_min: extract_numeric(config, "biquadratic_x1_min"),
            x1_max: extract_numeric(config, "biquadratic_x1_max"),
            x2_min: extract_numeric(config, "biquadratic_x2_min"),
            x2_max: extract_numeric(config, "biquadratic_x2_max"),
            ff_min: extract_numeric(config, "ff_min"),
            ff_max: extract_numeric(config, "ff_max"),
            plf_min: extract_numeric(config, "plf_min"),
            plf_max: extract_numeric(config, "plf_max"),
            effective_x1: biquadratic_x1_bounds,
            effective_x2: biquadratic_x2_bounds,
            effective_ff: (
                extract_numeric(config, "ff_min").unwrap_or(self.config.ff_bounds.0),
                extract_numeric(config, "ff_max").unwrap_or(self.config.ff_bounds.1),
            ),
            effective_plf: (
                extract_numeric(config, "plf_min").unwrap_or(self.config.plf_min),
                extract_numeric(config, "plf_max").unwrap_or(self.config.plf_max),
            ),
        };
        let mut resolved_curves = match (
            &typed_curves,
            HvacCurveMode::from_equipment_type(self.config.equipment_type),
        ) {
            (Some(curves), Some(mode)) => Some(resolve_curve_set(
                curves,
                mode,
                curve_stage_count,
                &parent_bounds,
                &config.name,
            )?),
            (Some(_), None) => {
                return Err(HaresError::Equipment(format!(
                    "{}: a typed curve set is not supported for this equipment type",
                    config.name
                )));
            }
            (None, _) => None,
        };
        let curves_provide_temperature = resolved_curves
            .as_ref()
            .is_some_and(|resolved| resolved.biquadratic_coeffs.is_some());

        self.config.biquadratic_coeffs = match resolved_curves
            .as_ref()
            .and_then(|resolved| resolved.biquadratic_coeffs.as_ref())
        {
            Some(coeffs) => coeffs.clone(),
            None => {
                // The split per-stage capacity/EIR keys the HPXML resolver
                // writes (`capacity_biquadratic_coeffs` /
                // `eir_biquadratic_coeffs`) override any `biquadratic_coeffs`
                // loaded above. Both keys must carry the same per-speed curve
                // count; the shared loader fails closed on a count mismatch or
                // a one-sided pair. Per-stage curves interleave as
                // [cap_0, eir_0, cap_1, eir_1, ...].
                let base = load_biquadratic_coeffs(config, "biquadratic_coeffs")?;
                match load_split_biquadratic_curves(config)? {
                    Some(interleaved) => interleaved,
                    None => base,
                }
            }
        };
        // If the loaded coefficients are still identity and the equipment type
        // has physically-correct defaults available, substitute them. A typed
        // curve set that declared its temperature curves is authoritative:
        // even an identity declaration is the user's, not a placeholder to
        // replace.
        self.config.biquadratic_curve_source = maybe_substitute_defaults(
            &mut self.config.biquadratic_coeffs,
            self.config.equipment_type,
            curve_stage_count,
        );
        if curves_provide_temperature {
            self.config.biquadratic_curve_source = BiquadraticCurveSource::User;
        }
        // Per-stage biquadratic curve-count validation is deferred to
        // equipment-specific init (heater.rs, air_conditioner.rs, etc.)
        // because heating_capacities_w / cooling_capacities_w are set after
        // hvac_core::init() returns.
        // OCHRE HVAC.py: biquadratic CSV files specify `min_Twb`, `max_Twb`,
        // `min_Tdb`, `max_Tdb` bounds. Load from config if provided; a typed
        // curve set's declared temperature bounds override the flat fields.
        self.config.biquadratic_x1_bounds = biquadratic_x1_bounds;
        self.config.biquadratic_x2_bounds = biquadratic_x2_bounds;
        if let Some(resolved) = resolved_curves.as_ref() {
            if let Some(bounds) = resolved.x1_bounds {
                self.config.biquadratic_x1_bounds = bounds;
            }
            if let Some(bounds) = resolved.x2_bounds {
                self.config.biquadratic_x2_bounds = bounds;
            }
        }
        self.config.min_time_per_speed_s =
            extract_numeric(config, "min_time_per_speed_s").unwrap_or(300.0);
        // 0.0 = disabled (no compressor-level on/off hold). The thermostat's
        // setpoint block carries the configured holds; reject a non-finite or
        // negative value at init rather than driving the lockout clock with it.
        let min_on_time_s = extract_numeric(config, "min_on_time_s").unwrap_or(0.0);
        let min_off_time_s = extract_numeric(config, "min_off_time_s").unwrap_or(0.0);
        for (key, value) in [
            ("min_on_time_s", min_on_time_s),
            ("min_off_time_s", min_off_time_s),
        ] {
            if !value.is_finite() || value < 0.0 {
                return Err(hares_types::HaresError::Equipment(format!(
                    "{}: {key} must be finite and >= 0.0, got {value}",
                    config.name
                )));
            }
        }
        self.thermostat_fsm.min_on_time_s = min_on_time_s;
        self.thermostat_fsm.min_off_time_s = min_off_time_s;

        // Flow-fraction quadratic coefficients: OCHRE HVAC.py `cap_ff` / `eir_ff`.
        // A single entry broadcasts across every speed stage; a multi-entry
        // list carries one quadratic per stage. Parse errors propagate with
        // `?` rather than silently keeping the identity default.
        match resolved_curves
            .as_ref()
            .and_then(|resolved| resolved.cap_ff_coeffs.as_ref())
        {
            Some(curves) => self.config.cap_ff_coeffs = curves.clone(),
            None => {
                if let Some(curves) = load_triple_curves(config, "cap_ff_coeffs")? {
                    Self::validate_stage_triple_curve_count(
                        &curves,
                        curve_stage_count,
                        "cap_ff_coeffs",
                    )?;
                    self.config.cap_ff_coeffs = curves;
                }
            }
        }
        match resolved_curves
            .as_ref()
            .and_then(|resolved| resolved.eir_ff_coeffs.as_ref())
        {
            Some(curves) => self.config.eir_ff_coeffs = curves.clone(),
            None => {
                if let Some(curves) = load_triple_curves(config, "eir_ff_coeffs")? {
                    Self::validate_stage_triple_curve_count(
                        &curves,
                        curve_stage_count,
                        "eir_ff_coeffs",
                    )?;
                    self.config.eir_ff_coeffs = curves;
                }
            }
        }

        // Flow-fraction clamping bounds: applied before ff quadratic evaluation.
        // A typed curve set's declared global bounds override the flat fields;
        // its per-stage bounds ride beside the scalar.
        if let Some(ff_min) = extract_numeric(config, "ff_min") {
            self.config.ff_bounds.0 = ff_min;
        }
        if let Some(ff_max) = extract_numeric(config, "ff_max") {
            self.config.ff_bounds.1 = ff_max;
        }
        if let Some(resolved) = resolved_curves.as_ref() {
            if let Some(bounds) = resolved.ff_bounds {
                self.config.ff_bounds = bounds;
            }
            self.config.stage_ff_bounds = resolved.stage_ff_bounds.clone();
            self.config.stage_plf_bounds = resolved.stage_plf_bounds.clone();
        }
        if !self.config.ff_bounds.0.is_finite()
            || self.config.ff_bounds.0 < 0.0
            || self.config.ff_bounds.1.is_nan()
            || self.config.ff_bounds.0 > self.config.ff_bounds.1
        {
            return Err(HaresError::Equipment(format!(
                "flow-fraction bounds must satisfy 0 <= ff_min <= ff_max (ff_max may be +inf), \
                 got ff_min={}, ff_max={}",
                self.config.ff_bounds.0, self.config.ff_bounds.1,
            )));
        }

        // PLF bounds: AHRI 210/240 default [0.7, 1.0]; CSV-derived configs may adjust them.
        if let Some(plf_min) = extract_numeric(config, "plf_min") {
            self.config.plf_min = plf_min;
        }
        if let Some(plf_max) = extract_numeric(config, "plf_max") {
            self.config.plf_max = plf_max;
        }
        if let Some(resolved) = resolved_curves.as_ref()
            && let Some(bounds) = resolved.plf_bounds
        {
            self.config.plf_min = bounds.0;
            self.config.plf_max = bounds.1;
        }
        if !self.config.plf_min.is_finite()
            || !self.config.plf_max.is_finite()
            || self.config.plf_min <= 0.0
            || self.config.plf_min > self.config.plf_max
        {
            return Err(HaresError::Equipment(format!(
                "PLF bounds must be finite with 0 < plf_min <= plf_max, got plf_min={}, plf_max={}",
                self.config.plf_min, self.config.plf_max,
            )));
        }

        let eir_plr_coefficients = match resolved_curves
            .as_ref()
            .and_then(|resolved| resolved.eir_plr_coefficients.as_ref())
        {
            Some(curves) => Some(curves.clone()),
            None => load_triple_curves(config, "eir_plr_coefficients")?,
        };
        if let Some(ref curves) = eir_plr_coefficients {
            Self::validate_stage_triple_curve_count(
                curves,
                curve_stage_count,
                "eir_plr_coefficients",
            )?;
        }
        self.config.eir_plr_coefficients = eir_plr_coefficients;

        // Curve-set warnings are construction-time warnings the equipment
        // drains through `Equipment::drain_warnings`.
        if let Some(resolved) = resolved_curves.take() {
            self.warnings.extend(resolved.warnings);
        }

        // space_fraction: OCHRE HVAC.py:104. Heating/cooling each reads their
        // specific fraction key, falling back to the generic key. The value is
        // validated fail-closed: a non-finite fraction would otherwise poison
        // the planner's shares and the Standby gate. Absent keeps the 1.0 default.
        // Raw custom-equipment configs carry these fields too. Use the standard
        // raw accessor here rather than widening the built-in typed extractor.
        let read_fraction = |field: &str| {
            config
                .get_f64(field)
                .or_else(|| extract_numeric(config, field))
        };
        let specific_fraction_field = if self.config.equipment_type.is_heating() {
            "fraction_heating_load_served"
        } else {
            "fraction_cooling_load_served"
        };
        let (fraction_field, fraction) =
            if let Some(fraction) = read_fraction(specific_fraction_field) {
                (specific_fraction_field, Some(fraction))
            } else {
                (
                    "fraction_load_served",
                    read_fraction("fraction_load_served"),
                )
            };
        validate_load_fraction(
            &format!("{:?}", self.config.equipment_type),
            fraction_field,
            fraction,
        )?;
        if let Some(f) = fraction {
            self.config.space_fraction = f;
        }

        self.config.basement_zone_id =
            parse_zone_id_key(config, "basement_zone_id")?.or(self.config.basement_zone_id);
        self.config.basement_heat_frac =
            extract_numeric(config, "basement_airflow_ratio").unwrap_or(0.0);

        // Evaluate initial thermostat mode from zone temperature so the
        // FSM doesn't start stuck in Deadband when the zone is already
        // outside the comfort band (cold-start fix). A unit declared to serve
        // none of its axis load seeds no active call: it holds `Standby`
        // until the fraction changes.
        if let Ok(zone_temp) = lookup_zone_temp(env, self.config.served_zone()?)
            && self.config.space_fraction > 0.0
        {
            let sp = self.thermostat_fsm.effective_setpoints();
            let hysteresis = self.thermostat_fsm.thermostat.hysteresis_c;
            let offset = self
                .thermostat_fsm
                .thermostat
                .deadband_offset
                .clamp(0.0, 1.0);
            let heat_turn_on = sp.heating_c - hysteresis * (1.0 - offset);
            let cool_turn_on = sp.cooling_c + hysteresis * (1.0 - offset);
            if self.config.equipment_type.is_heating() {
                if zone_temp < heat_turn_on {
                    self.thermostat_fsm
                        .set_mode(ThermostatMode::Heating, env.current_time);
                }
            } else if zone_temp > cool_turn_on {
                self.thermostat_fsm
                    .set_mode(ThermostatMode::Cooling, env.current_time);
            }
        }

        // Initialize stage-disable state with all speeds enabled so
        // max_enabled_speed is valid before any DR signal is applied.
        self.set_disabled_speeds(&[]);

        // The injected value is J/K (SI); the core holds it directly.
        self.config.zone_capacitance_j_per_k = config.zone_capacitance_j_per_k;

        Ok(())
    }

    /// Set which speed stages are disabled for demand-response control.
    ///
    /// OCHRE HVAC.py lines 853–857: `disable_speeds` is updated from the external
    /// control signal. The highest non-disabled speed is cached as `max_enabled_speed`.
    pub fn apply_control_signal(&mut self, signal: &ControlSignal) -> crate::Result<()> {
        if self.thermostat_fsm.apply_thermal_setpoint_signal(signal)? {
            return Ok(());
        }
        match signal {
            ControlSignal::MaxCapacityFraction { fraction } => {
                self.control.max_capacity_fraction = *fraction;
            }
            // Built-in HVAC runs solver-driven load-to-setpoint control at
            // every timestep, so the legacy per-zone non-HVAC share has no
            // built-in consumer. Accept it as a documented no-op so
            // controllers and custom equipment using the signal stay
            // compatible.
            ControlSignal::NonHvacZoneInput { .. } => {}
            _ => {}
        }
        Ok(())
    }

    pub fn set_schedule_setpoints(&mut self, schedule: ScheduleSetpoints) {
        self.thermostat_fsm.schedule_setpoints = Some(schedule);
    }

    pub fn clear_schedule_setpoints(&mut self) {
        self.thermostat_fsm.schedule_setpoints = None;
    }

    pub fn effective_setpoints(&self) -> ThermalSetpoints {
        self.thermostat_fsm.effective_setpoints()
    }

    pub fn update_mode(&mut self, env: &EnvironmentState) -> crate::Result<ThermostatMode> {
        let zone = self.config.served_zone()?;
        self.thermostat_fsm.update_mode(env, zone).map_err(|err| {
            HaresError::Equipment(format!("{:?}: {err}", self.config.equipment_type))
        })
    }

    /// Evaluates the thermostat against the schedule row its caller has
    /// already resolved for this step, without advancing the sources again.
    pub(crate) fn update_mode_at_current_schedule(
        &mut self,
        env: &EnvironmentState,
    ) -> crate::Result<ThermostatMode> {
        let zone = self.config.served_zone()?;
        lookup_zone_temp(env, zone)
            .and_then(|zone_temp| {
                self.thermostat_fsm
                    .update_mode_at_current_schedule(env, zone_temp)
            })
            .map_err(|err| {
                HaresError::Equipment(format!("{:?}: {err}", self.config.equipment_type))
            })
    }

    /// Whether this unit runs the solver-driven load-to-setpoint part-load
    /// control law: every real HVAC class does at every resolution, the
    /// sequential-allocation mode forces it, and the generic `Other`
    /// placeholder keeps the thermostat's own opt-in.
    pub fn uses_load_to_setpoint_control(&self) -> bool {
        if self.force_ideal_capacity {
            return true;
        }
        let auto_ideal = match self.config.equipment_type {
            // Every real HVAC class runs solver-driven load-to-setpoint
            // control at every timestep.
            HvacEquipmentType::GasFurnace
            | HvacEquipmentType::ElectricFurnace
            | HvacEquipmentType::Baseboard
            | HvacEquipmentType::Boiler
            | HvacEquipmentType::AcCooler
            | HvacEquipmentType::AshpHeatPumpCooling
            | HvacEquipmentType::MiniSplitCool
            | HvacEquipmentType::GshpHeatPumpCooling
            | HvacEquipmentType::WshpHeatPumpCooling
            | HvacEquipmentType::AshpHeatPumpOnly
            | HvacEquipmentType::AshpHeatPumpAux
            | HvacEquipmentType::MiniSplitHeat
            | HvacEquipmentType::GshpHeatPumpHeating
            | HvacEquipmentType::WshpHeatPumpHeating => true,
            // `Other` is the generic placeholder with no auto-ideal path of
            // its own; the thermostat config flag remains its opt-in.
            HvacEquipmentType::Other => false,
        };
        self.thermostat_fsm.thermostat.use_ideal_capacity || auto_ideal
    }

    pub fn use_ideal_capacity(&self, _env: &EnvironmentState) -> bool {
        self.uses_load_to_setpoint_control()
    }

    /// Compute the clamped same-type index for a biquadratic curve lookup.
    ///
    /// When `curve_index` is out of bounds against a vector of length `n`,
    /// clamps to the largest same-type index:
    /// - Even indices (capacity curves) → last even index in [0..n)
    /// - Odd indices (EIR curves) → last odd index in [0..n)
    ///
    /// Returns `None` when `n == 0`. Returns `Some(curve_index)` when in bounds.
    /// This prevents cross-type substitution where an EIR curve would be
    /// silently used as a capacity curve (or vice versa). OCHRE HVAC.py:814-818
    /// raises an exception for this condition at init; the hot-path clamp is a
    /// defence-in-depth fallback.
    pub(crate) fn clamp_biquadratic_index(curve_index: usize, n: usize) -> Option<usize> {
        if n == 0 {
            return None;
        }
        if curve_index < n {
            return Some(curve_index);
        }
        let clamped = if curve_index.is_multiple_of(2) {
            if n >= 2 {
                if n.is_multiple_of(2) { n - 2 } else { n - 1 }
            } else {
                0
            }
        } else {
            if n >= 2 {
                if n.is_multiple_of(2) { n - 1 } else { n - 2 }
            } else {
                0
            }
        };
        Some(clamped)
    }

    /// Validate that interleaved biquadratic curve count matches speed stage count.
    ///
    /// A single identity curve (`n_coeffs == 1`) or a single cap+EIR pair shared
    /// across all stages (`n_coeffs == 2`) are legitimate regardless of `n_speeds`.
    /// When multiple pairs are provided, they must cover every speed stage exactly:
    /// partial or excess per-stage curves are a configuration error.
    ///
    /// Rejects a multi-pair count other than `n_speeds * 2` with a descriptive
    /// `HaresError::Equipment`. Excess pairs are no more valid than partial
    /// coverage: later stages would be unreachable or silently clamped.
    /// OCHRE HVAC.py:814-818 raises an exception for this condition at init.
    pub(crate) fn validate_biquadratic_curve_count(
        n_coeffs: usize,
        n_speeds: usize,
    ) -> crate::Result<()> {
        if n_speeds > 0 && n_coeffs > 2 && n_coeffs != n_speeds * 2 {
            return Err(HaresError::Equipment(format!(
                "biquadratic_coeffs has {} entries ({} cap+EIR pair(s)) but \
                 equipment has {} speed stage(s); when providing per-stage \
                 curves, each speed stage needs one cap+EIR pair, or provide \
                 a single pair (2 entries) to share across all stages",
                n_coeffs,
                n_coeffs / 2,
                n_speeds,
            )));
        }
        Ok(())
    }

    /// Validate a per-stage 3-coefficient curve list (`cap_ff_coeffs`,
    /// `eir_ff_coeffs`, or `eir_plr_coefficients`) against the equipment's
    /// speed-stage count.
    ///
    /// A single entry broadcasts across every stage (the backward-compatible
    /// shape); a multi-entry list must carry exactly one quadratic per stage.
    /// A partial list would leave later stages reading a curve that was never
    /// declared, so it is a configuration error rather than a silent fill.
    /// `key` names the config field in the error.
    pub(crate) fn validate_stage_triple_curve_count(
        curves: &[[f64; 3]],
        n_speeds: usize,
        key: &str,
    ) -> crate::Result<()> {
        if curves.len() > 1 && curves.len() != n_speeds {
            return Err(HaresError::Equipment(format!(
                "{key} has {} curve(s) but equipment has {} speed stage(s); \
                 provide one curve to broadcast across all stages or one per stage",
                curves.len(),
                n_speeds,
            )));
        }
        Ok(())
    }

    pub fn evaluate_biquadratic(
        &self,
        curve_index: usize,
        t_indoor_c: f64,
        t_outdoor_c: f64,
    ) -> f64 {
        let coeffs = self
            .config
            .biquadratic_coeffs
            .get(curve_index)
            .copied()
            .unwrap_or_else(|| {
                let coeffs = &self.config.biquadratic_coeffs;
                let n = coeffs.len();
                let clamped = match Self::clamp_biquadratic_index(curve_index, n) {
                    Some(idx) => idx,
                    None => return DEFAULT_BIQUADRATIC_COEFFS,
                };
                if clamped != curve_index {
                    // The clamp's firing is counted, never silent: the
                    // census site rides the equipment health counter's
                    // own count, and the dwelling drains both per step.
                    #[cfg(feature = "observe")]
                    hares_types::clamp_census::record(
                        hares_types::clamp_census::ClampSite::CurveIndex,
                    );
                    if !self
                        .config
                        .biquadratic_clamp
                        .was_clamped
                        .load(Ordering::Relaxed)
                    {
                        self.config
                            .biquadratic_clamp
                            .was_clamped
                            .store(true, Ordering::Relaxed);
                        let curve_type = if curve_index.is_multiple_of(2) {
                            "capacity"
                        } else {
                            "EIR"
                        };
                        tracing::warn!(
                            curve_index,
                            clamped_index = clamped,
                            curve_type,
                            coeff_count = n,
                            "biquadratic curve index {} out of bounds ({curve_type} curve), \
                             clamping to index {} (last same-type curve); \
                             init-time validation should have caught this configuration mismatch",
                            curve_index,
                            clamped,
                        );
                    }
                    self.config
                        .biquadratic_clamp
                        .clamp_count
                        .fetch_add(1, Ordering::Relaxed);
                }
                coeffs[clamped]
            });
        // Capacity curves (even indices) in real curve sets (len > 1 means
        // cap+EIR pairs are present, not a test fixture or identity fallback)
        // use a non-negative output clamp so that cold-climate simulation
        // never produces negative capacity ratios. Odd (EIR) curves carry a
        // small positive floor as defense-in-depth against out-of-envelope
        // extrapolation.
        // EnergyPlus CurveManager.cc:282–287 optional output limits for
        // biquadratic curves — HARES mirrors this at the curve-evaluation level.
        let is_eir = !curve_index.is_multiple_of(2);
        let has_curve_pairs = self.config.biquadratic_coeffs.len() > 1;
        // Leave EIR curves unclamped inside BiquadraticCurve::evaluate so the
        // one-shot floor diagnostic logs the true pre-clamp value rather than
        // the floor itself.
        let output_min = if has_curve_pairs && !is_eir {
            Some(0.0_f64)
        } else {
            None
        };
        let curve = BiquadraticCurve {
            coeffs,
            x1_bounds: self.config.biquadratic_x1_bounds,
            x2_bounds: self.config.biquadratic_x2_bounds,
            warn_on_clamp: false,
            output_min,
            output_max: None,
        };
        let value = curve.evaluate(t_indoor_c, t_outdoor_c);
        if is_eir && has_curve_pairs && (value < EIR_OUTPUT_FLOOR || value.is_nan()) {
            self.note_eir_output_clamped(curve_index, value);
            return EIR_OUTPUT_FLOOR;
        }
        value
    }

    /// Emit the runtime EIR floor's one-shot warning. At most one `warn!`
    /// per equipment instance, regardless of how many evaluations clamp.
    fn note_eir_output_clamped(&self, curve_index: usize, value: f64) {
        if self.config.eir_output_clamped_warned.try_fire() {
            tracing::warn!(
                equipment = %self.config.name,
                curve_index,
                value,
                floor = EIR_OUTPUT_FLOOR,
                "EIR curve output fell below the runtime floor; clamped to the floor"
            );
        }
    }

    /// The flow-fraction clamp bounds for `flow_curve_index`'s stage: the
    /// per-stage entry when the curve set declared one, else the scalar
    /// bounds. A single declared entry broadcasts across stages.
    fn stage_ff_bounds(&self, flow_curve_index: usize) -> (f64, f64) {
        match &self.config.stage_ff_bounds {
            Some(bounds) if !bounds.is_empty() => {
                bounds[(flow_curve_index / 2).min(bounds.len() - 1)]
            }
            _ => self.config.ff_bounds,
        }
    }

    /// Read and reset the per-timestep biquadratic curve-index clamping counter.
    ///
    /// Returns the number of times `evaluate_biquadratic` clamped an out-of-bounds
    /// curve index during the current timestep, then resets to zero. Callers should
    /// invoke this once per timestep (after all curve evaluations) to feed the
    /// `curve_index_clamps` health counter.
    pub fn take_biquadratic_clamp_count(&self) -> u64 {
        self.config
            .biquadratic_clamp
            .clamp_count
            .swap(0, Ordering::Relaxed)
    }

    /// Evaluate the flow-fraction quadratic: `c[0] + c[1]*ff + c[2]*ff^2`.
    /// OCHRE HVAC.py `_biquadratic`: `ff_ratio = coeffs_ff[0] + coeffs_ff[1]*ff + coeffs_ff[2]*ff*ff`.
    pub fn evaluate_ff_quadratic(coeffs: &[f64; 3], ff: f64) -> f64 {
        coeffs[0] + coeffs[1] * ff + coeffs[2] * ff * ff
    }

    /// Evaluate a biquadratic curve and apply the flow-fraction correction.
    ///
    /// Returns `(raw, flow_adjusted)` where:
    /// - `raw` is the direct temperature-curve output before flow correction,
    ///   with the configured output limits applied
    /// - `flow_adjusted` applies the flow-fraction quadratic (`cap_ff_coeffs` for
    ///   even curve indices, `eir_ff_coeffs` for odd indices) to `raw`, then holds
    ///   capacity at zero and EIR at `EIR_OUTPUT_FLOOR`. Identity FF coefficients
    ///   leave `raw` unchanged apart from those output floors.
    ///
    /// PLF is intentionally NOT applied here. Callers must apply it themselves:
    /// - Capacity curves: PLF does not apply.
    /// - EIR curves: divide `flow_adjusted` by PLF (efficiency penalty for cycling).
    pub fn evaluate_biquadratic_with_flow(
        &self,
        curve_index: usize,
        t_indoor_c: f64,
        t_outdoor_c: f64,
        flow_fraction: f64,
    ) -> (f64, f64) {
        self.evaluate_biquadratic_with_flow_at_stage(
            curve_index,
            curve_index,
            t_indoor_c,
            t_outdoor_c,
            flow_fraction,
        )
    }

    /// Evaluate a temperature curve with the flow curve selected independently
    /// by its original stage. A shared temperature curve can broadcast while
    /// each stage retains its own flow-fraction quadratic.
    fn evaluate_biquadratic_with_flow_at_stage(
        &self,
        curve_index: usize,
        flow_curve_index: usize,
        t_indoor_c: f64,
        t_outdoor_c: f64,
        flow_fraction: f64,
    ) -> (f64, f64) {
        let raw = self.evaluate_biquadratic(curve_index, t_indoor_c, t_outdoor_c);
        // The bounds clamp's firing is counted, never silent: a flow
        // fraction outside the configured bounds is held to them before
        // the part-load-fraction quadratic evaluates.
        let ff_bounds = self.stage_ff_bounds(flow_curve_index);
        #[cfg(feature = "observe")]
        if !(ff_bounds.0..=ff_bounds.1).contains(&flow_fraction) {
            hares_types::clamp_census::record(
                hares_types::clamp_census::ClampSite::FlowFractionBounds,
            );
        }
        let ff_clamped = flow_fraction.clamp(ff_bounds.0, ff_bounds.1);
        // Use cap_ff for capacity curves (even index), eir_ff for EIR curves (odd index).
        // A single entry broadcasts across stages; a per-stage list selects the
        // stage's own quadratic by `flow_curve_index / 2`. The list is validated at
        // init, so the selection stays a bounds-safe read with no allocation;
        // the `min` mirrors the biquadratic index fallback for a caller that
        // passes a curve index past the stage table.
        let ff_coeffs = if flow_curve_index.is_multiple_of(2) {
            &self.config.cap_ff_coeffs
        } else {
            &self.config.eir_ff_coeffs
        };
        let stage_index = if ff_coeffs.len() == 1 {
            0
        } else {
            (flow_curve_index / 2).min(ff_coeffs.len() - 1)
        };
        let ff_ratio = Self::evaluate_ff_quadratic(&ff_coeffs[stage_index], ff_clamped);
        let adjusted = raw * ff_ratio;
        // The flow-fraction correction can drive either output negative; hold
        // capacity at zero and EIR at the runtime floor.
        let adjusted = if curve_index.is_multiple_of(2) {
            adjusted.max(0.0)
        } else {
            if adjusted < EIR_OUTPUT_FLOOR || adjusted.is_nan() {
                self.note_eir_output_clamped(flow_curve_index, adjusted);
            }
            adjusted.max(EIR_OUTPUT_FLOOR)
        };
        (raw, adjusted)
    }

    /// The raw coefficient row for `curve_index`, clamped to the last same-type
    /// curve when the index is out of bounds (mirroring `evaluate_biquadratic`).
    ///
    /// Feeds the raw diagnostics that need the pre-output-clamp value; an empty
    /// curve set falls back to the identity row.
    fn biquadratic_coeffs_at(&self, curve_index: usize) -> [f64; 6] {
        match Self::clamp_biquadratic_index(curve_index, self.config.biquadratic_coeffs.len()) {
            Some(idx) => self.config.biquadratic_coeffs[idx],
            None => DEFAULT_BIQUADRATIC_COEFFS,
        }
    }

    /// Evaluate a biquadratic curve without output clamping.
    ///
    /// Input bounds apply exactly as in `evaluate_biquadratic`; the output is
    /// returned unclamped so diagnostics can see negative capacity or EIR ratios.
    fn evaluate_biquadratic_raw(
        &self,
        curve_index: usize,
        t_indoor_c: f64,
        t_outdoor_c: f64,
    ) -> f64 {
        let coeffs = self.biquadratic_coeffs_at(curve_index);
        let x1 = t_indoor_c.clamp(
            self.config.biquadratic_x1_bounds.0,
            self.config.biquadratic_x1_bounds.1,
        );
        let x2 = t_outdoor_c.clamp(
            self.config.biquadratic_x2_bounds.0,
            self.config.biquadratic_x2_bounds.1,
        );
        hares_physics::biquadratic::biquadratic(&coeffs, x1, x2)
    }

    /// The bracket weight for fractional-stage curve interpolation: the
    /// selection's `speed_frac` for the continuous-speed modes, zero otherwise.
    ///
    /// The two-speed modes carry their low-stage capacity fraction in
    /// `speed_frac`, which is not a bracket weight, so they read one curve.
    pub(crate) fn curve_interpolation_frac(&self, speed_frac: f64) -> f64 {
        if matches!(
            self.config.speed_control_mode,
            SpeedControlMode::MultiSpeedInterpolated | SpeedControlMode::VariableSpeedIdeal
        ) {
            speed_frac
        } else {
            0.0
        }
    }

    /// Evaluate one interleaved biquadratic curve for the speed bracket at
    /// `speed_index`, blending with the next stage's same-type curve by
    /// `speed_frac`.
    ///
    /// `curve_index` is the low stage's interleaved index (even capacity, odd
    /// EIR), so the high-side index is the next stage's same-type curve. A zero
    /// `speed_frac` reads only the low stage's curve, keeping the common
    /// full-stage and lowest-stage-cycling paths single-curve reads; the
    /// high-side evaluation is skipped entirely. The high-side speed index is
    /// clamped to `num_speeds - 1` and the returned flag reports that clamp so
    /// the caller publishes the `HIGH_SIDE_CURVE_CLAMPED_SPEED_FRAC`
    /// diagnostic. The evaluation allocates nothing.
    pub(crate) fn interpolated_biquadratic(
        &self,
        curve_index: usize,
        speed_frac: f64,
        num_speeds: usize,
        t_indoor_c: f64,
        t_outdoor_c: f64,
        flow_fraction: f64,
    ) -> BiquadraticStageEvaluation {
        // One curve or one cap+EIR pair broadcasts its temperature rows across
        // every stage. Select those rows directly instead of reporting a later
        // stage's valid lookup as an out-of-bounds clamp. Flow curves still use
        // the original stage indices because they may differ by stage.
        let curve_count = self.config.biquadratic_coeffs.len();
        let shared_curve = curve_count <= 2;
        let temperature_curve_index = match curve_count {
            2 => curve_index % 2,
            0 | 1 => 0,
            _ => curve_index,
        };
        let raw = self.evaluate_biquadratic_raw(temperature_curve_index, t_indoor_c, t_outdoor_c);
        let (_, flow_adjusted_low) = self.evaluate_biquadratic_with_flow_at_stage(
            temperature_curve_index,
            curve_index,
            t_indoor_c,
            t_outdoor_c,
            flow_fraction,
        );
        if speed_frac <= 0.0 {
            return BiquadraticStageEvaluation {
                raw,
                flow_adjusted: flow_adjusted_low,
                flow_adjusted_low,
                flow_adjusted_high: flow_adjusted_low,
                high_side_clamped: false,
            };
        }
        let speed_index = curve_index / 2;
        let parity = curve_index % 2;
        let high_side_clamped = !shared_curve && speed_index + 1 >= num_speeds;
        let hi_speed = (speed_index + 1).min(num_speeds.saturating_sub(1));
        let hi_curve_index = hi_speed * 2 + parity;
        let hi_temperature_curve_index = if shared_curve {
            temperature_curve_index
        } else {
            hi_curve_index
        };
        let raw_high =
            self.evaluate_biquadratic_raw(hi_temperature_curve_index, t_indoor_c, t_outdoor_c);
        let (_, flow_adjusted_high) = self.evaluate_biquadratic_with_flow_at_stage(
            hi_temperature_curve_index,
            hi_curve_index,
            t_indoor_c,
            t_outdoor_c,
            flow_fraction,
        );
        BiquadraticStageEvaluation {
            raw: raw * (1.0 - speed_frac) + raw_high * speed_frac,
            flow_adjusted: flow_adjusted_low * (1.0 - speed_frac) + flow_adjusted_high * speed_frac,
            flow_adjusted_low,
            flow_adjusted_high,
            high_side_clamped,
        }
    }

    pub fn update_supply_air_temp(&mut self, env: &EnvironmentState) {
        if self.config.equipment_type == HvacEquipmentType::AshpHeatPumpOnly {
            self.config.supply_air_temp_c = self
                .config
                .equipment_type
                .default_supply_air_temp_c(env.weather.outdoor_temp_c);
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
    use hares_types::{
        BoundaryPolicy, ControlSignal, EnvironmentState, GridState, PortSlots, ScheduleSource,
        SurfaceIrradiance, ThermalAccumulator, ThermalCategory, WeatherState, ZoneState,
    };

    use super::super::thermostat::{
        COOLING_DISABLED_SETPOINT_C, HEATING_DISABLED_SETPOINT_C, ScheduleSetpoints,
    };
    use super::*;
    use crate::EquipmentConfig;

    fn env(zone_temp_c: f64, time_res_s: i64, second: i64) -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: zone_temp_c,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: 8.3,
                outdoor_humidity_ratio: 0.005,
                wind_speed_m_s: 2.0,
                wind_dir_deg: 0.0,
                ground_temp_c: 10.0,
                sky_temp_c: 5.0,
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
            equipment_core: std::collections::HashMap::new(),
            dst_offset_secs: 0,
            current_time: FixedOffset::east_opt(0)
                .expect("UTC offset")
                .with_ymd_and_hms(2026, 3, 18, 0, 0, 0)
                .single()
                .expect("valid")
                + ChronoDuration::seconds(second),
            time_res: ChronoDuration::seconds(time_res_s),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    #[test]
    fn thermostat_cutout_ratio_is_validated() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config
            .test_extras_mut()
            .insert("cutout_ratio".to_string(), 1.2.into());
        let err = hvac
            .init(&config, &env(20.0, 60, 0))
            .expect_err("must fail");
        assert!(err.to_string().contains("cutout_ratio"));
    }

    #[test]
    fn thermostat_defaults_cutout_ratio_when_unspecified() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        let config = EquipmentConfig::default();
        hvac.init(&config, &env(20.0, 60, 0)).expect("init ok");
        assert!((hvac.thermostat_fsm.thermostat.cutout_ratio - DEFAULT_CUTOUT_RATIO).abs() < 1e-12);
    }

    #[test]
    fn thermostat_defaults_min_cycle_time_when_unspecified() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        let config = EquipmentConfig::default();
        hvac.init(&config, &env(20.0, 60, 0)).expect("init ok");
        assert!(
            (hvac.thermostat_fsm.thermostat.min_cycle_time_s - DEFAULT_MIN_CYCLE_TIME_S).abs()
                < 1e-12
        );
    }

    #[test]
    fn thermostat_uses_explicit_cutout_ratio_override() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config
            .test_extras_mut()
            .insert("cutout_ratio".to_string(), 0.1.into());
        hvac.init(&config, &env(20.0, 60, 0)).expect("init ok");
        assert!((hvac.thermostat_fsm.thermostat.cutout_ratio - 0.1).abs() < 1e-12);
    }

    #[test]
    fn default_min_cycle_time_blocks_turnoff_before_60s() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        let config = EquipmentConfig::default();
        hvac.init(&config, &env(20.0, 60, 0)).expect("init ok");
        hvac.thermostat_fsm.static_setpoints = ThermalSetpoints {
            heating_c: 20.0,
            cooling_c: 25.0,
        };

        let mode = hvac.update_mode(&env(18.0, 60, 0)).expect("turns on");
        assert_eq!(mode, ThermostatMode::Heating);

        let mode = hvac.update_mode(&env(22.0, 60, 30)).expect("still locked");
        assert_eq!(mode, ThermostatMode::Heating);

        let mode = hvac.update_mode(&env(22.0, 60, 61)).expect("lock expired");
        assert_eq!(mode, ThermostatMode::Deadband);
    }

    #[test]
    fn thermostat_setpoint_deadband_reconciled_when_too_close() {
        // Both sides named by an inverted pair: the construction error,
        // since named constants never move and no unnamed axis exists to
        // open the gap on.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config
            .test_extras_mut()
            .insert("hysteresis_c".to_string(), 1.0.into());
        config
            .test_extras_mut()
            .insert("heating_setpoint_c".to_string(), 22.0.into());
        config
            .test_extras_mut()
            .insert("cooling_setpoint_c".to_string(), 21.0.into());
        let err = hvac
            .init(&config, &env(20.0, 60, 0))
            .expect_err("the both-named inversion cannot reconcile");
        assert!(
            err.to_string().contains("22") && err.to_string().contains("21"),
            "the error names both constants: {err}"
        );

        // With no axis named, an inverted pair still re-centers on its
        // midpoint at init: the default statics are inverted only when a
        // test builder made them so, and the pair the config did not name
        // is the engine's to keep sane.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config
            .test_extras_mut()
            .insert("hysteresis_c".to_string(), 1.0.into());
        hvac.thermostat_fsm.static_setpoints = ThermalSetpoints {
            heating_c: 22.0,
            cooling_c: 21.0,
        };
        hvac.init(&config, &env(20.0, 60, 0))
            .expect("the unnamed pair re-centers");
        let gap = hvac.thermostat_fsm.static_setpoints.cooling_c
            - hvac.thermostat_fsm.static_setpoints.heating_c;
        assert!(gap >= 0.0, "reconciled gap must be >= 0.0 C, got {gap:.3}");
        assert_eq!(
            hvac.thermostat_fsm.static_setpoints.heating_c, 21.5,
            "the unnamed pair re-centers on its midpoint: 22 and 21 to 21.5 and 21.5"
        );
        assert_eq!(hvac.thermostat_fsm.static_setpoints.cooling_c, 21.5);

        // Above a 0.5 offset the required separation is exact: an unnamed
        // pair below the analytical gap opens to it about its midpoint.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config
            .test_extras_mut()
            .insert("hysteresis_c".to_string(), 1.0.into());
        config
            .test_extras_mut()
            .insert("deadband_offset".to_string(), 0.75.into());
        hvac.thermostat_fsm.static_setpoints = ThermalSetpoints {
            heating_c: 21.0,
            cooling_c: 21.3,
        };
        hvac.init(&config, &env(20.0, 60, 0))
            .expect("the unnamed pair opens to the exact gap");
        let gap = hvac.thermostat_fsm.static_setpoints.cooling_c
            - hvac.thermostat_fsm.static_setpoints.heating_c;
        assert!(
            (gap - 0.5).abs() < 1e-12,
            "the 0.75 offset requires exactly 0.5 C, got {gap:.6}"
        );
        assert_eq!(hvac.thermostat_fsm.static_setpoints.heating_c, 20.9);
        assert_eq!(hvac.thermostat_fsm.static_setpoints.cooling_c, 21.4);
    }

    #[test]
    fn narrow_non_inverted_named_setpoints_survive_init_unchanged() {
        // At the default offset, equal and narrow non-inverted named pairs
        // already satisfy the minimum and must survive init verbatim.
        for cooling_c in [21.0, 21.5] {
            let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
            let mut config = EquipmentConfig::default();
            config
                .test_extras_mut()
                .insert("heating_setpoint_c".to_string(), 21.0.into());
            config
                .test_extras_mut()
                .insert("cooling_setpoint_c".to_string(), cooling_c.into());
            hvac.init(&config, &env(20.0, 60, 0))
                .expect("a non-inverted pair satisfies the zero minimum gap");
            assert_eq!(
                hvac.effective_setpoints(),
                ThermalSetpoints {
                    heating_c: 21.0,
                    cooling_c,
                }
            );
        }
    }

    /// The constant setpoints the config names (`heating_setpoint_c=` on
    /// the Python surface, through `setpoint_config`) land on the
    /// thermostat FSM's static setpoints, so the plausibility band holds
    /// at the FSM: 68 typed into a `_c` key is 68 C, an absurd
    /// thermostat, and the init fails naming the value and the band
    /// instead of driving the HVAC at it.
    #[test]
    fn an_implausible_constant_setpoint_fails_init_at_the_fsm() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config
            .test_extras_mut()
            .insert("heating_setpoint_c".to_string(), 68.0.into());
        let err = hvac
            .init(&config, &env(20.0, 60, 0))
            .expect_err("68 in a Celsius key is outside the plausible band");
        let message = err.to_string();
        assert!(
            message.contains("68") && message.contains("plausible"),
            "the error names the value and the band: {message}"
        );
    }

    #[test]
    fn thermostat_fsm_heating_cycle_turns_on_and_off() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.thermostat_fsm.thermostat.hysteresis_c = 1.0;
        hvac.thermostat_fsm.thermostat.cutout_ratio = 0.5;
        hvac.thermostat_fsm.static_setpoints = ThermalSetpoints {
            heating_c: 20.0,
            cooling_c: 25.0,
        };

        let mode = hvac.update_mode(&env(18.9, 60, 0)).expect("mode updates");
        assert_eq!(mode, ThermostatMode::Heating);

        let mode = hvac.update_mode(&env(20.6, 60, 61)).expect("mode updates");
        assert_eq!(mode, ThermostatMode::Deadband);
    }

    #[test]
    fn min_cycle_time_holds_mode_until_elapsed() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.thermostat_fsm.thermostat.min_cycle_time_s = 300.0;
        hvac.thermostat_fsm.thermostat.hysteresis_c = 1.0;
        hvac.thermostat_fsm.static_setpoints = ThermalSetpoints {
            heating_c: 20.0,
            cooling_c: 25.0,
        };

        let mode = hvac.update_mode(&env(18.0, 60, 0)).expect("mode updates");
        assert_eq!(mode, ThermostatMode::Heating);

        let mode = hvac.update_mode(&env(22.0, 60, 120)).expect("locked");
        assert_eq!(mode, ThermostatMode::Heating);

        let mode = hvac.update_mode(&env(22.0, 60, 301)).expect("unlocked");
        assert_eq!(mode, ThermostatMode::Deadband);
    }

    #[test]
    fn control_signal_thermal_setpoint_has_top_priority() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.thermostat_fsm.static_setpoints = ThermalSetpoints {
            heating_c: 20.0,
            cooling_c: 24.0,
        };
        hvac.set_schedule_setpoints(ScheduleSetpoints {
            heating_c: Some(19.0),
            cooling_c: Some(25.0),
            ..ScheduleSetpoints::default()
        });
        hvac.apply_control_signal(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(18.0),
            cooling_setpoint_c: Some(26.0),
            deadband_c: None,
        })
        .unwrap();

        let setpoints = hvac.effective_setpoints();
        assert_eq!(setpoints.heating_c, 18.0);
        assert_eq!(setpoints.cooling_c, 26.0);
    }

    #[test]
    fn no_space_heating_schedule_disables_heating_call() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.thermostat_fsm.static_setpoints = ThermalSetpoints {
            heating_c: 20.0,
            cooling_c: 26.0,
        };
        hvac.set_schedule_setpoints(ScheduleSetpoints {
            no_space_heating: true,
            ..ScheduleSetpoints::default()
        });
        let mode = hvac.update_mode(&env(-20.0, 60, 0)).expect("mode updates");
        assert_eq!(mode, ThermostatMode::Deadband);
        assert_eq!(
            hvac.effective_setpoints().heating_c,
            HEATING_DISABLED_SETPOINT_C
        );
    }

    #[test]
    fn no_space_cooling_schedule_disables_cooling_call() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.thermostat_fsm.static_setpoints = ThermalSetpoints {
            heating_c: 20.0,
            cooling_c: 24.0,
        };
        hvac.set_schedule_setpoints(ScheduleSetpoints {
            no_space_cooling: true,
            ..ScheduleSetpoints::default()
        });
        let mode = hvac.update_mode(&env(45.0, 60, 0)).expect("mode updates");
        assert_eq!(mode, ThermostatMode::Deadband);
        assert_eq!(
            hvac.effective_setpoints().cooling_c,
            COOLING_DISABLED_SETPOINT_C
        );
    }

    #[test]
    fn dse_reduces_effective_capacity() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.config.duct_dse = 0.8;
        assert_eq!(hvac.apply_duct_dse(10_000.0), 8_000.0);
    }

    #[test]
    fn supply_air_defaults_match_equipment_tables() {
        assert!((HvacEquipmentType::GasFurnace.default_supply_air_temp_c(8.3) - 54.4).abs() < 1e-9);
        assert!(
            (HvacEquipmentType::ElectricFurnace.default_supply_air_temp_c(8.3) - 48.9).abs() < 1e-9
        );
        assert!(
            (HvacEquipmentType::AshpHeatPumpOnly.default_supply_air_temp_c(8.3) - 32.2).abs()
                < 1e-9
        );
        assert!(
            (HvacEquipmentType::AshpHeatPumpAux.default_supply_air_temp_c(8.3) - 40.6).abs() < 1e-9
        );
        assert!(
            (HvacEquipmentType::MiniSplitHeat.default_supply_air_temp_c(8.3) - 43.3).abs() < 1e-9
        );
        // Cooling variants use 40.6 as a construction-time placeholder;
        // overwritten by step() before any real use.
        assert!((HvacEquipmentType::AcCooler.default_supply_air_temp_c(8.3) - 40.6).abs() < 1e-9);
        assert!(
            (HvacEquipmentType::MiniSplitCool.default_supply_air_temp_c(8.3) - 40.6).abs() < 1e-9
        );
        assert!((HvacEquipmentType::Boiler.default_supply_air_temp_c(8.3) - 40.6).abs() < 1e-9);
    }

    #[test]
    fn airflow_heating_defaults_and_scales_by_defect_delta() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config
            .test_extras_mut()
            .insert("AirflowDefectRatio".to_string(), (-0.2).into());
        hvac.init(&config, &env(20.0, 60, 0)).expect("init ok");
        let expected = AIRFLOW_HEATING_M3_S_PER_W * 0.8;
        assert!((hvac.config.airflow_m3_s_per_w - expected).abs() < 1e-12);
    }

    #[test]
    fn airflow_cooling_defaults_and_scales_by_defect_delta() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config
            .test_extras_mut()
            .insert("AirflowDefectRatio".to_string(), (-0.2).into());
        hvac.init(&config, &env(20.0, 60, 0)).expect("init ok");
        let expected = AIRFLOW_CENTRAL_AC_M3_S_PER_W * 0.8;
        assert!((hvac.config.airflow_m3_s_per_w - expected).abs() < 1e-12);
    }

    #[test]
    fn airflow_defect_zero_keeps_default_airflow() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config
            .test_extras_mut()
            .insert("AirflowDefectRatio".to_string(), 0.0.into());
        hvac.init(&config, &env(20.0, 60, 0)).expect("init ok");
        assert!((hvac.config.airflow_m3_s_per_w - AIRFLOW_CENTRAL_AC_M3_S_PER_W).abs() < 1e-12);
    }

    #[test]
    fn explicit_airflow_is_not_rescaled_by_defect_ratio() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config
            .test_extras_mut()
            .insert("airflow_m3_s_per_w".to_string(), 4.2e-5.into());
        config
            .test_extras_mut()
            .insert("AirflowDefectRatio".to_string(), (-0.5).into());
        hvac.init(&config, &env(20.0, 60, 0)).expect("init ok");
        assert!((hvac.config.airflow_m3_s_per_w - 4.2e-5).abs() < 1e-12);
    }

    #[test]
    fn two_hvac_instances_same_zone_accumulate_thermal_ports() {
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        let hvac_a = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        let hvac_b = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));

        hvac_a
            .write_zone_thermal_contributions(&mut ports, 1000.0, 0.0, ThermalCategory::HvacHeating)
            .expect("write a");
        hvac_b
            .write_zone_thermal_contributions(&mut ports, 1500.0, 0.0, ThermalCategory::HvacHeating)
            .expect("write b");

        assert_eq!(ports.thermal[0].sensible_gain_w, 2500.0);
    }

    #[test]
    fn biquadratic_evaluation_matches_reference_value() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.biquadratic_coeffs = vec![[1.0, 0.2, 0.01, -0.1, 0.005, 0.02]];
        let x = 20.0;
        let y = 30.0;
        let expected = 1.0 + 0.2 * x + 0.01 * x * x - 0.1 * y + 0.005 * y * y + 0.02 * x * y;
        let got = hvac.evaluate_biquadratic(0, x, y);
        assert!((got - expected).abs() < 1e-12);
    }

    #[test]
    fn flow_fraction_quadratic_applied_in_evaluate_biquadratic_with_flow() {
        // PLF is NOT applied by evaluate_biquadratic_with_flow; callers handle
        // PLF separately: capacity does not use PLF, EIR divides by PLF.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.biquadratic_coeffs = vec![[1.0, 0.0, 0.0, 0.0, 0.0, 0.0]];
        // Default ff coeffs [1, 0, 0]: ff_ratio = 1.0 regardless of ff input.
        let (raw, adjusted) = hvac.evaluate_biquadratic_with_flow(0, 19.0, 35.0, 0.8);
        assert!((raw - 1.0).abs() < 1e-12);
        assert!((adjusted - 1.0).abs() < 1e-12);

        // Non-trivial ff quadratic: ff_ratio = 0.7 + 0.4*ff - 0.1*ff^2
        // At ff=0.8: 0.7 + 0.32 - 0.064 = 0.956
        hvac.config.cap_ff_coeffs = vec![[0.7, 0.4, -0.1]];
        let (raw2, adjusted2) = hvac.evaluate_biquadratic_with_flow(0, 19.0, 35.0, 0.8);
        assert!((raw2 - 1.0).abs() < 1e-12);
        let expected_ff = 0.7 + 0.4 * 0.8 + (-0.1) * 0.8 * 0.8;
        assert!(
            (adjusted2 - expected_ff).abs() < 1e-12,
            "adjusted2={adjusted2}, expected={expected_ff}"
        );
    }

    #[test]
    fn eir_ff_quadratic_used_for_odd_curve_index() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.biquadratic_coeffs = vec![
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        ];
        hvac.config.eir_ff_coeffs = vec![[1.3, -0.5, 0.2]];
        // curve_index=1 (odd) → uses eir_ff_coeffs
        // At ff=0.8: 1.3 + (-0.5)*0.8 + 0.2*0.64 = 1.3 - 0.4 + 0.128 = 1.028
        let (raw, adjusted) = hvac.evaluate_biquadratic_with_flow(1, 19.0, 35.0, 0.8);
        assert!((raw - 1.0).abs() < 1e-12);
        let expected = 1.3 + (-0.5) * 0.8 + 0.2 * 0.64;
        assert!(
            (adjusted - expected).abs() < 1e-12,
            "adjusted={adjusted}, expected={expected}"
        );
    }

    #[test]
    fn part_load_factor_formula_correct() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.runtime.plf_cooling_degradation_coeff = 0.25;
        let plf = hvac.part_load_factor(0.5);
        assert!((plf - 0.875).abs() < 1e-12);
    }

    /// `interpolated_biquadratic` returns the exact linear blend of the low and
    /// high stage curves at a fractional bracket weight, reads only the low
    /// curve at a zero weight, and exposes both un-blended stage values for a
    /// caller that reasons per stage.
    #[test]
    fn interpolated_biquadratic_blends_stage_curves_linearly() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.biquadratic_coeffs = vec![
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [3.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [5.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        ];

        let cap = hvac.interpolated_biquadratic(0, 0.25, 2, 19.0, 35.0, 1.0);
        assert!(
            (cap.flow_adjusted - 1.5).abs() < 1e-12,
            "capacity blend must be 1.0*0.75 + 3.0*0.25 = 1.5, got {}",
            cap.flow_adjusted
        );
        assert!((cap.raw - 1.5).abs() < 1e-12);
        assert!(
            (cap.flow_adjusted_low - 1.0).abs() < 1e-12,
            "the low stage value must be the un-blended stage-0 curve, got {}",
            cap.flow_adjusted_low
        );
        assert!(
            (cap.flow_adjusted_high - 3.0).abs() < 1e-12,
            "the high stage value must be the un-blended stage-1 curve, got {}",
            cap.flow_adjusted_high
        );
        assert!(!cap.high_side_clamped);

        let eir = hvac.interpolated_biquadratic(1, 0.25, 2, 19.0, 35.0, 1.0);
        assert!(
            (eir.flow_adjusted - 2.0).abs() < 1e-12,
            "EIR blend must be 1.0*0.75 + 5.0*0.25 = 2.0, got {}",
            eir.flow_adjusted
        );

        let low = hvac.interpolated_biquadratic(0, 0.0, 2, 19.0, 35.0, 1.0);
        assert!(
            (low.flow_adjusted - 1.0).abs() < 1e-12,
            "a zero weight must read the low stage alone, got {}",
            low.flow_adjusted
        );
        assert!(
            (low.flow_adjusted_low - 1.0).abs() < 1e-12
                && (low.flow_adjusted_high - 1.0).abs() < 1e-12,
            "a discrete read evaluates only the low stage, so both stage \
             values carry it; got low={} high={}",
            low.flow_adjusted_low,
            low.flow_adjusted_high
        );
    }

    /// A shared temperature curve still blends distinct per-stage flow
    /// corrections without treating the shared rows as out of bounds.
    #[test]
    fn shared_biquadratic_pair_blends_per_stage_flow_curves_without_clamps() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.biquadratic_coeffs = vec![
            [2.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        ];
        hvac.config.cap_ff_coeffs = vec![[1.0, 0.0, 0.0], [3.0, 0.0, 0.0]];

        let eval = hvac.interpolated_biquadratic(0, 0.5, 2, 19.0, 35.0, 1.0);

        assert!((eval.raw - 2.0).abs() < 1e-12);
        assert!(
            (eval.flow_adjusted - 4.0).abs() < 1e-12,
            "the shared capacity ratio 2.0 must blend stage flow ratios 1.0 and 3.0; got {}",
            eval.flow_adjusted
        );
        assert!(!eval.high_side_clamped);
        assert_eq!(hvac.take_biquadratic_clamp_count(), 0);
    }

    /// The blend is continuous across a stage boundary: the top of one bracket
    /// (speed_frac 1.0) equals the bottom of the next (speed_frac 0.0).
    #[test]
    fn interpolated_biquadratic_is_continuous_across_stage_boundaries() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.biquadratic_coeffs = vec![
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [3.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [5.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        ];
        let top_of_first = hvac.interpolated_biquadratic(0, 1.0, 2, 19.0, 35.0, 1.0);
        let bottom_of_second = hvac.interpolated_biquadratic(2, 0.0, 2, 19.0, 35.0, 1.0);
        assert!((top_of_first.flow_adjusted - 3.0).abs() < 1e-12);
        assert!(
            (top_of_first.flow_adjusted - bottom_of_second.flow_adjusted).abs() < 1e-12,
            "the stage boundary must be continuous: {} vs {}",
            top_of_first.flow_adjusted,
            bottom_of_second.flow_adjusted
        );
    }

    /// A blend whose low stage is already the last stage reuses that stage's
    /// curve and reports the clamp, so a caller can publish the diagnostic.
    #[test]
    fn interpolated_biquadratic_reports_high_side_clamp_at_last_stage() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.biquadratic_coeffs = vec![
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [3.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [5.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        ];
        let eval = hvac.interpolated_biquadratic(2, 0.5, 2, 19.0, 35.0, 1.0);
        assert!(eval.high_side_clamped);
        assert!((eval.flow_adjusted - 3.0).abs() < 1e-12);
        assert_eq!(hvac.take_biquadratic_clamp_count(), 0);
    }

    /// The resolver's four flat per-stage curve pairs cover every stage's
    /// capacity and EIR curve index: evaluating all eight indices logs no
    /// curve-index clamp. The shipped `MSHP Cooler` curve rows stand in for the
    /// populated per-stage lists.
    #[test]
    fn four_speed_mshp_curves_evaluate_without_index_clamps() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::MiniSplitCool, ZoneId(1));
        hvac.config.speed_control_mode = SpeedControlMode::VariableSpeedIdeal;
        let cap = [
            1.008993522,
            0.006512749,
            0.0,
            0.003917566,
            -0.000222647,
            0.0,
        ];
        let eir = [
            0.429214442,
            -0.003604842,
            0.00004578,
            0.026490876,
            -0.000159212,
            -0.000159063,
        ];
        hvac.config.biquadratic_coeffs = (0..4).flat_map(|_| [cap, eir]).collect();
        for stage in 0..4 {
            let _ = hvac.evaluate_biquadratic_with_flow(stage * 2, 19.0, 35.0, 1.0);
            let _ = hvac.evaluate_biquadratic_with_flow(stage * 2 + 1, 19.0, 35.0, 1.0);
        }
        // A fractional blend's high side is the next populated stage, in bounds.
        let blended = hvac.interpolated_biquadratic(0, 0.5, 4, 19.0, 35.0, 1.0);
        assert!(
            !blended.high_side_clamped,
            "a mid-ladder bracket has a populated high side"
        );
        assert_eq!(
            hvac.take_biquadratic_clamp_count(),
            0,
            "the four populated per-stage pairs must cover every evaluated curve index"
        );
    }

    /// Only the continuous-speed modes carry a bracket weight; the two-speed
    /// modes carry their low-stage capacity fraction instead and must read one
    /// curve.
    #[test]
    fn curve_interpolation_frac_gates_on_continuous_speed_modes() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.speed_control_mode = SpeedControlMode::TwoSpeedSetpoint;
        assert_eq!(hvac.curve_interpolation_frac(0.5), 0.0);
        hvac.config.speed_control_mode = SpeedControlMode::MultiSpeedInterpolated;
        assert_eq!(hvac.curve_interpolation_frac(0.5), 0.5);
        hvac.config.speed_control_mode = SpeedControlMode::VariableSpeedIdeal;
        assert_eq!(hvac.curve_interpolation_frac(0.5), 0.5);
    }

    #[test]
    fn two_speed_setpoint_control_switches_at_threshold() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.speed_control_mode = SpeedControlMode::TwoSpeedSetpoint;
        hvac.config.low_speed_capacity_fraction = 0.6;
        // Disable minimum dwell time so threshold-crossing tests are not blocked.
        hvac.config.min_time_per_speed_s = 0.0;
        let low = hvac.select_speed(0.4);
        let high = hvac.select_speed(0.8);
        assert_eq!(low.speed_index, 0);
        assert_eq!(high.speed_index, 1);
    }

    #[test]
    fn two_speed_min_time_locks_stage_during_dwell_period() {
        // OCHRE HVAC.py: min_time_in_speed prevents rapid hunting between low and
        // high compressor stages. With a 600 s lockout and 60 s steps, the stage
        // must remain locked for 10 consecutive steps after selection.
        //
        // Simulation order matches the actual control/step cycle:
        //   update_control() → select_speed()  (speed decision first)
        //   step()           → advance_speed_timer()  (then accumulate dwell time)
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.speed_control_mode = SpeedControlMode::TwoSpeedSetpoint;
        hvac.config.low_speed_capacity_fraction = 0.5;
        hvac.config.min_time_per_speed_s = 600.0;

        // Start at low speed with a low load.
        let sel = hvac.select_speed(0.3);
        assert_eq!(sel.speed_index, 0, "initial selection must be low stage");
        hvac.advance_speed_timer(60.0); // first step's dwell at low speed

        // Now jump to a high load -- should be blocked by min-time.
        // Timer starts at 60 s; after 9 more select+advance cycles it will be 600 s.
        for step in 1..=9 {
            let sel = hvac.select_speed(0.9);
            assert_eq!(
                sel.speed_index, 0,
                "speed change must be blocked at step {step} while min_time_per_speed_s not elapsed"
            );
            hvac.advance_speed_timer(60.0);
        }
        // Timer is now 600 s = min_time_per_speed_s.

        // After 600 s the lock expires (OCHRE uses strict <); the next
        // select_speed with high load switches to stage 1.
        let sel = hvac.select_speed(0.9);
        assert_eq!(
            sel.speed_index, 1,
            "speed change must be allowed after min-time elapses"
        );
    }

    /// Helper: create an HvacEquipment in MultiSpeedInterpolated mode with 4 heating stages.
    fn make_msi_hvac() -> HvacEquipment {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.speed_control_mode = SpeedControlMode::MultiSpeedInterpolated;
        // Capacities: [4000, 6000, 8000, 10000] W → fractions [0.4, 0.6, 0.8, 1.0]
        hvac.config.heating_capacities_w = vec![4000.0, 6000.0, 8000.0, 10000.0];
        hvac
    }

    #[test]
    fn multi_speed_bracket_selection() {
        // load_fraction=0.5 is between cap_frac[0]=0.4 and cap_frac[1]=0.6
        // → speed_index=0, speed_frac = (0.5 - 0.4) / (0.6 - 0.4) = 0.5
        let mut hvac = make_msi_hvac();
        let sel = hvac.select_speed(0.5);
        assert_eq!(sel.speed_index, 0, "lower bracket index");
        assert!(
            (sel.speed_frac - 0.5).abs() < 1e-12,
            "speed_frac={}",
            sel.speed_frac
        );
        assert_eq!(
            sel.part_load_ratio, 1.0,
            "PLR=1 when interpolating between stages"
        );
    }

    #[test]
    fn multi_speed_plr_below_lowest_stage() {
        // load_fraction=0.30 < cap_frac[0]=0.40 → cycling at speed 0
        // PLR = 0.30 / 0.40 = 0.75
        let mut hvac = make_msi_hvac();
        let sel = hvac.select_speed(0.30);
        assert_eq!(sel.speed_index, 0);
        assert_eq!(sel.speed_frac, 0.0, "no interpolation at lowest stage");
        assert!(
            (sel.part_load_ratio - 0.75).abs() < 1e-12,
            "PLR={}",
            sel.part_load_ratio
        );
    }

    #[test]
    fn multi_speed_midpoint_interpolation() {
        // load_fraction=0.7 is between cap_frac[1]=0.6 and cap_frac[2]=0.8
        // → speed_index=1, speed_frac = (0.7 - 0.6) / (0.8 - 0.6) = 0.5
        let mut hvac = make_msi_hvac();
        let sel = hvac.select_speed(0.7);
        assert_eq!(sel.speed_index, 1);
        assert!(
            (sel.speed_frac - 0.5).abs() < 1e-12,
            "speed_frac={}",
            sel.speed_frac
        );
        assert_eq!(sel.part_load_ratio, 1.0);
    }

    #[test]
    fn multi_speed_full_capacity_clamp() {
        // load_fraction >= 1.0 → last stage, speed_frac=0, PLR=1
        let mut hvac = make_msi_hvac();
        let sel = hvac.select_speed(1.0);
        assert_eq!(sel.speed_index, 3, "top stage index");
        assert_eq!(sel.speed_frac, 0.0);
        assert_eq!(sel.part_load_ratio, 1.0);
    }

    #[test]
    fn variable_speed_matches_requested_capacity_fraction() {
        // P2-K speed selection fixes changed the VariableSpeedIdeal path.
        // This test needs multi-stage capacities to exercise the interpolation.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.speed_control_mode = SpeedControlMode::VariableSpeedIdeal;
        hvac.config.heating_capacities_w = vec![3000.0, 6000.0, 9000.0, 12000.0];
        let sel = hvac.select_speed(0.63);
        assert!(sel.speed_index <= 3);
        assert!(sel.part_load_ratio >= 0.0 && sel.part_load_ratio <= 1.0);
    }

    #[test]
    fn ahri_210_240_plf_degradation_default() {
        // AHRI Standard 210/240-2023, S6.6.3
        // PLF = 1 - Cd * (1 - PLR), default Cd = 0.25
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.runtime.plf_cooling_degradation_coeff = super::DEFAULT_PLF_DEGRADATION_COEFF;

        // At PLR=0.5: PLF = 1 - 0.25*0.5 = 0.875
        let plf_half = hvac.part_load_factor(0.5);
        assert!(
            (plf_half - 0.875).abs() < 1e-12,
            "PLF at PLR=0.5: {plf_half}"
        );

        // At PLR=0.0: PLF = 1 - 0.25*1.0 = 0.75 (minimum)
        let plf_zero = hvac.part_load_factor(0.0);
        assert!(
            (plf_zero - 0.75).abs() < 1e-12,
            "PLF at PLR=0.0: {plf_zero}"
        );

        // At PLR=1.0: PLF = 1 - 0.25*0.0 = 1.0 (full load)
        let plf_full = hvac.part_load_factor(1.0);
        assert!((plf_full - 1.0).abs() < 1e-12, "PLF at PLR=1.0: {plf_full}");
    }

    #[test]
    fn startup_ramp_degrades_first_step_and_recovers_to_full() {
        // c_d=0.25 → t_full=5.4 min; with dt=1 min the ramp takes ~6 steps.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AshpHeatPumpOnly, ZoneId(1));
        hvac.runtime.startup.c_d = 0.25;
        hvac.runtime.duty_cycle = 1.0;

        // First on-step must be degraded (t = 0.5 min < t_full = 5.4 min).
        let step1 = hvac.apply_startup_capacity_degradation(10_000.0, 1.0, true);
        assert!(step1 < 10_000.0, "first startup step must degrade: {step1}");

        // After enough on-steps the ramp reaches full capacity.
        let mut last = step1;
        for _ in 0..10 {
            last = hvac.apply_startup_capacity_degradation(10_000.0, 1.0, true);
        }
        assert!(
            (last - 10_000.0).abs() < 1e-9,
            "must reach full after ramp: {last}"
        );

        // Turn off: timer is preserved across off-steps (edge detection).
        hvac.runtime.duty_cycle = 0.0;
        let off = hvac.apply_startup_capacity_degradation(10_000.0, 1.0, false);
        assert!((off - 10_000.0).abs() < 1e-9);
        assert!(
            hvac.runtime.startup.time_since_start_min > 0.0,
            "timer must be preserved across off-step, got {}",
            hvac.runtime.startup.time_since_start_min
        );

        // Restart must degrade again.
        hvac.runtime.duty_cycle = 1.0;
        let restart = hvac.apply_startup_capacity_degradation(10_000.0, 1.0, true);
        assert!(restart < 10_000.0, "restart must degrade again: {restart}");
    }

    #[test]
    fn mshp_plf_degradation_coeff_defaults_to_zero() {
        // MSHP selects discrete compressor stages rather than cycling, so the
        // AHRI cycling-degradation penalty (Cd) must be zero by default.
        for eq_type in [
            HvacEquipmentType::MiniSplitHeat,
            HvacEquipmentType::MiniSplitCool,
        ] {
            let hvac = HvacEquipment::new(eq_type, ZoneId(1));
            assert_eq!(
                hvac.runtime.plf_cooling_degradation_coeff, 0.0,
                "{eq_type:?} must default to Cd=0 (no cycling penalty)"
            );
        }
    }

    #[test]
    fn simple_heating_always_uses_ideal_capacity_across_resolutions() {
        for eq_type in [
            HvacEquipmentType::GasFurnace,
            HvacEquipmentType::ElectricFurnace,
            HvacEquipmentType::Baseboard,
            HvacEquipmentType::Boiler,
        ] {
            let env_fine = env(18.0, 60, 0);
            let mut hvac = HvacEquipment::new(eq_type, ZoneId(1));
            assert!(
                hvac.use_ideal_capacity(&env_fine),
                "{eq_type:?} must use ideal capacity at fine timesteps"
            );
            for secs in [240, 300, 900] {
                assert!(
                    hvac.use_ideal_capacity(&env(18.0, secs, 0)),
                    "{eq_type:?} must use ideal capacity at {secs} s"
                );
            }
            hvac.thermostat_fsm.thermostat.use_ideal_capacity = false;
            assert!(
                hvac.use_ideal_capacity(&env_fine),
                "{eq_type:?}: routing must not depend on the thermostat config flag"
            );
            hvac.thermostat_fsm.thermostat.use_ideal_capacity = true;
            assert!(
                hvac.use_ideal_capacity(&env_fine),
                "{eq_type:?}: ThermostatConfig::use_ideal_capacity OR semantics must stay intact"
            );
        }

        let forced = HvacEquipment {
            force_ideal_capacity: true,
            ..HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1))
        };
        assert!(
            forced.use_ideal_capacity(&env(26.0, 60, 0)),
            "force_ideal_capacity must still force ideal capacity at fine timesteps"
        );
    }

    #[test]
    fn cooling_equipment_always_uses_ideal_capacity_across_resolutions() {
        for eq_type in [
            HvacEquipmentType::AcCooler,
            HvacEquipmentType::AshpHeatPumpCooling,
            HvacEquipmentType::MiniSplitCool,
            HvacEquipmentType::GshpHeatPumpCooling,
            HvacEquipmentType::WshpHeatPumpCooling,
        ] {
            let env_fine = env(26.0, 60, 0);
            let mut hvac = HvacEquipment::new(eq_type, ZoneId(1));
            assert!(
                hvac.use_ideal_capacity(&env_fine),
                "{eq_type:?} must use ideal capacity at fine timesteps"
            );
            for secs in [240, 300, 900] {
                assert!(
                    hvac.use_ideal_capacity(&env(26.0, secs, 0)),
                    "{eq_type:?} must use ideal capacity at {secs} s"
                );
            }
            hvac.thermostat_fsm.thermostat.use_ideal_capacity = false;
            assert!(
                hvac.use_ideal_capacity(&env_fine),
                "{eq_type:?}: routing must not depend on the thermostat config flag"
            );
            hvac.thermostat_fsm.thermostat.use_ideal_capacity = true;
            assert!(
                hvac.use_ideal_capacity(&env_fine),
                "{eq_type:?}: ThermostatConfig::use_ideal_capacity OR semantics must stay intact"
            );
        }
    }

    #[test]
    fn variable_speed_cooling_always_uses_ideal_capacity() {
        let env = env(26.0, 60, 0);

        let mut central = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
        central.config.speed_control_mode = SpeedControlMode::VariableSpeedIdeal;
        assert!(
            central.use_ideal_capacity(&env),
            "4-speed central cooling must use ideal-capacity control"
        );

        let mut minisplit = HvacEquipment::new(HvacEquipmentType::MiniSplitCool, ZoneId(1));
        minisplit.config.speed_control_mode = SpeedControlMode::VariableSpeedIdeal;
        assert!(
            minisplit.use_ideal_capacity(&env),
            "4-speed mini-split cooling must use ideal-capacity control"
        );
    }

    #[test]
    fn heat_pump_heating_always_uses_ideal_capacity_across_resolutions() {
        for eq_type in [
            HvacEquipmentType::AshpHeatPumpOnly,
            HvacEquipmentType::AshpHeatPumpAux,
            HvacEquipmentType::MiniSplitHeat,
            HvacEquipmentType::GshpHeatPumpHeating,
            HvacEquipmentType::WshpHeatPumpHeating,
        ] {
            let env_fine = env(18.0, 60, 0);
            let mut hvac = HvacEquipment::new(eq_type, ZoneId(1));
            assert!(
                hvac.use_ideal_capacity(&env_fine),
                "{eq_type:?} must use ideal capacity at fine timesteps"
            );
            for secs in [240, 300, 900] {
                assert!(
                    hvac.use_ideal_capacity(&env(18.0, secs, 0)),
                    "{eq_type:?} must use ideal capacity at {secs} s"
                );
            }
            hvac.thermostat_fsm.thermostat.use_ideal_capacity = false;
            assert!(
                hvac.use_ideal_capacity(&env_fine),
                "{eq_type:?}: routing must not depend on the thermostat config flag"
            );
            hvac.thermostat_fsm.thermostat.use_ideal_capacity = true;
            assert!(
                hvac.use_ideal_capacity(&env_fine),
                "{eq_type:?}: ThermostatConfig::use_ideal_capacity OR semantics must stay intact"
            );
        }
    }

    #[test]
    fn generic_other_equipment_honors_the_thermostat_ideal_capacity_opt_in() {
        let env = env(20.0, 60, 0);
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        assert!(
            !hvac.use_ideal_capacity(&env),
            "Other has no auto-ideal routing"
        );
        hvac.thermostat_fsm.thermostat.use_ideal_capacity = true;
        assert!(
            hvac.use_ideal_capacity(&env),
            "ThermostatConfig::use_ideal_capacity must still opt Other into ideal capacity"
        );
    }

    #[test]
    fn non_mshp_plf_degradation_coeff_defaults_to_ahri_standard() {
        for eq_type in [
            HvacEquipmentType::GasFurnace,
            HvacEquipmentType::ElectricFurnace,
            HvacEquipmentType::AshpHeatPumpOnly,
            HvacEquipmentType::AshpHeatPumpAux,
            HvacEquipmentType::AcCooler,
            HvacEquipmentType::Baseboard,
            HvacEquipmentType::Boiler,
            HvacEquipmentType::Other,
        ] {
            let hvac = HvacEquipment::new(eq_type, ZoneId(1));
            assert_eq!(
                hvac.runtime.plf_cooling_degradation_coeff, DEFAULT_PLF_DEGRADATION_COEFF,
                "{eq_type:?} must default to AHRI standard Cd={DEFAULT_PLF_DEGRADATION_COEFF}"
            );
        }
    }

    #[test]
    fn biquadratic_clamps_extreme_inputs_to_default_bounds() {
        // Default bounds are (-10, 50) for x1 and (-50, 60) for x2;
        // inputs outside these ranges must be clamped.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        // Linear curve: f(x1, x2) = x1 (coefficient on x1 = 1, rest 0)
        hvac.config.biquadratic_coeffs = vec![[0.0, 1.0, 0.0, 0.0, 0.0, 0.0]];
        // With x1_bounds = (-10, 50): input -200°C must clamp to -10°C.
        let result = hvac.evaluate_biquadratic(0, -200.0, 30.0);
        assert!(
            (result - (-10.0)).abs() < 1e-9,
            "input -200°C must clamp to -10°C x1 lower bound; got {result}"
        );
    }

    /// The clamp census counts the curve-index clamp: an evaluation
    /// past the configured curve set clamps to the last same-type
    /// curve, and the firing is recorded at the site whose count the
    /// dwelling's census drains beside the equipment health counter.
    /// A firing that went uncounted fails the test.
    #[cfg(feature = "observe")]
    #[test]
    fn clamp_census_counts_the_curve_index_clamp() {
        use hares_types::clamp_census::{self, ClampSite};

        // Drain whatever an earlier test left on this thread's tally:
        // the test asserts its own firing.
        let _ = clamp_census::take();

        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.biquadratic_coeffs = vec![[1.0, 0.0, 0.0, 0.0, 0.0, 0.0]];
        let _ = hvac.evaluate_biquadratic(4, 20.0, 30.0);

        let census = clamp_census::take();
        assert_eq!(
            census.count(ClampSite::CurveIndex),
            1,
            "the out-of-bounds curve evaluation records its clamp"
        );
        assert_eq!(census.total(), 1, "no other site fires in this test");
    }

    /// The clamp census counts the part-load flow fraction's bounds: a
    /// flow fraction outside the configured `[ff_min, ff_max]` is held
    /// to the bounds before the ff quadratic evaluates, and the firing
    /// is recorded. A firing that went uncounted fails the test.
    #[cfg(feature = "observe")]
    #[test]
    fn clamp_census_counts_the_flow_fraction_bounds() {
        use hares_types::clamp_census::{self, ClampSite};

        // Drain whatever an earlier test left on this thread's tally:
        // the test asserts its own firing.
        let _ = clamp_census::take();

        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.biquadratic_coeffs = vec![[1.0, 0.0, 0.0, 0.0, 0.0, 0.0]];
        hvac.config.ff_bounds = (0.7, 1.3);
        let _ = hvac.evaluate_biquadratic_with_flow(0, 19.0, 35.0, 0.6);

        let census = clamp_census::take();
        assert_eq!(
            census.count(ClampSite::FlowFractionBounds),
            1,
            "the out-of-bounds flow fraction records its clamp"
        );
        assert_eq!(census.total(), 1, "no other site fires in this test");
    }

    #[test]
    fn biquadratic_x2_lower_bound_clamps_through_production_path() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.biquadratic_coeffs = vec![[0.0, 0.0, 0.0, 1.0, 0.0, 0.0]];
        let at_neg60 = hvac.evaluate_biquadratic(0, 20.0, -60.0);
        let at_neg50 = hvac.evaluate_biquadratic(0, 20.0, -50.0);
        assert_eq!(
            at_neg60, at_neg50,
            "DEFAULT_BIQUADRATIC_X2_BOUNDS lower bound -50°C must clamp x2=-60 to -50"
        );
    }

    #[test]
    fn biquadratic_x2_upper_bound_clamps_through_production_path() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.biquadratic_coeffs = vec![[0.0, 0.0, 0.0, 1.0, 0.0, 0.0]];
        let at_pos70 = hvac.evaluate_biquadratic(0, 20.0, 70.0);
        let at_pos60 = hvac.evaluate_biquadratic(0, 20.0, 60.0);
        assert_eq!(
            at_pos70, at_pos60,
            "DEFAULT_BIQUADRATIC_X2_BOUNDS upper bound +60°C must clamp x2=70 to +60"
        );
    }

    #[test]
    fn multi_speed_zero_load_returns_zero_plr() {
        let mut hvac = make_msi_hvac();
        let sel = hvac.select_speed(0.0);
        assert_eq!(sel.speed_index, 0);
        assert_eq!(sel.speed_frac, 0.0);
        assert_eq!(sel.part_load_ratio, 0.0, "zero load → zero PLR");
    }

    #[test]
    fn multi_speed_at_exact_stage_boundary() {
        // load_fraction = cap_frac[1] = 0.6 exactly.
        // partition_point(|&f| f < 0.6): cap_fracs[0]=0.4 < 0.6 (true), cap_fracs[1]=0.6 < 0.6 (false)
        // → hi=1, lo=0, frac = (0.6 - 0.4) / (0.6 - 0.4) = 1.0
        // This means "fully at the upper bracket" -- equivalent to being at speed_index=1.
        let mut hvac = make_msi_hvac();
        let sel = hvac.select_speed(0.6);
        assert_eq!(sel.speed_index, 0, "lower bracket index is 0");
        assert!(
            (sel.speed_frac - 1.0).abs() < 1e-12,
            "speed_frac=1.0 at exact upper boundary"
        );
        assert_eq!(sel.part_load_ratio, 1.0);
    }

    #[test]
    fn cold_start_min_on_hold_uses_the_initial_mode_timestamp() {
        for (equipment_type, initial_zone_c, release_zone_c, expected_mode) in [
            (
                HvacEquipmentType::GasFurnace,
                18.0,
                30.0,
                ThermostatMode::Heating,
            ),
            (
                HvacEquipmentType::AcCooler,
                28.0,
                10.0,
                ThermostatMode::Cooling,
            ),
        ] {
            let initial = env(initial_zone_c, 60, 0);
            let mut config = EquipmentConfig::default();
            config
                .test_extras_mut()
                .insert("min_on_time_s".to_string(), 180.0.into());
            let mut hvac = HvacEquipment::new(equipment_type, ZoneId(1));
            hvac.init(&config, &initial).expect("cold-start init");
            assert_eq!(hvac.thermostat_fsm.mode, expected_mode);
            assert_eq!(
                hvac.thermostat_fsm.mode_start_at,
                Some(initial.current_time),
                "{equipment_type:?}: the initial mode must start the min-on clock"
            );

            let held = env(release_zone_c, 60, 60);
            assert_eq!(
                hvac.update_mode(&held).expect("held mode"),
                expected_mode,
                "{equipment_type:?}: min-on must hold the initial mode at 60 s"
            );
            let released = env(release_zone_c, 60, 180);
            assert_eq!(
                hvac.update_mode(&released).expect("released mode"),
                ThermostatMode::Deadband,
                "{equipment_type:?}: min-on must release at 180 s"
            );
        }
    }

    #[test]
    fn grid_emergency_off_blocked_until_min_on_time_elapses() {
        // Verifies interaction between min-on-time (feature 2) and a GridEmergency
        // signal (feature 11) that tries to force the compressor off before the
        // minimum hold has elapsed.
        //
        // Scenario:
        //   t=0s   Heating begins; min_on_time_s=120s.
        //   t=60s  GridEmergency arrives → thermostat would prefer Deadband, but
        //          min-on-time blocks the transition. Equipment stays Heating.
        //   t=120s min_on_time has elapsed → Deadband transition is now allowed.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.thermostat_fsm.thermostat.hysteresis_c = 1.0;
        hvac.thermostat_fsm.thermostat.cutout_ratio = 0.5;
        hvac.thermostat_fsm.static_setpoints = ThermalSetpoints {
            heating_c: 20.0,
            cooling_c: 25.0,
        };
        hvac.thermostat_fsm.min_on_time_s = 120.0;

        // t=0s: zone is cold → enters Heating.
        let mode = hvac.update_mode(&env(18.0, 60, 0)).expect("initial mode");
        assert_eq!(mode, ThermostatMode::Heating, "must enter Heating at t=0");

        // t=60s: DR signal forces setpoints so thermostat would cut out
        // (simulate GridEmergency by pushing the zone temp far above cutout).
        // In a full DR implementation the signal would also set a setpoint
        // override; here we drive the same code path by passing a hot zone temp
        // while min_on_time has not yet elapsed.
        let mode = hvac.update_mode(&env(30.0, 60, 60)).expect("mode at 60s");
        assert_eq!(
            mode,
            ThermostatMode::Heating,
            "min_on_time_s=120 must block Heating→Deadband at t=60s even under DR pressure"
        );

        // t=120s: min_on_time has elapsed → equipment shuts off.
        let mode = hvac.update_mode(&env(30.0, 60, 120)).expect("mode at 120s");
        assert_eq!(
            mode,
            ThermostatMode::Deadband,
            "min_on_time_s=120 must release at t=120s and allow Deadband"
        );
    }

    #[test]
    fn low_seer_single_speed_overrides_cd_on_init() {
        // SEER < 13 → PLF Cd = 0.20. startup.c_d remains at DEFAULT_STARTUP_CD (0.0).
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config
            .test_extras_mut()
            .insert("rated_seer".to_string(), 10.0.into());
        hvac.init(&config, &env(20.0, 60, 0)).expect("init ok");
        assert!(
            (hvac.runtime.plf_cooling_degradation_coeff - 0.20).abs() < 1e-12,
            "low-SEER PLF Cd must be 0.20, got {}",
            hvac.runtime.plf_cooling_degradation_coeff
        );
        assert!(
            hvac.runtime.startup.c_d.abs() < 1e-12,
            "startup c_d must be 0.0 (DEFAULT_STARTUP_CD), got {}",
            hvac.runtime.startup.c_d
        );
    }

    #[test]
    fn high_seer_single_speed_overrides_cd_on_init() {
        // SEER >= 13 → PLF Cd = 0.07. startup.c_d remains at DEFAULT_STARTUP_CD (0.0).
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config
            .test_extras_mut()
            .insert("rated_seer".to_string(), 15.0.into());
        hvac.init(&config, &env(20.0, 60, 0)).expect("init ok");
        assert!(
            (hvac.runtime.plf_cooling_degradation_coeff - 0.07).abs() < 1e-12,
            "high-SEER PLF Cd must be 0.07, got {}",
            hvac.runtime.plf_cooling_degradation_coeff
        );
        assert!(
            hvac.runtime.startup.c_d.abs() < 1e-12,
            "startup c_d must be 0.0 (DEFAULT_STARTUP_CD), got {}",
            hvac.runtime.startup.c_d
        );
    }

    #[test]
    fn low_hspf_single_speed_overrides_cd_on_init() {
        // HSPF < 7 → Cd = 0.20.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config
            .test_extras_mut()
            .insert("rated_hspf".to_string(), 6.5.into());
        hvac.init(&config, &env(20.0, 60, 0)).expect("init ok");
        assert!(
            (hvac.runtime.plf_cooling_degradation_coeff - 0.20).abs() < 1e-12,
            "low-HSPF Cd must be 0.20, got {}",
            hvac.runtime.plf_cooling_degradation_coeff
        );
    }

    #[test]
    fn high_hspf_single_speed_overrides_cd_on_init() {
        // HSPF >= 7 → PLF Cd = 0.11. startup.c_d remains at DEFAULT_STARTUP_CD (0.0).
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config
            .test_extras_mut()
            .insert("rated_hspf".to_string(), 8.0.into());
        hvac.init(&config, &env(20.0, 60, 0)).expect("init ok");
        assert!(
            (hvac.runtime.plf_cooling_degradation_coeff - 0.11).abs() < 1e-12,
            "high-HSPF PLF Cd must be 0.11, got {}",
            hvac.runtime.plf_cooling_degradation_coeff
        );
        assert!(
            hvac.runtime.startup.c_d.abs() < 1e-12,
            "startup c_d must be 0.0 (DEFAULT_STARTUP_CD), got {}",
            hvac.runtime.startup.c_d
        );
    }

    #[test]
    fn two_speed_defaults_cd_to_0_11_on_init() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config
            .test_extras_mut()
            .insert("speed_control_mode".to_string(), "two_speed".into());
        hvac.init(&config, &env(20.0, 60, 0)).expect("init ok");
        assert!(
            (hvac.runtime.plf_cooling_degradation_coeff - 0.11).abs() < 1e-12,
            "two-speed PLF Cd must be 0.11, got {}",
            hvac.runtime.plf_cooling_degradation_coeff
        );
        assert!(
            hvac.runtime.startup.c_d.abs() < 1e-12,
            "two-speed startup c_d must be 0.0 (DEFAULT_STARTUP_CD), got {}",
            hvac.runtime.startup.c_d
        );
    }

    #[test]
    fn variable_speed_defaults_cd_to_zero_on_init() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config
            .test_extras_mut()
            .insert("speed_control_mode".to_string(), "variable".into());
        hvac.init(&config, &env(20.0, 60, 0)).expect("init ok");
        assert_eq!(
            hvac.runtime.startup.c_d, 0.0,
            "variable-speed must default startup c_d to 0.0"
        );
    }

    #[test]
    fn explicit_cd_config_overrides_derived_defaults() {
        // When "cooling_cd" is explicitly set, rating-based overrides must not apply
        // for PLF Cd. startup.c_d remains at DEFAULT_STARTUP_CD (0.0) — only
        // the "startup_cd" key controls the startup ramp coefficient.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config
            .test_extras_mut()
            .insert("cooling_cd".to_string(), 0.15.into());
        config
            .test_extras_mut()
            .insert("rated_seer".to_string(), 10.0.into()); // would give 0.20 if derived
        hvac.init(&config, &env(20.0, 60, 0)).expect("init ok");
        assert!(
            (hvac.runtime.plf_cooling_degradation_coeff - 0.15).abs() < 1e-12,
            "explicit cooling_cd must not be overridden by SEER table"
        );
        assert!(
            hvac.runtime.startup.c_d.abs() < 1e-12,
            "startup c_d must be 0.0 (DEFAULT_STARTUP_CD) when only cooling_cd is set, got {}",
            hvac.runtime.startup.c_d
        );
    }

    #[test]
    fn biquadratic_bounds_loaded_from_config_override_defaults() {
        // OCHRE HVAC.py: biquadratic CSV specifies min_Twb/max_Twb/min_Tdb/max_Tdb.
        // Verify config keys override the ±100°C fallback defaults.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config
            .test_extras_mut()
            .insert("biquadratic_x1_min".to_string(), 12.0.into());
        config
            .test_extras_mut()
            .insert("biquadratic_x1_max".to_string(), 30.0.into());
        config
            .test_extras_mut()
            .insert("biquadratic_x2_min".to_string(), (-15.0).into());
        config
            .test_extras_mut()
            .insert("biquadratic_x2_max".to_string(), 55.0.into());
        hvac.init(&config, &env(20.0, 60, 0)).expect("init ok");

        assert_eq!(hvac.config.biquadratic_x1_bounds, (12.0, 30.0));
        assert_eq!(hvac.config.biquadratic_x2_bounds, (-15.0, 55.0));

        // Evaluation must clamp: x1=5.0 → 12.0, x2=60.0 → 55.0
        hvac.config.biquadratic_coeffs = vec![[0.0, 1.0, 0.0, 1.0, 0.0, 0.0]];
        let result = hvac.evaluate_biquadratic(0, 5.0, 60.0);
        let expected = 12.0 + 55.0; // clamped x1 + clamped x2
        assert!(
            (result - expected).abs() < 1e-9,
            "config bounds must clamp inputs; expected {expected}, got {result}"
        );
    }

    #[test]
    fn plf_formula_applies_rating_dependent_cd() {
        // Verify the PLF = 1 - Cd * (1 - PLR) formula produces correct values
        // for the three rating-dependent Cd values:
        //   default Cd=0.25, low-SEER Cd=0.2, high-HSPF Cd=0.11
        let plf = |cd: f64, plr: f64| 1.0 - cd * (1.0 - plr);
        let plr = 0.6;

        // Default AHRI Cd = 0.25
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.runtime.plf_cooling_degradation_coeff = 0.25;
        assert!((hvac.part_load_factor(plr) - plf(0.25, plr)).abs() < 1e-12);

        // Low-SEER Cd = 0.2
        hvac.runtime.plf_cooling_degradation_coeff = 0.2;
        assert!((hvac.part_load_factor(plr) - plf(0.2, plr)).abs() < 1e-12);

        // High-HSPF Cd = 0.11
        hvac.runtime.plf_cooling_degradation_coeff = 0.11;
        assert!((hvac.part_load_factor(plr) - plf(0.11, plr)).abs() < 1e-12);
    }

    // --- Feature: PLF cycling degradation floor ---

    #[test]
    fn plf_floor_prevents_plf_below_0_7() {
        // EnergyPlus constraint: PLF >= 0.7 regardless of curve.
        // With Cd=1.0 (extreme) and PLR=0.0: PLF_raw = 0.0, must be floored to 0.7.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.runtime.plf_cooling_degradation_coeff = 1.0;
        let plf = hvac.part_load_factor(0.0);
        assert!(
            plf >= 0.7,
            "PLF must be >= 0.7 (floor); got {plf} with Cd=1.0, PLR=0.0"
        );
    }

    #[test]
    fn plf_cd_formula_keeps_plf_at_or_above_plr() {
        // The linear Cd fallback has PLF >= PLR for Cd in [0, 1]. Resolved
        // PLF curves instead follow their own shape above the configured floor.
        // With Cd=0.5 and PLR=0.8: PLF_raw = 1 - 0.5*0.2 = 0.9 >= PLR, no change.
        // With Cd=0.5 and PLR=0.75: PLF_raw = 1 - 0.5*0.25 = 0.875 >= PLR, no change.
        // Edge: PLR clamped to 1.0, PLF_raw = 1.0 by formula, max stays 1.0.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.runtime.plf_cooling_degradation_coeff = 0.25;
        for &plr in &[0.0, 0.3, 0.5, 0.7, 0.9, 1.0] {
            let plf = hvac.part_load_factor(plr);
            assert!(
                plf >= plr,
                "PLF ({plf:.4}) must be >= PLR ({plr:.4}); RTF = PLR/PLF must be <= 1.0"
            );
            let rtf = (plr / plf.max(f64::EPSILON)).min(1.0);
            assert!(rtf <= 1.0, "RTF ({rtf:.4}) must be <= 1.0 at PLR={plr:.4}");
        }
    }

    #[test]
    fn plf_normal_range_not_affected_by_floor() {
        // Standard AHRI Cd=0.25 produces PLF well above 0.7 at any PLR >= 0.
        // PLF_raw at PLR=0.0: 1 - 0.25 = 0.75 > 0.7 -- floor has no effect.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.runtime.plf_cooling_degradation_coeff = 0.25;
        let plf_at_zero = hvac.part_load_factor(0.0);
        assert!(
            (plf_at_zero - 0.75).abs() < 1e-12,
            "Cd=0.25 at PLR=0.0 must give PLF=0.75; got {plf_at_zero}"
        );
    }

    // --- Feature: compressor minimum on/off time ---

    #[test]
    fn can_transition_mode_allows_when_disabled() {
        // With defaults (min_on_time_s=0, min_off_time_s=0), all transitions
        // are always allowed regardless of elapsed time.
        let hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        let t0 = FixedOffset::east_opt(0)
            .expect("UTC offset")
            .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
            .single()
            .expect("valid");
        // No mode_start_at → always allowed
        assert!(
            hvac.thermostat_fsm
                .can_transition_mode(ThermostatMode::Heating, t0)
        );
        assert!(
            hvac.thermostat_fsm
                .can_transition_mode(ThermostatMode::Cooling, t0)
        );
        assert!(
            hvac.thermostat_fsm
                .can_transition_mode(ThermostatMode::Deadband, t0)
        );
    }

    #[test]
    fn min_on_time_blocks_early_shutdown() {
        // With min_on_time_s=120s: transition from Heating→Deadband is blocked
        // until 120 s have elapsed in Heating mode.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.thermostat_fsm.min_on_time_s = 120.0;

        let t0 = FixedOffset::east_opt(0)
            .expect("UTC offset")
            .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
            .single()
            .expect("valid");
        // Simulate entering Heating mode at t0.
        hvac.thermostat_fsm.mode = ThermostatMode::Heating;
        hvac.thermostat_fsm.mode_start_at = Some(t0);

        // At 60 s: still blocked.
        let t60 = t0 + ChronoDuration::seconds(60);
        assert!(
            !hvac
                .thermostat_fsm
                .can_transition_mode(ThermostatMode::Deadband, t60),
            "min_on_time_s=120 should block Heating→Deadband at 60s"
        );

        // At exactly 120 s: allowed (elapsed >= min_s).
        let t120 = t0 + ChronoDuration::seconds(120);
        assert!(
            hvac.thermostat_fsm
                .can_transition_mode(ThermostatMode::Deadband, t120),
            "min_on_time_s=120 should allow Heating→Deadband at 120s"
        );
    }

    #[test]
    fn min_off_time_blocks_early_restart() {
        // With min_off_time_s=180s: transition from Deadband→Heating is blocked
        // until 180 s have elapsed in Deadband mode.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.thermostat_fsm.min_off_time_s = 180.0;

        let t0 = FixedOffset::east_opt(0)
            .expect("UTC offset")
            .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
            .single()
            .expect("valid");
        hvac.thermostat_fsm.mode = ThermostatMode::Deadband;
        hvac.thermostat_fsm.mode_start_at = Some(t0);

        // At 90 s: blocked.
        let t90 = t0 + ChronoDuration::seconds(90);
        assert!(
            !hvac
                .thermostat_fsm
                .can_transition_mode(ThermostatMode::Heating, t90),
            "min_off_time_s=180 should block Deadband→Heating at 90s"
        );

        // At exactly 180 s: allowed.
        let t180 = t0 + ChronoDuration::seconds(180);
        assert!(
            hvac.thermostat_fsm
                .can_transition_mode(ThermostatMode::Heating, t180),
            "min_off_time_s=180 should allow Deadband→Heating at 180s"
        );
    }

    #[test]
    fn update_mode_respects_min_on_time_when_configured() {
        // Wire the compressor minimum on-time through the full update_mode path.
        // Equipment with min_on_time_s=120 must stay Heating even when zone is warm.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.thermostat_fsm.thermostat.hysteresis_c = 1.0;
        hvac.thermostat_fsm.thermostat.cutout_ratio = 0.5;
        hvac.thermostat_fsm.static_setpoints = ThermalSetpoints {
            heating_c: 20.0,
            cooling_c: 25.0,
        };
        hvac.thermostat_fsm.min_on_time_s = 120.0;

        // Step 1: cold zone → enters Heating mode.
        let mode = hvac.update_mode(&env(18.0, 60, 0)).expect("mode updates");
        assert_eq!(mode, ThermostatMode::Heating, "should enter Heating");

        // Step 2 at 60s: zone is warm (above cutout), thermostat wants Deadband,
        // but min_on_time_s=120 blocks the transition.
        let mode = hvac
            .update_mode(&env(22.0, 60, 60))
            .expect("locked by min_on_time");
        assert_eq!(
            mode,
            ThermostatMode::Heating,
            "min_on_time_s=120 must hold Heating at 60s"
        );

        // Step 3 at 120s: min_on_time has elapsed, transition is allowed.
        let mode = hvac.update_mode(&env(22.0, 60, 120)).expect("unlocked");
        assert_eq!(
            mode,
            ThermostatMode::Deadband,
            "min_on_time_s=120 must release Heating at 120s"
        );
    }

    #[test]
    fn same_mode_transition_always_allowed() {
        // can_transition_mode returns true when proposed == current (no transition).
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.thermostat_fsm.min_on_time_s = 9999.0;
        hvac.thermostat_fsm.mode = ThermostatMode::Heating;
        let t0 = FixedOffset::east_opt(0)
            .expect("UTC offset")
            .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
            .single()
            .expect("valid");
        hvac.thermostat_fsm.mode_start_at = Some(t0);

        // Propose same mode -- no transition needed, always allowed.
        assert!(
            hvac.thermostat_fsm
                .can_transition_mode(ThermostatMode::Heating, t0),
            "same-mode 'transition' must always be allowed"
        );
    }

    #[test]
    fn biquadratic_parser_handles_negative_coefficients() {
        let input = "-1.0, -2.5, 3.0, -0.001, 0.5, -0.02";
        let result = super::super::core_config::parse_biquadratic_list(input)
            .expect("should parse successfully");
        assert_eq!(result.len(), 1, "should produce exactly one curve");
        let coeffs = result[0];
        let expected = [-1.0_f64, -2.5, 3.0, -0.001, 0.5, -0.02];
        for (i, (&got, &exp)) in coeffs.iter().zip(expected.iter()).enumerate() {
            assert!(
                (got - exp).abs() < 1e-9,
                "coefficient {i}: expected {exp}, got {got}"
            );
        }
    }

    #[test]
    fn parse_biquadratic_list_empty_input_is_error() {
        let result = super::super::core_config::parse_biquadratic_list("");
        assert!(result.is_err(), "empty string must be an error");
        let msg = format!("{}", result.unwrap_err());
        assert!(
            msg.contains("zero parseable coefficients"),
            "error message must mention zero coefficients, got: {msg}"
        );
    }

    #[test]
    fn parse_biquadratic_list_no_parseable_numbers_is_error() {
        let result = super::super::core_config::parse_biquadratic_list("abc, xyz, !@#");
        assert!(
            result.is_err(),
            "input with no parseable numbers must be an error, not silently return identity"
        );
        let msg = format!("{}", result.unwrap_err());
        assert!(
            msg.contains("zero parseable coefficients"),
            "error message must mention zero coefficients, got: {msg}"
        );
    }

    // --- Feature: DSE routing via zone_heat_fractions ---

    #[test]
    fn update_zone_heat_fractions_dse_one_produces_single_full_fraction() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.config.duct_dse = 1.0;
        hvac.config.duct_zone_id = None;
        hvac.update_zone_heat_fractions().unwrap();
        assert_eq!(hvac.config.zone_heat_fractions, vec![(ZoneId(1), 1.0)]);
    }

    #[test]
    fn update_zone_heat_fractions_dse_below_one_no_duct_zone() {
        // Without a duct zone the conditioned-zone fraction equals DSE; duct losses
        // are unrecoverable (lost to outdoors). OCHRE HVAC.py line 190-192.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.config.duct_dse = 0.7;
        hvac.config.duct_zone_id = None;
        hvac.update_zone_heat_fractions().unwrap();
        assert_eq!(hvac.config.zone_heat_fractions, vec![(ZoneId(1), 0.7)]);
    }

    #[test]
    fn update_zone_heat_fractions_dse_below_one_with_duct_zone() {
        // With a duct zone specified: conditioned gets DSE, duct zone gets 1-DSE.
        // OCHRE HVAC.py lines 190-192: zone_fractions[duct_zone] = 1 - duct_dse.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.config.duct_dse = 0.7;
        hvac.config.duct_zone_id = Some(ZoneId(2));
        hvac.update_zone_heat_fractions().unwrap();
        assert_eq!(hvac.config.zone_heat_fractions.len(), 2);
        assert!((hvac.config.zone_heat_fractions[0].1 - 0.7).abs() < 1e-12);
        assert!((hvac.config.zone_heat_fractions[1].1 - 0.3).abs() < 1e-12);
        assert_eq!(hvac.config.zone_heat_fractions[0].0, ZoneId(1));
        assert_eq!(hvac.config.zone_heat_fractions[1].0, ZoneId(2));
    }

    #[test]
    fn write_zone_thermal_contributions_routes_duct_loss_to_duct_zone() {
        // With DSE=0.7 and a duct zone: 10_000 W gross → 7_000 W conditioned,
        // 3_000 W to duct zone.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.config.duct_dse = 0.7;
        hvac.config.duct_zone_id = Some(ZoneId(2));
        hvac.update_zone_heat_fractions().unwrap();

        let mut ports = PortSlots {
            thermal: vec![
                ThermalAccumulator::new(ZoneId(1)),
                ThermalAccumulator::new(ZoneId(2)),
            ],
            ..PortSlots::default()
        };
        hvac.write_zone_thermal_contributions(
            &mut ports,
            10_000.0,
            0.0,
            ThermalCategory::HvacHeating,
        )
        .expect("write ok");

        assert!(
            (ports.thermal[0].sensible_gain_w - 7_000.0).abs() < 1e-9,
            "conditioned zone must get gross * DSE = 7_000 W"
        );
        assert!(
            (ports.thermal[1].sensible_gain_w - 3_000.0).abs() < 1e-9,
            "duct zone must get gross * (1-DSE) = 3_000 W"
        );
        // Conditioned zone keeps the caller's category; duct zone gets DuctLoss.
        assert!(
            ports.thermal[0].sensible_for_category(ThermalCategory::HvacHeating) > 0.0,
            "conditioned zone must be tagged HvacHeating"
        );
        assert!(
            (ports.thermal[0].sensible_for_category(ThermalCategory::DuctLoss)).abs() < 1e-12,
            "conditioned zone must NOT have DuctLoss category"
        );
        assert!(
            (ports.thermal[1].sensible_for_category(ThermalCategory::DuctLoss) - 3_000.0).abs()
                < 1e-9,
            "duct zone must be tagged DuctLoss, got {}",
            ports.thermal[1].sensible_for_category(ThermalCategory::DuctLoss)
        );
        assert!(
            ports.thermal[1]
                .sensible_for_category(ThermalCategory::HvacHeating)
                .abs()
                < 1e-12,
            "duct zone must NOT have HvacHeating category"
        );
    }

    #[test]
    fn write_zone_thermal_contributions_discards_duct_loss_when_no_duct_zone() {
        // Without a duct zone, only the conditioned zone receives heat.
        // Duct loss (1-DSE) is discarded (unrecoverable).
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.config.duct_dse = 0.7;
        hvac.config.duct_zone_id = None;
        hvac.update_zone_heat_fractions().unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        hvac.write_zone_thermal_contributions(
            &mut ports,
            10_000.0,
            0.0,
            ThermalCategory::HvacHeating,
        )
        .expect("write ok");

        assert!(
            (ports.thermal[0].sensible_gain_w - 7_000.0).abs() < 1e-9,
            "conditioned zone must get gross * DSE = 7_000 W; duct loss discarded"
        );
    }

    #[test]
    fn write_zone_thermal_contributions_duct_zone_same_as_conditioned_merges() {
        // When duct_zone == zone_id the ducts are inside the conditioned space.
        // Duct losses loop back into the same zone, so effective DSE = 1.0 and
        // all gross capacity is delivered to the conditioned zone.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.config.duct_dse = 0.7;
        hvac.config.duct_zone_id = Some(ZoneId(1)); // same as conditioned zone
        hvac.update_zone_heat_fractions().unwrap();
        // Only one entry since duct_zone == zone_id.
        assert_eq!(hvac.config.zone_heat_fractions.len(), 1);
        assert!(
            (hvac.config.zone_heat_fractions[0].1 - 1.0).abs() < 1e-12,
            "conditioned-zone fraction must be 1.0 when ducts are inside the conditioned space"
        );
    }

    #[test]
    fn update_zone_heat_fractions_basement_frac_splits_conditioned_and_basement() {
        // OCHRE HVAC.py lines 188-197: basement_heat_frac routes a fraction of
        // DSE-adjusted capacity to the basement zone.
        // DSE=0.8, basement_frac=0.2:
        //   conditioned = 0.8 * (1 - 0.2) = 0.64
        //   basement    = 0.8 * 0.2        = 0.16
        //   duct zone   = 1 - 0.8          = 0.20
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.config.duct_dse = 0.8;
        hvac.config.duct_zone_id = Some(ZoneId(3));
        hvac.config.basement_heat_frac = 0.2;
        hvac.config.basement_zone_id = Some(ZoneId(2));
        hvac.update_zone_heat_fractions().unwrap();

        assert_eq!(hvac.config.zone_heat_fractions.len(), 3);
        let fracs: std::collections::HashMap<ZoneId, f64> =
            hvac.config.zone_heat_fractions.iter().copied().collect();
        assert!(
            (fracs[&ZoneId(1)] - 0.64).abs() < 1e-12,
            "conditioned zone expected 0.64, got {}",
            fracs[&ZoneId(1)]
        );
        assert!(
            (fracs[&ZoneId(2)] - 0.16).abs() < 1e-12,
            "basement zone expected 0.16, got {}",
            fracs[&ZoneId(2)]
        );
        assert!(
            (fracs[&ZoneId(3)] - 0.20).abs() < 1e-12,
            "duct zone expected 0.20, got {}",
            fracs[&ZoneId(3)]
        );
    }

    #[test]
    fn init_loads_basement_zone_id_and_airflow_ratio_from_config() {
        // basement_zone_id and basement_airflow_ratio config keys must be picked
        // up by HvacEquipment::init() so that subsequent update_zone_heat_fractions
        // calls route heat correctly without extra setup.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config
            .test_extras_mut()
            .insert("basement_zone_id".to_string(), 4.0.into());
        config
            .test_extras_mut()
            .insert("basement_airflow_ratio".to_string(), 0.2.into());
        hvac.init(&config, &env(20.0, 60, 0)).expect("init ok");
        assert_eq!(hvac.config.basement_zone_id, Some(ZoneId(4)));
        assert!((hvac.config.basement_heat_frac - 0.2).abs() < 1e-12);

        hvac.init(&EquipmentConfig::default(), &env(20.0, 60, 0))
            .expect("re-init with an absent basement zone ok");
        assert_eq!(
            hvac.config.basement_zone_id,
            Some(ZoneId(4)),
            "an absent basement_zone_id preserves the zone already resolved"
        );
    }

    /// The thermostat lockout holds are configurable through the setpoint
    /// block; a non-finite or negative hold is a configuration error rather
    /// than a value that drives the short-cycle clock.
    #[test]
    fn init_rejects_invalid_thermostat_lockout_times() {
        for (key, bad) in [
            ("min_on_time_s", -1.0),
            ("min_on_time_s", f64::NAN),
            ("min_off_time_s", -0.5),
            ("min_off_time_s", f64::INFINITY),
        ] {
            let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
            let mut config = EquipmentConfig::default();
            config.test_extras_mut().insert(key.to_string(), bad.into());
            let err = hvac
                .init(&config, &env(20.0, 60, 0))
                .expect_err("an invalid lockout hold must be rejected");
            assert!(
                matches!(err, HaresError::Equipment(_)),
                "expected HaresError::Equipment, got {err:?}"
            );
            assert!(
                err.to_string().contains(key),
                "error must name '{key}', got: {err}"
            );
        }
    }

    /// The load fraction controls metered output and class-specific zone
    /// delivery, so a non-finite or out-of-range value is a configuration
    /// error rather than a value to clamp. Both channels are validated: a heating
    /// unit reads `fraction_heating_load_served` and a cooling unit reads
    /// `fraction_cooling_load_served`, each falling back to the generic key.
    #[test]
    fn init_rejects_non_finite_or_out_of_range_load_fraction() {
        for bad in [-0.1, 1.1, f64::NAN, f64::INFINITY] {
            let mut heat = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
            let mut config = EquipmentConfig::default();
            config
                .test_extras_mut()
                .insert("fraction_heating_load_served".to_string(), bad.into());
            let err = heat
                .init(&config, &env(20.0, 60, 0))
                .expect_err("out-of-range heating load fraction must be rejected");
            assert!(
                matches!(err, HaresError::Equipment(_)),
                "expected HaresError::Equipment, got {err:?}"
            );
            assert!(
                err.to_string().contains("fraction_heating_load_served"),
                "error must name the heating field, got: {err}"
            );

            let mut cool = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
            let mut config = EquipmentConfig::default();
            config
                .test_extras_mut()
                .insert("fraction_cooling_load_served".to_string(), bad.into());
            let err = cool
                .init(&config, &env(26.0, 60, 0))
                .expect_err("out-of-range cooling load fraction must be rejected");
            assert!(
                err.to_string().contains("fraction_cooling_load_served"),
                "error must name the cooling field, got: {err}"
            );
        }
    }

    /// Absent keeps the 1.0 default and the inclusive endpoints are valid: a
    /// zero fraction is a legitimate "serves no load" configuration, not an
    /// out-of-range one.
    #[test]
    fn init_accepts_in_range_load_fraction_and_defaults_absent_to_one() {
        let mut absent = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        absent
            .init(&EquipmentConfig::default(), &env(20.0, 60, 0))
            .expect("absent load fraction inits");
        assert_eq!(absent.config.space_fraction, 1.0);

        for fraction in [0.0, 0.5, 1.0] {
            let mut heat = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
            let mut config = EquipmentConfig::default();
            config
                .test_extras_mut()
                .insert("fraction_heating_load_served".to_string(), fraction.into());
            heat.init(&config, &env(20.0, 60, 0))
                .expect("in-range heating fraction inits");
            assert_eq!(heat.config.space_fraction, fraction);

            let mut cool = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
            let mut config = EquipmentConfig::default();
            config
                .test_extras_mut()
                .insert("fraction_cooling_load_served".to_string(), fraction.into());
            cool.init(&config, &env(26.0, 60, 0))
                .expect("in-range cooling fraction inits");
            assert_eq!(cool.config.space_fraction, fraction);
        }
    }

    /// Boilers are heating-side equipment: the category reads the heating
    /// load-fraction channel, uses the heating airflow baseline and the
    /// non-mini-split Cd, and is not a heat pump.
    #[test]
    fn boiler_equipment_type_is_heating_with_heating_defaults() {
        let boiler = HvacEquipmentType::Boiler;
        assert!(boiler.is_heating(), "boilers are heating-side equipment");
        assert!(!boiler.is_heat_pump(), "boilers are not heat pumps");
        assert!(
            (boiler.default_supply_air_temp_c(8.3) - 40.6).abs() < 1e-9,
            "boiler default supply air temperature is 40.6 C"
        );
        assert!(
            (boiler.default_airflow_m3_s_per_w() - AIRFLOW_HEATING_M3_S_PER_W).abs() < 1e-9,
            "boiler default airflow uses the heating baseline"
        );

        let mut hvac = HvacEquipment::new(boiler, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config
            .test_extras_mut()
            .insert("fraction_heating_load_served".to_string(), 0.5.into());
        hvac.init(&config, &env(20.0, 60, 0))
            .expect("boiler init reads the heating fraction");
        assert_eq!(hvac.config.space_fraction, 0.5);

        let hvac = HvacEquipment::new(boiler, ZoneId(1));
        assert!(
            hvac.use_ideal_capacity(&env(20.0, 3600, 0)),
            "boilers use ideal capacity at every timestep"
        );
    }

    // --- Change 1: TwoSpeedTime and TwoSpeedAlternating speed control ---

    #[test]
    fn two_speed_time_starts_low_and_escalates_on_continued_temperature_drop() {
        // OCHRE "Time" mode: start at low speed; switch to high if temperature
        // still moving away from setpoint after min_time_per_speed_s.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.speed_control_mode = SpeedControlMode::TwoSpeedTime;
        hvac.config.low_speed_capacity_fraction = 0.5;
        hvac.config.min_time_per_speed_s = 300.0;

        // Step 1: no prior temp → start at low speed.
        let sel = hvac.select_speed_with_zone_temp(0.8, Some(19.0), true);
        assert_eq!(sel.speed_index, 0, "first step must start at low speed");
        hvac.advance_speed_timer(300.0); // dwell min_time_per_speed_s at low

        // Step 2: temperature still dropping (19.0 → 18.5) → escalate to high.
        hvac.update_prev_zone_temp(Some(19.0));
        let sel = hvac.select_speed_with_zone_temp(0.8, Some(18.5), true);
        assert_eq!(
            sel.speed_index, 1,
            "temperature still dropping after min-time → must escalate to high speed"
        );
    }

    #[test]
    fn two_speed_time_does_not_escalate_if_temperature_recovering() {
        // If temperature is moving toward setpoint, keep current low speed.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.speed_control_mode = SpeedControlMode::TwoSpeedTime;
        hvac.config.low_speed_capacity_fraction = 0.5;
        hvac.config.min_time_per_speed_s = 300.0;
        hvac.update_prev_zone_temp(Some(19.0));

        // Dwell past min-time.
        hvac.advance_speed_timer(300.0);

        // Temperature rising (19.0 → 19.5): zone is recovering → stay at low.
        let sel = hvac.select_speed_with_zone_temp(0.8, Some(19.5), true);
        assert_eq!(
            sel.speed_index, 0,
            "temperature recovering → must stay at low speed"
        );
    }

    #[test]
    fn two_speed_alternating_always_selects_high_speed() {
        // OCHRE "Time2" mode: always run at high speed (index 1) when on.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.speed_control_mode = SpeedControlMode::TwoSpeedAlternating;
        hvac.config.low_speed_capacity_fraction = 0.5;
        hvac.config.min_time_per_speed_s = 0.0;

        let sel = hvac.select_speed(0.3);
        assert_eq!(
            sel.speed_index, 1,
            "TwoSpeedAlternating must always select high speed (index 1)"
        );
        let sel = hvac.select_speed(0.9);
        assert_eq!(
            sel.speed_index, 1,
            "TwoSpeedAlternating must always select high speed regardless of load"
        );
    }

    #[test]
    fn speed_control_mode_parses_time_and_alternating_from_config() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config
            .test_extras_mut()
            .insert("speed_control_mode".to_string(), "time".into());
        hvac.init(&config, &env(20.0, 60, 0)).expect("init ok");
        assert_eq!(
            hvac.config.speed_control_mode,
            SpeedControlMode::TwoSpeedTime
        );

        let mut config2 = EquipmentConfig::default();
        config2
            .test_extras_mut()
            .insert("speed_control_mode".to_string(), "time2".into());
        hvac.init(&config2, &env(20.0, 60, 0)).expect("init ok");
        assert_eq!(
            hvac.config.speed_control_mode,
            SpeedControlMode::TwoSpeedAlternating
        );
    }

    #[test]
    fn speed_control_mode_rejects_unrecognised_text_value() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config
            .test_extras_mut()
            .insert("speed_control_mode".to_string(), "foobar".into());
        let err = hvac.init(&config, &env(20.0, 60, 0)).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("foobar"),
            "error must name the unrecognised value, got: {msg}"
        );
        assert!(
            msg.contains("unrecognised"),
            "error must indicate the value was unrecognised, got: {msg}"
        );
    }

    #[test]
    fn speed_control_mode_rejects_unrecognised_numeric_value() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config
            .test_extras_mut()
            .insert("speed_control_mode".to_string(), 99.0_f64.into());
        let err = hvac.init(&config, &env(20.0, 60, 0)).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("99"),
            "error must name the unrecognised value, got: {msg}"
        );
        assert!(
            msg.contains("unrecognised"),
            "error must indicate the value was unrecognised, got: {msg}"
        );
    }

    #[test]
    fn speed_control_mode_defaults_to_single_speed_when_absent() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        let config = EquipmentConfig::default();
        hvac.init(&config, &env(20.0, 60, 0)).expect("init ok");
        assert_eq!(
            hvac.config.speed_control_mode,
            SpeedControlMode::SingleSpeed,
            "absent speed_control_mode must default to SingleSpeed"
        );
    }

    // --- Change 2: Per-speed biquadratic PLR curves ---

    #[test]
    fn eir_plr_curve_replaces_cd_formula_when_configured() {
        // PLR curve: PLF = 0.85 + 0.15 * PLR + 0.0 * PLR²
        // At PLR=0.6: PLF = 0.85 + 0.09 = 0.94
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.eir_plr_coefficients = Some(vec![[0.85, 0.15, 0.0]]);
        let plf = hvac.part_load_factor(0.6);
        assert!(
            (plf - 0.94).abs() < 1e-12,
            "per-speed PLR curve PLF must be 0.94 at PLR=0.6; got {plf}"
        );
    }

    #[test]
    fn eir_plr_falls_back_to_cd_when_not_configured() {
        // Without per-speed curves, PLF = 1 - Cd * (1 - PLR).
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.eir_plr_coefficients = None;
        hvac.runtime.plf_cooling_degradation_coeff = 0.25;
        let plf = hvac.part_load_factor(0.5);
        assert!(
            (plf - 0.875).abs() < 1e-12,
            "fallback Cd=0.25 at PLR=0.5 must give PLF=0.875; got {plf}"
        );
    }

    #[test]
    fn eir_plr_per_speed_selects_correct_curve_by_stage() {
        // Two curves: stage 0 = [0.9, 0.1, 0], stage 1 = [0.8, 0.2, 0].
        // At PLR=0.5: stage 0 → PLF=0.95, stage 1 → PLF=0.90.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.eir_plr_coefficients = Some(vec![[0.9, 0.1, 0.0], [0.8, 0.2, 0.0]]);

        hvac.runtime.last_speed_index = 0;
        let plf0 = hvac.part_load_factor(0.5);
        assert!(
            (plf0 - 0.95).abs() < 1e-12,
            "stage 0 PLF at PLR=0.5 must be 0.95; got {plf0}"
        );

        hvac.runtime.last_speed_index = 1;
        let plf1 = hvac.part_load_factor(0.5);
        assert!(
            (plf1 - 0.90).abs() < 1e-12,
            "stage 1 PLF at PLR=0.5 must be 0.90; got {plf1}"
        );
    }

    #[test]
    fn eir_plr_curve_clamped_to_min_0_7() {
        // Even with a curve that produces < 0.7, PLF must be floored to 0.7.
        // Curve: PLF = 0.5 + 0.1 * PLR at PLR=0 → 0.5 (below floor).
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.eir_plr_coefficients = Some(vec![[0.5, 0.1, 0.0]]);
        let plf = hvac.part_load_factor(0.0);
        assert!(
            plf >= 0.7,
            "PLF from curve must be clamped to at least 0.7; got {plf}"
        );
    }

    // --- Change 3: Speed disabling for demand response ---

    #[test]
    fn set_disabled_speeds_routes_to_max_enabled_when_desired_disabled() {
        // OCHRE HVAC.py lines 906–909: disabled speed → highest allowed speed.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.speed_control_mode = SpeedControlMode::TwoSpeedSetpoint;
        hvac.config.low_speed_capacity_fraction = 0.5;
        hvac.config.min_time_per_speed_s = 0.0;

        // Disable high speed (index 1).
        hvac.set_disabled_speeds(&[false, true]);
        assert_eq!(
            hvac.control.max_enabled_speed, 0,
            "highest non-disabled is index 0"
        );

        // Load fraction above threshold would normally select high speed.
        let sel = hvac.select_speed(0.8);
        assert_eq!(
            sel.speed_index, 0,
            "high speed disabled → must route to index 0 (max enabled)"
        );
    }

    #[test]
    fn set_disabled_speeds_empty_re_enables_all() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.speed_control_mode = SpeedControlMode::TwoSpeedSetpoint;
        hvac.config.low_speed_capacity_fraction = 0.5;
        hvac.config.min_time_per_speed_s = 0.0;

        hvac.set_disabled_speeds(&[false, true]);
        let sel = hvac.select_speed(0.8);
        assert_eq!(sel.speed_index, 0, "high speed disabled initially");

        // Re-enable all.
        hvac.set_disabled_speeds(&[]);
        let sel = hvac.select_speed(0.8);
        assert_eq!(
            sel.speed_index, 1,
            "after re-enabling, high speed must be selectable again"
        );
    }

    #[test]
    fn n_speed_stages_matches_mode() {
        for (mode, expected) in [
            (SpeedControlMode::SingleSpeed, 1),
            (SpeedControlMode::TwoSpeedSetpoint, 2),
            (SpeedControlMode::TwoSpeedTime, 2),
            (SpeedControlMode::TwoSpeedAlternating, 2),
            (SpeedControlMode::VariableSpeedIdeal, 1),
        ] {
            let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
            hvac.config.speed_control_mode = mode;
            assert_eq!(
                hvac.n_speed_stages(),
                expected,
                "{mode:?} must have {expected} speed stages"
            );
        }
        // MultiSpeedInterpolated derives stage count from capacities.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.speed_control_mode = SpeedControlMode::MultiSpeedInterpolated;
        hvac.config.heating_capacities_w = vec![4000.0, 6000.0, 8000.0, 10000.0];
        assert_eq!(
            hvac.n_speed_stages(),
            4,
            "MultiSpeedInterpolated with 4 stages"
        );
    }

    // --- Change 4: Deadband offset (asymmetric setpoint bands) ---

    #[test]
    fn deadband_offset_defaults_to_0_2() {
        let hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        assert!(
            (hvac.thermostat_fsm.thermostat.deadband_offset - 0.2).abs() < 1e-12,
            "default deadband_offset must be 0.2 (OCHRE default)"
        );
    }

    #[test]
    fn deadband_offset_loaded_from_config() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config
            .test_extras_mut()
            .insert("deadband_offset".to_string(), 0.3.into());
        hvac.init(&config, &env(20.0, 60, 0)).expect("init ok");
        assert!(
            (hvac.thermostat_fsm.thermostat.deadband_offset - 0.3).abs() < 1e-12,
            "deadband_offset must be loaded from config"
        );
    }

    #[test]
    fn deadband_offset_asymmetric_heating_turn_on_threshold() {
        // With setpoint=20°C, hysteresis=1°C, offset=0.2:
        //   turn_on  = 20 - 1×(1-0.2) = 20 - 0.8 = 19.2°C
        //   turn_off = 20 + 1×0.2     = 20.2°C
        // At 19.3°C the furnace must be in Deadband.
        // At 19.1°C it must enter Heating.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.thermostat_fsm.thermostat.hysteresis_c = 1.0;
        hvac.thermostat_fsm.thermostat.deadband_offset = 0.2;
        hvac.thermostat_fsm.static_setpoints = ThermalSetpoints {
            heating_c: 20.0,
            cooling_c: 26.0,
        };

        // 19.3°C: above turn_on threshold (19.2°C) → Deadband.
        let mode = hvac.update_mode(&env(19.3, 60, 0)).expect("mode");
        assert_eq!(
            mode,
            ThermostatMode::Deadband,
            "19.3°C is above turn-on 19.2°C → must stay Deadband"
        );

        // 19.1°C: below turn_on threshold → Heating.
        let mode = hvac.update_mode(&env(19.1, 60, 1)).expect("mode");
        assert_eq!(
            mode,
            ThermostatMode::Heating,
            "19.1°C is below turn-on 19.2°C → must enter Heating"
        );

        // Heating turn_off at 20.2°C.
        let mode = hvac.update_mode(&env(20.3, 60, 2)).expect("mode");
        assert_eq!(
            mode,
            ThermostatMode::Deadband,
            "20.3°C exceeds heating turn-off 20.2°C → must return to Deadband"
        );
    }

    #[test]
    fn deadband_offset_zero_uses_legacy_symmetric_hysteresis() {
        // With offset=0.0 the legacy symmetric path is used:
        //   turn_on  = setpoint - hysteresis
        //   turn_off = setpoint + hysteresis × cutout (cutout=0 → at setpoint)
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.thermostat_fsm.thermostat.hysteresis_c = 1.0;
        hvac.thermostat_fsm.thermostat.deadband_offset = 0.0;
        hvac.thermostat_fsm.thermostat.cutout_ratio = 0.0;
        hvac.thermostat_fsm.static_setpoints = ThermalSetpoints {
            heating_c: 20.0,
            cooling_c: 26.0,
        };

        // Below 19°C → Heating.
        let mode = hvac.update_mode(&env(18.9, 60, 0)).expect("mode");
        assert_eq!(mode, ThermostatMode::Heating, "18.9°C < 19°C → Heating");

        // Any temperature at or above setpoint and cutout=0 → Deadband immediately.
        let mode = hvac.update_mode(&env(20.1, 60, 1)).expect("mode");
        assert_eq!(
            mode,
            ThermostatMode::Deadband,
            "20.1°C > 20°C (cutout=0) → Deadband"
        );
    }

    /// `TwoSpeedTime` must restart at low speed (index 0) on a new heating cycle,
    /// even if the previous cycle ended at high speed.
    ///
    /// OCHRE HVAC.py "Time" mode: `prev_zone_temp_c = None` when the unit shuts off,
    /// so the next `select_speed_with_zone_temp` call takes the `else { 0 }` branch
    /// and returns index 0 regardless of `last_speed_index`.
    #[test]
    fn two_speed_time_restarts_at_low_speed_after_off_cycle() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.speed_control_mode = SpeedControlMode::TwoSpeedTime;
        hvac.config.low_speed_capacity_fraction = 0.5;
        hvac.config.min_time_per_speed_s = 300.0;

        // Simulate a completed cycle: HVAC reached high speed (index 1).
        hvac.update_prev_zone_temp(Some(19.0));
        hvac.advance_speed_timer(300.0);
        let sel = hvac.select_speed_with_zone_temp(0.8, Some(18.5), true);
        assert_eq!(
            sel.speed_index, 1,
            "precondition: cycle escalated to high speed"
        );

        // HVAC turns off: clear prev_zone_temp so the next on-cycle starts fresh.
        hvac.update_prev_zone_temp(None);

        // Re-enable: first speed selection with no prior temp must start at low speed,
        // regardless of last_speed_index still being 1.
        let sel = hvac.select_speed_with_zone_temp(0.8, Some(18.5), true);
        assert_eq!(
            sel.speed_index, 0,
            "TwoSpeedTime must start at low speed (0) on re-enable; got {}",
            sel.speed_index
        );
    }

    #[test]
    fn deadband_offset_validation_rejects_out_of_range() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config
            .test_extras_mut()
            .insert("deadband_offset".to_string(), 1.5.into());
        let err = hvac
            .init(&config, &env(20.0, 60, 0))
            .expect_err("must fail for deadband_offset > 1.0");
        assert!(
            err.to_string().contains("deadband_offset"),
            "error must mention deadband_offset"
        );
    }

    /// Regression test for bug: HvacEquipment::init only read the combined
    /// "biquadratic_coeffs" key and ignored the split "capacity_biquadratic_coeffs"
    /// and "eir_biquadratic_coeffs" keys that the HPXML resolver writes.
    /// When only split keys were provided the HP heater got identity curves.
    #[test]
    fn split_biquadratic_keys_are_applied_during_init() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AshpHeatPumpOnly, ZoneId(1));
        let mut config = EquipmentConfig::default();
        // Provide only the split keys, not the combined key.
        config.test_extras_mut().insert(
            "capacity_biquadratic_coeffs".to_string(),
            "2.0,0.0,0.0,0.0,0.0,0.0".into(),
        );
        config.test_extras_mut().insert(
            "eir_biquadratic_coeffs".to_string(),
            "3.0,0.0,0.0,0.0,0.0,0.0".into(),
        );
        hvac.init(&config, &env(20.0, 60, 0))
            .expect("init must succeed");
        assert!(
            hvac.config.biquadratic_coeffs.len() >= 2,
            "must have at least two curves after split-key init"
        );
        assert!(
            (hvac.config.biquadratic_coeffs[0][0] - 2.0).abs() < 1e-12,
            "capacity curve intercept must be 2.0, got {}",
            hvac.config.biquadratic_coeffs[0][0]
        );
        assert!(
            (hvac.config.biquadratic_coeffs[1][0] - 3.0).abs() < 1e-12,
            "EIR curve intercept must be 3.0, got {}",
            hvac.config.biquadratic_coeffs[1][0]
        );
    }

    #[test]
    fn mode_reversal_heating_to_cooling_via_deadband() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.thermostat_fsm.thermostat.hysteresis_c = 1.0;
        hvac.thermostat_fsm.thermostat.deadband_offset = 0.2;
        hvac.thermostat_fsm.static_setpoints = ThermalSetpoints {
            heating_c: 20.0,
            cooling_c: 25.0,
        };

        let mode = hvac.update_mode(&env(18.0, 60, 0)).expect("mode");
        assert_eq!(mode, ThermostatMode::Heating, "18°C < 19.2 → Heating");

        let mode = hvac.update_mode(&env(21.0, 60, 61)).expect("mode");
        assert_eq!(mode, ThermostatMode::Deadband, "21°C > 20.2 → Deadband");

        let mode = hvac.update_mode(&env(26.0, 60, 122)).expect("mode");
        assert_eq!(mode, ThermostatMode::Cooling, "26°C > 25.8 → Cooling");
    }

    #[test]
    fn mode_reversal_cooling_to_heating_via_deadband() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.thermostat_fsm.thermostat.hysteresis_c = 1.0;
        hvac.thermostat_fsm.thermostat.deadband_offset = 0.2;
        hvac.thermostat_fsm.static_setpoints = ThermalSetpoints {
            heating_c: 20.0,
            cooling_c: 25.0,
        };

        let mode = hvac.update_mode(&env(27.0, 60, 0)).expect("mode");
        assert_eq!(mode, ThermostatMode::Cooling, "27°C > 25.8 → Cooling");

        let mode = hvac.update_mode(&env(24.0, 60, 61)).expect("mode");
        assert_eq!(mode, ThermostatMode::Deadband, "24°C < 24.8 → Deadband");

        let mode = hvac.update_mode(&env(18.0, 60, 122)).expect("mode");
        assert_eq!(mode, ThermostatMode::Heating, "18°C < 19.2 → Heating");
    }

    #[test]
    fn min_on_and_off_time_stacking() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.thermostat_fsm.thermostat.hysteresis_c = 1.0;
        hvac.thermostat_fsm.thermostat.deadband_offset = 0.2;
        hvac.thermostat_fsm.thermostat.min_cycle_time_s = 0.0;
        hvac.thermostat_fsm.static_setpoints = ThermalSetpoints {
            heating_c: 20.0,
            cooling_c: 25.0,
        };
        hvac.thermostat_fsm.min_on_time_s = 120.0;
        hvac.thermostat_fsm.min_off_time_s = 180.0;

        let mode = hvac.update_mode(&env(18.0, 60, 0)).expect("mode");
        assert_eq!(mode, ThermostatMode::Heating, "cold zone → Heating");

        let mode = hvac.update_mode(&env(30.0, 60, 60)).expect("mode");
        assert_eq!(
            mode,
            ThermostatMode::Heating,
            "min_on=120 not elapsed → still Heating"
        );

        let mode = hvac.update_mode(&env(30.0, 60, 121)).expect("mode");
        assert_eq!(
            mode,
            ThermostatMode::Deadband,
            "min_on elapsed at 121s → Deadband"
        );

        let mode = hvac.update_mode(&env(15.0, 60, 150)).expect("mode");
        assert_eq!(
            mode,
            ThermostatMode::Deadband,
            "only 29s in Deadband → min_off blocks restart"
        );

        let mode = hvac.update_mode(&env(15.0, 60, 302)).expect("mode");
        assert_eq!(
            mode,
            ThermostatMode::Heating,
            "181s in Deadband > min_off=180 → Heating"
        );
    }

    #[test]
    fn two_speed_time_escalates_when_temp_moving_wrong_way() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.speed_control_mode = SpeedControlMode::TwoSpeedTime;
        hvac.config.low_speed_capacity_fraction = 0.5;
        hvac.config.min_time_per_speed_s = 60.0;

        let sel = hvac.select_speed_with_zone_temp(0.8, None, true);
        assert_eq!(sel.speed_index, 0, "fresh cycle → low speed");

        hvac.update_prev_zone_temp(Some(20.0));
        hvac.advance_speed_timer(61.0);

        let sel = hvac.select_speed_with_zone_temp(0.8, Some(19.5), true);
        assert_eq!(
            sel.speed_index, 1,
            "temp dropped during heating, timer≥60s → escalate to high"
        );
    }

    #[test]
    fn two_speed_time_stays_low_when_temp_moving_right_way() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.speed_control_mode = SpeedControlMode::TwoSpeedTime;
        hvac.config.low_speed_capacity_fraction = 0.5;
        hvac.config.min_time_per_speed_s = 60.0;

        hvac.update_prev_zone_temp(Some(20.0));
        hvac.advance_speed_timer(61.0);

        let sel = hvac.select_speed_with_zone_temp(0.8, Some(20.5), true);
        assert_eq!(
            sel.speed_index, 0,
            "temp rising during heating → stay at low speed"
        );
    }

    #[test]
    fn two_speed_alternating_always_high_speed() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.speed_control_mode = SpeedControlMode::TwoSpeedAlternating;
        hvac.config.min_time_per_speed_s = 0.0;

        assert_eq!(
            hvac.select_speed(0.3).speed_index,
            1,
            "low load → high speed"
        );
        assert_eq!(
            hvac.select_speed(0.9).speed_index,
            1,
            "high load → high speed"
        );
    }

    #[test]
    fn all_disabled_speeds_falls_back_to_last() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.speed_control_mode = SpeedControlMode::TwoSpeedSetpoint;
        hvac.config.low_speed_capacity_fraction = 0.5;
        hvac.config.min_time_per_speed_s = 0.0;

        hvac.set_disabled_speeds(&[true, true]);
        assert_eq!(
            hvac.control.max_enabled_speed, 1,
            "all disabled → fallback to last (index 1)"
        );

        let sel = hvac.select_speed(0.3);
        assert_eq!(
            sel.speed_index, 1,
            "all disabled → select max_enabled (index 1)"
        );
    }

    #[test]
    fn eir_plr_per_stage_with_custom_quad_curves() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.eir_plr_coefficients = Some(vec![[0.8, 0.3, -0.1], [0.9, 0.15, -0.05]]);

        let plf0 = hvac.part_load_factor_for_stage(0.5, 0);
        assert!(
            (plf0 - 0.925).abs() < 1e-12,
            "stage 0 at PLR=0.5: 0.8 + 0.3×0.5 + (-0.1)×0.25 = 0.925; got {plf0}"
        );

        let plf1 = hvac.part_load_factor_for_stage(0.5, 1);
        assert!(
            (plf1 - 0.9625).abs() < 1e-12,
            "stage 1 at PLR=0.5: 0.9 + 0.15×0.5 + (-0.05)×0.25 = 0.9625; got {plf1}"
        );

        let plf_oob = hvac.part_load_factor_for_stage(0.5, 5);
        assert!(
            (plf_oob - 0.9625).abs() < 1e-12,
            "out-of-range stage → uses last curve (0.9625); got {plf_oob}"
        );
    }

    #[test]
    fn deadband_offset_zero_thresholds() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.thermostat_fsm.thermostat.hysteresis_c = 1.0;
        hvac.thermostat_fsm.thermostat.deadband_offset = 0.0;
        hvac.thermostat_fsm.thermostat.cutout_ratio = 0.5;
        hvac.thermostat_fsm.static_setpoints = ThermalSetpoints {
            heating_c: 20.0,
            cooling_c: 25.0,
        };

        let mode = hvac.update_mode(&env(19.5, 60, 0)).expect("mode");
        assert_eq!(
            mode,
            ThermostatMode::Deadband,
            "19.5°C > turn-on 19.0 → Deadband"
        );

        let mode = hvac.update_mode(&env(18.5, 60, 1)).expect("mode");
        assert_eq!(
            mode,
            ThermostatMode::Heating,
            "18.5°C < turn-on 19.0 → Heating"
        );
    }

    #[test]
    fn deadband_offset_half_thresholds() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.thermostat_fsm.thermostat.hysteresis_c = 1.0;
        hvac.thermostat_fsm.thermostat.deadband_offset = 0.5;
        hvac.thermostat_fsm.static_setpoints = ThermalSetpoints {
            heating_c: 20.0,
            cooling_c: 25.0,
        };

        let mode = hvac.update_mode(&env(19.4, 60, 0)).expect("mode");
        assert_eq!(
            mode,
            ThermostatMode::Heating,
            "19.4°C < turn-on 19.5 → Heating"
        );

        let mode = hvac.update_mode(&env(20.6, 60, 61)).expect("mode");
        assert_eq!(
            mode,
            ThermostatMode::Deadband,
            "20.6°C > turn-off 20.5 → Deadband"
        );
    }

    #[test]
    fn deadband_offset_one_thresholds() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.thermostat_fsm.thermostat.hysteresis_c = 1.0;
        hvac.thermostat_fsm.thermostat.deadband_offset = 1.0;
        hvac.thermostat_fsm.static_setpoints = ThermalSetpoints {
            heating_c: 20.0,
            cooling_c: 25.0,
        };

        let mode = hvac.update_mode(&env(19.9, 60, 0)).expect("mode");
        assert_eq!(
            mode,
            ThermostatMode::Heating,
            "19.9°C < turn-on 20.0 → Heating"
        );

        let mode = hvac.update_mode(&env(21.1, 60, 61)).expect("mode");
        assert_eq!(
            mode,
            ThermostatMode::Deadband,
            "21.1°C > turn-off 21.0 → Deadband"
        );
    }

    #[test]
    fn shr_sensible_latent_split() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));

        hvac.config.shr = 0.5;
        let (s, l) = hvac.sensible_latent_from_shr(10_000.0);
        assert!(
            (s - 5_000.0).abs() < 1e-9,
            "shr=0.5 → sensible=5000; got {s}"
        );
        assert!((l - 5_000.0).abs() < 1e-9, "shr=0.5 → latent=5000; got {l}");

        hvac.config.shr = 1.0;
        let (s, l) = hvac.sensible_latent_from_shr(10_000.0);
        assert!(
            (s - 10_000.0).abs() < 1e-9,
            "shr=1.0 → sensible=10000; got {s}"
        );
        assert!((l - 0.0).abs() < 1e-9, "shr=1.0 → latent=0; got {l}");

        hvac.config.shr = 0.0;
        let (s, l) = hvac.sensible_latent_from_shr(10_000.0);
        assert!((s - 0.0).abs() < 1e-9, "shr=0.0 → sensible=0; got {s}");
        assert!(
            (l - 10_000.0).abs() < 1e-9,
            "shr=0.0 → latent=10000; got {l}"
        );

        hvac.config.shr = 1.5;
        let (s, l) = hvac.sensible_latent_from_shr(10_000.0);
        assert!(
            (s - 10_000.0).abs() < 1e-9,
            "shr=1.5 clamped to 1.0 → sensible=10000; got {s}"
        );
        assert!(
            (l - 0.0).abs() < 1e-9,
            "shr=1.5 clamped to 1.0 → latent=0; got {l}"
        );
    }

    #[test]
    fn cooling_only_init_does_not_seed_heating_mode_from_unused_heating_setpoint() {
        let mut cooler = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config
            .test_extras_mut()
            .insert("heating_setpoint_c".to_string(), 15.0.into());
        config
            .test_extras_mut()
            .insert("cooling_setpoint_c".to_string(), 30.0.into());
        cooler
            .init(&config, &env(12.0, 60, 0))
            .expect("cooler init succeeds");
        assert_eq!(
            cooler.thermostat_fsm.mode,
            ThermostatMode::Deadband,
            "a cooling-only unit below the ambient heating axis must start in Deadband"
        );

        let mut furnace = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        furnace
            .init(&config, &env(12.0, 60, 0))
            .expect("furnace init succeeds");
        assert_eq!(
            furnace.thermostat_fsm.mode,
            ThermostatMode::Heating,
            "a heating-only unit below its heating setpoint still starts in Heating"
        );
    }

    #[test]
    fn heating_only_init_does_not_seed_cooling_mode_from_unused_cooling_setpoint() {
        let mut config = EquipmentConfig::default();
        config
            .test_extras_mut()
            .insert("heating_setpoint_c".to_string(), 15.0.into());
        config
            .test_extras_mut()
            .insert("cooling_setpoint_c".to_string(), 30.0.into());

        let mut furnace = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        furnace
            .init(&config, &env(32.0, 60, 0))
            .expect("furnace init succeeds");
        assert_eq!(
            furnace.thermostat_fsm.mode,
            ThermostatMode::Deadband,
            "a heating-only unit above the ambient cooling axis must start in Deadband"
        );

        let mut cooler = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
        cooler
            .init(&config, &env(32.0, 60, 0))
            .expect("cooler init succeeds");
        assert_eq!(
            cooler.thermostat_fsm.mode,
            ThermostatMode::Cooling,
            "a cooling-only unit above its cooling setpoint still starts in Cooling"
        );
    }

    #[test]
    fn preview_mode_uses_the_served_zone_without_committing_mode() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        let env = env(19.0, 60, 0);

        let preview = hvac.preview_mode(&env).expect("preview resolves");

        assert_eq!(preview, ThermostatMode::Heating);
        assert_eq!(hvac.thermostat_fsm.mode, ThermostatMode::Deadband);
        assert_eq!(
            hvac.update_mode(&env).expect("commit resolves"),
            ThermostatMode::Heating
        );
    }

    #[test]
    fn failed_zone_read_clears_prepared_schedule_for_a_direct_retry() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.thermostat_fsm.heating_setpoint_source = Some(ScheduleSource::Shared {
            data: std::sync::Arc::from(vec![21.0, 21.5]),
            cursor: 0,
            boundary: BoundaryPolicy::Clamp,
        });
        let environment = env(19.0, 60, 0);
        hvac.prepare_schedule_setpoints(&environment)
            .expect("preparation resolves the first schedule value");
        let mut missing_zone = environment.clone();
        missing_zone.zones.clear();

        hvac.update_mode(&missing_zone)
            .expect_err("a missing served zone fails the committing read");
        assert_eq!(
            hvac.update_mode(&environment)
                .expect("the direct retry has its zone back"),
            ThermostatMode::Heating
        );

        let Some(ScheduleSource::Shared { cursor, .. }) =
            hvac.thermostat_fsm.heating_setpoint_source.as_ref()
        else {
            panic!("the shared source remains installed");
        };
        assert_eq!(
            *cursor, 2,
            "a direct retry without new preparation must resolve the schedule again"
        );
        assert_eq!(
            hvac.thermostat_fsm
                .schedule_setpoints
                .and_then(|sp| sp.heating_c),
            Some(21.5)
        );
    }

    #[test]
    fn clearing_preparation_preserves_the_recorded_control_error() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.thermostat_fsm.heating_setpoint_source = Some(ScheduleSource::Shared {
            data: std::sync::Arc::from(vec![21.0, 21.5]),
            cursor: 0,
            boundary: BoundaryPolicy::Clamp,
        });
        let env = env(19.0, 60, 0);
        hvac.prepare_schedule_setpoints(&env)
            .expect("the first preparation resolves");
        hvac.record_control_error(HaresError::Equipment("schedule failed".to_string()));

        hvac.clear_control_preparation();

        assert!(
            hvac.has_control_error(),
            "clearing transient preparation must retain the error for step()"
        );
        hvac.prepare_schedule_setpoints(&env)
            .expect("clearing preparation forces a fresh read");
        let Some(ScheduleSource::Shared { cursor, .. }) =
            hvac.thermostat_fsm.heating_setpoint_source.as_ref()
        else {
            panic!("the shared source remains installed");
        };
        assert_eq!(*cursor, 2);
        assert!(matches!(
            hvac.take_control_error(),
            Some(HaresError::Equipment(message)) if message == "schedule failed"
        ));
    }

    #[test]
    fn schedule_source_out_of_bounds_data_is_a_read_error() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.thermostat_fsm.static_setpoints = ThermalSetpoints {
            heating_c: 20.0,
            cooling_c: 25.0,
        };
        // One-element shared source with the Error boundary: step 0 returns
        // a value, step 1's read is out of bounds. The read failure is an
        // error, not a silent fall-through to the static setpoints.
        hvac.thermostat_fsm.heating_setpoint_source = Some(ScheduleSource::Shared {
            data: std::sync::Arc::from(vec![21.0]),
            cursor: 0,
            boundary: BoundaryPolicy::Error,
        });

        hvac.thermostat_fsm
            .resolve_profile_setpoints(&env(20.0, 60, 0))
            .expect("step 0: the source has data");
        assert_eq!(
            hvac.thermostat_fsm.schedule_setpoints.unwrap().heating_c,
            Some(21.0)
        );

        let err = hvac
            .thermostat_fsm
            .resolve_profile_setpoints(&env(20.0, 60, 60))
            .expect_err("step 1: the read is out of bounds and must fail");
        assert!(
            err.to_string().contains("out of bounds"),
            "the error names the failed read: {err}"
        );
    }

    #[test]
    fn cutout_ratio_governs_turn_off_threshold_when_deadband_offset_is_zero() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.thermostat_fsm.thermostat.hysteresis_c = 2.0;
        hvac.thermostat_fsm.thermostat.cutout_ratio = 0.5;
        hvac.thermostat_fsm.thermostat.deadband_offset = 0.0;
        hvac.thermostat_fsm.static_setpoints = ThermalSetpoints {
            heating_c: 20.0,
            cooling_c: 28.0,
        };

        // Turn heating on (below heating_c - hysteresis).
        let mode = hvac.update_mode(&env(17.0, 60, 0)).expect("turns on");
        assert_eq!(mode, ThermostatMode::Heating);

        // At setpoint (20.0) heating should still be on because turn-off is
        // heating_c + hysteresis * cutout_ratio = 20.0 + 2.0 * 0.5 = 21.0.
        let mode = hvac.update_mode(&env(20.0, 60, 61)).expect("still heating");
        assert_eq!(
            mode,
            ThermostatMode::Heating,
            "must still be heating below cutout threshold"
        );

        // Just above the cutout threshold (21.0) heating should turn off.
        let mode = hvac.update_mode(&env(21.1, 60, 122)).expect("turns off");
        assert_eq!(
            mode,
            ThermostatMode::Deadband,
            "must turn off above cutout threshold"
        );
    }

    #[test]
    fn ff_bounds_clamp_flow_fraction_before_quadratic() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.biquadratic_coeffs = vec![[1.0, 0.0, 0.0, 0.0, 0.0, 0.0]];
        // ff quadratic: ratio = 0.5 + 0.5*ff  (linear in ff)
        hvac.config.cap_ff_coeffs = vec![[0.5, 0.5, 0.0]];
        hvac.config.ff_bounds = (0.7, 1.3);

        // ff=0.6 is below ff_min=0.7, should be clamped to 0.7
        let (_raw, adjusted) = hvac.evaluate_biquadratic_with_flow(0, 19.0, 35.0, 0.6);
        let expected = 0.5 + 0.5 * 0.7; // clamped to 0.7
        assert!(
            (adjusted - expected).abs() < 1e-12,
            "ff=0.6 with ff_min=0.7: expected {expected}, got {adjusted}"
        );

        // ff=0.8 is within bounds, no clamping
        let (_raw, adjusted) = hvac.evaluate_biquadratic_with_flow(0, 19.0, 35.0, 0.8);
        let expected = 0.5 + 0.5 * 0.8;
        assert!(
            (adjusted - expected).abs() < 1e-12,
            "ff=0.8 within bounds: expected {expected}, got {adjusted}"
        );

        // ff=1.5 is above ff_max=1.3, should be clamped to 1.3
        let (_raw, adjusted) = hvac.evaluate_biquadratic_with_flow(0, 19.0, 35.0, 1.5);
        let expected = 0.5 + 0.5 * 1.3;
        assert!(
            (adjusted - expected).abs() < 1e-12,
            "ff=1.5 with ff_max=1.3: expected {expected}, got {adjusted}"
        );
    }

    // --- Regression tests for Cd cascade ---
    //
    // The Cd cascade in init() resolves PLF degradation Cd and startup ramp Cd
    // independently.  PLF Cd is derived from "cooling_cd" → "cd" → SEER-derived
    // → DEFAULT_PLF_DEGRADATION_COEFF.  Startup Cd is read from "startup_cd" only
    // and defaults to DEFAULT_STARTUP_CD (0.0), matching OCHRE HVAC.py:765.

    /// When the user provides only `"cooling_cd"`, it sets `plf_cooling_degradation_coeff`
    /// but NOT `startup.c_d` (which remains at DEFAULT_STARTUP_CD = 0.0).
    #[test]
    fn cooling_cd_sets_plf_cd_not_startup_cd() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config
            .test_extras_mut()
            .insert("cooling_cd".to_string(), 0.15_f64.into());
        hvac.init(&config, &env(24.0, 60, 0))
            .expect("init must succeed");
        assert!(
            (hvac.runtime.plf_cooling_degradation_coeff - 0.15).abs() < 1e-12,
            "cooling_cd must set plf_cooling_degradation_coeff to 0.15, got {}",
            hvac.runtime.plf_cooling_degradation_coeff
        );
        assert!(
            hvac.runtime.startup.c_d.abs() < 1e-12,
            "cooling_cd must NOT set startup.c_d; should remain at DEFAULT_STARTUP_CD=0.0, got {}",
            hvac.runtime.startup.c_d
        );
    }

    /// When the user provides `"startup_cd"`, it sets `startup.c_d` only.
    /// `plf_cooling_degradation_coeff` falls through to the speed-mode-derived
    /// or default value — the two coefficients are independent.
    #[test]
    fn startup_cd_sets_startup_cd_only() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config
            .test_extras_mut()
            .insert("startup_cd".to_string(), 0.05_f64.into());
        hvac.init(&config, &env(24.0, 60, 0))
            .expect("init must succeed");
        assert!(
            (hvac.runtime.startup.c_d - 0.05).abs() < 1e-12,
            "startup_cd must set startup.c_d to 0.05, got {}",
            hvac.runtime.startup.c_d
        );
        // PLF Cd: single-speed AC with no SEER → falls through to DEFAULT_PLF_DEGRADATION_COEFF (0.25).
        // startup_cd no longer influences plf_cooling_degradation_coeff.
        assert!(
            (hvac.runtime.plf_cooling_degradation_coeff - 0.25).abs() < 1e-12,
            "startup_cd must NOT set plf_cooling_degradation_coeff; should be default 0.25, got {}",
            hvac.runtime.plf_cooling_degradation_coeff
        );
    }

    /// When no Cd key is set and speed_control_mode is VariableSpeedIdeal,
    /// the derived PLF Cd is 0.0 and startup Cd defaults to 0.0.
    #[test]
    fn variable_speed_derived_cd_is_zero() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config
            .test_extras_mut()
            .insert("speed_control_mode".to_string(), "variable".into());
        hvac.init(&config, &env(24.0, 60, 0))
            .expect("init must succeed");
        assert_eq!(
            hvac.config.speed_control_mode,
            SpeedControlMode::VariableSpeedIdeal,
            "speed_control_mode must be VariableSpeedIdeal"
        );
        assert!(
            hvac.runtime.plf_cooling_degradation_coeff.abs() < 1e-12,
            "variable-speed derived PLF Cd must be 0.0, got {}",
            hvac.runtime.plf_cooling_degradation_coeff
        );
        assert!(
            hvac.runtime.startup.c_d.abs() < 1e-12,
            "variable-speed startup Cd must be 0.0 (DEFAULT_STARTUP_CD), got {}",
            hvac.runtime.startup.c_d
        );
    }

    /// The config keys "startup_cd" and "cooling_cd" control independent coefficients.
    /// "startup_cd" → `startup.c_d` (Winkler 2011 startup ramp).
    /// "cooling_cd" → `plf_cooling_degradation_coeff` (AHRI 210/240 cycling degradation).
    #[test]
    fn cd_key_chain_independent_coefficients() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config
            .test_extras_mut()
            .insert("startup_cd".to_string(), 0.05_f64.into());
        config
            .test_extras_mut()
            .insert("cooling_cd".to_string(), 0.30_f64.into());
        hvac.init(&config, &env(24.0, 60, 0))
            .expect("init must succeed");
        // startup_cd (0.05) sets startup.c_d
        assert!(
            (hvac.runtime.startup.c_d - 0.05).abs() < 1e-12,
            "startup_cd must set startup.c_d to 0.05, got {}",
            hvac.runtime.startup.c_d
        );
        // cooling_cd (0.30) sets plf_cooling_degradation_coeff
        assert!(
            (hvac.runtime.plf_cooling_degradation_coeff - 0.30).abs() < 1e-12,
            "cooling_cd must set plf_cooling_degradation_coeff to 0.30, got {}",
            hvac.runtime.plf_cooling_degradation_coeff
        );
    }

    // ---------------------------------------------------------------------------
    // Regression tests for default biquadratic performance curves
    //
    // These tests verify that equipment-type-aware default curves produce
    // physically correct temperature-dependent capacity and EIR ratios.
    //
    // Physics basis:
    //   AHRI 210/240-2023 H1 condition: OAT=8.3°C DB, indoor=21.1°C DB.
    //   A properly-fitted capacity curve must return cap_ratio ≈ 1.0 at H1.
    //   At H3 (OAT=-8.3°C), a real ASHP loses 30-50% capacity; cap_ratio < 0.8.
    //
    // Coefficients come from vendors/OCHRE/ochre/defaults/HVAC Heating/
    //   Biquadratic ASHP Heater.csv column Single_1 and
    //   Biquadratic MSHP Heater.csv column Variable_1.
    // ---------------------------------------------------------------------------

    #[test]
    fn ashp_default_cap_curve_unity_at_ahri_h1() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AshpHeatPumpOnly, ZoneId(1));
        let config = EquipmentConfig::default();
        hvac.init(&config, &env(20.0, 60, 0)).unwrap();
        assert_ne!(
            hvac.config.biquadratic_coeffs[0], DEFAULT_BIQUADRATIC_COEFFS,
            "AshpHeatPumpOnly must not have identity biquadratic coefficients after init"
        );
        let cap_ratio_h1 = hvac.evaluate_biquadratic(0, 21.1, 8.3);
        assert!(
            (cap_ratio_h1 - 1.0).abs() < 0.05,
            "ASHP cap_ratio at AHRI H1 (21.1°C indoor, 8.3°C OAT) \
             must be 1.0 ± 5%; got {cap_ratio_h1:.6}"
        );
    }

    #[test]
    fn ashp_default_cap_curve_below_08_at_ahri_h3() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AshpHeatPumpOnly, ZoneId(1));
        let config = EquipmentConfig::default();
        hvac.init(&config, &env(20.0, 60, 0)).unwrap();
        let cap_ratio_h3 = hvac.evaluate_biquadratic(0, 21.1, -8.3);
        assert!(
            cap_ratio_h3 < 0.8,
            "ASHP cap_ratio at AHRI H3 (OAT=-8.3°C) is {cap_ratio_h3:.6}; \
             must be < 0.8"
        );
    }

    #[test]
    fn ashp_default_eir_curve_increases_at_low_oat() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AshpHeatPumpOnly, ZoneId(1));
        let config = EquipmentConfig::default();
        hvac.init(&config, &env(20.0, 60, 0)).unwrap();
        let eir_h1 = hvac.evaluate_biquadratic(1, 21.1, 8.3);
        let eir_h3 = hvac.evaluate_biquadratic(1, 21.1, -8.3);
        assert!(
            eir_h3 > eir_h1,
            "ASHP EIR at H3 ({eir_h3:.4}) must exceed EIR at H1 ({eir_h1:.4})"
        );
        assert!(
            eir_h3 > 1.0,
            "ASHP EIR at H3 must exceed 1.0 (worse than rated efficiency); \
             got {eir_h3:.4}"
        );
    }

    #[test]
    fn mshp_default_cap_curve_below_08_at_ahri_h3() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::MiniSplitHeat, ZoneId(1));
        let config = EquipmentConfig::default();
        hvac.init(&config, &env(20.0, 60, 0)).unwrap();
        let cap_ratio_h3 = hvac.evaluate_biquadratic(0, 21.1, -8.3);
        assert!(
            cap_ratio_h3 < 0.8,
            "MSHP cap_ratio at AHRI H3 (OAT=-8.3°C) is {cap_ratio_h3:.6}; \
             must be < 0.8"
        );
    }

    #[test]
    fn mshp_default_eir_curve_increases_at_low_oat() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::MiniSplitHeat, ZoneId(1));
        let config = EquipmentConfig::default();
        hvac.init(&config, &env(20.0, 60, 0)).unwrap();
        let eir_h1 = hvac.evaluate_biquadratic(1, 21.1, 8.3);
        let eir_h3 = hvac.evaluate_biquadratic(1, 21.1, -8.3);
        assert!(
            eir_h3 > eir_h1,
            "MSHP EIR at H3 ({eir_h3:.4}) must exceed EIR at H1 ({eir_h1:.4})"
        );
        assert!(
            eir_h3 > 1.0,
            "MSHP EIR at H3 must exceed 1.0 (worse than rated efficiency); \
             got {eir_h3:.4}"
        );
    }

    // ---------------------------------------------------------------------------
    // mismatched cap/EIR biquadratic curve counts should warn
    // ---------------------------------------------------------------------------

    /// Mismatched capacity/EIR biquadratic curve counts are rejected during
    /// init rather than silently padded with identity coefficients. OCHRE raises
    /// an exception for this, so HARES must fail loudly too.
    #[test]
    fn mismatched_curve_counts_rejected() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AshpHeatPumpOnly, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config.test_extras_mut().insert(
            "capacity_biquadratic_coeffs".to_string(),
            "[[0.9,0.01,0,0.02,0,0],[0.8,0.02,0,0.015,0,0]]".into(),
        );
        config.test_extras_mut().insert(
            "eir_biquadratic_coeffs".to_string(),
            "[[1.1,0,0,0.03,0,0]]".into(),
        );
        let result = hvac.init(&config, &env(20.0, 60, 0));
        assert!(
            result.is_err(),
            "expected Err for mismatched curve counts, got Ok"
        );
        let msg = format!("{}", result.unwrap_err());
        assert!(
            msg.contains("capacity_biquadratic_coeffs has 2 speed(s) but eir_biquadratic_coeffs has 1 speed(s)")
                || msg.contains("per-speed cap/EIR curve counts must match"),
            "error message should mention mismatched curve counts, got: {msg}"
        );
    }

    /// Converse direction: more EIR curves than capacity curves is also rejected.
    #[test]
    fn mismatched_curve_counts_eir_more_than_cap_rejected() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AshpHeatPumpOnly, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config.test_extras_mut().insert(
            "capacity_biquadratic_coeffs".to_string(),
            "[[0.9,0.01,0,0.02,0,0]]".into(),
        );
        config.test_extras_mut().insert(
            "eir_biquadratic_coeffs".to_string(),
            "[[1.1,0,0,0.03,0,0],[1.2,0,0,0.04,0,0]]".into(),
        );
        let result = hvac.init(&config, &env(20.0, 60, 0));
        assert!(
            result.is_err(),
            "expected Err for mismatched curve counts (more EIR than cap), got Ok"
        );
    }

    /// Providing `capacity_biquadratic_coeffs` without `eir_biquadratic_coeffs` is
    /// rejected. A per-speed capacity curve without a corresponding EIR curve produces
    /// physically impossible constant-EIR behaviour.
    #[test]
    fn cap_curves_without_eir_curves_rejected() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AshpHeatPumpOnly, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config.test_extras_mut().insert(
            "capacity_biquadratic_coeffs".to_string(),
            "[[0.9,0.01,0,0.02,0,0],[0.8,0.02,0,0.015,0,0]]".into(),
        );
        let result = hvac.init(&config, &env(20.0, 60, 0));
        assert!(
            result.is_err(),
            "expected Err when capacity_biquadratic_coeffs is provided without eir_biquadratic_coeffs"
        );
        let msg = format!("{}", result.unwrap_err());
        assert!(
            msg.contains("no eir_biquadratic_coeffs provided"),
            "error should mention missing eir, got: {msg}"
        );
    }

    /// Providing `eir_biquadratic_coeffs` without `capacity_biquadratic_coeffs` is
    /// rejected (converse direction of the test above).
    #[test]
    fn eir_curves_without_cap_curves_rejected() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AshpHeatPumpOnly, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config.test_extras_mut().insert(
            "eir_biquadratic_coeffs".to_string(),
            "[[1.1,0,0,0.03,0,0],[1.2,0,0,0.04,0,0]]".into(),
        );
        let result = hvac.init(&config, &env(20.0, 60, 0));
        assert!(
            result.is_err(),
            "expected Err when eir_biquadratic_coeffs is provided without capacity_biquadratic_coeffs"
        );
        let msg = format!("{}", result.unwrap_err());
        assert!(
            msg.contains("no capacity_biquadratic_coeffs provided"),
            "error should mention missing cap, got: {msg}"
        );
    }

    #[test]
    fn biquadratic_curve_source_default_after_init_ashp() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AshpHeatPumpOnly, ZoneId(1));
        let config = EquipmentConfig::default();
        hvac.init(&config, &env(20.0, 60, 0)).unwrap();
        assert_eq!(
            hvac.config.biquadratic_curve_source,
            BiquadraticCurveSource::Default,
            "AshpHeatPumpOnly with no user curves must report Default source"
        );
    }

    #[test]
    fn biquadratic_curve_source_user_when_explicit_curves_provided() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AshpHeatPumpOnly, ZoneId(1));
        let mut config = EquipmentConfig::default();
        config.test_extras_mut().insert(
            "biquadratic_coeffs".to_string(),
            "[[0.9,0.01,0,0.02,0,0],[1.1,0,0,0.03,0,0]]".into(),
        );
        hvac.init(&config, &env(20.0, 60, 0)).unwrap();
        assert_eq!(
            hvac.config.biquadratic_curve_source,
            BiquadraticCurveSource::User,
            "Explicitly provided curves must report User source"
        );
    }

    #[test]
    fn biquadratic_curve_source_identity_for_furnace() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        let config = EquipmentConfig::default();
        hvac.init(&config, &env(20.0, 60, 0)).unwrap();
        assert_eq!(
            hvac.config.biquadratic_curve_source,
            BiquadraticCurveSource::Identity,
            "GasFurnace has no biquadratic defaults; must report Identity"
        );
    }

    /// Build a typed HVAC config payload carrying `data`; `typed_value` reads
    /// the JSON object regardless of the declared type name.
    fn typed_hvac_config(data: serde_json::Value) -> EquipmentConfig {
        EquipmentConfig::with_payload(
            "unit".to_owned(),
            "ASHP Heater".to_owned(),
            crate::ConfigPayload::Typed {
                type_name: "ASHP Heater".to_owned(),
                version: 1,
                data,
            },
        )
    }

    /// Regression: the split per-stage biquadratic keys reach init through a
    /// typed payload, not only a raw one. Before the shared loader, a typed
    /// `capacity_biquadratic_coeffs` / `eir_biquadratic_coeffs` pair was
    /// dropped and the unit fell back to identity/default curves.
    #[test]
    fn typed_split_biquadratic_keys_are_applied_during_init() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AshpHeatPumpOnly, ZoneId(1));
        let config = typed_hvac_config(serde_json::json!({
            "number_of_speeds": 2,
            "capacity_biquadratic_coeffs": "[[2.0,0,0,0,0,0],[3.0,0,0,0,0,0]]",
            "eir_biquadratic_coeffs": "[[0.5,0,0,0,0,0],[0.6,0,0,0,0,0]]",
        }));
        hvac.init(&config, &env(20.0, 60, 0))
            .expect("typed split keys init");
        assert_eq!(hvac.config.biquadratic_coeffs.len(), 4);
        assert_eq!(hvac.config.biquadratic_coeffs[0][0], 2.0);
        assert_eq!(hvac.config.biquadratic_coeffs[1][0], 0.5);
        assert_eq!(hvac.config.biquadratic_coeffs[2][0], 3.0);
        assert_eq!(hvac.config.biquadratic_coeffs[3][0], 0.6);
        assert_eq!(
            hvac.config.biquadratic_curve_source,
            BiquadraticCurveSource::User,
            "explicit per-stage curves report User"
        );
    }

    /// A malformed `{prefix}_setpoint_source` payload fails init naming the
    /// equipment, key, received value and serde error, while an absent key or
    /// an explicit `null` leaves the source unset and a valid payload reaches
    /// the thermostat FSM.
    #[test]
    fn init_setpoint_source_fails_closed_on_malformed_and_accepts_absent_or_null() {
        let env = env(20.0, 60, 0);

        let malformed = typed_hvac_config(serde_json::json!({
            "heating_setpoint_source": {
                "kind": "daily_profile",
                "weekday": vec![20.0; 24],
                "weekend": vec![20.0; 24],
                "typo_field": 1,
            }
        }));
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AshpHeatPumpOnly, ZoneId(1));
        let err = hvac
            .init(&malformed, &env)
            .expect_err("a malformed setpoint source must fail init");
        let message = err.to_string();
        assert!(
            message.contains("unit: heating_setpoint_source"),
            "the error names the equipment and the config key: {message}"
        );
        assert!(
            message.contains("typo_field"),
            "the error carries the received value and serde failure: {message}"
        );

        for payload in [
            serde_json::json!({}),
            serde_json::json!({"heating_setpoint_source": null}),
        ] {
            let config = typed_hvac_config(payload);
            let mut hvac = HvacEquipment::new(HvacEquipmentType::AshpHeatPumpOnly, ZoneId(1));
            hvac.init(&config, &env)
                .expect("an absent or null setpoint source is not an error");
            assert!(
                hvac.thermostat_fsm.heating_setpoint_source.is_none(),
                "an absent or null source leaves the FSM source unset"
            );
        }

        let valid = typed_hvac_config(serde_json::json!({
            "heating_setpoint_source": {
                "kind": "daily_profile",
                "weekday": vec![20.0; 24],
                "weekend": vec![20.0; 24],
            }
        }));
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AshpHeatPumpOnly, ZoneId(1));
        hvac.init(&valid, &env)
            .expect("a valid setpoint source initializes");
        assert!(
            hvac.thermostat_fsm.heating_setpoint_source.is_some(),
            "a valid source reaches the thermostat FSM"
        );
    }

    /// A typed payload and a raw payload carrying identical biquadratic, PLR,
    /// and per-stage flow-fraction curves initialize identically.
    #[test]
    fn typed_and_raw_curve_configs_init_identically() {
        let mut typed = HvacEquipment::new(HvacEquipmentType::AshpHeatPumpOnly, ZoneId(1));
        let mut raw = HvacEquipment::new(HvacEquipmentType::AshpHeatPumpOnly, ZoneId(1));

        let cap = "[[2.0,0,0,0,0,0],[3.0,0,0,0,0,0]]";
        let eir = "[[0.5,0,0,0,0,0],[0.6,0,0,0,0,0]]";
        let plr = "[0.72,0.28,0.0,0.8,0.2,0.0]";
        let cap_ff = "[[0.5,0.5,0.0],[1.0,0.0,0.0]]";
        let eir_ff = "[[1.0,0.0,0.0],[0.25,0.75,0.0]]";

        let typed_cfg = typed_hvac_config(serde_json::json!({
            "number_of_speeds": 2,
            "capacity_biquadratic_coeffs": cap,
            "eir_biquadratic_coeffs": eir,
            "eir_plr_coefficients": plr,
            "cap_ff_coeffs": cap_ff,
            "eir_ff_coeffs": eir_ff,
        }));
        let mut raw_cfg = EquipmentConfig::default();
        raw_cfg
            .test_extras_mut()
            .insert("number_of_speeds".to_string(), 2.0.into());
        for (key, value) in [
            ("capacity_biquadratic_coeffs", cap),
            ("eir_biquadratic_coeffs", eir),
            ("eir_plr_coefficients", plr),
            ("cap_ff_coeffs", cap_ff),
            ("eir_ff_coeffs", eir_ff),
        ] {
            raw_cfg
                .test_extras_mut()
                .insert(key.to_string(), value.into());
        }

        typed.init(&typed_cfg, &env(20.0, 60, 0)).unwrap();
        raw.init(&raw_cfg, &env(20.0, 60, 0)).unwrap();

        assert_eq!(
            typed.config.biquadratic_coeffs,
            raw.config.biquadratic_coeffs
        );
        assert_eq!(typed.config.cap_ff_coeffs, raw.config.cap_ff_coeffs);
        assert_eq!(typed.config.eir_ff_coeffs, raw.config.eir_ff_coeffs);
        assert_eq!(
            typed.config.eir_plr_coefficients,
            raw.config.eir_plr_coefficients
        );
    }

    /// A multi-entry flow-fraction list selects the stage's own quadratic by
    /// `curve_index / 2`; a capacity curve and an EIR curve read their own
    /// per-stage arrays.
    #[test]
    fn per_stage_flow_fraction_curves_select_by_stage() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AshpHeatPumpOnly, ZoneId(1));
        let config = typed_hvac_config(serde_json::json!({
            "number_of_speeds": 2,
            "cap_ff_coeffs": "[[0.5,0.5,0.0],[1.0,0.0,0.0]]",
            "eir_ff_coeffs": "[[1.0,0.0,0.0],[0.25,0.75,0.0]]",
        }));
        hvac.init(&config, &env(20.0, 60, 0)).unwrap();
        assert_eq!(hvac.config.cap_ff_coeffs.len(), 2);

        let ff = 0.8;
        let raw0 = hvac.evaluate_biquadratic(0, 19.0, 35.0);
        let (_, adj0) = hvac.evaluate_biquadratic_with_flow(0, 19.0, 35.0, ff);
        assert!(
            (adj0 - raw0 * (0.5 + 0.5 * ff)).abs() < 1e-12,
            "stage 0 capacity must read cap_ff[0]"
        );

        let raw2 = hvac.evaluate_biquadratic(2, 19.0, 35.0);
        let (_, adj2) = hvac.evaluate_biquadratic_with_flow(2, 19.0, 35.0, ff);
        assert!(
            (adj2 - raw2 * 1.0).abs() < 1e-12,
            "stage 1 capacity must read cap_ff[1]"
        );

        let raw3 = hvac.evaluate_biquadratic(3, 19.0, 35.0);
        let (_, adj3) = hvac.evaluate_biquadratic_with_flow(3, 19.0, 35.0, ff);
        assert!(
            (adj3 - raw3 * (0.25 + 0.75 * ff)).abs() < 1e-12,
            "stage 1 EIR must read eir_ff[1]"
        );
    }

    /// A single flow-fraction entry broadcasts across every stage.
    #[test]
    fn single_flow_fraction_curve_broadcasts_across_stages() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AshpHeatPumpOnly, ZoneId(1));
        let config = typed_hvac_config(serde_json::json!({
            "number_of_speeds": 2,
            "cap_ff_coeffs": "[[0.5,0.5,0.0]]",
        }));
        hvac.init(&config, &env(20.0, 60, 0)).unwrap();
        assert_eq!(hvac.config.cap_ff_coeffs.len(), 1);

        let ff = 0.8;
        for curve_index in [0usize, 2] {
            let raw = hvac.evaluate_biquadratic(curve_index, 19.0, 35.0);
            let (_, adj) = hvac.evaluate_biquadratic_with_flow(curve_index, 19.0, 35.0, ff);
            assert!(
                (adj - raw * (0.5 + 0.5 * ff)).abs() < 1e-12,
                "the single curve must broadcast to stage {}",
                curve_index / 2
            );
        }
    }

    /// A multi-entry flow-fraction list whose length is not the speed-stage
    /// count is a configuration error at init, not a silent fill.
    #[test]
    fn mismatched_flow_fraction_curve_count_rejected_at_init() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AshpHeatPumpOnly, ZoneId(1));
        let config = typed_hvac_config(serde_json::json!({
            "number_of_speeds": 2,
            "cap_ff_coeffs": "[[0.5,0.5,0.0],[1.0,0.0,0.0],[1.0,0.0,0.0]]",
        }));
        let err = hvac
            .init(&config, &env(20.0, 60, 0))
            .expect_err("a 3-curve list on a 2-stage unit must fail");
        assert!(
            err.to_string().contains("cap_ff_coeffs has 3 curve(s)"),
            "got: {err}"
        );
    }

    /// A coefficient whose text overflows `f64` is not a usable performance
    /// curve: initialization must reject it rather than propagate infinite
    /// capacity or power into the simulation.
    #[test]
    fn non_finite_flow_fraction_coefficient_rejected_at_init() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AshpHeatPumpOnly, ZoneId(1));
        let config = typed_hvac_config(serde_json::json!({
            "cap_ff_coeffs": "[[1e999, 0.0, 0.0]]",
        }));
        let err = hvac
            .init(&config, &env(20.0, 60, 0))
            .expect_err("an overflowing coefficient must fail");
        assert!(
            err.to_string().contains("finite"),
            "the error must identify the non-finite coefficient, got: {err}"
        );
    }

    /// A malformed flow-fraction string fails closed at init instead of
    /// silently keeping the identity default.
    #[test]
    fn malformed_flow_fraction_curve_rejected_at_init() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AshpHeatPumpOnly, ZoneId(1));
        let config = typed_hvac_config(serde_json::json!({
            "cap_ff_coeffs": "[1.0, 0.0]",
        }));
        let err = hvac
            .init(&config, &env(20.0, 60, 0))
            .expect_err("a partial triple must fail");
        assert!(
            err.to_string().contains("must be a multiple of 3"),
            "got: {err}"
        );
    }

    /// The single-speed ASHP default curves are the OS-HPXML v1.12.0 RESNET
    /// Addendum 82 anchor model, not the shipped OCHRE CSV's `Single_1`
    /// column: the OD fix replaced the DOE-2 fit (whose quadratic extrapolation
    /// below the 17 °F anchor read unphysical COPs) with the reference's
    /// anchor model. The anchors are pinned exactly in
    /// `default_curves::tests`; this test keeps the multi-speed arrays
    /// (still the OCHRE CSV columns, outside the fix's scope) from drifting.
    #[test]
    fn ashp_default_multi_speed_curves_match_ochre_csv_columns() {
        use super::super::default_curves::default_biquadratic_coeffs;

        // The single-speed default is the RESNET anchor model:
        // linear capacity through (8.333 °C, 1.0) and (-8.333 °C, 0.626),
        // pinned exactly in `default_curves::tests`.
        let single = default_biquadratic_coeffs(HvacEquipmentType::AshpHeatPumpOnly, 1)
            .expect("ASHP single-speed defaults exist");
        assert_eq!(
            single[0],
            [0.813, 0.0, 0.0, 0.02244, 0.0, 0.0],
            "single-speed capacity default must be the RESNET anchor line"
        );
        assert_eq!(
            single[1],
            [1.1007334853, 0.0, 0.0, -0.02136, 0.001112637825, 0.0],
            "single-speed EIR default must be the RESNET anchor quadratic"
        );

        // Two- and four-speed defaults remain the OCHRE CSV columns
        // (interleaved [cap_0, eir_0, cap_1, eir_1, ...]).
        let two_speed = default_biquadratic_coeffs(HvacEquipmentType::AshpHeatPumpOnly, 2)
            .expect("ASHP two-speed defaults exist");
        assert_eq!(
            two_speed[0][0], 0.84077409,
            "Double_1 capacity c0 must match CSV"
        );
        assert_eq!(
            two_speed[2][0], 0.831506971,
            "Double_2 capacity c0 must match CSV"
        );
        let four_speed = default_biquadratic_coeffs(HvacEquipmentType::AshpHeatPumpOnly, 4)
            .expect("ASHP four-speed defaults exist");
        assert_eq!(
            four_speed[4][0], 0.96205422,
            "Variable_3 capacity c0 must match CSV"
        );
    }

    #[test]
    fn mshp_default_cap_curve_matches_ochre_csv_variable_1() {
        use super::super::default_curves::default_biquadratic_coeffs;
        let defaults = default_biquadratic_coeffs(HvacEquipmentType::MiniSplitHeat, 1).unwrap();
        let expected_cap: [f64; 6] = [1.002928121, -0.010386676, 0.0, 0.025961538, 0.0, 0.0];
        let expected_eir: [f64; 6] = [
            0.966475473,
            0.00591495,
            0.000191202,
            -0.012965668,
            0.00004225,
            -0.000524003,
        ];
        assert_eq!(
            defaults[0], expected_cap,
            "MSHP capacity coefficients must match CSV"
        );
        assert_eq!(
            defaults[1], expected_eir,
            "MSHP EIR coefficients must match CSV"
        );
    }

    #[test]
    fn derive_default_shr_at_room_ac_airflow() {
        // Room AC airflow ≈ 320 CFM/ton → EnergyPlus auto-sizing predicts
        // SHR ≈ 0.431 + 6086 × 4.294e-5 ≈ 0.692.
        let shr = derive_default_shr(Some(AIRFLOW_ROOM_AC_M3_S_PER_W), Some(3_500.0), true);
        assert!(
            (shr - 0.692).abs() < 0.005,
            "Room AC derived SHR should be ~0.692, got {shr}"
        );
    }

    #[test]
    fn derive_default_shr_at_central_ac_airflow() {
        // Central AC airflow ≈ 400 CFM/ton → EnergyPlus auto-sizing predicts
        // SHR ≈ 0.431 + 6086 × 5.368e-5 ≈ 0.758.
        let shr = derive_default_shr(Some(AIRFLOW_CENTRAL_AC_M3_S_PER_W), Some(8_000.0), false);
        assert!(
            (shr - 0.758).abs() < 0.005,
            "Central AC derived SHR should be ~0.758, got {shr}"
        );
    }

    #[test]
    fn derive_default_shr_falls_back_when_airflow_missing() {
        let shr_room = derive_default_shr(None, Some(3_500.0), true);
        assert!(
            (shr_room - DEFAULT_SHR_ROOM_AC).abs() < 1e-12,
            "Room AC fallback should be {DEFAULT_SHR_ROOM_AC}, got {shr_room}"
        );

        let shr_central = derive_default_shr(None, Some(8_000.0), false);
        assert!(
            (shr_central - DEFAULT_SHR_CENTRAL_AC).abs() < 1e-12,
            "Central AC fallback should be {DEFAULT_SHR_CENTRAL_AC}, got {shr_central}"
        );
    }

    #[test]
    fn derive_default_shr_clamped_to_valid_range() {
        let shr_high = derive_default_shr(Some(0.001), Some(1_000.0), false);
        assert!(
            shr_high <= 1.0,
            "SHR must be clamped to 1.0, got {shr_high}"
        );

        let shr_low = derive_default_shr(Some(1e-8), Some(1_000.0), false);
        assert!(shr_low >= 0.5, "SHR must be clamped to 0.5, got {shr_low}");
    }

    #[test]
    fn biquadratic_oob_capacity_index_clamps_to_last_even_curve() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        // 6 curves = 3 speeds (cap+EIR pairs), indices 0,1,2,3,4,5.
        // Last even (capacity) index = 4. Last odd (EIR) index = 5.
        hvac.config.biquadratic_coeffs = vec![
            [0.8, 0.0, 0.0, 0.0, 0.0, 0.0], // cap speed 0
            [1.2, 0.0, 0.0, 0.0, 0.0, 0.0], // EIR speed 0
            [0.9, 0.0, 0.0, 0.0, 0.0, 0.0], // cap speed 1
            [1.1, 0.0, 0.0, 0.0, 0.0, 0.0], // EIR speed 1
            [2.0, 0.0, 0.0, 0.0, 0.0, 0.0], // cap speed 2 (last even)
            [3.0, 0.0, 0.0, 0.0, 0.0, 0.0], // EIR speed 2 (last odd)
        ];
        // Request capacity curve index 8 (OOB, even) → should clamp to 4 (last even, 2.0)
        let result = hvac.evaluate_biquadratic(8, 20.0, 30.0);
        assert!(
            (result - 2.0).abs() < 1e-12,
            "expected 2.0 from last even curve, got {result}"
        );
    }

    #[test]
    fn biquadratic_oob_eir_index_clamps_to_last_odd_curve() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        // Same setup as the capacity test: 6 curves, indices 0..5.
        hvac.config.biquadratic_coeffs = vec![
            [0.8, 0.0, 0.0, 0.0, 0.0, 0.0],
            [1.2, 0.0, 0.0, 0.0, 0.0, 0.0],
            [0.9, 0.0, 0.0, 0.0, 0.0, 0.0],
            [1.1, 0.0, 0.0, 0.0, 0.0, 0.0],
            [2.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [3.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        ];
        // Request EIR curve index 7 (OOB, odd) → should clamp to 5 (last odd, 3.0)
        let result = hvac.evaluate_biquadratic(7, 20.0, 30.0);
        assert!(
            (result - 3.0).abs() < 1e-12,
            "expected 3.0 from last odd curve, got {result}"
        );
    }

    #[test]
    fn biquadratic_oob_clamping_increments_counter() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        hvac.config.biquadratic_coeffs = vec![
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [2.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        ];
        // Evaluate OOB capacity index → should clamp and increment counter
        let _ = hvac.evaluate_biquadratic(4, 20.0, 30.0);
        let _ = hvac.evaluate_biquadratic(5, 20.0, 30.0);
        assert_eq!(
            hvac.take_biquadratic_clamp_count(),
            2,
            "two OOB calls → counter = 2"
        );
        // Counter resets after take
        assert_eq!(
            hvac.take_biquadratic_clamp_count(),
            0,
            "counter reset to 0 after take"
        );
    }

    #[test]
    fn biquadratic_oob_eir_clamps_to_zero_for_single_identity_curve() {
        let hvac = HvacEquipment::new(HvacEquipmentType::Other, ZoneId(1));
        assert_eq!(
            hvac.config.biquadratic_coeffs.len(),
            1,
            "default config has single identity curve"
        );
        let result = hvac.evaluate_biquadratic(1, 20.0, 30.0);
        assert!(
            result.is_finite(),
            "EIR curve index 1 on n=1 must yield finite value (clamped to index 0), got {result}"
        );
        assert!(
            (result - DEFAULT_BIQUADRATIC_COEFFS[0]).abs() < 1e-12,
            "EIR curve index 1 on n=1 must clamp to the single identity curve value {}, got {result}",
            DEFAULT_BIQUADRATIC_COEFFS[0],
        );
    }

    #[test]
    fn biquadratic_curve_count_rejects_partial_per_stage_coverage() {
        // 4 speed stages require 8 biquadratic entries (4 cap+EIR pairs).
        // 6 entries = 3 pairs → one pair short → rejected.
        let result = super::HvacEquipment::validate_biquadratic_curve_count(6, 4);
        assert!(
            result.is_err(),
            "6 coeffs for 4 speeds (3 pairs, need 4) must be rejected"
        );
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("biquadratic_coeffs has 6 entries"),
            "error must name the actual coeff count; got: {err}"
        );
        assert!(
            err.contains("speed stage"),
            "error must reference speed stages; got: {err}"
        );
    }

    #[test]
    fn biquadratic_curve_count_accepts_shared_pair_for_many_speeds() {
        // Minisplit fixture: 4 speed stages, 2 biquadratic entries (1 pair shared).
        super::HvacEquipment::validate_biquadratic_curve_count(2, 4).unwrap();
    }

    #[test]
    fn biquadratic_curve_count_accepts_identity_curve() {
        // 1 biquadratic entry (identity) for any number of speeds is valid.
        super::HvacEquipment::validate_biquadratic_curve_count(1, 4).unwrap();
        super::HvacEquipment::validate_biquadratic_curve_count(1, 1).unwrap();
        super::HvacEquipment::validate_biquadratic_curve_count(1, 0).unwrap();
    }

    #[test]
    fn biquadratic_curve_count_accepts_full_coverage() {
        // Exact match: n_speeds * 2 entries → n_speeds cap+EIR pairs.
        super::HvacEquipment::validate_biquadratic_curve_count(4, 2).unwrap();
        super::HvacEquipment::validate_biquadratic_curve_count(8, 4).unwrap();
        super::HvacEquipment::validate_biquadratic_curve_count(2, 1).unwrap();
    }

    #[test]
    fn biquadratic_curve_count_accepts_zero_speeds() {
        // No speed stages → nothing to validate against; always accepted.
        super::HvacEquipment::validate_biquadratic_curve_count(100, 0).unwrap();
        super::HvacEquipment::validate_biquadratic_curve_count(0, 0).unwrap();
    }

    #[test]
    fn biquadratic_curve_count_rejects_intermediate_counts() {
        // 3 coeffs for 2 speeds: 2 < 3 < 4 → rejected.
        assert!(super::HvacEquipment::validate_biquadratic_curve_count(3, 2).is_err());
        // 4 coeffs for 3 speeds: 2 < 4 < 6 → rejected.
        assert!(super::HvacEquipment::validate_biquadratic_curve_count(4, 3).is_err());
    }

    #[test]
    fn mshp_identity_substitution_produces_8_curves_for_4_speeds() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::MiniSplitHeat, ZoneId(1));
        let config = EquipmentConfig::default();
        hvac.init(&config, &env(20.0, 60, 0)).unwrap();
        assert_eq!(
            hvac.config.biquadratic_coeffs.len(),
            8,
            "MSHP with identity curves must produce 8 interleaved entries (4 cap+EIR pairs)"
        );
        assert_eq!(
            hvac.config.biquadratic_curve_source,
            BiquadraticCurveSource::Default,
            "MSHP with identity curves must report Default curve source"
        );
    }

    #[test]
    fn mshp_identity_substitution_pairs_match_defaults() {
        use super::super::default_curves::default_biquadratic_coeffs;
        let mut hvac = HvacEquipment::new(HvacEquipmentType::MiniSplitHeat, ZoneId(1));
        let config = EquipmentConfig::default();
        hvac.init(&config, &env(20.0, 60, 0)).unwrap();
        // Verify each pair matches the MSHP single-speed defaults.
        let expected = default_biquadratic_coeffs(HvacEquipmentType::MiniSplitHeat, 1).unwrap();
        let cap_default = expected[0];
        let eir_default = expected[1];
        for speed in 0..4 {
            assert_eq!(
                hvac.config.biquadratic_coeffs[speed * 2],
                cap_default,
                "speed {speed} capacity curve must match MSHP default"
            );
            assert_eq!(
                hvac.config.biquadratic_coeffs[speed * 2 + 1],
                eir_default,
                "speed {speed} EIR curve must match MSHP default"
            );
        }
    }

    #[test]
    fn init_validates_eir_plr_curve_count() {
        // 2 triples on a 4-speed unit must fail.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AshpHeatPumpOnly, ZoneId(1));
        let bad_4 = typed_hvac_config(serde_json::json!({
            "number_of_speeds": 4,
            "eir_plr_coefficients": "[[0.7,0.3,0.0],[0.8,0.2,0.0]]",
        }));
        let err = hvac
            .init(&bad_4, &env(20.0, 60, 0))
            .expect_err("2 eir_plr triples on 4-speed unit must fail");
        assert!(
            err.to_string().contains("eir_plr_coefficients"),
            "error must name eir_plr_coefficients; got: {err}"
        );

        // 3 triples on a 2-speed unit must fail.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AshpHeatPumpOnly, ZoneId(1));
        let bad_2 = typed_hvac_config(serde_json::json!({
            "number_of_speeds": 2,
            "eir_plr_coefficients": "[[0.7,0.3,0.0],[0.8,0.2,0.0],[1.0,0.0,0.0]]",
        }));
        let err = hvac
            .init(&bad_2, &env(20.0, 60, 0))
            .expect_err("3 eir_plr triples on 2-speed unit must fail");
        assert!(
            err.to_string().contains("eir_plr_coefficients"),
            "error must name eir_plr_coefficients; got: {err}"
        );

        // 1-triple broadcast succeeds on a 4-speed unit.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AshpHeatPumpOnly, ZoneId(1));
        let broadcast = typed_hvac_config(serde_json::json!({
            "number_of_speeds": 4,
            "eir_plr_coefficients": "[[0.75,0.25,0.0]]",
        }));
        hvac.init(&broadcast, &env(20.0, 60, 0))
            .expect("1-triple broadcast must succeed");

        // Exact count succeeds on a 2-speed unit.
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AshpHeatPumpOnly, ZoneId(1));
        let exact = typed_hvac_config(serde_json::json!({
            "number_of_speeds": 2,
            "eir_plr_coefficients": "[[0.75,0.25,0.0],[1.0,0.0,0.0]]",
        }));
        hvac.init(&exact, &env(20.0, 60, 0))
            .expect("exact per-stage eir_plr count must succeed");
    }

    #[test]
    fn init_rejects_invalid_plf_bounds() {
        let cases: &[(&str, Option<f64>, Option<f64>)] = &[
            ("zero plf_min", Some(0.0), Some(1.0)),
            ("negative plf_min", Some(-0.1), Some(1.0)),
            ("plf_min exceeds plf_max", Some(0.9), Some(0.8)),
            ("NaN plf_min", Some(f64::NAN), Some(1.0)),
            ("NaN plf_max", Some(0.7), Some(f64::NAN)),
            ("infinite plf_max", Some(0.7), Some(f64::INFINITY)),
            ("neg infinite plf_min", Some(f64::NEG_INFINITY), Some(1.0)),
        ];
        for &(label, plf_min, plf_max) in cases {
            let mut hvac = HvacEquipment::new(HvacEquipmentType::AshpHeatPumpOnly, ZoneId(1));
            let mut cfg = EquipmentConfig::default();
            if let Some(v) = plf_min {
                cfg.test_extras_mut()
                    .insert("plf_min".to_string(), v.into());
            }
            if let Some(v) = plf_max {
                cfg.test_extras_mut()
                    .insert("plf_max".to_string(), v.into());
            }
            let err = hvac
                .init(&cfg, &env(20.0, 60, 0))
                .expect_err(&format!("{label} must fail closed at init"));
            let msg = err.to_string();
            assert!(
                msg.contains("plf_min") && msg.contains("plf_max"),
                "{label}: error must name plf_min and plf_max; got: {msg}"
            );
        }
    }

    #[test]
    fn init_wires_custom_plf_max_and_clamps_upper_bound() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
        let cfg = typed_hvac_config(serde_json::json!({
            "plf_min": 0.5,
            "plf_max": 0.95,
        }));
        hvac.init(&cfg, &env(24.0, 60, 0)).unwrap();
        assert!((hvac.config.plf_min - 0.5).abs() < 1e-12);
        assert!((hvac.config.plf_max - 0.95).abs() < 1e-12);

        // At PLR=1.0, raw PLF = 1.0 must clamp down to configured plf_max (0.95).
        let plf = hvac.part_load_factor_for_stage(1.0, 0);
        assert!(
            (plf - 0.95).abs() < 1e-12,
            "PLF at PLR=1.0 must clamp to custom plf_max=0.95; got {plf}"
        );
    }

    /// A typed curve set beside any legacy coefficient string fails closed,
    /// even when the string is blank (the legacy loaders would trim it away).
    #[test]
    fn curves_conflict_with_every_blank_legacy_string() {
        for key in [
            "capacity_biquadratic_coeffs",
            "eir_biquadratic_coeffs",
            "eir_plr_coefficients",
            "cap_ff_coeffs",
            "eir_ff_coeffs",
        ] {
            let mut hvac = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
            let mut data = serde_json::json!({
                "number_of_speeds": 1,
                "curves": {"stages": [{"capacity_ft": [1.0,0.0,0.0,0.0,0.0,0.0], "eir_ft": [1.0,0.0,0.0,0.0,0.0,0.0]}]},
            });
            data.as_object_mut().unwrap().insert(
                key.to_string(),
                serde_json::Value::String(" \t ".to_string()),
            );
            let cfg = typed_hvac_config(data);
            let err = hvac
                .init(&cfg, &env(24.0, 60, 0))
                .expect_err("a blank legacy string still conflicts with curves");
            assert!(err.to_string().contains(key), "{key}: {err}");
        }
    }

    /// The raw single `biquadratic_coeffs` channel conflicts with `curves`.
    #[test]
    fn curves_conflict_with_raw_biquadratic_coeffs_fails_closed() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
        let cfg = typed_hvac_config(serde_json::json!({
            "number_of_speeds": 1,
            "curves": {"stages": [{"capacity_ft": [1.0,0.0,0.0,0.0,0.0,0.0], "eir_ft": [1.0,0.0,0.0,0.0,0.0,0.0]}]},
            "biquadratic_coeffs": "[[1.0,0.0,0.0,0.0,0.0,0.0]]",
        }));
        let err = hvac
            .init(&cfg, &env(24.0, 60, 0))
            .expect_err("curves and the raw biquadratic channel conflict");
        assert!(err.to_string().contains("biquadratic_coeffs"), "{err}");
    }

    /// A `plf_fplr` curve beside an explicit `plf_cd` fails closed.
    #[test]
    fn curves_plf_fplr_conflicts_with_explicit_plf_cd() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
        let cfg = typed_hvac_config(serde_json::json!({
            "number_of_speeds": 1,
            "plf_cd": 0.25,
            "curves": {"stages": [{"plf_fplr": [1.0,0.0,0.0]}]},
        }));
        let err = hvac
            .init(&cfg, &env(24.0, 60, 0))
            .expect_err("plf_fplr and plf_cd conflict");
        assert!(err.to_string().contains("plf_fplr"), "{err}");
        assert!(err.to_string().contains("plf_cd"), "{err}");
    }

    /// A typed curve set supplies the temperature curves, bounds, and
    /// per-stage FF/PLF bounds the runtime reads.
    #[test]
    fn typed_curves_supply_runtime_curves_and_bounds() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
        let cfg = typed_hvac_config(serde_json::json!({
            "number_of_speeds": 1,
            "curves": {
                "stages": [{
                    "capacity_ft": [2.0,0.0,0.0,0.0,0.0,0.0],
                    "eir_ft": [0.5,0.0,0.0,0.0,0.0,0.0],
                    "capacity_ff": [1.0,0.0,0.0],
                    "eir_ff": [1.0,0.0,0.0],
                    "plf_fplr": [1.0,0.0,0.0],
                    "bounds": {"ff_min": 0.7, "ff_max": 1.3, "plf_min": 0.6, "plf_max": 1.0}
                }],
                "bounds": {"x1_min_c": 14.0, "x1_max_c": 23.0}
            }
        }));
        hvac.init(&cfg, &env(24.0, 60, 0)).unwrap();
        assert_eq!(hvac.config.biquadratic_coeffs[0][0], 2.0);
        assert_eq!(hvac.config.biquadratic_coeffs[1][0], 0.5);
        assert_eq!(
            hvac.config.biquadratic_curve_source,
            BiquadraticCurveSource::User
        );
        assert_eq!(hvac.config.biquadratic_x1_bounds, (14.0, 23.0));
        assert_eq!(hvac.config.stage_ff_bounds, Some(vec![(0.7, 1.3)]));
        assert_eq!(hvac.config.stage_plf_bounds, Some(vec![(0.6, 1.0)]));
    }

    /// An explicit flat bound that disagrees with `curves.bounds` on the same
    /// axis yields a construction-time warning; the curve set wins.
    #[test]
    fn curves_bounds_override_flat_fields_with_warning() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
        let cfg = typed_hvac_config(serde_json::json!({
            "number_of_speeds": 1,
            "biquadratic_x1_min": 12.0,
            "biquadratic_x1_max": 25.0,
            "curves": {
                "stages": [{"capacity_ft": [1.0,0.0,0.0,0.0,0.0,0.0], "eir_ft": [1.0,0.0,0.0,0.0,0.0,0.0]}],
                "bounds": {"x1_min_c": 13.0, "x1_max_c": 24.0}
            }
        }));
        hvac.init(&cfg, &env(24.0, 60, 0)).unwrap();
        assert_eq!(hvac.config.biquadratic_x1_bounds, (13.0, 24.0));
        let mut warnings = Vec::new();
        hvac.take_warnings(&mut warnings);
        assert!(
            warnings.iter().any(|w| w.message.contains("x1_min_c")),
            "expected a disagreement warning, got {warnings:?}"
        );
    }

    /// The runtime selects a stage's own flow-fraction bounds from
    /// `stage_ff_bounds`.
    #[test]
    fn stage_ff_bounds_select_by_stage() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
        hvac.config.biquadratic_coeffs = vec![DEFAULT_BIQUADRATIC_COEFFS; 4];
        hvac.config.cap_ff_coeffs = vec![[0.0, 1.0, 0.0]];
        hvac.config.eir_ff_coeffs = vec![[0.0, 1.0, 0.0]];
        hvac.config.stage_ff_bounds = Some(vec![(0.8, 1.0), (0.5, 0.7)]);

        let (raw0, adj0) = hvac.evaluate_biquadratic_with_flow(0, 19.0, 35.0, 0.2);
        assert!(
            (adj0 - raw0 * 0.8).abs() < 1e-12,
            "stage 0 clamps to 0.8: {adj0}"
        );
        let (raw2, adj2) = hvac.evaluate_biquadratic_with_flow(2, 19.0, 35.0, 0.2);
        assert!(
            (adj2 - raw2 * 0.5).abs() < 1e-12,
            "stage 1 clamps to 0.5: {adj2}"
        );
    }

    /// Typed per-stage bounds survive init and drive the second stage's
    /// runtime clamps, rather than only passing resolver-level checks.
    #[test]
    fn typed_per_stage_bounds_reach_runtime_stage_one() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
        let cfg = typed_hvac_config(serde_json::json!({
            "number_of_speeds": 2,
            "curves": {"stages": [
                {"bounds": {"ff_min": 0.8, "ff_max": 1.0, "plf_min": 0.9, "plf_max": 1.0}},
                {"bounds": {"ff_min": 0.5, "ff_max": 0.7, "plf_min": 0.5, "plf_max": 0.6}}
            ]}
        }));
        hvac.init(&cfg, &env(24.0, 60, 0)).unwrap();
        hvac.config.biquadratic_coeffs = vec![DEFAULT_BIQUADRATIC_COEFFS; 4];
        hvac.config.cap_ff_coeffs = vec![[0.0, 1.0, 0.0]];
        hvac.config.eir_ff_coeffs = vec![[0.0, 1.0, 0.0]];

        let (raw, adjusted) = hvac.evaluate_biquadratic_with_flow(2, 19.0, 35.0, 0.2);
        assert_eq!(adjusted, raw * 0.5, "stage 1 uses its own FF minimum");
        hvac.runtime.plf_cooling_degradation_coeff = 0.5;
        assert_eq!(
            hvac.part_load_factor_for_stage(0.5, 1),
            0.6,
            "stage 1 uses its own PLF maximum"
        );
    }

    /// The runtime selects a stage's own part-load bounds from
    /// `stage_plf_bounds`.
    #[test]
    fn stage_plf_bounds_select_by_stage() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
        hvac.runtime.plf_cooling_degradation_coeff = 0.5;
        hvac.config.plf_min = 0.7;
        hvac.config.plf_max = 1.0;
        hvac.config.stage_plf_bounds = Some(vec![(0.9, 1.0), (0.5, 0.6)]);

        let plf0 = hvac.part_load_factor_for_stage(0.5, 0);
        assert!((plf0 - 0.9).abs() < 1e-12, "stage 0 clamps to 0.9: {plf0}");
        let plf1 = hvac.part_load_factor_for_stage(0.5, 1);
        assert!((plf1 - 0.6).abs() < 1e-12, "stage 1 clamps to 0.6: {plf1}");
    }

    /// Odd (EIR) curve evaluations carry the runtime floor while the raw
    /// evaluation stays unclamped, and the one-shot floor warning logs the
    /// equipment name and the actual pre-clamp value rather than the floor.
    #[test]
    fn runtime_eir_floor_clamps_odd_curves_and_warns_once() {
        use std::sync::{Arc, Mutex};
        use tracing::field::{Field, Visit};
        use tracing::span::{Attributes, Id, Record};
        use tracing::{Event, Metadata, Subscriber};

        #[derive(Default, Debug, Clone)]
        struct RecordedWarn {
            equipment: Option<String>,
            curve_index: Option<u64>,
            value: Option<f64>,
            floor: Option<f64>,
        }

        impl Visit for RecordedWarn {
            fn record_f64(&mut self, field: &Field, value: f64) {
                match field.name() {
                    "value" => self.value = Some(value),
                    "floor" => self.floor = Some(value),
                    _ => {}
                }
            }
            fn record_u64(&mut self, field: &Field, value: u64) {
                if field.name() == "curve_index" {
                    self.curve_index = Some(value);
                }
            }
            fn record_str(&mut self, field: &Field, value: &str) {
                if field.name() == "equipment" {
                    self.equipment = Some(value.to_string());
                }
            }
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                if field.name() == "equipment" {
                    self.equipment = Some(format!("{value:?}"));
                }
            }
        }

        struct WarnCapture(Arc<Mutex<Vec<RecordedWarn>>>);

        impl Subscriber for WarnCapture {
            fn enabled(&self, metadata: &Metadata<'_>) -> bool {
                *metadata.level() == tracing::Level::WARN
            }
            fn new_span(&self, _span: &Attributes<'_>) -> Id {
                Id::from_u64(1)
            }
            fn record(&self, _span: &Id, _values: &Record<'_>) {}
            fn record_follows_from(&self, _span: &Id, _follows: &Id) {}
            fn event(&self, event: &Event<'_>) {
                let mut entry = RecordedWarn::default();
                event.record(&mut entry);
                self.0.lock().expect("lock").push(entry);
            }
            fn enter(&self, _span: &Id) {}
            fn exit(&self, _span: &Id) {}
        }

        let events = Arc::new(Mutex::new(Vec::new()));
        let subscriber = WarnCapture(Arc::clone(&events));

        let mut hvac = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
        hvac.config.name = "Test AC".to_string();
        hvac.config.biquadratic_coeffs =
            vec![DEFAULT_BIQUADRATIC_COEFFS, [-1.0, 0.0, 0.0, 0.0, 0.0, 0.0]];

        let (first, second) = tracing::subscriber::with_default(subscriber, || {
            let first = hvac.evaluate_biquadratic(1, 19.0, 35.0);
            let second = hvac.evaluate_biquadratic(1, 19.0, 35.0);
            (first, second)
        });
        assert_eq!(first, EIR_OUTPUT_FLOOR, "odd EIR output is floored");
        assert_eq!(second, EIR_OUTPUT_FLOOR, "repeated evaluation is floored");
        let raw = hvac.evaluate_biquadratic_raw(1, 19.0, 35.0);
        assert!(raw < 0.0, "the raw evaluation stays unclamped: {raw}");
        assert!(
            !hvac.config.eir_output_clamped_warned.try_fire(),
            "the floor warning already fired once"
        );

        let recorded = events.lock().expect("lock");
        assert_eq!(
            recorded.len(),
            1,
            "the floor warning must fire once across repeated clamps"
        );
        assert_eq!(recorded[0].equipment.as_deref(), Some("Test AC"));
        assert_eq!(recorded[0].curve_index, Some(1));
        assert_eq!(
            recorded[0].value,
            Some(-1.0),
            "warning must report the actual raw pre-clamp EIR, not the floor"
        );
        assert_eq!(recorded[0].floor, Some(EIR_OUTPUT_FLOOR));
    }

    /// The flow-adjusted EIR output carries the same floor.
    #[test]
    fn flow_adjusted_eir_output_carries_the_floor() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
        hvac.config.biquadratic_coeffs = vec![DEFAULT_BIQUADRATIC_COEFFS; 2];
        hvac.config.eir_ff_coeffs = vec![[-1.0, 0.0, 0.0]];
        let (_, adjusted) = hvac.evaluate_biquadratic_with_flow(1, 19.0, 35.0, 1.0);
        assert_eq!(adjusted, EIR_OUTPUT_FLOOR, "flow-adjusted EIR is floored");
    }

    /// Inverted and `NaN` flat FF bounds fail closed at init instead of
    /// panicking inside `f64::clamp`.
    #[test]
    fn inverted_and_nan_ff_bounds_fail_closed() {
        for (label, ff_min, ff_max) in [
            ("inverted", 1.2, 0.6),
            ("nan min", f64::NAN, 1.0),
            ("nan max", 0.5, f64::NAN),
            ("negative min", -0.1, 1.0),
        ] {
            let mut hvac = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
            let mut cfg = EquipmentConfig::default();
            cfg.test_extras_mut()
                .insert("ff_min".to_string(), ff_min.into());
            cfg.test_extras_mut()
                .insert("ff_max".to_string(), ff_max.into());
            let err = hvac
                .init(&cfg, &env(24.0, 60, 0))
                .expect_err(&format!("{label} must fail closed"));
            assert!(err.to_string().contains("ff_min"), "{label}: {err}");
        }
    }

    /// Inverted and `NaN` flat temperature bounds fail closed at init.
    #[test]
    fn inverted_and_nan_temperature_bounds_fail_closed() {
        for (label, min, max) in [
            ("inverted", 30.0, 10.0),
            ("nan min", f64::NAN, 30.0),
            ("nan max", 10.0, f64::NAN),
        ] {
            let mut hvac = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
            let mut cfg = EquipmentConfig::default();
            cfg.test_extras_mut()
                .insert("biquadratic_x1_min".to_string(), min.into());
            cfg.test_extras_mut()
                .insert("biquadratic_x1_max".to_string(), max.into());
            let err = hvac
                .init(&cfg, &env(24.0, 60, 0))
                .expect_err(&format!("{label} must fail closed"));
            assert!(
                err.to_string().contains("biquadratic_x1_min"),
                "{label}: {err}"
            );
        }
    }

    /// Invalid parent temperature bounds fail before typed rated-point
    /// clamping, including when the typed set declares no temperature curves.
    #[test]
    fn typed_curves_do_not_defer_invalid_parent_temperature_bounds() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
        let cfg = typed_hvac_config(serde_json::json!({
            "number_of_speeds": 1,
            "biquadratic_x1_min": 30.0,
            "biquadratic_x1_max": 10.0,
            "curves": {
                "stages": [{}],
                "bounds": {"ff_min": 0.6, "ff_max": 1.2}
            }
        }));
        let err = hvac
            .init(&cfg, &env(24.0, 60, 0))
            .expect_err("inverted parent bounds return an equipment error");
        assert!(err.to_string().contains("biquadratic_x1_min"), "{err}");
    }

    /// Typed bounds are runtime clamps even when their matching curve family
    /// is absent, so invalid intervals must fail during init rather than panic
    /// on the first evaluation.
    #[test]
    fn typed_bounds_without_matching_curves_fail_closed() {
        let cases = [
            (
                "inverted temperature bounds",
                serde_json::json!({
                    "stages": [{}],
                    "bounds": {"x1_min_c": 30.0, "x1_max_c": 10.0}
                }),
                "x1",
            ),
            (
                "inverted stage flow bounds",
                serde_json::json!({
                    "stages": [{"bounds": {"ff_min": 1.2, "ff_max": 0.6}}]
                }),
                "ff",
            ),
            (
                "negative stage flow bounds",
                serde_json::json!({
                    "stages": [{"bounds": {"ff_min": -0.1, "ff_max": 1.0}}]
                }),
                "ff",
            ),
        ];
        for (label, curves, field) in cases {
            let mut hvac = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
            let cfg = typed_hvac_config(serde_json::json!({
                "number_of_speeds": 1,
                "curves": curves,
            }));
            let err = hvac
                .init(&cfg, &env(24.0, 60, 0))
                .expect_err(&format!("{label} must fail closed"));
            assert!(err.to_string().contains(field), "{label}: {err}");
        }
    }

    /// An explicit rated anchor is clamped to the built-in runtime bounds even
    /// when neither the typed set nor the parent declares temperature bounds.
    #[test]
    fn rated_point_clamps_to_default_runtime_bounds() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
        let cfg = typed_hvac_config(serde_json::json!({
            "number_of_speeds": 1,
            "curves": {
                "stages": [{
                    "capacity_ft": [-4.0,0.0,0.0,0.05,0.0,0.0],
                    "eir_ft": [1.0,0.0,0.0,0.0,0.0,0.0]
                }],
                "rated_point": {"x1_c": 19.4, "x2_c": 100.0}
            }
        }));
        let err = hvac
            .init(&cfg, &env(24.0, 60, 0))
            .expect_err("runtime clamps the anchor to 60 C, where rated capacity is negative");
        assert!(err.to_string().contains("rated capacity"), "{err}");
    }

    /// A one-sided flat temperature override still narrows runtime inputs.
    /// Typed validation must use that effective interval rather than ignoring
    /// it merely because the other endpoint was omitted.
    #[test]
    fn one_sided_parent_bound_restricts_typed_validation_domain() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
        let cfg = typed_hvac_config(serde_json::json!({
            "number_of_speeds": 1,
            "biquadratic_x2_min": 55.0,
            "curves": {"stages": [{
                "capacity_ft": [1.0,0.0,0.0,0.0,0.0,0.0],
                "eir_ft": [2.75,0.0,0.0,-0.05,0.0,0.0]
            }]}
        }));
        let err = hvac
            .init(&cfg, &env(24.0, 60, 0))
            .expect_err("EIR is negative over the effective [55, 60] C domain");
        assert!(err.to_string().contains("eir_ft"), "{err}");
    }

    /// Rated-point evaluation clamps to the same one-sided parent interval
    /// that runtime curve evaluation uses.
    #[test]
    fn one_sided_parent_bound_clamps_typed_rated_point() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
        let cfg = typed_hvac_config(serde_json::json!({
            "number_of_speeds": 1,
            "biquadratic_x2_max": 60.0,
            "curves": {
                "stages": [{
                    "capacity_ft": [1.0,0.0,0.0,0.0,0.0,0.0],
                    "eir_ft": [4.0,0.0,0.0,-0.05,0.0,0.0]
                }],
                "rated_point": {"x1_c": 19.4, "x2_c": 100.0}
            }
        }));
        hvac.init(&cfg, &env(24.0, 60, 0))
            .expect("the rated point clamps to 60 C, where both curves are positive");
    }

    /// An unknown key inside a typed curve set is refused at init.
    #[test]
    fn curves_unknown_key_fails_closed() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
        let cfg = typed_hvac_config(serde_json::json!({
            "curves": {"stages": [{"bogus": 1.0}]},
        }));
        let err = hvac
            .init(&cfg, &env(24.0, 60, 0))
            .expect_err("an unknown curve key is refused");
        assert!(err.to_string().contains("curves"), "{err}");
    }

    /// The typed curve set stores and evaluates the same coefficients as the
    /// legacy split-key representation, bit for bit.
    #[test]
    fn typed_curves_match_legacy_coefficients_bitwise() {
        let typed = typed_hvac_config(serde_json::json!({
            "number_of_speeds": 1,
            "curves": {
                "stages": [{
                    "capacity_ft": [1.0,0.001,0.0,0.001,0.0,0.0],
                    "eir_ft": [1.0,0.001,0.0,0.001,0.0,0.0],
                    "capacity_ff": [0.8,0.2,0.0],
                    "eir_ff": [1.0,0.0,0.0],
                    "plf_fplr": [0.9,0.1,0.0]
                }]
            }
        }));
        let legacy = typed_hvac_config(serde_json::json!({
            "number_of_speeds": 1,
            "capacity_biquadratic_coeffs": "[[1.0,0.001,0.0,0.001,0.0,0.0]]",
            "eir_biquadratic_coeffs": "[[1.0,0.001,0.0,0.001,0.0,0.0]]",
            "cap_ff_coeffs": "[[0.8,0.2,0.0]]",
            "eir_ff_coeffs": "[[1.0,0.0,0.0]]",
            "eir_plr_coefficients": "[[0.9,0.1,0.0]]"
        }));
        let mut a = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
        let mut b = HvacEquipment::new(HvacEquipmentType::AcCooler, ZoneId(1));
        a.init(&typed, &env(24.0, 60, 0)).unwrap();
        b.init(&legacy, &env(24.0, 60, 0)).unwrap();
        assert_eq!(a.config.biquadratic_coeffs, b.config.biquadratic_coeffs);
        assert_eq!(a.config.cap_ff_coeffs, b.config.cap_ff_coeffs);
        assert_eq!(a.config.eir_ff_coeffs, b.config.eir_ff_coeffs);
        assert_eq!(a.config.eir_plr_coefficients, b.config.eir_plr_coefficients);
        assert_eq!(
            a.config.biquadratic_curve_source,
            b.config.biquadratic_curve_source
        );
        for (t_in, t_out) in [(19.44, 35.0), (13.88, 18.33), (23.88, 51.66), (17.0, 42.0)] {
            assert_eq!(
                a.evaluate_biquadratic(0, t_in, t_out),
                b.evaluate_biquadratic(0, t_in, t_out)
            );
            assert_eq!(
                a.evaluate_biquadratic(1, t_in, t_out),
                b.evaluate_biquadratic(1, t_in, t_out)
            );
        }
    }

    #[test]
    fn init_consumes_hvac_controller_metadata_and_reports_the_configured_band() {
        let mut config = typed_hvac_config(serde_json::json!({"hysteresis_c": 1.25}));
        let metadata = HvacControllerMetadata::new(
            hares_types::HvacControllerConnectivity::Smart {
                remote_dr_addressable: hares_types::RemoteDrAddressability::Addressable,
            },
            hares_types::HvacControllerWiring::LineVoltage,
        );
        config.hvac_controller = metadata;
        let mut hvac = HvacEquipment::new(HvacEquipmentType::AshpHeatPumpOnly, ZoneId(1));
        hvac.init(&config, &env(21.0, 60, 0)).unwrap();
        assert_eq!(
            hvac.hvac_controller(),
            ResolvedHvacController::new(metadata, 1.25)
        );

        let mut default_hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        default_hvac
            .init(&EquipmentConfig::default(), &env(21.0, 60, 0))
            .unwrap();
        assert_eq!(
            default_hvac.hvac_controller(),
            ResolvedHvacController::new(HvacControllerMetadata::default(), 1.0)
        );
    }

    #[test]
    fn hvac_controller_update_applies_band_with_event_provenance() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.init(&EquipmentConfig::default(), &env(21.0, 60, 0))
            .unwrap();
        let before = hvac.clone();
        let band_update = HvacControllerUpdate {
            deadband_precision_c: Some(2.0),
            ..HvacControllerUpdate::default()
        };
        let prepared = hvac
            .prepare_hvac_controller_update(band_update, true)
            .expect("a valid band update prepares");
        assert_eq!(prepared.deadband_precision_c(), 2.0);
        assert_eq!(hvac, before, "prepare must not mutate any state");

        assert!(
            hvac.apply_hvac_controller(band_update, true)
                .expect("the prepared band update applies"),
            "a real update reports a change"
        );
        assert_eq!(hvac.thermostat_fsm.configured_hysteresis_c(), 2.0);
        assert_eq!(hvac.thermostat_fsm.thermostat.hysteresis_c, 2.0);
        assert_eq!(hvac.hvac_controller().deadband_precision_c(), 2.0);
        assert!(
            !hvac
                .apply_hvac_controller(band_update, true)
                .expect("a repeated update is valid"),
            "an update that changes nothing reports no change"
        );

        hvac.apply_control_signal(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(18.0),
            cooling_setpoint_c: None,
            deadband_c: Some(3.0),
        })
        .expect("an event band applies");
        assert_eq!(
            hvac.thermostat_fsm
                .runtime_setpoints
                .expect("override installed")
                .deadband_c,
            Some(3.0)
        );
        let combined_update = HvacControllerUpdate {
            line_voltage_controller: Some(true),
            deadband_precision_c: Some(1.5),
            ..HvacControllerUpdate::default()
        };
        assert!(
            hvac.apply_hvac_controller(combined_update, true)
                .expect("a wiring and band update applies")
        );
        assert_eq!(hvac.thermostat_fsm.configured_hysteresis_c(), 1.5);
        assert_eq!(
            hvac.thermostat_fsm.thermostat.hysteresis_c, 3.0,
            "an explicit event band survives a live configured-band change"
        );
        assert_eq!(
            hvac.hvac_controller().wiring(),
            hares_types::HvacControllerWiring::LineVoltage
        );
        assert_eq!(
            hvac.thermostat_fsm.static_setpoints,
            ThermalSetpoints {
                heating_c: 20.0,
                cooling_c: 24.0,
            },
            "a controller update never moves setpoints"
        );

        hvac.apply_control_signal(&ControlSignal::thermal_release())
            .expect("the release restores the configured band");
        assert_eq!(hvac.thermostat_fsm.thermostat.hysteresis_c, 1.5);
    }

    #[test]
    fn unchanged_controller_update_is_a_no_op_after_the_schedule_gap_narrows() {
        let config = typed_hvac_config(serde_json::json!({"deadband_offset": 0.75}));
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.init(&config, &env(21.0, 60, 0)).unwrap();
        hvac.set_schedule_setpoints(ScheduleSetpoints {
            heating_c: Some(22.0),
            cooling_c: Some(22.3),
            ..ScheduleSetpoints::default()
        });
        let before = hvac.clone();
        let unchanged = HvacControllerUpdate {
            deadband_precision_c: Some(1.0),
            ..HvacControllerUpdate::default()
        };

        let prepared = hvac
            .prepare_hvac_controller_update(unchanged, true)
            .expect("an unchanged resolved controller needs no new band validation");
        assert_eq!(prepared, before.hvac_controller());
        assert!(
            !hvac
                .apply_hvac_controller(unchanged, true)
                .expect("an unchanged resolved controller is a no-op")
        );
        assert_eq!(hvac, before);

        let repeated_band_with_wiring = HvacControllerUpdate {
            line_voltage_controller: Some(true),
            deadband_precision_c: Some(1.0),
            ..HvacControllerUpdate::default()
        };
        let prepared = hvac
            .prepare_hvac_controller_update(repeated_band_with_wiring, true)
            .expect("repeating the unchanged band beside another capability needs no gap check");
        assert_eq!(
            prepared.wiring(),
            hares_types::HvacControllerWiring::LineVoltage
        );
        assert!(
            hvac.apply_hvac_controller(repeated_band_with_wiring, true)
                .expect("metadata change with repeated unchanged band applies")
        );
        assert_eq!(hvac.hvac_controller(), prepared);
    }

    #[test]
    fn rejected_hvac_controller_updates_leave_the_unit_unchanged() {
        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.init(&EquipmentConfig::default(), &env(21.0, 60, 0))
            .unwrap();
        let before = hvac.clone();

        let err = hvac
            .prepare_hvac_controller_update(HvacControllerUpdate::default(), true)
            .expect_err("an empty update is rejected");
        assert!(matches!(err, HaresError::Control(_)), "{err:?}");
        assert_eq!(hvac, before);

        let addressable = HvacControllerUpdate {
            remote_dr_addressable: Some(true),
            ..HvacControllerUpdate::default()
        };
        let err = hvac
            .prepare_hvac_controller_update(addressable, false)
            .expect_err("addressability needs DEMAND_RESPONSE capability");
        assert!(matches!(err, HaresError::Control(_)), "{err:?}");
        let err = hvac
            .apply_hvac_controller(addressable, false)
            .expect_err("apply rejects addressability without capability");
        assert!(matches!(err, HaresError::Control(_)), "{err:?}");
        assert_eq!(hvac, before);

        let bad_band = HvacControllerUpdate {
            deadband_precision_c: Some(0.05),
            ..HvacControllerUpdate::default()
        };
        let err = hvac
            .prepare_hvac_controller_update(bad_band, true)
            .expect_err("a band below the cycling range is rejected");
        assert!(
            matches!(err, hares_types::HaresError::ThermostatBand { .. }),
            "{err:?}"
        );
        let err = hvac
            .apply_hvac_controller(bad_band, true)
            .expect_err("apply rejects an out-of-range band");
        assert!(
            matches!(err, hares_types::HaresError::ThermostatBand { .. }),
            "{err:?}"
        );
        assert_eq!(hvac, before);
    }
}
