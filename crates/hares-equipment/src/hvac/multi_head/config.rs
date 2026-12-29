//! Typed configuration for the composite multi-head mini-split model.

use hares_physics::biquadratic::quadratic;
use hares_types::{FieldMeta, HaresError, ZoneKey};
use serde::{Deserialize, Serialize};

use crate::config::EquipmentTypedConfig;
use crate::hvac::curve_config::{HvacCurveSetConfig, cubic_extrema};
use crate::hvac::heat_pump::defrost::DefrostConfig;
use crate::hvac::heating_config::HvacSetpointConfig;
use crate::hvac::speed_control::SpeedControlMode;

/// Canonical registry and typed-config name of the composite model.
pub const MULTI_HEAD_MINI_SPLIT_TYPE_NAME: &str = "Multi Head Mini Split";

/// Version of the equipment-local composite checkpoint blob.
pub const MULTI_HEAD_MSHP_CHECKPOINT_VERSION: u32 = 2;

/// Default minimum interval between an active heating/cooling reversal `[s]`.
pub const DEFAULT_MIN_MODE_SWITCH_TIME_S: f64 = 300.0;
/// Default condensate pan heater rating `[W]`.
pub const DEFAULT_PAN_HEATER_W: f64 = 150.0;
/// Default outdoor temperature below which the condensate pan heater runs `[C]`.
pub const DEFAULT_PAN_HEATER_TEMP_C: f64 = 0.0;
/// Default single-compressor crankcase heater rating `[W]`.
pub const DEFAULT_CRANKCASE_HEATER_W: f64 = 15.0;
/// Default crankcase heater activation threshold `[C]`.
pub const DEFAULT_CRANKCASE_MAX_TEMP_C: f64 = 0.0;
/// Default minimum part-load ratio before cycling applies.
pub const DEFAULT_MIN_PLR: f64 = 0.25;
/// Default design combination ratio used when autosizing the outdoor unit.
pub const DEFAULT_DESIGN_COMBINATION_RATIO: f64 = 1.0;

/// Preferred v1 geographic/engineering combination-ratio envelope.
pub const COMBINATION_RATIO_MIN: f64 = 0.50;
/// Preferred v1 geographic/engineering combination-ratio envelope.
pub const COMBINATION_RATIO_MAX: f64 = 1.50;
/// Upper warning threshold for a combination ratio above unity.
pub const COMBINATION_RATIO_WARN_HIGH: f64 = 1.30;
/// Upper limit for the reversal lock timer `[s]`.
pub const MAX_MODE_SWITCH_TIME_S: f64 = 3600.0;
/// Inclusive rounding envelope accepted for a full-service head fraction.
pub const HEAD_FRACTION_MIN: f64 = 1.0;
/// Inclusive rounding envelope accepted for a full-service head fraction.
pub const HEAD_FRACTION_MAX: f64 = 1.01;

/// Minimum internal EIR curve value accepted before EIR safety-floor runtime clamp.
const EIR_CURVE_FLOOR: f64 = 1e-6;

/// Upper PLR domain bound on which the EIR-FPLR cubics are validated and
/// evaluated. Shared by [`validate_eir_cubic`] and the runtime cycling solve.
pub(crate) const EIR_FPLR_MAX_PLR: f64 = 1.5;

fn default_one() -> f64 {
    1.0
}

fn identity_biquadratic() -> [f64; 6] {
    [1.0, 0.0, 0.0, 0.0, 0.0, 0.0]
}

fn default_eir_fplr_low() -> [f64; 4] {
    [1.0, 0.0, 0.0, 0.0]
}

fn default_plf_fplr() -> [f64; 3] {
    [0.85, 0.15, 0.0]
}

fn default_min_plr() -> f64 {
    DEFAULT_MIN_PLR
}

fn default_min_mode_switch_time_s() -> f64 {
    DEFAULT_MIN_MODE_SWITCH_TIME_S
}

fn default_pan_heater_w() -> f64 {
    DEFAULT_PAN_HEATER_W
}

fn default_pan_heater_temp_c() -> f64 {
    DEFAULT_PAN_HEATER_TEMP_C
}

fn default_crankcase_heater_w() -> f64 {
    DEFAULT_CRANKCASE_HEATER_W
}

fn default_crankcase_max_temp_c() -> f64 {
    DEFAULT_CRANKCASE_MAX_TEMP_C
}

fn default_design_combination_ratio() -> f64 {
    DEFAULT_DESIGN_COMBINATION_RATIO
}

fn default_multispeed_mode() -> SpeedControlMode {
    SpeedControlMode::MultiSpeedInterpolated
}

fn default_plf_cd() -> f64 {
    0.25
}

fn default_cr_input_min() -> f64 {
    COMBINATION_RATIO_MIN
}

fn default_cr_input_max() -> f64 {
    COMBINATION_RATIO_MAX
}

/// Default continuous EnergyPlus VRF defrost configuration for input resolvers.
pub fn defrost_default_vrf() -> DefrostConfig {
    DefrostConfig {
        defrost_discrete_cycle: false,
        ..DefrostConfig::default()
    }
}

/// Which mode-arbitration rule resolves a heating/cooling conflict among heads.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModePriority {
    /// Compare the summed sensible heating and cooling demands.
    #[default]
    LoadPriority,
    /// Compare the count of heating-calling and cooling-calling heads.
    ZoneCountPriority,
    /// Follow the named master head; zero demand at the master selects `Off`.
    MasterZone { master_head_id: String },
}

/// Closed v1 capacity allocation policy among active indoor heads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CapacityAllocationPolicy {
    /// Equalize the allocated ceiling across requesting heads (EnergyPlus `LimitCoilCapacity`).
    #[default]
    WaterFilling,
    /// Allocate sequentially in configured `(priority, zone, head_id)` order.
    PriorityOrder,
    /// Scale every requesting head proportionally to the available capacity.
    ProRata,
}

/// Closed v1 condenser medium; only an air-cooled condenser is supported.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CondenserType {
    /// Air-to-air condenser.
    #[default]
    AirCooled,
    /// Water-cooled condenser (rejected in v1).
    WaterCooled,
    /// Evaporative condenser (rejected in v1).
    Evaporative,
}

/// Rated curve-based outdoor performance model (EnergyPlus VRF system curves).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VrfSysCurveAxisConfig {
    /// Rated cooling or heating capacity `[W]`.
    pub rated_capacity_w: f64,
    /// Rated energy input ratio `[W/W]`.
    pub rated_eir: f64,
    /// Capacity modifier biquadratic `[a, b, c, d, e, f]` over `(T_in, OAT)`.
    #[serde(default = "identity_biquadratic")]
    pub cap_ft: [f64; 6],
    /// EIR modifier biquadratic `[a, b, c, d, e, f]` over `(T_in, OAT)`.
    #[serde(default = "identity_biquadratic")]
    pub eir_ft: [f64; 6],
    /// Outdoor temperature `[C]` separating the low- and high-temperature curves.
    #[serde(default)]
    pub outdoor_temp_boundary_c: Option<f64>,
    /// Optional high-outdoor-temperature capacity modifier curve.
    #[serde(default)]
    pub cap_ft_high: Option<[f64; 6]>,
    /// Optional high-outdoor-temperature EIR modifier curve.
    #[serde(default)]
    pub eir_ft_high: Option<[f64; 6]>,
    /// Cubic EIR-FPLR curve used when raw PLR is at or below 1.0.
    #[serde(default = "default_eir_fplr_low")]
    pub eir_fplr_low: [f64; 4],
    /// Optional cubic EIR-FPLR curve used when raw PLR exceeds 1.0.
    #[serde(default)]
    pub eir_fplr_high: Option<[f64; 4]>,
    /// Quadratic cycling PLF curve over the clipped cycling ratio.
    #[serde(default = "default_plf_fplr")]
    pub plf_fplr: [f64; 3],
    /// Minimum part-load ratio before cycling applies.
    #[serde(default = "default_min_plr")]
    pub min_plr: f64,
}

/// Resolved residential four-speed outdoor stage model.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MultispeedOutdoorAxisConfig {
    /// Stage capacities `[W]`, ascending, at least three stages.
    pub stage_capacities_w: Vec<f64>,
    /// Stage energy input ratios `[W/W]`.
    pub stage_eirs: Vec<f64>,
    /// Continuous multi-speed control mode (single/two-speed rejected in v1).
    #[serde(default = "default_multispeed_mode")]
    pub speed_control_mode: SpeedControlMode,
    /// Part-load-factor cycling degradation coefficient.
    #[serde(default = "default_plf_cd")]
    pub plf_cd: f64,
    /// Optional minimum part-load ratio override.
    #[serde(default)]
    pub min_plr: Option<f64>,
    /// Optional typed temperature/flow/PLF curve set resolved by the input layer.
    #[serde(default)]
    pub curves: Option<HvacCurveSetConfig>,
}

/// Closed v1 outdoor performance model selection.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "model", rename_all = "snake_case", deny_unknown_fields)]
pub enum OutdoorPerformanceModel {
    /// Explicit EnergyPlus VRF curve model.
    VrfSysCurve(VrfSysCurveAxisConfig),
    /// Resolved continuous multi-speed stage table.
    MultispeedStages(MultispeedOutdoorAxisConfig),
}

/// Combination-ratio capacity correction curve after final capacities.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CombinationRatioCurveConfig {
    /// Cubic coefficients `[c0, c1, c2, c3]` over the combination ratio.
    pub coeffs: [f64; 4],
    /// Inclusive lower input domain bound.
    #[serde(default = "default_cr_input_min")]
    pub input_min: f64,
    /// Inclusive upper input domain bound.
    #[serde(default = "default_cr_input_max")]
    pub input_max: f64,
    /// Optional curve-declared lower output limit.
    #[serde(default)]
    pub output_min: Option<f64>,
    /// Optional curve-declared upper output limit (must be >= 1.0).
    #[serde(default)]
    pub output_max: Option<f64>,
}

impl CombinationRatioCurveConfig {
    /// Named DOAToVRF cooling preset: `[0.618055, 0.381945, 0, 0]`, output `[1.0, 1.2]`.
    #[must_use]
    pub fn cooling_preset() -> Self {
        Self {
            coeffs: [0.618_055, 0.381_945, 0.0, 0.0],
            input_min: COMBINATION_RATIO_MIN,
            input_max: COMBINATION_RATIO_MAX,
            output_min: Some(1.0),
            output_max: Some(1.2),
        }
    }

    /// Named DOAToVRF heating preset: `[0.96034, 0.03966, 0, 0]`, output `[1.0, 1.023]`.
    #[must_use]
    pub fn heating_preset() -> Self {
        Self {
            coeffs: [0.960_34, 0.039_66, 0.0, 0.0],
            input_min: COMBINATION_RATIO_MIN,
            input_max: COMBINATION_RATIO_MAX,
            output_min: Some(1.0),
            output_max: Some(1.023),
        }
    }
}

/// One indoor head configuration.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeadConfig {
    /// Stable head identifier, unique within the composite.
    pub head_id: String,
    /// Canonical conditioned indoor zone key served by this head.
    pub zone_key: ZoneKey,
    /// Rated heating capacity `[W]`.
    pub heating_capacity_w: f64,
    /// Rated cooling capacity `[W]`.
    pub cooling_capacity_w: f64,
    /// Rated cooling sensible heat ratio in (0, 1].
    pub rated_shr: f64,
    /// Rated indoor fan electric power `[W]`.
    pub fan_power_w: f64,
    /// Optional rated indoor volumetric airflow `[m^3/s]`.
    #[serde(default)]
    pub airflow_m3_s: Option<f64>,
    /// Fraction of the zone heating load served by this head (must be full).
    #[serde(default = "default_one")]
    pub fraction_heat_load_served: f64,
    /// Fraction of the zone cooling load served by this head (must be full).
    #[serde(default = "default_one")]
    pub fraction_cool_load_served: f64,
    /// Per-head thermostat setpoint configuration.
    #[serde(default)]
    pub setpoint: HvacSetpointConfig,
    /// Optional thermostat band `[C]`; defaults to 1.0 C.
    #[serde(default)]
    pub deadband_c: Option<f64>,
    /// Optional allocation order; lower values receive capacity first.
    #[serde(default)]
    pub priority: Option<u32>,
    /// Optional Henderson-Rengarajan cycling latent degradation coefficient.
    #[serde(default)]
    pub latent_degradation_gamma: f64,
}

/// Composite multi-head mini-split configuration.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MultiHeadMiniSplitConfig {
    /// Dwelling-assigned equipment id, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub equipment_id: Option<u32>,
    /// Indoor head configurations (declaration order; canonicalized at construction).
    pub heads: Vec<HeadConfig>,
    /// Cooling-axis outdoor performance model.
    pub cooling: OutdoorPerformanceModel,
    /// Heating-axis outdoor performance model.
    pub heating: OutdoorPerformanceModel,
    /// Piping correction factor on the cooling axis.
    #[serde(default = "default_one")]
    pub piping_correction_factor_cooling: f64,
    /// Piping correction factor on the heating axis.
    #[serde(default = "default_one")]
    pub piping_correction_factor_heating: f64,
    /// Heating/cooling conflict arbitration rule.
    #[serde(default)]
    pub mode_priority: ModePriority,
    /// Reversal lock duration `[s]`; `0.0` disables it.
    #[serde(default = "default_min_mode_switch_time_s")]
    pub min_mode_switch_time_s: f64,
    /// Outdoor capacity allocation policy.
    #[serde(default)]
    pub capacity_allocation_policy: CapacityAllocationPolicy,
    /// Shared outdoor defrost configuration.
    #[serde(default = "defrost_default_vrf")]
    pub defrost: DefrostConfig,
    /// Single outdoor crankcase heater rated power `[W]`.
    #[serde(default = "default_crankcase_heater_w")]
    pub crankcase_heater_w: f64,
    /// Outdoor temperature below which the crankcase heater runs `[C]`.
    #[serde(default = "default_crankcase_max_temp_c")]
    pub crankcase_max_temp_c: f64,
    /// Optional quadratic crankcase capacity curve over outdoor temperature.
    #[serde(default)]
    pub crankcase_capacity_curve_coeffs: Option<[f64; 3]>,
    /// Single outdoor condensate pan heater rated power `[W]`.
    #[serde(default = "default_pan_heater_w")]
    pub pan_heater_w: f64,
    /// Outdoor temperature below which the pan heater runs `[C]`.
    #[serde(default = "default_pan_heater_temp_c")]
    pub pan_heater_temp_c: f64,
    /// Design combination ratio used by autosizing (never divided by piping).
    #[serde(default = "default_design_combination_ratio")]
    pub design_combination_ratio: f64,
    /// Cooling combination-ratio correction curve.
    #[serde(default)]
    pub cr_curve_cooling: Option<CombinationRatioCurveConfig>,
    /// Heating combination-ratio correction curve.
    #[serde(default)]
    pub cr_curve_heating: Option<CombinationRatioCurveConfig>,
    /// Minimum outdoor temperature for compressor cooling `[C]`.
    #[serde(default)]
    pub min_oat_compressor_cooling_c: Option<f64>,
    /// Maximum outdoor temperature for compressor heating `[C]`.
    #[serde(default)]
    pub max_oat_heating_c: Option<f64>,
    /// Number of outdoor compressors; v1 requires exactly one.
    #[serde(default = "default_one_u32")]
    pub num_compressors: u32,
    /// Simultaneous heat-recovery flag; v1 rejects heat recovery.
    #[serde(default)]
    pub heat_recovery: bool,
    /// Condenser medium; v1 supports air-cooled only.
    #[serde(default)]
    pub condenser_type: CondenserType,
    /// Integrated electric backup flag; v1 rejects integrated backup.
    #[serde(default)]
    pub integrated_electric_backup: bool,
    /// Continuous indoor-fan flag; v1 rejects continuous-fan contracts.
    #[serde(default)]
    pub continuous_fan: bool,
    /// Whether the input layer autosized any head or outdoor capacity on the heating axis.
    #[serde(default)]
    pub autosize_heating: bool,
    /// Whether the input layer autosized any head or outdoor capacity on the cooling axis.
    #[serde(default)]
    pub autosize_cooling: bool,
}

fn default_one_u32() -> u32 {
    1
}

impl EquipmentTypedConfig for MultiHeadMiniSplitConfig {
    fn equipment_type_name() -> &'static str {
        MULTI_HEAD_MINI_SPLIT_TYPE_NAME
    }

    fn schema_version() -> u32 {
        1
    }
}

impl VrfSysCurveAxisConfig {
    /// Validate curves, capacities, and part-load parameters.
    pub fn validate(&self, label: &str) -> crate::Result<()> {
        if !self.rated_capacity_w.is_finite() || self.rated_capacity_w <= 0.0 {
            return Err(HaresError::Equipment(format!(
                "{label}: rated_capacity_w must be finite and positive, got {}",
                self.rated_capacity_w
            )));
        }
        if !self.rated_eir.is_finite() || self.rated_eir <= 0.0 {
            return Err(HaresError::Equipment(format!(
                "{label}: rated_eir must be finite and positive, got {}",
                self.rated_eir
            )));
        }
        for (name, coeffs) in [("cap_ft", &self.cap_ft), ("eir_ft", &self.eir_ft)] {
            validate_biquadratic_coefficients(label, name, coeffs)?;
        }
        if self.cap_ft_high.is_some() != self.eir_ft_high.is_some() {
            return Err(HaresError::Equipment(format!(
                "{label}: cap_ft_high and eir_ft_high must be supplied together"
            )));
        }
        if self.cap_ft_high.is_some() && self.outdoor_temp_boundary_c.is_none() {
            return Err(HaresError::Equipment(format!(
                "{label}: high-outdoor-temperature curves require an outdoor_temp_boundary_c"
            )));
        }
        if let Some(boundary) = self.outdoor_temp_boundary_c
            && !boundary.is_finite()
        {
            return Err(HaresError::Equipment(format!(
                "{label}: outdoor_temp_boundary_c must be finite, got {boundary}"
            )));
        }
        if let Some(coeffs) = &self.cap_ft_high {
            validate_biquadratic_coefficients(label, "cap_ft_high", coeffs)?;
        }
        if let Some(coeffs) = &self.eir_ft_high {
            validate_biquadratic_coefficients(label, "eir_ft_high", coeffs)?;
        }
        validate_eir_cubic(label, "eir_fplr_low", &self.eir_fplr_low)?;
        if let Some(coeffs) = &self.eir_fplr_high {
            validate_eir_cubic(label, "eir_fplr_high", coeffs)?;
        }
        validate_plf_quadratic(label, &self.plf_fplr)?;
        if !self.min_plr.is_finite() || self.min_plr <= 0.0 || self.min_plr > 1.0 {
            return Err(HaresError::Equipment(format!(
                "{label}: min_plr must be finite in (0.0, 1.0], got {}",
                self.min_plr
            )));
        }
        Ok(())
    }
}

impl MultispeedOutdoorAxisConfig {
    /// Validate stage tables, curve set, and part-load parameters.
    pub fn validate(&self, label: &str) -> crate::Result<()> {
        if self.stage_capacities_w.len() < 3 {
            return Err(HaresError::Equipment(format!(
                "{label}: v1 requires a variable-speed outdoor unit with at least 3 stages, got {}",
                self.stage_capacities_w.len()
            )));
        }
        if self.stage_capacities_w.len() != self.stage_eirs.len() {
            return Err(HaresError::Equipment(format!(
                "{label}: stage_capacities_w length {} must match stage_eirs length {}",
                self.stage_capacities_w.len(),
                self.stage_eirs.len()
            )));
        }
        let mut previous = 0.0;
        for (index, &cap) in self.stage_capacities_w.iter().enumerate() {
            if !cap.is_finite() || cap <= 0.0 {
                return Err(HaresError::Equipment(format!(
                    "{label}: stage_capacities_w[{index}] must be finite and positive, got {cap}"
                )));
            }
            if index > 0 && cap < previous {
                return Err(HaresError::Equipment(format!(
                    "{label}: stage_capacities_w must be non-decreasing, stage {index} is {cap} \
                     after {previous}"
                )));
            }
            previous = cap;
        }
        for (index, &eir) in self.stage_eirs.iter().enumerate() {
            if !eir.is_finite() || eir <= 0.0 {
                return Err(HaresError::Equipment(format!(
                    "{label}: stage_eirs[{index}] must be finite and positive, got {eir}"
                )));
            }
        }
        match self.speed_control_mode {
            SpeedControlMode::SingleSpeed
            | SpeedControlMode::TwoSpeedSetpoint
            | SpeedControlMode::TwoSpeedTime
            | SpeedControlMode::TwoSpeedAlternating => {
                return Err(HaresError::Equipment(format!(
                    "{label}: 1-speed/2-speed multi-head mini-splits are not supported in v1; \
                     a continuous multi-speed mode is required"
                )));
            }
            SpeedControlMode::MultiSpeedInterpolated | SpeedControlMode::VariableSpeedIdeal => {}
        }
        if !self.plf_cd.is_finite() || !(0.0..=1.0).contains(&self.plf_cd) {
            return Err(HaresError::Equipment(format!(
                "{label}: plf_cd must be a finite fraction in [0.0, 1.0], got {}",
                self.plf_cd
            )));
        }
        if let Some(min_plr) = self.min_plr
            && (!min_plr.is_finite() || min_plr <= 0.0 || min_plr > 1.0)
        {
            return Err(HaresError::Equipment(format!(
                "{label}: min_plr must be finite in (0.0, 1.0], got {min_plr}"
            )));
        }
        if let Some(curves) = &self.curves {
            // Ductless multi-head condensers have no single ducted
            // air-handler flow-fraction variable: reject flow-fraction curves
            // and bounds fail-closed instead of accepting inert inputs.
            let has_flow_bounds = curves
                .bounds
                .as_ref()
                .is_some_and(|bounds| bounds.ff_min.is_some() || bounds.ff_max.is_some())
                || curves.stages.iter().any(|stage| {
                    stage.capacity_ff.is_some()
                        || stage.eir_ff.is_some()
                        || stage.bounds.as_ref().is_some_and(|bounds| {
                            bounds.ff_min.is_some() || bounds.ff_max.is_some()
                        })
                });
            if has_flow_bounds {
                return Err(HaresError::Equipment(format!(
                    "{label}: flow-fraction curves and bounds (capacity_ff, eir_ff, ff_min, ff_max) \
                     are not supported for multi-head mini-splits; cooling SHR is governed \
                     per indoor head and there is no ducted air-handler flow fraction"
                )));
            }
            use crate::hvac::curve_config::{CurveParentBounds, HvacCurveMode, resolve_curve_set};
            let mode = if label.to_ascii_lowercase().contains("cooling") {
                HvacCurveMode::CoolingAir
            } else {
                HvacCurveMode::HeatingAir
            };
            let parent = CurveParentBounds {
                x1_min: None,
                x1_max: None,
                x2_min: None,
                x2_max: None,
                ff_min: None,
                ff_max: None,
                plf_min: None,
                plf_max: None,
                effective_x1: (-10.0, 50.0),
                effective_x2: (-50.0, 60.0),
                effective_ff: (0.0, f64::INFINITY),
                effective_plf: (0.7, 1.0),
            };
            resolve_curve_set(curves, mode, self.stage_capacities_w.len(), &parent, label)?;
        }
        Ok(())
    }

    /// Outdoor rated capacity represented by the top stage `[W]`.
    #[must_use]
    pub fn rated_capacity_w(&self) -> f64 {
        self.stage_capacities_w.last().copied().unwrap_or(0.0)
    }
}

impl OutdoorPerformanceModel {
    /// Validate the selected outdoor model.
    pub fn validate(&self, label: &str) -> crate::Result<()> {
        match self {
            Self::VrfSysCurve(config) => config.validate(label),
            Self::MultispeedStages(config) => config.validate(label),
        }
    }

    /// Rated capacity of the model on its axis `[W]`.
    #[must_use]
    pub fn rated_capacity_w(&self) -> f64 {
        match self {
            Self::VrfSysCurve(config) => config.rated_capacity_w,
            Self::MultispeedStages(config) => config.rated_capacity_w(),
        }
    }
}

impl CombinationRatioCurveConfig {
    /// Validate curve coefficients, domain, and declared output limits.
    pub fn validate(&self, label: &str) -> crate::Result<()> {
        for (index, coeff) in self.coeffs.iter().enumerate() {
            if !coeff.is_finite() {
                return Err(HaresError::Equipment(format!(
                    "{label}: coeffs[{index}] must be finite, got {coeff}"
                )));
            }
        }
        if !self.input_min.is_finite()
            || !self.input_max.is_finite()
            || self.input_min > self.input_max
        {
            return Err(HaresError::Equipment(format!(
                "{label}: input domain must be finite with input_min <= input_max, got [{}, {}]",
                self.input_min, self.input_max
            )));
        }
        if let Some(min) = self.output_min
            && !min.is_finite()
        {
            return Err(HaresError::Equipment(format!(
                "{label}: output_min must be finite, got {min}"
            )));
        }
        if let Some(max) = self.output_max {
            if !max.is_finite() || max < 1.0 {
                return Err(HaresError::Equipment(format!(
                    "{label}: output_max must be finite and >= 1.0, got {max}"
                )));
            }
            if let Some(min) = self.output_min
                && min > max
            {
                return Err(HaresError::Equipment(format!(
                    "{label}: output_min {min} must be <= output_max {max}"
                )));
            }
        }
        let extrema = cubic_extrema(self.coeffs, (self.input_min, self.input_max))
            .map_err(|err| HaresError::Equipment(format!("{label}: {err}")))?;
        if !extrema.minimum.is_finite() || !extrema.maximum.is_finite() {
            return Err(HaresError::Equipment(format!(
                "{label}: curve extrema must be finite over [{}, {}]",
                self.input_min, self.input_max
            )));
        }
        Ok(())
    }

    /// Evaluate the raw cubic at `cr`.
    #[must_use]
    pub fn evaluate(&self, cr: f64) -> f64 {
        hares_physics::biquadratic::cubic(&self.coeffs, cr)
    }
}

impl HeadConfig {
    /// Validate the head's capacities, SHR, fan power, and full-service fractions.
    pub fn validate(&self, index: usize) -> crate::Result<()> {
        let label = format!("heads[{index}]");
        if self.head_id.trim().is_empty() {
            return Err(HaresError::Equipment(format!(
                "{label}: head_id must not be empty"
            )));
        }
        if self.zone_key.as_str().trim().is_empty() {
            return Err(HaresError::Equipment(format!(
                "{label}: zone_key must not be empty"
            )));
        }
        for (name, value) in [
            ("heating_capacity_w", self.heating_capacity_w),
            ("cooling_capacity_w", self.cooling_capacity_w),
        ] {
            if !value.is_finite() || value <= 0.0 {
                return Err(HaresError::Equipment(format!(
                    "{label} ('{}'): {name} must be finite and positive, got {value}",
                    self.head_id
                )));
            }
        }
        if !self.rated_shr.is_finite() || self.rated_shr <= 0.0 || self.rated_shr > 1.0 {
            return Err(HaresError::Equipment(format!(
                "{label} ('{}'): rated_shr must be finite in (0.0, 1.0], got {}",
                self.head_id, self.rated_shr
            )));
        }
        if !self.fan_power_w.is_finite() || self.fan_power_w < 0.0 {
            return Err(HaresError::Equipment(format!(
                "{label} ('{}'): fan_power_w must be finite and >= 0.0, got {}",
                self.head_id, self.fan_power_w
            )));
        }
        if let Some(airflow) = self.airflow_m3_s
            && (!airflow.is_finite() || airflow <= 0.0)
        {
            return Err(HaresError::Equipment(format!(
                "{label} ('{}'): airflow_m3_s must be finite and positive, got {airflow}",
                self.head_id
            )));
        }
        for (axis, fraction) in [
            ("heating", self.fraction_heat_load_served),
            ("cooling", self.fraction_cool_load_served),
        ] {
            if !fraction.is_finite() || !(HEAD_FRACTION_MIN..=HEAD_FRACTION_MAX).contains(&fraction)
            {
                return Err(HaresError::Equipment(format!(
                    "{label} ('{}'): fraction_{}load_served must be 1.0 in v1, got {fraction}",
                    self.head_id,
                    if axis == "heating" { "heat_" } else { "cool_" }
                )));
            }
        }
        if let Some(band) = self.deadband_c
            && (!band.is_finite() || !(0.1..=10.0).contains(&band))
        {
            return Err(HaresError::Equipment(format!(
                "{label} ('{}'): deadband_c must be finite in [0.1, 10.0], got {band}",
                self.head_id
            )));
        }
        if !self.latent_degradation_gamma.is_finite()
            || !(0.0..=1.0).contains(&self.latent_degradation_gamma)
        {
            return Err(HaresError::Equipment(format!(
                "{label} ('{}'): latent_degradation_gamma must be finite in [0.0, 1.0], got {}",
                self.head_id, self.latent_degradation_gamma
            )));
        }
        for (name, value) in [
            ("heating_setpoint_c", self.setpoint.heating_setpoint_c),
            ("cooling_setpoint_c", self.setpoint.cooling_setpoint_c),
        ] {
            if let Some(v) = value
                && !v.is_finite()
            {
                return Err(HaresError::Equipment(format!(
                    "{label} ('{}'): setpoint.{name} must be finite, got {v}",
                    self.head_id
                )));
            }
        }
        for (name, value) in [
            ("min_cycle_time_s", self.setpoint.min_cycle_time_s),
            ("min_on_time_s", self.setpoint.min_on_time_s),
            ("min_off_time_s", self.setpoint.min_off_time_s),
        ] {
            if let Some(v) = value
                && (!v.is_finite() || v < 0.0)
            {
                return Err(HaresError::Equipment(format!(
                    "{label} ('{}'): setpoint.{name} must be finite and >= 0.0, got {v}",
                    self.head_id
                )));
            }
        }
        Ok(())
    }
}

impl MultiHeadMiniSplitConfig {
    /// Validate the composite's shared outdoor defrost configuration: the
    /// common defrost rules plus the multi-head-only rejection of inert fixed
    /// power and unsupported resistive defrost zone heat leakage.
    pub fn validate_defrost(defrost: &DefrostConfig) -> crate::Result<()> {
        defrost.validate().map_err(|err| {
            HaresError::Equipment(format!("Multi Head Mini Split defrost config: {err}"))
        })?;
        if defrost.defrost_power_w != 0.0 {
            return Err(HaresError::Equipment(
                "Multi Head Mini Split: defrost_power_w must be 0.0; the VrfEnergyPlus model \
                 does not use the legacy fixed defrost power term"
                    .to_string(),
            ));
        }
        if defrost.resistive_defrost_zone_fraction > 0.0 {
            return Err(HaresError::Equipment(
                "Multi Head Mini Split: resistive_defrost_zone_fraction must be 0.0; outdoor \
                 resistive defrost zone heat leakage is not supported for multi-head mini-splits"
                    .to_string(),
            ));
        }
        Ok(())
    }

    /// Validate every composite field except the post-capacity combination
    /// ratio envelope. Used by input layers to fail closed on an
    /// autosize-pending declaration whose capacities are not final yet.
    pub fn validate_parts(&self) -> crate::Result<()> {
        if self.heads.len() < 2 {
            return Err(HaresError::Equipment(format!(
                "Multi Head Mini Split requires at least two indoor heads; got {}",
                self.heads.len()
            )));
        }
        if self.num_compressors != 1 {
            return Err(HaresError::Equipment(format!(
                "Multi Head Mini Split v1 requires exactly one outdoor compressor; got {}",
                self.num_compressors
            )));
        }
        if self.heat_recovery {
            return Err(HaresError::Equipment(
                "Multi Head Mini Split v1 does not support simultaneous heat recovery".to_string(),
            ));
        }
        if self.condenser_type != CondenserType::AirCooled {
            return Err(HaresError::Equipment(format!(
                "Multi Head Mini Split v1 supports only an air-cooled condenser; got {:?}",
                self.condenser_type
            )));
        }
        if self.integrated_electric_backup {
            return Err(HaresError::Equipment(
                "Multi Head Mini Split v1 does not support integrated electric backup".to_string(),
            ));
        }
        if self.continuous_fan {
            return Err(HaresError::Equipment(
                "Multi Head Mini Split v1 does not support a continuous-fan contract".to_string(),
            ));
        }
        if !self.min_mode_switch_time_s.is_finite()
            || !(0.0..=MAX_MODE_SWITCH_TIME_S).contains(&self.min_mode_switch_time_s)
        {
            return Err(HaresError::Equipment(format!(
                "Multi Head Mini Split: min_mode_switch_time_s must be finite in [0.0, {MAX_MODE_SWITCH_TIME_S}], got {}",
                self.min_mode_switch_time_s
            )));
        }
        if !self.pan_heater_w.is_finite() || self.pan_heater_w < 0.0 {
            return Err(HaresError::Equipment(format!(
                "Multi Head Mini Split: pan_heater_w must be finite and >= 0.0, got {}",
                self.pan_heater_w
            )));
        }
        if !self.pan_heater_temp_c.is_finite() {
            return Err(HaresError::Equipment(format!(
                "Multi Head Mini Split: pan_heater_temp_c must be finite, got {}",
                self.pan_heater_temp_c
            )));
        }
        if !self.crankcase_heater_w.is_finite() || self.crankcase_heater_w < 0.0 {
            return Err(HaresError::Equipment(format!(
                "Multi Head Mini Split: crankcase_heater_w must be finite and >= 0.0, got {}",
                self.crankcase_heater_w
            )));
        }
        if !self.crankcase_max_temp_c.is_finite() {
            return Err(HaresError::Equipment(format!(
                "Multi Head Mini Split: crankcase_max_temp_c must be finite, got {}",
                self.crankcase_max_temp_c
            )));
        }
        if let Some(curve) = self.crankcase_capacity_curve_coeffs
            && curve.iter().any(|value| !value.is_finite())
        {
            return Err(HaresError::Equipment(
                "Multi Head Mini Split: crankcase_capacity_curve_coeffs must be finite".to_string(),
            ));
        }
        for (name, value) in [
            (
                "piping_correction_factor_cooling",
                self.piping_correction_factor_cooling,
            ),
            (
                "piping_correction_factor_heating",
                self.piping_correction_factor_heating,
            ),
        ] {
            if !value.is_finite() || value <= 0.0 {
                return Err(HaresError::Equipment(format!(
                    "Multi Head Mini Split: {name} must be finite and positive, got {value}"
                )));
            }
        }
        if !self.design_combination_ratio.is_finite()
            || !(COMBINATION_RATIO_MIN..=COMBINATION_RATIO_MAX)
                .contains(&self.design_combination_ratio)
        {
            return Err(HaresError::Equipment(format!(
                "Multi Head Mini Split: design_combination_ratio must be in [{COMBINATION_RATIO_MIN}, {COMBINATION_RATIO_MAX}], got {}",
                self.design_combination_ratio
            )));
        }
        for (name, value) in [
            (
                "min_oat_compressor_cooling_c",
                self.min_oat_compressor_cooling_c,
            ),
            ("max_oat_heating_c", self.max_oat_heating_c),
        ] {
            if let Some(v) = value
                && !v.is_finite()
            {
                return Err(HaresError::Equipment(format!(
                    "Multi Head Mini Split: {name} must be finite, got {v}"
                )));
            }
        }
        Self::validate_defrost(&self.defrost)?;
        let mut head_ids: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
        let mut zone_keys: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
        for (index, head) in self.heads.iter().enumerate() {
            head.validate(index)?;
            if !head_ids.insert(head.head_id.as_str()) {
                return Err(HaresError::Equipment(format!(
                    "Multi Head Mini Split: duplicate head id '{}'",
                    head.head_id
                )));
            }
            if !zone_keys.insert(head.zone_key.as_str()) {
                return Err(HaresError::Equipment(format!(
                    "Multi Head Mini Split: duplicate head zone '{}'",
                    head.zone_key
                )));
            }
        }
        if let ModePriority::MasterZone { master_head_id } = &self.mode_priority
            && !head_ids.contains(master_head_id.as_str())
        {
            return Err(HaresError::Equipment(format!(
                "Multi Head Mini Split: ModePriority::MasterZone names unknown master head '{master_head_id}'"
            )));
        }
        self.cooling.validate("Multi Head Mini Split cooling")?;
        self.heating.validate("Multi Head Mini Split heating")?;
        if let Some(curve) = &self.cr_curve_cooling {
            curve.validate("Multi Head Mini Split cr_curve_cooling")?;
        }
        if let Some(curve) = &self.cr_curve_heating {
            curve.validate("Multi Head Mini Split cr_curve_heating")?;
        }
        Ok(())
    }

    /// Validate the complete composite configuration (fail-closed v1 scope).
    pub fn validate(&self) -> crate::Result<()> {
        self.validate_parts()?;
        let heating_sum: f64 = self.heads.iter().map(|head| head.heating_capacity_w).sum();
        let cooling_sum: f64 = self.heads.iter().map(|head| head.cooling_capacity_w).sum();
        validate_combination_ratio("cooling", cooling_sum, self.cooling.rated_capacity_w())?;
        validate_combination_ratio("heating", heating_sum, self.heating.rated_capacity_w())?;
        Ok(())
    }

    /// Combination ratio on the cooling axis after final capacities.
    #[must_use]
    pub fn combination_ratio_cooling(&self) -> f64 {
        let head_sum: f64 = self.heads.iter().map(|head| head.cooling_capacity_w).sum();
        head_sum / self.cooling.rated_capacity_w()
    }

    /// Combination ratio on the heating axis after final capacities.
    #[must_use]
    pub fn combination_ratio_heating(&self) -> f64 {
        let head_sum: f64 = self.heads.iter().map(|head| head.heating_capacity_w).sum();
        head_sum / self.heating.rated_capacity_w()
    }
}

fn validate_combination_ratio(label: &str, head_sum: f64, outdoor_rated: f64) -> crate::Result<()> {
    if !outdoor_rated.is_finite() || outdoor_rated <= 0.0 {
        return Err(HaresError::Equipment(format!(
            "Multi Head Mini Split {label}: outdoor rated capacity must be finite and positive, got {outdoor_rated}"
        )));
    }
    let cr = head_sum / outdoor_rated;
    if !cr.is_finite() || !(COMBINATION_RATIO_MIN..=COMBINATION_RATIO_MAX).contains(&cr) {
        return Err(HaresError::Equipment(format!(
            "Multi Head Mini Split {label}: combination ratio {cr} is outside the supported [{COMBINATION_RATIO_MIN}, {COMBINATION_RATIO_MAX}] envelope"
        )));
    }
    Ok(())
}

fn validate_biquadratic_coefficients(
    label: &str,
    name: &str,
    coeffs: &[f64; 6],
) -> crate::Result<()> {
    for (index, coeff) in coeffs.iter().enumerate() {
        if !coeff.is_finite() {
            return Err(HaresError::Equipment(format!(
                "{label}: {name}[{index}] must be finite, got {coeff}"
            )));
        }
    }
    Ok(())
}

fn validate_eir_cubic(label: &str, name: &str, coeffs: &[f64; 4]) -> crate::Result<()> {
    let extrema = cubic_extrema(*coeffs, (0.0, EIR_FPLR_MAX_PLR))
        .map_err(|err| HaresError::Equipment(format!("{label}: {name}: {err}")))?;
    if extrema.minimum < EIR_CURVE_FLOOR {
        return Err(HaresError::Equipment(format!(
            "{label}: {name} minimum {} over PLR [0, {EIR_FPLR_MAX_PLR}] is below the {EIR_CURVE_FLOOR} safety floor",
            extrema.minimum
        )));
    }
    Ok(())
}

fn validate_plf_quadratic(label: &str, coeffs: &[f64; 3]) -> crate::Result<()> {
    for (index, coeff) in coeffs.iter().enumerate() {
        if !coeff.is_finite() {
            return Err(HaresError::Equipment(format!(
                "{label}: plf_fplr[{index}] must be finite, got {coeff}"
            )));
        }
    }
    let mut min = f64::INFINITY;
    for x in [0.0, 1.0] {
        min = min.min(quadratic(coeffs, x));
    }
    if coeffs[2] != 0.0 {
        let vertex = -coeffs[1] / (2.0 * coeffs[2]);
        if (0.0..=1.0).contains(&vertex) {
            min = min.min(quadratic(coeffs, vertex));
        }
    }
    if min <= 0.0 {
        return Err(HaresError::Equipment(format!(
            "{label}: plf_fplr must stay strictly positive over [0, 1], minimum {min}"
        )));
    }
    Ok(())
}

impl hares_types::DescribeFields for MultiHeadMiniSplitConfig {
    fn fields() -> Vec<hares_types::FieldSchema> {
        let mut schemas = crate::describe_fields::field_schemas::<Self>(&[
            (
                "equipment_id",
                FieldMeta {
                    description: Some("the dwelling-assigned equipment id"),
                    ..Default::default()
                },
            ),
            (
                "heads",
                FieldMeta {
                    description: Some("ordered indoor head configurations"),
                    ..Default::default()
                },
            ),
            (
                "cooling",
                FieldMeta {
                    description: Some("cooling-axis outdoor performance model"),
                    ..Default::default()
                },
            ),
            (
                "heating",
                FieldMeta {
                    description: Some("heating-axis outdoor performance model"),
                    ..Default::default()
                },
            ),
            (
                "piping_correction_factor_cooling",
                FieldMeta {
                    description: Some("cooling-axis piping correction factor"),
                    ..Default::default()
                },
            ),
            (
                "piping_correction_factor_heating",
                FieldMeta {
                    description: Some("heating-axis piping correction factor"),
                    ..Default::default()
                },
            ),
            (
                "mode_priority",
                FieldMeta {
                    description: Some("heating/cooling conflict arbitration rule"),
                    ..Default::default()
                },
            ),
            (
                "min_mode_switch_time_s",
                FieldMeta {
                    unit: Some("s"),
                    description: Some("minimum reversal lock interval in seconds"),
                    ..Default::default()
                },
            ),
            (
                "capacity_allocation_policy",
                FieldMeta {
                    description: Some("capacity allocation policy among heads"),
                    ..Default::default()
                },
            ),
            (
                "defrost",
                FieldMeta {
                    description: Some("shared outdoor defrost configuration"),
                    ..Default::default()
                },
            ),
            (
                "crankcase_heater_w",
                FieldMeta {
                    unit: Some("W"),
                    description: Some("rated crankcase heater power"),
                    ..Default::default()
                },
            ),
            (
                "crankcase_max_temp_c",
                FieldMeta {
                    unit: Some("C"),
                    description: Some("outdoor temperature below which the crankcase heater runs"),
                    ..Default::default()
                },
            ),
            (
                "crankcase_capacity_curve_coeffs",
                FieldMeta {
                    description: Some("optional quadratic crankcase capacity curve"),
                    ..Default::default()
                },
            ),
            (
                "pan_heater_w",
                FieldMeta {
                    unit: Some("W"),
                    description: Some("rated condensate pan heater power"),
                    ..Default::default()
                },
            ),
            (
                "pan_heater_temp_c",
                FieldMeta {
                    unit: Some("C"),
                    description: Some("outdoor temperature below which the pan heater runs"),
                    ..Default::default()
                },
            ),
            (
                "design_combination_ratio",
                FieldMeta {
                    description: Some("design combination ratio used by outdoor autosizing"),
                    ..Default::default()
                },
            ),
            (
                "cr_curve_cooling",
                FieldMeta {
                    description: Some("optional cooling combination-ratio correction curve"),
                    ..Default::default()
                },
            ),
            (
                "cr_curve_heating",
                FieldMeta {
                    description: Some("optional heating combination-ratio correction curve"),
                    ..Default::default()
                },
            ),
            (
                "min_oat_compressor_cooling_c",
                FieldMeta {
                    unit: Some("C"),
                    description: Some("minimum outdoor temperature for compressor cooling"),
                    ..Default::default()
                },
            ),
            (
                "max_oat_heating_c",
                FieldMeta {
                    unit: Some("C"),
                    description: Some("maximum outdoor temperature for compressor heating"),
                    ..Default::default()
                },
            ),
            (
                "num_compressors",
                FieldMeta {
                    description: Some("outdoor compressor count (v1 requires one)"),
                    ..Default::default()
                },
            ),
            (
                "heat_recovery",
                FieldMeta {
                    description: Some("simultaneous heat-recovery flag (rejected in v1)"),
                    ..Default::default()
                },
            ),
            (
                "condenser_type",
                FieldMeta {
                    description: Some("condenser medium (air-cooled only in v1)"),
                    ..Default::default()
                },
            ),
            (
                "integrated_electric_backup",
                FieldMeta {
                    description: Some("integrated electric backup flag (rejected in v1)"),
                    ..Default::default()
                },
            ),
            (
                "continuous_fan",
                FieldMeta {
                    description: Some("continuous-fan contract flag (rejected in v1)"),
                    ..Default::default()
                },
            ),
            (
                "autosize_heating",
                FieldMeta {
                    description: Some("whether any heating head or outdoor capacity was autosized"),
                    ..Default::default()
                },
            ),
            (
                "autosize_cooling",
                FieldMeta {
                    description: Some("whether any cooling head or outdoor capacity was autosized"),
                    ..Default::default()
                },
            ),
        ]);
        for name in [
            "heads",
            "cooling",
            "heating",
            "mode_priority",
            "capacity_allocation_policy",
            "defrost",
            "cr_curve_cooling",
            "cr_curve_heating",
            "condenser_type",
        ] {
            crate::describe_fields::patch_object_field(&mut schemas, name);
        }
        crate::describe_fields::patch_field_type(
            &mut schemas,
            "crankcase_capacity_curve_coeffs",
            hares_types::ValueType::Array,
        );
        schemas
    }
}
