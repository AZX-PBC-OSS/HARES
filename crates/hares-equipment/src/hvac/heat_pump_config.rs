//! Typed configuration structs for heat pump HVAC equipment.

use serde::{Deserialize, Serialize};
use tracing::warn;

use super::core_config::LOAD_FRACTION_BOUNDS;
use super::core_config::default_one;
use super::core_config::validate_design_airflow_m3_s;
use super::core_config::validate_load_fraction;
use super::core_config::validate_plf_cd;
use super::core_config::validate_speed_control_consistency;
use super::heat_pump::CapacityRetention;
use super::heat_pump::defrost::DefrostConfig;
use super::heating_config::{DuctConfig, HvacSetpointConfig};

use super::speed_control::SpeedControlMode;
use crate::config::EquipmentTypedConfig;
use hares_physics::borehole::BoreholeConfig;
use hares_types::{FuelType, ThermostatBandClass, validate_thermostat_band_c};

/// Fields shared between `HeatPumpHeaterConfig` and `HeatPumpCoolerConfig`.
///
/// `deny_unknown_fields` is intentionally omitted: serde `flatten` is
/// incompatible with `deny_unknown_fields` on both the inner (flattened) struct
/// and the outer struct that flattens it. Neither struct uses it.
/// See <https://serde.rs/attr-flatten.html> and <https://github.com/serde-rs/serde/issues/2384>.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HeatPumpCommonConfig {
    pub equipment_id: Option<u32>,
    pub zone_id: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heating_capacity_w: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heating_eir: Option<f64>,
    /// Per-stage heating capacities (W), the unit's capacity ladder when
    /// present: the heater's init builds the stage table from it and reads
    /// [`Self::heating_capacity_w`] only as the fallback a no-table config
    /// takes. An override of the table applies per stage; an override of
    /// the scalar beside a table the config carries is refused at the
    /// merge, naming this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_heating_capacities_w: Option<Vec<f64>>,
    /// Per-stage heating EIRs, read ahead of [`Self::heating_eir`] on a
    /// config carrying the table.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_heating_eirs: Option<Vec<f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_fuel: Option<FuelType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_capacity_w: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_eir: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fraction_heating_load_served: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooling_capacity_w: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooling_eir: Option<f64>,
    /// Per-stage cooling capacities (W), the cooler's ladder: the init
    /// builds the stage table from it and reads [`Self::cooling_capacity_w`]
    /// only as the fallback a no-table config takes (the cooler maps the
    /// two onto the central AC config's `stage_capacities_w` and
    /// `capacity_w`). An override of the table applies per stage; an
    /// override of the scalar beside a table the config carries is refused
    /// at the merge, naming this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_cooling_capacities_w: Option<Vec<f64>>,
    /// Per-stage cooling EIRs, read ahead of [`Self::cooling_eir`] on a
    /// config carrying the table.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_cooling_eirs: Option<Vec<f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fraction_cooling_load_served: Option<f64>,
    #[serde(default = "default_one")]
    pub number_of_speeds: u8,
    /// The speed-control mode the input declared, when it stated one.
    ///
    /// `None` (the serde default) keeps the established count-derived
    /// derivation: mini-split heaters and coolers default to
    /// `VariableSpeedIdeal`, while their non-mini-split counterparts map
    /// stage count to the historic control mode. An explicit value is honored
    /// by both heater and cooler families, so HPXML `<CompressorType>` reaches
    /// the equipment unchanged. Fixed-stage modes must agree with
    /// `number_of_speeds` and
    /// every per-stage table or the owning config's `validate` refuses the
    /// config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed_control_mode: Option<SpeedControlMode>,
    #[serde(default)]
    pub is_mini_split: bool,
    /// Explicit physical compressor-pair identifier shared by a heat pump's
    /// heater and cooler. Used to wire the crankcase companion interlock
    /// between the two sides without inferring pairing from positions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compressor_pair_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shr: Option<f64>,
    /// Explicit part-load-factor cycling degradation coefficient (PLF Cd).
    ///
    /// The heat-pump cooler maps this onto its `CentralAirConditionerConfig`,
    /// so an ISO 16358-1 fixed-speed `CSPF` rating can carry `C_D = 0.25`
    /// without disturbing the Winkler startup ramp Cd. Must be a finite
    /// fraction in `[0.0, 1.0]` when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plf_cd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fan_power_w: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fan_power_w_per_cfm: Option<f64>,
    #[serde(default)]
    pub airflow_m3_s_per_w: Option<f64>,
    /// Shared blower design airflow [m^3/s]. Defaults to the unit's own
    /// maximum primary-stage airflow when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub design_airflow_m3_s: Option<f64>,
    #[serde(default)]
    pub setpoint: HvacSetpointConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hysteresis_c: Option<f64>,
    #[serde(default)]
    pub duct: DuctConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub biquadratic_x1_min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub biquadratic_x1_max: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub biquadratic_x2_min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub biquadratic_x2_max: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ff_min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ff_max: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plf_min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plf_max: Option<f64>,
    /// Per-stage capacity biquadratic coefficients, as a flat list of
    /// 6-element curves (`[[a,b,c,d,e,f], ...]`), lowest stage first. The
    /// legacy resolver field the shared split-key loader reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity_biquadratic_coeffs: Option<String>,
    /// Per-stage EIR biquadratic coefficients, one curve per speed stage;
    /// must pair with [`Self::capacity_biquadratic_coeffs`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eir_biquadratic_coeffs: Option<String>,
    /// Per-stage EIR part-load-ratio quadratic coefficients, as a flat list
    /// of 3-element curves, lowest stage first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eir_plr_coefficients: Option<String>,
    /// Per-stage capacity flow-fraction quadratic coefficients, as a flat
    /// list of 3-element curves. One entry broadcasts across every stage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cap_ff_coeffs: Option<String>,
    /// Per-stage EIR flow-fraction quadratic coefficients, as a flat list of
    /// 3-element curves. One entry broadcasts across every stage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eir_ff_coeffs: Option<String>,
    /// Typed performance-curve set: temperature, flow-fraction and part-load
    /// curves plus their declared bounds and rated anchor. Mutually exclusive
    /// with the legacy coefficient strings above; the init refuses a config
    /// that declares both. Forwarded to the cooler mappers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub curves: Option<super::curve_config::HvacCurveSetConfig>,
    /// The secondary fan and circulation pump motor reactive power factor
    /// overrides. `fan` applies to every heat pump; `pump` is allowed only
    /// on ground- and water-source units (the init refuses `pump` on an
    /// air-source or mini-split unit).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary_pf: Option<super::core_config::SecondaryMotorPfConfig>,
    /// Minimum compressor speed as a fraction of rated capacity for mini-split heat
    /// pumps, as declared by the input (HPXML `MinimumCapacity` / HeatingCapacity).
    /// `None` (the serde default) means undeclared: the mini-split heater takes
    /// OCHRE's default stage table (`MSHP_DEFAULT_STAGE_RATIOS`). A declared value,
    /// including 0.25, keeps the even stage family from that fraction as the
    /// explicit override. EnergyPlus sets minimum compressor capacity via the ratio
    /// of Speed 1 to Speed N `Gross Rated Heating Capacity` fields in
    /// `Coil:Heating:DX:MultiSpeed` — there is no single "minimum fraction" parameter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_compressor_fraction: Option<f64>,
    /// Fractional EIR reduction at part load: `eir[i] = rated_eir * (1 - benefit * (1 - frac[i]))`.
    /// Default `None` = 0.0 (constant EIR, current behavior). Values of 0.1–0.2 are typical
    /// for inverter compressors where COP improves at lower compressor speeds due to reduced
    /// pressure ratio (AHRI 210/240 variable-speed test procedure).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eir_part_load_benefit: Option<f64>,
    /// Number of discrete electric-resistance backup heating stages.
    /// Residential ER backup is typically a single binary element (1 stage) or
    /// 2–3 sequenced strips activated by an outdoor thermostat (ASHRAE HVAC Systems
    /// and Equipment 2020 Ch.9). Each stage is an on/off resistive element; there is
    /// no continuous modulation within a stage. Valid range: 1–4.
    /// AHRI 210/240 rates supplemental ER at nominal capacity, consistent with
    /// discrete staged operation rather than modulation.
    #[serde(default = "default_one")]
    pub er_stages: u8,
    /// Refrigerant charge defect ratio `(InstalledCharge - DesignCharge) / DesignCharge`.
    /// Applied multiplicatively to all rated capacity and EIR values during equipment init.
    /// Correction factors: ANSI/RESNET/ACCA 310-2020.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charge_defect_ratio: Option<f64>,

    // ── Ground-loop circulation pump (GSHP only) ───
    /// Vertical borehole loop depth (m). Default 60 m (≈200 ft), typical for
    /// residential vertical ground loops.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pump_loop_depth_m: Option<f64>,
    /// Inner diameter of the HDPE U-bend pipe (m). Default 0.025 m (1″ nominal
    /// SDR11 pipe, ≈ 0.027 m OD, ≈ 0.022 m ID — HARES default rounds to 0.025).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pump_pipe_diameter_m: Option<f64>,
    /// Design volumetric flow rate through the circulation loop [m³/s].
    /// Default 0.00019 m³/s (≈3 US GPM per borehole), sized for a single
    /// borehole at 3 GPM/ton for a 1‑ton system. Scale for multi‑ton or
    /// multi‑borehole installations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pump_flow_rate_m3_per_s: Option<f64>,
    /// Hydraulic‑to‑shaft efficiency of the circulator pump [-].
    /// Default 0.35, typical for small wet‑rotor circulators at design point.
    /// Combined wire‑to‑water efficiency = `pump_efficiency * pump_motor_efficiency`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pump_efficiency: Option<f64>,
    /// Electrical‑to‑shaft efficiency of the pump motor [-].
    /// Default 0.40, typical for PSC fractional‑HP motors. ECM motors reach
    /// 0.70–0.85; set accordingly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pump_motor_efficiency: Option<f64>,
    /// Additional head loss beyond the borehole loop (m), covering the
    /// water‑to‑refrigerant heat exchanger, distribution headers, isolation
    /// valves, and strainer. Default 3.0 m for a typical residential 4‑ton
    /// brazed‑plate HX per ASHRAE HVAC Systems & Equipment 2020 Ch.9 Table 7.
    /// Set to 0.0 for borehole‑loop‑only head loss.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pump_system_head_loss_m: Option<f64>,

    // ── Water-source heat pump entering water temperature ───
    /// Entering water temperature [°C] for water-source (water-loop-to-air,
    /// water-to-air) heat pumps. Default 10°C (typical US groundwater temperature).
    /// For water-loop applications (boiler/condenser loop), 20–30°C is typical.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enter_water_temp_c: Option<f64>,

    // ── Borehole heat exchanger (GSHP) ───
    /// Vertical borehole depth (m). Default 60 m.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub borehole_depth_m: Option<f64>,
    /// Borehole radius (m). Default 0.0762 m (3″ radius, 6″ borehole).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub borehole_radius_m: Option<f64>,
    /// Center-to-center U-tube shank spacing (m). Default 0.062 m.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub borehole_shank_spacing_m: Option<f64>,
    /// Number of boreholes in the field. Default 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number_of_boreholes: Option<u32>,
    /// Soil thermal conductivity [W/(m·K)]. Default 2.0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub borehole_soil_conductivity_w_per_m_k: Option<f64>,
    /// Soil thermal diffusivity [m²/day]. Default 0.05 m²/day
    /// (DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY in hares-physics::ground).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub borehole_soil_diffusivity_m2_per_day: Option<f64>,
    /// Grout (backfill) thermal conductivity [W/(m·K)]. Default 0.73.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub borehole_grout_conductivity_w_per_m_k: Option<f64>,
    /// HDPE U-tube pipe outer radius (m). Default 0.01335 m.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub borehole_pipe_outer_radius_m: Option<f64>,
    /// HDPE U-tube pipe inner radius (m). Default 0.01085 m.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub borehole_pipe_inner_radius_m: Option<f64>,
    /// HDPE pipe thermal conductivity [W/(m·K)]. Default 0.40.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub borehole_pipe_conductivity_w_per_m_k: Option<f64>,
}

impl Default for HeatPumpCommonConfig {
    fn default() -> Self {
        Self {
            equipment_id: None,
            zone_id: None,
            heating_capacity_w: None,
            heating_eir: None,
            stage_heating_capacities_w: None,
            stage_heating_eirs: None,
            backup_fuel: None,
            backup_capacity_w: None,
            backup_eir: None,
            fraction_heating_load_served: None,
            cooling_capacity_w: None,
            cooling_eir: None,
            stage_cooling_capacities_w: None,
            stage_cooling_eirs: None,
            fraction_cooling_load_served: None,
            number_of_speeds: 1,
            speed_control_mode: None,
            is_mini_split: false,
            compressor_pair_id: None,
            shr: None,
            plf_cd: None,
            fan_power_w: None,
            fan_power_w_per_cfm: None,
            airflow_m3_s_per_w: None,
            design_airflow_m3_s: None,
            setpoint: HvacSetpointConfig::default(),
            hysteresis_c: None,
            duct: DuctConfig::default(),
            biquadratic_x1_min: None,
            biquadratic_x1_max: None,
            biquadratic_x2_min: None,
            biquadratic_x2_max: None,
            ff_min: None,
            ff_max: None,
            plf_min: None,
            plf_max: None,
            capacity_biquadratic_coeffs: None,
            eir_biquadratic_coeffs: None,
            eir_plr_coefficients: None,
            cap_ff_coeffs: None,
            eir_ff_coeffs: None,
            curves: None,
            secondary_pf: None,
            min_compressor_fraction: None,
            eir_part_load_benefit: None,
            er_stages: 1,
            charge_defect_ratio: None,
            pump_loop_depth_m: None,
            pump_pipe_diameter_m: None,
            pump_flow_rate_m3_per_s: None,
            pump_efficiency: None,
            pump_motor_efficiency: None,
            pump_system_head_loss_m: None,
            enter_water_temp_c: None,
            borehole_depth_m: None,
            borehole_radius_m: None,
            borehole_shank_spacing_m: None,
            number_of_boreholes: None,
            borehole_soil_conductivity_w_per_m_k: None,
            borehole_soil_diffusivity_m2_per_day: None,
            borehole_grout_conductivity_w_per_m_k: None,
            borehole_pipe_outer_radius_m: None,
            borehole_pipe_inner_radius_m: None,
            borehole_pipe_conductivity_w_per_m_k: None,
        }
    }
}

impl HeatPumpCommonConfig {
    /// Resolve the declared borehole geometry into the ground model's own
    /// input, taking [`BoreholeConfig`]'s documented defaults for every field
    /// left at `None`.
    ///
    /// One mapping for the GSHP heater's init, the GSHP cooler's init, and
    /// [`validate_borehole_fields`], so validation checks exactly the geometry
    /// the model would otherwise receive.
    pub(crate) fn borehole_config(&self) -> BoreholeConfig {
        let defaults = BoreholeConfig::default();
        BoreholeConfig {
            borehole_depth_m: self.borehole_depth_m.unwrap_or(defaults.borehole_depth_m),
            borehole_radius_m: self.borehole_radius_m.unwrap_or(defaults.borehole_radius_m),
            shank_spacing_m: self
                .borehole_shank_spacing_m
                .unwrap_or(defaults.shank_spacing_m),
            number_of_boreholes: self
                .number_of_boreholes
                .unwrap_or(defaults.number_of_boreholes),
            soil_conductivity_w_per_m_k: self
                .borehole_soil_conductivity_w_per_m_k
                .unwrap_or(defaults.soil_conductivity_w_per_m_k),
            soil_diffusivity_m2_per_day: self
                .borehole_soil_diffusivity_m2_per_day
                .unwrap_or(defaults.soil_diffusivity_m2_per_day),
            grout_conductivity_w_per_m_k: self
                .borehole_grout_conductivity_w_per_m_k
                .unwrap_or(defaults.grout_conductivity_w_per_m_k),
            pipe_outer_radius_m: self
                .borehole_pipe_outer_radius_m
                .unwrap_or(defaults.pipe_outer_radius_m),
            pipe_inner_radius_m: self
                .borehole_pipe_inner_radius_m
                .unwrap_or(defaults.pipe_inner_radius_m),
            pipe_conductivity_w_per_m_k: self
                .borehole_pipe_conductivity_w_per_m_k
                .unwrap_or(defaults.pipe_conductivity_w_per_m_k),
        }
    }
}

/// Reject blank explicit compressor-pair identifiers.
fn validate_compressor_pair_id(
    common: &HeatPumpCommonConfig,
    config_name: &str,
) -> crate::Result<()> {
    if let Some(id) = &common.compressor_pair_id
        && id.trim().is_empty()
    {
        return Err(hares_types::HaresError::Equipment(format!(
            "{config_name}: compressor_pair_id must not be empty or whitespace-only"
        )));
    }
    Ok(())
}

fn validate_crankcase_fields(
    config_name: &str,
    crankcase_heater_w: Option<f64>,
    crankcase_heater_threshold_c: Option<f64>,
    crankcase_capacity_curve_coeffs: Option<[f64; 3]>,
) -> crate::Result<()> {
    use hares_types::HaresError;
    if let Some(v) = crankcase_heater_w
        && (!v.is_finite() || v < 0.0)
    {
        return Err(HaresError::Equipment(format!(
            "{config_name}: crankcase_heater_w must be finite and >= 0, got {v}"
        )));
    }
    if let Some(v) = crankcase_heater_threshold_c
        && !v.is_finite()
    {
        return Err(HaresError::Equipment(format!(
            "{config_name}: crankcase_heater_threshold_c must be finite, got {v}"
        )));
    }
    if let Some(coeffs) = crankcase_capacity_curve_coeffs
        && coeffs.iter().any(|v| !v.is_finite())
    {
        return Err(HaresError::Equipment(format!(
            "{config_name}: crankcase_capacity_curve_coeffs must be finite"
        )));
    }
    Ok(())
}

/// Validate the borehole geometry shared by heating and cooling equipment.
/// Invalid geometry otherwise reaches the g-function and multipole equations,
/// where it can produce non-finite entering-water temperatures. The field
/// names in the errors are the configuration's own, not the resolved model's.
fn validate_borehole_fields(common: &HeatPumpCommonConfig, config_name: &str) -> crate::Result<()> {
    use hares_types::HaresError;

    let resolved = common.borehole_config();
    for (field, value) in [
        ("borehole_depth_m", resolved.borehole_depth_m),
        ("borehole_radius_m", resolved.borehole_radius_m),
        ("borehole_shank_spacing_m", resolved.shank_spacing_m),
        (
            "borehole_soil_conductivity_w_per_m_k",
            resolved.soil_conductivity_w_per_m_k,
        ),
        (
            "borehole_soil_diffusivity_m2_per_day",
            resolved.soil_diffusivity_m2_per_day,
        ),
        (
            "borehole_grout_conductivity_w_per_m_k",
            resolved.grout_conductivity_w_per_m_k,
        ),
        ("borehole_pipe_outer_radius_m", resolved.pipe_outer_radius_m),
        ("borehole_pipe_inner_radius_m", resolved.pipe_inner_radius_m),
        (
            "borehole_pipe_conductivity_w_per_m_k",
            resolved.pipe_conductivity_w_per_m_k,
        ),
    ] {
        if !value.is_finite() || value <= 0.0 {
            return Err(HaresError::Equipment(format!(
                "{config_name}: {field} must be finite and positive, got {value}"
            )));
        }
    }
    if resolved.number_of_boreholes == 0 {
        return Err(HaresError::Equipment(format!(
            "{config_name}: number_of_boreholes must be positive, got 0"
        )));
    }

    let borehole_radius = resolved.borehole_radius_m;
    let pipe_outer = resolved.pipe_outer_radius_m;
    let pipe_inner = resolved.pipe_inner_radius_m;
    let shank_spacing = resolved.shank_spacing_m;
    if pipe_outer <= pipe_inner {
        return Err(HaresError::Equipment(format!(
            "{config_name}: borehole_pipe_outer_radius_m ({pipe_outer}) must exceed \
             borehole_pipe_inner_radius_m ({pipe_inner})"
        )));
    }
    if borehole_radius <= pipe_outer {
        return Err(HaresError::Equipment(format!(
            "{config_name}: borehole_radius_m ({borehole_radius}) must exceed \
             borehole_pipe_outer_radius_m ({pipe_outer})"
        )));
    }
    if shank_spacing < 2.0 * pipe_outer {
        return Err(HaresError::Equipment(format!(
            "{config_name}: borehole_shank_spacing_m ({shank_spacing}) must be at least \
             twice borehole_pipe_outer_radius_m ({pipe_outer})"
        )));
    }
    if shank_spacing / 2.0 + pipe_outer > borehole_radius {
        return Err(HaresError::Equipment(format!(
            "{config_name}: borehole_shank_spacing_m ({shank_spacing}) and \
             borehole_pipe_outer_radius_m ({pipe_outer}) must fit inside \
             borehole_radius_m ({borehole_radius})"
        )));
    }
    Ok(())
}

/// Typed configuration for heat-pump heaters (ASHP and MSHP heating side).
///
/// A mini-split with no explicit `speed_control_mode` defaults to four
/// variable-speed stages in the equipment init path, not in this struct: the
/// struct records user intent, and an explicit one- or two-stage mode keeps
/// its declared ladder.
///
/// `deny_unknown_fields` cannot sit on a flattened struct, so the trailing
/// flattened `reject_unknown_keys` catcher rejects the keys no real field
/// consumed instead (an unknown key is a deserialization error naming it).
/// The `heater_rejects_cooler_only_field_stage_shrs` and
/// `cooler_rejects_heater_only_field_hp_lockout` tests guard against key leakage
/// between heater and cooler structs.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HeatPumpHeaterConfig {
    #[serde(flatten)]
    pub common: HeatPumpCommonConfig,
    /// Heat-pump lockout below this outdoor temperature (C).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hp_lockout_temp_c: Option<f64>,
    /// Electric-resistance lockout below this outdoor temperature (C).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub er_lockout_temp_c: Option<f64>,
    /// EnergyPlus supplemental-ER upper OAT cap (C).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_oat_supplemental_c: Option<f64>,
    /// ER call threshold offset below the heating setpoint (C).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub er_setpoint_offset_c: Option<f64>,
    /// ER hard lockout duration after a setpoint raise (s).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub er_hard_lockout_time_s: Option<f64>,
    /// ER soft-lockout duration (s): the post-hard hold that keeps the
    /// backup element off while the zone temperature still rises after a
    /// setpoint raise. Defaults to the hard lockout's own value (OCHRE
    /// `HVAC.py:1216` reads `Backup Soft Lockout Time (minutes)` with the
    /// hard time as its default), and a value below the hard one clamps
    /// up to it at init - the soft stage can never shorten the hard
    /// lockout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub er_soft_lockout_time_s: Option<f64>,
    /// Heating-side sensible heat ratio. Default 1.0 (all-sensible) matching
    /// OCHRE HVAC.py:458-462 which returns SHR=1 for all heating modes.
    /// When < 1.0, a small positive latent gain is emitted during
    /// reverse-cycle defrost from indoor-coil surface moisture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heating_shr: Option<f64>,
    /// Ratio of heating capacity at 17°F (-8.33°C) to rated capacity at
    /// 47°F (8.33°C), from HPXML HeatingCapacity17F / HeatingCapacity.
    /// AHRI 210/240 H3 low-ambient rating point for ASHPs. Mutually
    /// exclusive with the `heating_capacity_retention_*` pair below.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity_ratio_at_17f: Option<f64>,
    /// Fraction of the 47°F rated heating capacity retained at
    /// `heating_capacity_retention_temp_c`, from HPXML
    /// `<HeatingCapacityRetention><Fraction>`. Requires the temperature
    /// field alongside it and is mutually exclusive with
    /// `capacity_ratio_at_17f`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heating_capacity_retention_fraction: Option<f64>,
    /// Outdoor dry-bulb (C) the `heating_capacity_retention_fraction` is
    /// declared at, from HPXML `<HeatingCapacityRetention><Temperature>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heating_capacity_retention_temp_c: Option<f64>,
    /// Crankcase heater rated power [W]. Applied as a standby load when the
    /// outdoor air is below the threshold and the shared compressor is off.
    /// Air-source heat pumps default to 50 W (ASHP) or 15 W (MSHP); ground-
    /// and water-source heat pumps disable the heater and reject explicit
    /// positive values at init.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crankcase_heater_w: Option<f64>,
    /// Crankcase heater activation threshold [C]. The heater draws power when
    /// the outdoor temperature is below this threshold and the compressor is
    /// off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crankcase_heater_threshold_c: Option<f64>,
    /// Crankcase heater capacity curve coefficients `[c0, c1, c2]` over the
    /// outdoor temperature [C].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crankcase_capacity_curve_coeffs: Option<[f64; 3]>,
    /// Defrost configuration: control mode, strategy, timing, capacity.
    /// Flattened into the same JSON namespace as heater-only fields.
    /// All fields default to the OnDemand/ReverseCycle values matching
    /// the previous `DefrostConfig::on_demand(1.0, 0.0)` hardcoded path.
    #[serde(flatten)]
    pub defrost: DefrostConfig,
    /// Rejects the keys no field above consumed: an unknown key is a
    /// deserialization error naming it, never a silent no-op.
    #[serde(flatten)]
    pub reject_unknown_keys: crate::RejectUnknownKeys,
}

impl EquipmentTypedConfig for HeatPumpHeaterConfig {
    fn equipment_type_name() -> &'static str {
        super::core_config::equipment_type_name::ASHP_HEATER
    }
}

/// The heat pump heater's fields as the input schema publishes them: the
/// flattened common's, the heater-only ones and the flattened defrost's,
/// hand-listed (a flattened struct rejects the probe without a list) and
/// pinned by the deserialisation round trip in the module's tests.
impl hares_types::DescribeFields for HeatPumpHeaterConfig {
    fn fields() -> Vec<hares_types::FieldSchema> {
        let mut schemas = crate::describe_fields::named_field_schemas::<Self>(&[
            (
                "equipment_id",
                hares_types::FieldMeta {
                    description: Some("the explicit equipment id the assembly assigns"),
                    ..Default::default()
                },
            ),
            (
                "zone_id",
                hares_types::FieldMeta {
                    description: Some("the zone the equipment sits in"),
                    ..Default::default()
                },
            ),
            (
                "heating_capacity_w",
                hares_types::FieldMeta {
                    description: Some("the rated heating capacity, watts"),
                    ..Default::default()
                },
            ),
            (
                "heating_eir",
                hares_types::FieldMeta {
                    description: Some("the heating energy input ratio"),
                    ..Default::default()
                },
            ),
            (
                "stage_heating_capacities_w",
                hares_types::FieldMeta {
                    description: Some("the per-stage heating capacities, watts"),
                    ..Default::default()
                },
            ),
            (
                "stage_heating_eirs",
                hares_types::FieldMeta {
                    description: Some("the per-stage heating energy input ratios"),
                    ..Default::default()
                },
            ),
            (
                "backup_fuel",
                hares_types::FieldMeta {
                    description: Some("the backup heating fuel"),
                    ..Default::default()
                },
            ),
            (
                "backup_capacity_w",
                hares_types::FieldMeta {
                    description: Some("the backup heating capacity, watts"),
                    ..Default::default()
                },
            ),
            (
                "backup_eir",
                hares_types::FieldMeta {
                    description: Some("the backup heating energy input ratio"),
                    ..Default::default()
                },
            ),
            (
                "fraction_heating_load_served",
                hares_types::FieldMeta {
                    description: Some("the fraction of the heating load the equipment serves"),
                    bounds: LOAD_FRACTION_BOUNDS,
                    ..Default::default()
                },
            ),
            (
                "cooling_capacity_w",
                hares_types::FieldMeta {
                    description: Some("the rated cooling capacity, watts"),
                    ..Default::default()
                },
            ),
            (
                "cooling_eir",
                hares_types::FieldMeta {
                    description: Some("the cooling energy input ratio"),
                    ..Default::default()
                },
            ),
            (
                "stage_cooling_capacities_w",
                hares_types::FieldMeta {
                    description: Some("the per-stage cooling capacities, watts"),
                    ..Default::default()
                },
            ),
            (
                "stage_cooling_eirs",
                hares_types::FieldMeta {
                    description: Some("the per-stage cooling energy input ratios"),
                    ..Default::default()
                },
            ),
            (
                "fraction_cooling_load_served",
                hares_types::FieldMeta {
                    description: Some("the fraction of the cooling load the equipment serves"),
                    bounds: LOAD_FRACTION_BOUNDS,
                    ..Default::default()
                },
            ),
            (
                "number_of_speeds",
                hares_types::FieldMeta {
                    description: Some("the number of speed stages"),
                    ..Default::default()
                },
            ),
            (
                "speed_control_mode",
                hares_types::FieldMeta {
                    description: Some("the explicit speed-control mode, when the input states one"),
                    ..Default::default()
                },
            ),
            (
                "is_mini_split",
                hares_types::FieldMeta {
                    description: Some("whether the unit is a ductless mini-split"),
                    ..Default::default()
                },
            ),
            (
                "shr",
                hares_types::FieldMeta {
                    description: Some("the sensible heat ratio"),
                    ..Default::default()
                },
            ),
            (
                "plf_cd",
                hares_types::FieldMeta {
                    description: Some(
                        "the explicit part-load-factor cycling degradation coefficient",
                    ),
                    ..Default::default()
                },
            ),
            (
                "fan_power_w",
                hares_types::FieldMeta {
                    description: Some("the fan's rated power, watts"),
                    ..Default::default()
                },
            ),
            (
                "fan_power_w_per_cfm",
                hares_types::FieldMeta {
                    description: Some("the fan power per cfm of airflow, W/cfm"),
                    ..Default::default()
                },
            ),
            (
                "airflow_m3_s_per_w",
                hares_types::FieldMeta {
                    description: Some("the explicit airflow per watt of capacity, m3/s/W"),
                    ..Default::default()
                },
            ),
            (
                "design_airflow_m3_s",
                hares_types::FieldMeta {
                    description: Some("the shared blower design airflow, m3/s"),
                    unit: Some("m3/s"),
                    ..Default::default()
                },
            ),
            (
                "setpoint",
                hares_types::FieldMeta {
                    description: Some("the thermostat setpoint configuration"),
                    ..Default::default()
                },
            ),
            (
                "hysteresis_c",
                hares_types::FieldMeta {
                    description: Some("the cycling hysteresis band, Celsius"),
                    ..Default::default()
                },
            ),
            (
                "duct",
                hares_types::FieldMeta {
                    description: Some("the duct distribution configuration"),
                    ..Default::default()
                },
            ),
            (
                "biquadratic_x1_min",
                hares_types::FieldMeta {
                    description: Some("the capacity curve's indoor-temperature lower bound"),
                    ..Default::default()
                },
            ),
            (
                "biquadratic_x1_max",
                hares_types::FieldMeta {
                    description: Some("the capacity curve's indoor-temperature upper bound"),
                    ..Default::default()
                },
            ),
            (
                "biquadratic_x2_min",
                hares_types::FieldMeta {
                    description: Some("the capacity curve's outdoor-temperature lower bound"),
                    ..Default::default()
                },
            ),
            (
                "biquadratic_x2_max",
                hares_types::FieldMeta {
                    description: Some("the capacity curve's outdoor-temperature upper bound"),
                    ..Default::default()
                },
            ),
            (
                "ff_min",
                hares_types::FieldMeta {
                    description: Some("the flow-fraction curve's lower bound"),
                    ..Default::default()
                },
            ),
            (
                "ff_max",
                hares_types::FieldMeta {
                    description: Some("the flow-fraction curve's upper bound"),
                    ..Default::default()
                },
            ),
            (
                "plf_min",
                hares_types::FieldMeta {
                    description: Some("the part-load factor's lower bound"),
                    ..Default::default()
                },
            ),
            (
                "plf_max",
                hares_types::FieldMeta {
                    description: Some("the part-load factor's upper bound"),
                    ..Default::default()
                },
            ),
            (
                "capacity_biquadratic_coeffs",
                hares_types::FieldMeta {
                    description: Some(
                        "the per-stage capacity biquadratic coefficients, \
                         a flat list of 6-element curves",
                    ),
                    ..Default::default()
                },
            ),
            (
                "eir_biquadratic_coeffs",
                hares_types::FieldMeta {
                    description: Some(
                        "the per-stage EIR biquadratic coefficients, \
                         a flat list of 6-element curves",
                    ),
                    ..Default::default()
                },
            ),
            (
                "eir_plr_coefficients",
                hares_types::FieldMeta {
                    description: Some(
                        "the per-stage EIR part-load-ratio quadratic coefficients, \
                         a flat list of 3-element curves",
                    ),
                    ..Default::default()
                },
            ),
            (
                "cap_ff_coeffs",
                hares_types::FieldMeta {
                    description: Some(
                        "the per-stage capacity flow-fraction quadratic coefficients, \
                         a flat list of 3-element curves",
                    ),
                    ..Default::default()
                },
            ),
            (
                "eir_ff_coeffs",
                hares_types::FieldMeta {
                    description: Some(
                        "the per-stage EIR flow-fraction quadratic coefficients, \
                         a flat list of 3-element curves",
                    ),
                    ..Default::default()
                },
            ),
            (
                "min_compressor_fraction",
                hares_types::FieldMeta {
                    description: Some("the compressor's minimum modulation fraction"),
                    ..Default::default()
                },
            ),
            (
                "eir_part_load_benefit",
                hares_types::FieldMeta {
                    description: Some("the part-load EIR benefit"),
                    ..Default::default()
                },
            ),
            (
                "er_stages",
                hares_types::FieldMeta {
                    description: Some("the electric-resistance backup's stages"),
                    ..Default::default()
                },
            ),
            (
                "charge_defect_ratio",
                hares_types::FieldMeta {
                    description: Some("the refrigerant charge defect ratio"),
                    ..Default::default()
                },
            ),
            (
                "pump_loop_depth_m",
                hares_types::FieldMeta {
                    description: Some("the ground loop's depth, metres"),
                    ..Default::default()
                },
            ),
            (
                "pump_pipe_diameter_m",
                hares_types::FieldMeta {
                    description: Some("the ground loop's pipe diameter, metres"),
                    ..Default::default()
                },
            ),
            (
                "pump_flow_rate_m3_per_s",
                hares_types::FieldMeta {
                    description: Some("the ground loop's flow rate, m3/s"),
                    ..Default::default()
                },
            ),
            (
                "pump_efficiency",
                hares_types::FieldMeta {
                    description: Some("the circulation pump's efficiency"),
                    ..Default::default()
                },
            ),
            (
                "pump_motor_efficiency",
                hares_types::FieldMeta {
                    description: Some("the pump motor's efficiency"),
                    ..Default::default()
                },
            ),
            (
                "pump_system_head_loss_m",
                hares_types::FieldMeta {
                    description: Some("the pump system's head loss, metres"),
                    ..Default::default()
                },
            ),
            (
                "enter_water_temp_c",
                hares_types::FieldMeta {
                    description: Some("the ground loop's entering water temperature, Celsius"),
                    ..Default::default()
                },
            ),
            (
                "borehole_depth_m",
                hares_types::FieldMeta {
                    description: Some("the borehole's depth, metres"),
                    ..Default::default()
                },
            ),
            (
                "borehole_radius_m",
                hares_types::FieldMeta {
                    description: Some("the borehole's radius, metres"),
                    ..Default::default()
                },
            ),
            (
                "borehole_shank_spacing_m",
                hares_types::FieldMeta {
                    description: Some("the borehole's shank spacing, metres"),
                    ..Default::default()
                },
            ),
            (
                "number_of_boreholes",
                hares_types::FieldMeta {
                    description: Some("the borefield's borehole count"),
                    ..Default::default()
                },
            ),
            (
                "borehole_soil_conductivity_w_per_m_k",
                hares_types::FieldMeta {
                    description: Some("the soil's thermal conductivity, W/m K"),
                    ..Default::default()
                },
            ),
            (
                "borehole_soil_diffusivity_m2_per_day",
                hares_types::FieldMeta {
                    description: Some("the soil's thermal diffusivity, m2/day"),
                    ..Default::default()
                },
            ),
            (
                "borehole_grout_conductivity_w_per_m_k",
                hares_types::FieldMeta {
                    description: Some("the grout's thermal conductivity, W/m K"),
                    ..Default::default()
                },
            ),
            (
                "borehole_pipe_outer_radius_m",
                hares_types::FieldMeta {
                    description: Some("the U-tube's outer radius, metres"),
                    ..Default::default()
                },
            ),
            (
                "borehole_pipe_inner_radius_m",
                hares_types::FieldMeta {
                    description: Some("the U-tube's inner radius, metres"),
                    ..Default::default()
                },
            ),
            (
                "borehole_pipe_conductivity_w_per_m_k",
                hares_types::FieldMeta {
                    description: Some("the pipe's thermal conductivity, W/m K"),
                    ..Default::default()
                },
            ),
            (
                "hp_lockout_temp_c",
                hares_types::FieldMeta {
                    description: Some("the heat pump's lockout outdoor temperature, Celsius"),
                    ..Default::default()
                },
            ),
            (
                "er_lockout_temp_c",
                hares_types::FieldMeta {
                    description: Some(
                        "the electric-resistance backup's lockout temperature, Celsius",
                    ),
                    ..Default::default()
                },
            ),
            (
                "max_oat_supplemental_c",
                hares_types::FieldMeta {
                    description: Some("the supplemental ER's outdoor-temperature cap, Celsius"),
                    ..Default::default()
                },
            ),
            (
                "er_setpoint_offset_c",
                hares_types::FieldMeta {
                    description: Some("the ER call threshold below the heating setpoint, Celsius"),
                    ..Default::default()
                },
            ),
            (
                "er_hard_lockout_time_s",
                hares_types::FieldMeta {
                    description: Some(
                        "the ER hard lockout duration after a setpoint raise, seconds",
                    ),
                    ..Default::default()
                },
            ),
            (
                "er_soft_lockout_time_s",
                hares_types::FieldMeta {
                    description: Some(
                        "the ER soft-lockout duration holding the backup off while the zone \
                         still rises after a setpoint raise, seconds, defaulting to the hard \
                         lockout's value",
                    ),
                    ..Default::default()
                },
            ),
            (
                "heating_shr",
                hares_types::FieldMeta {
                    description: Some("the heating-side sensible heat ratio"),
                    ..Default::default()
                },
            ),
            (
                "capacity_ratio_at_17f",
                hares_types::FieldMeta {
                    description: Some("the heating capacity's ratio at 17 F to its rated capacity"),
                    ..Default::default()
                },
            ),
            (
                "heating_capacity_retention_fraction",
                hares_types::FieldMeta {
                    description: Some(
                        "the fraction of the 47 F rated heating capacity retained at the \
                         declared retention temperature",
                    ),
                    ..Default::default()
                },
            ),
            (
                "heating_capacity_retention_temp_c",
                hares_types::FieldMeta {
                    description: Some(
                        "the outdoor temperature the heating capacity retention fraction is \
                         declared at, degrees Celsius",
                    ),
                    ..Default::default()
                },
            ),
            (
                "defrost_capacity_reduction_factor",
                hares_types::FieldMeta {
                    description: Some("the defrost's capacity reduction factor"),
                    ..Default::default()
                },
            ),
            (
                "defrost_power_w",
                hares_types::FieldMeta {
                    description: Some("the fixed defrost power draw, watts"),
                    ..Default::default()
                },
            ),
            (
                "defrost_control",
                hares_types::FieldMeta {
                    description: Some("the defrost control mode"),
                    ..Default::default()
                },
            ),
            (
                "defrost_strategy",
                hares_types::FieldMeta {
                    description: Some("the defrost strategy"),
                    ..Default::default()
                },
            ),
            (
                "defrost_time_fraction",
                hares_types::FieldMeta {
                    description: Some("the timed defrost's hour fraction"),
                    ..Default::default()
                },
            ),
            (
                "defrost_max_oat_c",
                hares_types::FieldMeta {
                    description: Some(
                        "the defrost activation's maximum outdoor temperature, Celsius",
                    ),
                    ..Default::default()
                },
            ),
            (
                "defrost_eir_coeffs",
                hares_types::FieldMeta {
                    description: Some("the defrost EIR curve's coefficients"),
                    ..Default::default()
                },
            ),
            (
                "resistive_defrost_capacity_w",
                hares_types::FieldMeta {
                    description: Some("the resistive defrost heater's capacity, watts"),
                    ..Default::default()
                },
            ),
            (
                "resistive_defrost_zone_fraction",
                hares_types::FieldMeta {
                    description: Some(
                        "the resistive defrost element's share of heat reaching the zone; \
                         the remainder is frost-melt loss outdoors",
                    ),
                    ..Default::default()
                },
            ),
            (
                "defrost_discrete_cycle",
                hares_types::FieldMeta {
                    description: Some(
                        "whether the discrete frost cycle resolves the defrost penalty \
                         into explicit events owning the per-step multipliers",
                    ),
                    ..Default::default()
                },
            ),
            (
                "compressor_pair_id",
                hares_types::FieldMeta {
                    description: Some(
                        "the explicit physical compressor-pair identifier shared by the \
                         paired heater and cooler",
                    ),
                    ..Default::default()
                },
            ),
            (
                "crankcase_heater_w",
                hares_types::FieldMeta {
                    description: Some("the crankcase heater's power, watts"),
                    ..Default::default()
                },
            ),
            (
                "crankcase_heater_threshold_c",
                hares_types::FieldMeta {
                    description: Some("the crankcase heater's outdoor threshold, Celsius"),
                    ..Default::default()
                },
            ),
            (
                "crankcase_capacity_curve_coeffs",
                hares_types::FieldMeta {
                    description: Some("the crankcase heater's capacity curve coefficients"),
                    ..Default::default()
                },
            ),
            (
                "curves",
                hares_types::FieldMeta {
                    description: Some(
                        "the typed performance-curve set: per-stage temperature, \
                         flow-fraction and part-load curves with their bounds and \
                         rated anchor",
                    ),
                    ..Default::default()
                },
            ),
            (
                "secondary_pf",
                hares_types::FieldMeta {
                    description: Some(
                        "the fan and circulation pump motor reactive power factor overrides",
                    ),
                    ..Default::default()
                },
            ),
        ]);
        crate::describe_fields::patch_object_field(&mut schemas, "curves");
        crate::describe_fields::patch_object_field(&mut schemas, "secondary_pf");
        crate::describe_fields::patch_field_type(
            &mut schemas,
            "compressor_pair_id",
            hares_types::ValueType::String,
        );
        schemas
    }
}

/// The heat pump cooler's fields, the common's plus the cooler-only ones.
impl hares_types::DescribeFields for HeatPumpCoolerConfig {
    fn fields() -> Vec<hares_types::FieldSchema> {
        let mut schemas = crate::describe_fields::named_field_schemas::<Self>(&[
            (
                "equipment_id",
                hares_types::FieldMeta {
                    description: Some("the explicit equipment id the assembly assigns"),
                    ..Default::default()
                },
            ),
            (
                "zone_id",
                hares_types::FieldMeta {
                    description: Some("the zone the equipment sits in"),
                    ..Default::default()
                },
            ),
            (
                "heating_capacity_w",
                hares_types::FieldMeta {
                    description: Some("the rated heating capacity, watts"),
                    ..Default::default()
                },
            ),
            (
                "heating_eir",
                hares_types::FieldMeta {
                    description: Some("the heating energy input ratio"),
                    ..Default::default()
                },
            ),
            (
                "stage_heating_capacities_w",
                hares_types::FieldMeta {
                    description: Some("the per-stage heating capacities, watts"),
                    ..Default::default()
                },
            ),
            (
                "stage_heating_eirs",
                hares_types::FieldMeta {
                    description: Some("the per-stage heating energy input ratios"),
                    ..Default::default()
                },
            ),
            (
                "backup_fuel",
                hares_types::FieldMeta {
                    description: Some("the backup heating fuel"),
                    ..Default::default()
                },
            ),
            (
                "backup_capacity_w",
                hares_types::FieldMeta {
                    description: Some("the backup heating capacity, watts"),
                    ..Default::default()
                },
            ),
            (
                "backup_eir",
                hares_types::FieldMeta {
                    description: Some("the backup heating energy input ratio"),
                    ..Default::default()
                },
            ),
            (
                "fraction_heating_load_served",
                hares_types::FieldMeta {
                    description: Some("the fraction of the heating load the equipment serves"),
                    bounds: LOAD_FRACTION_BOUNDS,
                    ..Default::default()
                },
            ),
            (
                "cooling_capacity_w",
                hares_types::FieldMeta {
                    description: Some("the rated cooling capacity, watts"),
                    ..Default::default()
                },
            ),
            (
                "cooling_eir",
                hares_types::FieldMeta {
                    description: Some("the cooling energy input ratio"),
                    ..Default::default()
                },
            ),
            (
                "stage_cooling_capacities_w",
                hares_types::FieldMeta {
                    description: Some("the per-stage cooling capacities, watts"),
                    ..Default::default()
                },
            ),
            (
                "stage_cooling_eirs",
                hares_types::FieldMeta {
                    description: Some("the per-stage cooling energy input ratios"),
                    ..Default::default()
                },
            ),
            (
                "fraction_cooling_load_served",
                hares_types::FieldMeta {
                    description: Some("the fraction of the cooling load the equipment serves"),
                    bounds: LOAD_FRACTION_BOUNDS,
                    ..Default::default()
                },
            ),
            (
                "number_of_speeds",
                hares_types::FieldMeta {
                    description: Some("the number of speed stages"),
                    ..Default::default()
                },
            ),
            (
                "speed_control_mode",
                hares_types::FieldMeta {
                    description: Some("the explicit speed-control mode, when the input states one"),
                    ..Default::default()
                },
            ),
            (
                "is_mini_split",
                hares_types::FieldMeta {
                    description: Some("whether the unit is a ductless mini-split"),
                    ..Default::default()
                },
            ),
            (
                "shr",
                hares_types::FieldMeta {
                    description: Some("the sensible heat ratio"),
                    ..Default::default()
                },
            ),
            (
                "plf_cd",
                hares_types::FieldMeta {
                    description: Some(
                        "the explicit part-load-factor cycling degradation coefficient",
                    ),
                    ..Default::default()
                },
            ),
            (
                "fan_power_w",
                hares_types::FieldMeta {
                    description: Some("the fan's rated power, watts"),
                    ..Default::default()
                },
            ),
            (
                "fan_power_w_per_cfm",
                hares_types::FieldMeta {
                    description: Some("the fan power per cfm of airflow, W/cfm"),
                    ..Default::default()
                },
            ),
            (
                "airflow_m3_s_per_w",
                hares_types::FieldMeta {
                    description: Some("the explicit airflow per watt of capacity, m3/s/W"),
                    ..Default::default()
                },
            ),
            (
                "design_airflow_m3_s",
                hares_types::FieldMeta {
                    description: Some("the shared blower design airflow, m3/s"),
                    unit: Some("m3/s"),
                    ..Default::default()
                },
            ),
            (
                "setpoint",
                hares_types::FieldMeta {
                    description: Some("the thermostat setpoint configuration"),
                    ..Default::default()
                },
            ),
            (
                "hysteresis_c",
                hares_types::FieldMeta {
                    description: Some("the cycling hysteresis band, Celsius"),
                    ..Default::default()
                },
            ),
            (
                "duct",
                hares_types::FieldMeta {
                    description: Some("the duct distribution configuration"),
                    ..Default::default()
                },
            ),
            (
                "biquadratic_x1_min",
                hares_types::FieldMeta {
                    description: Some("the capacity curve's indoor-temperature lower bound"),
                    ..Default::default()
                },
            ),
            (
                "biquadratic_x1_max",
                hares_types::FieldMeta {
                    description: Some("the capacity curve's indoor-temperature upper bound"),
                    ..Default::default()
                },
            ),
            (
                "biquadratic_x2_min",
                hares_types::FieldMeta {
                    description: Some("the capacity curve's outdoor-temperature lower bound"),
                    ..Default::default()
                },
            ),
            (
                "biquadratic_x2_max",
                hares_types::FieldMeta {
                    description: Some("the capacity curve's outdoor-temperature upper bound"),
                    ..Default::default()
                },
            ),
            (
                "ff_min",
                hares_types::FieldMeta {
                    description: Some("the flow-fraction curve's lower bound"),
                    ..Default::default()
                },
            ),
            (
                "ff_max",
                hares_types::FieldMeta {
                    description: Some("the flow-fraction curve's upper bound"),
                    ..Default::default()
                },
            ),
            (
                "plf_min",
                hares_types::FieldMeta {
                    description: Some("the part-load factor's lower bound"),
                    ..Default::default()
                },
            ),
            (
                "plf_max",
                hares_types::FieldMeta {
                    description: Some("the part-load factor's upper bound"),
                    ..Default::default()
                },
            ),
            (
                "capacity_biquadratic_coeffs",
                hares_types::FieldMeta {
                    description: Some(
                        "the per-stage capacity biquadratic coefficients, \
                         a flat list of 6-element curves",
                    ),
                    ..Default::default()
                },
            ),
            (
                "eir_biquadratic_coeffs",
                hares_types::FieldMeta {
                    description: Some(
                        "the per-stage EIR biquadratic coefficients, \
                         a flat list of 6-element curves",
                    ),
                    ..Default::default()
                },
            ),
            (
                "eir_plr_coefficients",
                hares_types::FieldMeta {
                    description: Some(
                        "the per-stage EIR part-load-ratio quadratic coefficients, \
                         a flat list of 3-element curves",
                    ),
                    ..Default::default()
                },
            ),
            (
                "cap_ff_coeffs",
                hares_types::FieldMeta {
                    description: Some(
                        "the per-stage capacity flow-fraction quadratic coefficients, \
                         a flat list of 3-element curves",
                    ),
                    ..Default::default()
                },
            ),
            (
                "eir_ff_coeffs",
                hares_types::FieldMeta {
                    description: Some(
                        "the per-stage EIR flow-fraction quadratic coefficients, \
                         a flat list of 3-element curves",
                    ),
                    ..Default::default()
                },
            ),
            (
                "min_compressor_fraction",
                hares_types::FieldMeta {
                    description: Some("the compressor's minimum modulation fraction"),
                    ..Default::default()
                },
            ),
            (
                "eir_part_load_benefit",
                hares_types::FieldMeta {
                    description: Some("the part-load EIR benefit"),
                    ..Default::default()
                },
            ),
            (
                "er_stages",
                hares_types::FieldMeta {
                    description: Some("the electric-resistance backup's stages"),
                    ..Default::default()
                },
            ),
            (
                "charge_defect_ratio",
                hares_types::FieldMeta {
                    description: Some("the refrigerant charge defect ratio"),
                    ..Default::default()
                },
            ),
            (
                "pump_loop_depth_m",
                hares_types::FieldMeta {
                    description: Some("the ground loop's depth, metres"),
                    ..Default::default()
                },
            ),
            (
                "pump_pipe_diameter_m",
                hares_types::FieldMeta {
                    description: Some("the ground loop's pipe diameter, metres"),
                    ..Default::default()
                },
            ),
            (
                "pump_flow_rate_m3_per_s",
                hares_types::FieldMeta {
                    description: Some("the ground loop's flow rate, m3/s"),
                    ..Default::default()
                },
            ),
            (
                "pump_efficiency",
                hares_types::FieldMeta {
                    description: Some("the circulation pump's efficiency"),
                    ..Default::default()
                },
            ),
            (
                "pump_motor_efficiency",
                hares_types::FieldMeta {
                    description: Some("the pump motor's efficiency"),
                    ..Default::default()
                },
            ),
            (
                "pump_system_head_loss_m",
                hares_types::FieldMeta {
                    description: Some("the pump system's head loss, metres"),
                    ..Default::default()
                },
            ),
            (
                "enter_water_temp_c",
                hares_types::FieldMeta {
                    description: Some("the ground loop's entering water temperature, Celsius"),
                    ..Default::default()
                },
            ),
            (
                "borehole_depth_m",
                hares_types::FieldMeta {
                    description: Some("the borehole's depth, metres"),
                    ..Default::default()
                },
            ),
            (
                "borehole_radius_m",
                hares_types::FieldMeta {
                    description: Some("the borehole's radius, metres"),
                    ..Default::default()
                },
            ),
            (
                "borehole_shank_spacing_m",
                hares_types::FieldMeta {
                    description: Some("the borehole's shank spacing, metres"),
                    ..Default::default()
                },
            ),
            (
                "number_of_boreholes",
                hares_types::FieldMeta {
                    description: Some("the borefield's borehole count"),
                    ..Default::default()
                },
            ),
            (
                "borehole_soil_conductivity_w_per_m_k",
                hares_types::FieldMeta {
                    description: Some("the soil's thermal conductivity, W/m K"),
                    ..Default::default()
                },
            ),
            (
                "borehole_soil_diffusivity_m2_per_day",
                hares_types::FieldMeta {
                    description: Some("the soil's thermal diffusivity, m2/day"),
                    ..Default::default()
                },
            ),
            (
                "borehole_grout_conductivity_w_per_m_k",
                hares_types::FieldMeta {
                    description: Some("the grout's thermal conductivity, W/m K"),
                    ..Default::default()
                },
            ),
            (
                "borehole_pipe_outer_radius_m",
                hares_types::FieldMeta {
                    description: Some("the U-tube's outer radius, metres"),
                    ..Default::default()
                },
            ),
            (
                "borehole_pipe_inner_radius_m",
                hares_types::FieldMeta {
                    description: Some("the U-tube's inner radius, metres"),
                    ..Default::default()
                },
            ),
            (
                "borehole_pipe_conductivity_w_per_m_k",
                hares_types::FieldMeta {
                    description: Some("the pipe's thermal conductivity, W/m K"),
                    ..Default::default()
                },
            ),
            (
                "stage_shrs",
                hares_types::FieldMeta {
                    description: Some("the per-stage sensible heat ratios"),
                    ..Default::default()
                },
            ),
            (
                "crankcase_heater_w",
                hares_types::FieldMeta {
                    description: Some("the crankcase heater's power, watts"),
                    ..Default::default()
                },
            ),
            (
                "crankcase_heater_threshold_c",
                hares_types::FieldMeta {
                    description: Some("the crankcase heater's outdoor threshold, Celsius"),
                    ..Default::default()
                },
            ),
            (
                "crankcase_capacity_curve_coeffs",
                hares_types::FieldMeta {
                    description: Some("the crankcase heater's capacity curve coefficients"),
                    ..Default::default()
                },
            ),
            (
                "compressor_pair_id",
                hares_types::FieldMeta {
                    description: Some(
                        "the explicit physical compressor-pair identifier shared by the \
                         paired heater and cooler",
                    ),
                    ..Default::default()
                },
            ),
            (
                "min_oat_cooling_c",
                hares_types::FieldMeta {
                    description: Some(
                        "the compressor's minimum outdoor temperature for cooling, Celsius",
                    ),
                    ..Default::default()
                },
            ),
            (
                "curves",
                hares_types::FieldMeta {
                    description: Some(
                        "the typed performance-curve set: per-stage temperature, \
                         flow-fraction and part-load curves with their bounds and \
                         rated anchor",
                    ),
                    ..Default::default()
                },
            ),
            (
                "secondary_pf",
                hares_types::FieldMeta {
                    description: Some(
                        "the fan and circulation pump motor reactive power factor overrides",
                    ),
                    ..Default::default()
                },
            ),
        ]);
        crate::describe_fields::patch_object_field(&mut schemas, "curves");
        crate::describe_fields::patch_object_field(&mut schemas, "secondary_pf");
        crate::describe_fields::patch_field_type(
            &mut schemas,
            "compressor_pair_id",
            hares_types::ValueType::String,
        );
        schemas
    }
}

impl HeatPumpHeaterConfig {
    /// Returns the explicit mini-split ladder's length when it has two or more
    /// stages, the generated four-speed count for other mini-splits, and the
    /// declared count for other heat pumps. An explicit `speed_control_mode`
    /// that fixes the stage count wins over the mini-split four-speed default.
    pub fn effective_number_of_speeds(&self) -> u8 {
        if let Some(n) = self
            .common
            .speed_control_mode
            .and_then(SpeedControlMode::declared_stage_count)
        {
            return n;
        }
        if self.common.is_mini_split {
            match self.common.stage_heating_capacities_w.as_deref() {
                Some(stages) if stages.len() >= 2 => stages.len().min(u8::MAX as usize) as u8,
                _ => 4,
            }
        } else {
            self.common.number_of_speeds
        }
    }

    /// The unified heating-capacity retention anchor, or `None` when the
    /// config declares neither form.
    ///
    /// `capacity_ratio_at_17f` and the `heating_capacity_retention_*` pair
    /// are two encodings of the same anchor. Exactly one form may be present:
    /// both together is a conflict, and a lone fraction or temperature is a
    /// partial declaration, both refused naming the fields. The declared
    /// anchor is domain-validated through [`CapacityRetention::validate`].
    pub fn capacity_retention(&self) -> crate::Result<Option<CapacityRetention>> {
        let conflict = || {
            hares_types::HaresError::Equipment(
                "HeatPumpHeaterConfig: capacity_ratio_at_17f conflicts with \
                 heating_capacity_retention_fraction/temp_c; declare exactly one \
                 retention form"
                    .to_string(),
            )
        };
        let partial = || {
            hares_types::HaresError::Equipment(
                "HeatPumpHeaterConfig: heating_capacity_retention_fraction and \
                 heating_capacity_retention_temp_c must be declared together"
                    .to_string(),
            )
        };
        let anchor = match (
            self.capacity_ratio_at_17f,
            self.heating_capacity_retention_fraction,
            self.heating_capacity_retention_temp_c,
        ) {
            (None, None, None) => return Ok(None),
            (Some(ratio), None, None) => CapacityRetention::at_17f(ratio),
            (None, Some(fraction), Some(temp_c)) => CapacityRetention { fraction, temp_c },
            (None, Some(_), None) | (None, None, Some(_)) => return Err(partial()),
            (Some(_), _, _) => return Err(conflict()),
        };
        anchor.validate().map_err(|e| {
            hares_types::HaresError::Equipment(format!("HeatPumpHeaterConfig: {e}"))
        })?;
        Ok(Some(anchor))
    }

    /// Validate that capacity and efficiency fields are finite and positive when present.
    pub fn validate(&self) -> crate::Result<()> {
        use hares_types::HaresError;
        validate_borehole_fields(&self.common, "HeatPumpHeaterConfig")?;
        validate_compressor_pair_id(&self.common, "HeatPumpHeaterConfig")?;
        validate_design_airflow_m3_s("HeatPumpHeaterConfig", self.common.design_airflow_m3_s)?;
        validate_crankcase_fields(
            "HeatPumpHeaterConfig",
            self.crankcase_heater_w,
            self.crankcase_heater_threshold_c,
            self.crankcase_capacity_curve_coeffs,
        )?;
        if let Some(pf) = &self.common.secondary_pf {
            pf.validate("HeatPumpHeaterConfig")?;
        }
        let check = |v: f64, field: &str| -> crate::Result<()> {
            if !v.is_finite() || v <= 0.0 {
                Err(HaresError::Equipment(format!(
                    "HeatPumpHeaterConfig: {field} must be finite and positive, got {v}"
                )))
            } else {
                Ok(())
            }
        };
        if let Some(v) = self.common.heating_capacity_w {
            check(v, "heating_capacity_w")?;
        }
        if let Some(v) = self.common.heating_eir {
            check(v, "heating_eir")?;
        }
        if let Some(v) = self.common.cooling_capacity_w {
            check(v, "cooling_capacity_w")?;
        }
        if let Some(v) = self.common.cooling_eir {
            check(v, "cooling_eir")?;
        }
        if let Some(v) = self.common.backup_capacity_w
            && (v.is_nan() || (v < 0.0 && v.is_finite()))
        {
            return Err(HaresError::Equipment(format!(
                "HeatPumpHeaterConfig: backup_capacity_w must be finite and non-negative, got {v}"
            )));
        }
        // The water-source entering water temperature must be finite: a
        // NaN becomes `SourceTemperature::Constant(NaN)` (heater.rs init)
        // and silently poisons the WSHP COP and all its energy figures.
        if let Some(t) = self.common.enter_water_temp_c
            && !t.is_finite()
        {
            return Err(HaresError::Equipment(format!(
                "HeatPumpHeaterConfig: enter_water_temp_c must be finite, got {t}"
            )));
        }
        for (name, value) in [
            (
                "heating_setpoint_c",
                self.common.setpoint.heating_setpoint_c,
            ),
            (
                "cooling_setpoint_c",
                self.common.setpoint.cooling_setpoint_c,
            ),
            ("hysteresis_c", self.common.hysteresis_c),
            ("airflow_m3_s_per_w", self.common.airflow_m3_s_per_w),
            ("hp_lockout_temp_c", self.hp_lockout_temp_c),
            ("er_lockout_temp_c", self.er_lockout_temp_c),
            ("max_oat_supplemental_c", self.max_oat_supplemental_c),
            ("er_setpoint_offset_c", self.er_setpoint_offset_c),
            ("er_hard_lockout_time_s", self.er_hard_lockout_time_s),
            ("er_soft_lockout_time_s", self.er_soft_lockout_time_s),
            ("heating_shr", self.heating_shr),
        ] {
            if let Some(v) = value
                && !v.is_finite()
            {
                return Err(HaresError::Equipment(format!(
                    "HeatPumpHeaterConfig: {name} must be finite, got {v}"
                )));
            }
        }
        if let Some(v) = self.common.hysteresis_c {
            validate_thermostat_band_c(
                ThermostatBandClass::Cycling,
                "HeatPumpHeaterConfig hysteresis_c",
                v,
            )?;
        }
        if let Some(v) = self.common.airflow_m3_s_per_w
            && v <= 0.0
        {
            return Err(HaresError::Equipment(
                "HeatPumpHeaterConfig: airflow_m3_s_per_w must be > 0".to_string(),
            ));
        }
        if let Some(v) = self.er_hard_lockout_time_s
            && v < 0.0
        {
            return Err(HaresError::Equipment(
                "HeatPumpHeaterConfig: er_hard_lockout_time_s must be >= 0".to_string(),
            ));
        }
        if let Some(v) = self.er_soft_lockout_time_s
            && v < 0.0
        {
            return Err(HaresError::Equipment(
                "HeatPumpHeaterConfig: er_soft_lockout_time_s must be >= 0".to_string(),
            ));
        }
        if let Some(v) = self.heating_shr
            && !(0.0..=1.0).contains(&v)
        {
            return Err(HaresError::Equipment(format!(
                "HeatPumpHeaterConfig: heating_shr must be in [0, 1], got {v}"
            )));
        }
        validate_plf_cd("HeatPumpHeaterConfig", self.common.plf_cd)?;
        self.common.duct.validate("HeatPumpHeaterConfig")?;
        if !self.common.is_mini_split {
            let n_speeds = self.effective_number_of_speeds() as usize;
            if n_speeds >= 2 {
                if let Some(stages) = &self.common.stage_heating_capacities_w
                    && stages.len() != n_speeds
                {
                    return Err(HaresError::Equipment(format!(
                        "HeatPumpHeaterConfig: stage_heating_capacities_w has {} elements but number_of_speeds is {}; lengths must match",
                        stages.len(),
                        n_speeds,
                    )));
                }
                if let Some(stages) = &self.common.stage_heating_eirs
                    && stages.len() != n_speeds
                {
                    return Err(HaresError::Equipment(format!(
                        "HeatPumpHeaterConfig: stage_heating_eirs has {} elements but number_of_speeds is {}; lengths must match",
                        stages.len(),
                        n_speeds,
                    )));
                }
            }
        }
        validate_speed_control_consistency(
            "HeatPumpHeaterConfig",
            self.common.speed_control_mode,
            self.common.number_of_speeds,
            &[
                (
                    "stage_heating_capacities_w",
                    self.common.stage_heating_capacities_w.as_deref(),
                ),
                (
                    "stage_heating_eirs",
                    self.common.stage_heating_eirs.as_deref(),
                ),
            ],
        )?;
        if self.common.is_mini_split
            && let Some(v) = self.common.min_compressor_fraction
            && (!v.is_finite() || !(0.1..=0.5).contains(&v))
        {
            return Err(HaresError::Equipment(format!(
                "HeatPumpHeaterConfig: min_compressor_fraction must be in [0.1, 0.5], got {v}"
            )));
        }
        if let Some(v) = self.common.eir_part_load_benefit {
            if !v.is_finite() || !(0.0..=1.0).contains(&v) {
                return Err(HaresError::Equipment(format!(
                    "HeatPumpHeaterConfig: eir_part_load_benefit must be in [0.0, 1.0], got {v}"
                )));
            }
            if v > 0.5 {
                tracing::warn!(
                    benefit = v,
                    "HeatPumpHeaterConfig: eir_part_load_benefit={v} exceeds 0.5; \
                     measured COP improvement at minimum stage vs rated is typically 30–50% \
                     for inverter compressors (AHRI 210/240, NREL field studies)"
                );
            }
        }
        if !(1..=4).contains(&self.common.er_stages) {
            return Err(HaresError::Equipment(format!(
                "HeatPumpHeaterConfig: er_stages must be in [1, 4], got {}",
                self.common.er_stages
            )));
        }
        validate_load_fraction(
            "HeatPumpHeaterConfig",
            "fraction_heating_load_served",
            self.common.fraction_heating_load_served,
        )?;
        validate_load_fraction(
            "HeatPumpHeaterConfig",
            "fraction_cooling_load_served",
            self.common.fraction_cooling_load_served,
        )?;
        self.capacity_retention()?;
        self.defrost
            .validate()
            .map_err(|e| HaresError::Equipment(format!("HeatPumpHeaterConfig: {e}")))?;
        Ok(())
    }
}

/// Typed configuration for heat-pump coolers (ASHP and MSHP cooling side).
///
/// Contains the same fields as `HeatPumpHeaterConfig` but registers under the
/// "ASHP Cooler" equipment type name so that typed configs round-trip correctly.
///
/// `deny_unknown_fields` cannot sit on a flattened struct, so the trailing
/// flattened `reject_unknown_keys` catcher rejects the keys no real field
/// consumed instead (an unknown key is a deserialization error naming it).
/// The `cooler_rejects_heater_only_field_hp_lockout` and
/// `heater_rejects_cooler_only_field_stage_shrs` tests guard against key leakage.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HeatPumpCoolerConfig {
    #[serde(flatten)]
    pub common: HeatPumpCommonConfig,
    /// Per-stage sensible heat ratios.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_shrs: Option<Vec<f64>>,
    /// Crankcase heater rated power [W]. Applied as a standby load when the
    /// compressor is off and outdoor air temperature is below the threshold.
    /// A direct cooler config defaults to 0 W so a paired heater is the sole
    /// owner; cooling-only paths supply explicit watts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crankcase_heater_w: Option<f64>,
    /// Crankcase heater activation threshold [C]. The heater draws power when
    /// OAT < this threshold and the compressor is off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crankcase_heater_threshold_c: Option<f64>,
    /// Crankcase heater capacity curve coefficients `[c0, c1, c2]` over the
    /// outdoor temperature [C].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crankcase_capacity_curve_coeffs: Option<[f64; 3]>,
    /// Minimum outdoor air temperature for cooling compressor operation [°C].
    /// Below this temperature the cooling compressor is locked out and the heat
    /// pump relies on the economizer for free cooling.
    ///
    /// Default 10.0 °C per ASHRAE 90.1-2022 §6.5.1.4 economizer changeover
    /// guidance. EnergyPlus `UnitarySystem.cc:12778` enforces this as
    /// `OutsideDryBulbTemp > m_MinOATCompressorCooling`.
    #[serde(default = "default_min_oat_cooling_c")]
    pub min_oat_cooling_c: f64,
    /// Rejects the keys no field above consumed: an unknown key is a
    /// deserialization error naming it, never a silent no-op.
    #[serde(flatten)]
    pub reject_unknown_keys: crate::RejectUnknownKeys,
}

fn default_min_oat_cooling_c() -> f64 {
    10.0
}

impl EquipmentTypedConfig for HeatPumpCoolerConfig {
    fn equipment_type_name() -> &'static str {
        super::core_config::equipment_type_name::ASHP_COOLER
    }
}

// Manual Default impl: f64 fields must use the same default as serde
// (10.0 °C for min_oat_cooling_c), not std::default (0.0).
impl Default for HeatPumpCoolerConfig {
    fn default() -> Self {
        Self {
            common: HeatPumpCommonConfig::default(),
            stage_shrs: None,
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            min_oat_cooling_c: default_min_oat_cooling_c(),
            reject_unknown_keys: crate::RejectUnknownKeys,
        }
    }
}

impl HeatPumpCoolerConfig {
    /// Returns the explicit mini-split ladder's length when present and
    /// non-empty, the generated four-speed count otherwise, and the declared
    /// count for other heat pumps. An explicit `speed_control_mode` that fixes
    /// the stage count wins over the mini-split four-speed default.
    pub fn effective_number_of_speeds(&self) -> u8 {
        if let Some(n) = self
            .common
            .speed_control_mode
            .and_then(SpeedControlMode::declared_stage_count)
        {
            return n;
        }
        if self.common.is_mini_split {
            self.common
                .stage_cooling_capacities_w
                .as_ref()
                .filter(|stages| !stages.is_empty())
                .map(|stages| stages.len().min(u8::MAX as usize) as u8)
                .unwrap_or(4)
        } else {
            self.common.number_of_speeds
        }
    }

    /// Cooling-side control mode derived from the typed config.
    ///
    /// An explicit `speed_control_mode` wins; otherwise mini-split coolers are
    /// modeled as continuously variable-speed equipment.
    pub fn cooling_speed_control_mode(&self) -> SpeedControlMode {
        if let Some(mode) = self.common.speed_control_mode {
            return mode;
        }
        if self.common.is_mini_split {
            return SpeedControlMode::VariableSpeedIdeal;
        }
        let n = self.effective_number_of_speeds();
        match n {
            1 => SpeedControlMode::SingleSpeed,
            2 => SpeedControlMode::TwoSpeedSetpoint,
            n if n >= 4 => SpeedControlMode::VariableSpeedIdeal,
            _ => {
                if n == 3 {
                    warn!(
                        n,
                        "3-speed cooling equipment is atypical; verify input data. \
                         Using MultiSpeedInterpolated control mode (previously mapped \
                         to SingleSpeed)."
                    );
                }
                SpeedControlMode::MultiSpeedInterpolated
            }
        }
    }

    /// Derived startup degradation coefficient for typed cooling operation.
    ///
    /// Single-speed coolers retain the generic HVAC-core default unless an explicit
    /// typed startup Cd is available upstream.
    pub fn derived_cooling_startup_cd(&self) -> Option<f64> {
        match self.cooling_speed_control_mode() {
            SpeedControlMode::VariableSpeedIdeal => Some(0.0),
            SpeedControlMode::TwoSpeedSetpoint
            | SpeedControlMode::TwoSpeedTime
            | SpeedControlMode::TwoSpeedAlternating => Some(0.11),
            SpeedControlMode::SingleSpeed | SpeedControlMode::MultiSpeedInterpolated => None,
        }
    }

    /// Validate that cooling-side fields are finite and positive when present.
    pub fn validate(&self) -> crate::Result<()> {
        use hares_types::HaresError;

        validate_borehole_fields(&self.common, "HeatPumpCoolerConfig")?;
        validate_compressor_pair_id(&self.common, "HeatPumpCoolerConfig")?;
        validate_design_airflow_m3_s("HeatPumpCoolerConfig", self.common.design_airflow_m3_s)?;
        validate_crankcase_fields(
            "HeatPumpCoolerConfig",
            self.crankcase_heater_w,
            self.crankcase_heater_threshold_c,
            self.crankcase_capacity_curve_coeffs,
        )?;
        self.common.duct.validate("HeatPumpCoolerConfig")?;
        if let Some(pf) = &self.common.secondary_pf {
            pf.validate("HeatPumpCoolerConfig")?;
        }
        let check_positive = |value: f64, field: &str| -> crate::Result<()> {
            if !value.is_finite() || value <= 0.0 {
                Err(HaresError::Equipment(format!(
                    "HeatPumpCoolerConfig: {field} must be finite and positive, got {value}"
                )))
            } else {
                Ok(())
            }
        };

        if let Some(value) = self.common.cooling_capacity_w {
            check_positive(value, "cooling_capacity_w")?;
        }
        if let Some(value) = self.common.cooling_eir {
            check_positive(value, "cooling_eir")?;
        }
        if let Some(value) = self.common.heating_capacity_w {
            check_positive(value, "heating_capacity_w")?;
        }
        if let Some(value) = self.common.heating_eir {
            check_positive(value, "heating_eir")?;
        }
        if let Some(value) = self.common.backup_capacity_w
            && (!value.is_finite() || value < 0.0)
        {
            return Err(HaresError::Equipment(format!(
                "HeatPumpCoolerConfig: backup_capacity_w must be finite and non-negative, got {value}"
            )));
        }
        // The water-source entering water temperature must be finite: a
        // NaN becomes `SourceTemperature::Constant(NaN)` (cooler.rs init)
        // and silently poisons the WSHP COP and all its energy figures —
        // the same guard the heater config's validate carries.
        if let Some(t) = self.common.enter_water_temp_c
            && !t.is_finite()
        {
            return Err(HaresError::Equipment(format!(
                "HeatPumpCoolerConfig: enter_water_temp_c must be finite, got {t}"
            )));
        }

        for (name, value) in [
            (
                "heating_setpoint_c",
                self.common.setpoint.heating_setpoint_c,
            ),
            (
                "cooling_setpoint_c",
                self.common.setpoint.cooling_setpoint_c,
            ),
            ("hysteresis_c", self.common.hysteresis_c),
            ("airflow_m3_s_per_w", self.common.airflow_m3_s_per_w),
        ] {
            if let Some(value) = value
                && !value.is_finite()
            {
                return Err(HaresError::Equipment(format!(
                    "HeatPumpCoolerConfig: {name} must be finite, got {value}"
                )));
            }
        }

        if let Some(value) = self.common.hysteresis_c {
            validate_thermostat_band_c(
                ThermostatBandClass::Cycling,
                "HeatPumpCoolerConfig hysteresis_c",
                value,
            )?;
        }
        if let Some(value) = self.common.airflow_m3_s_per_w
            && value <= 0.0
        {
            return Err(HaresError::Equipment(
                "HeatPumpCoolerConfig: airflow_m3_s_per_w must be > 0".to_string(),
            ));
        }
        validate_plf_cd("HeatPumpCoolerConfig", self.common.plf_cd)?;

        if self.common.is_mini_split
            && let Some(v) = self.common.min_compressor_fraction
            && (!v.is_finite() || !(0.1..=0.5).contains(&v))
        {
            return Err(HaresError::Equipment(format!(
                "HeatPumpCoolerConfig: min_compressor_fraction must be in [0.1, 0.5], got {v}"
            )));
        }
        validate_speed_control_consistency(
            "HeatPumpCoolerConfig",
            self.common.speed_control_mode,
            self.common.number_of_speeds,
            &[
                (
                    "stage_cooling_capacities_w",
                    self.common.stage_cooling_capacities_w.as_deref(),
                ),
                (
                    "stage_cooling_eirs",
                    self.common.stage_cooling_eirs.as_deref(),
                ),
                ("stage_shrs", self.stage_shrs.as_deref()),
            ],
        )?;
        if let Some(v) = self.common.eir_part_load_benefit {
            if !v.is_finite() || !(0.0..=1.0).contains(&v) {
                return Err(HaresError::Equipment(format!(
                    "HeatPumpCoolerConfig: eir_part_load_benefit must be in [0.0, 1.0], got {v}"
                )));
            }
            if v > 0.5 {
                tracing::warn!(
                    benefit = v,
                    "HeatPumpCoolerConfig: eir_part_load_benefit={v} exceeds 0.5; \
                     measured COP improvement at minimum stage vs rated is typically 30–50% \
                     for inverter compressors (AHRI 210/240, NREL field studies)"
                );
            }
        }

        // Compile-time invariant: min_oat_cooling_c must be within a reasonable range.
        // -10 °C to 30 °C covers all practical climates and equipment.
        if !(-10.0..=30.0).contains(&self.min_oat_cooling_c) {
            return Err(HaresError::Equipment(format!(
                "HeatPumpCoolerConfig: min_oat_cooling_c must be in [-10, 30] °C, got {}",
                self.min_oat_cooling_c
            )));
        }

        validate_load_fraction(
            "HeatPumpCoolerConfig",
            "fraction_heating_load_served",
            self.common.fraction_heating_load_served,
        )?;
        validate_load_fraction(
            "HeatPumpCoolerConfig",
            "fraction_cooling_load_served",
            self.common.fraction_cooling_load_served,
        )?;

        Ok(())
    }
}

/// Alias for `HeatPumpHeaterConfig`; prefer the full name for new code.
pub type HeatPumpConfig = HeatPumpHeaterConfig;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ConfigPayload, EquipmentConfig};

    fn typed_config<T: EquipmentTypedConfig>(config: T) -> EquipmentConfig {
        EquipmentConfig::from_typed(
            "test".to_string(),
            T::equipment_type_name().to_string(),
            config,
        )
        .unwrap()
    }

    #[test]
    fn heat_pump_heater_config_round_trips() {
        let cfg = HeatPumpHeaterConfig {
            reject_unknown_keys: crate::RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: Some(1),
                zone_id: Some(1),
                heating_capacity_w: Some(10_000.0),
                heating_eir: Some(9.0),
                stage_heating_capacities_w: Some(vec![5_000.0, 10_000.0]),
                stage_heating_eirs: Some(vec![0.28, 0.25]),
                backup_fuel: Some(FuelType::Electric),
                backup_capacity_w: Some(5_000.0),
                backup_eir: Some(1.0),
                fraction_heating_load_served: Some(1.0),
                cooling_capacity_w: Some(12_000.0),
                cooling_eir: Some(16.0),
                stage_cooling_capacities_w: Some(vec![6_000.0, 12_000.0]),
                stage_cooling_eirs: Some(vec![0.25, 0.22]),
                fraction_cooling_load_served: Some(1.0),
                number_of_speeds: 1,
                is_mini_split: true,
                shr: Some(0.75),
                fan_power_w: Some(300.0),
                fan_power_w_per_cfm: None,
                airflow_m3_s_per_w: Some(4.0e-5),
                setpoint: HvacSetpointConfig {
                    heating_setpoint_c: Some(21.0),
                    cooling_setpoint_c: Some(26.0),
                    ..Default::default()
                },
                hysteresis_c: Some(1.0),
                duct: DuctConfig::default(),
                biquadratic_x1_min: Some(12.0),
                biquadratic_x1_max: Some(24.0),
                biquadratic_x2_min: Some(18.0),
                biquadratic_x2_max: Some(46.0),
                ff_min: Some(0.6),
                ff_max: Some(1.2),
                plf_min: Some(0.7),
                plf_max: Some(1.0),
                min_compressor_fraction: Some(0.25),
                eir_part_load_benefit: None,
                er_stages: 1,
                charge_defect_ratio: None,
                ..Default::default()
            },
            hp_lockout_temp_c: Some(-17.8),
            er_lockout_temp_c: Some(4.4),
            max_oat_supplemental_c: Some(21.0),
            er_setpoint_offset_c: Some(1.6),
            er_hard_lockout_time_s: Some(600.0),
            er_soft_lockout_time_s: None,
            heating_shr: None,
            capacity_ratio_at_17f: None,
            heating_capacity_retention_fraction: None,
            heating_capacity_retention_temp_c: None,
            defrost: DefrostConfig::default(),
            crankcase_capacity_curve_coeffs: None,
            crankcase_heater_threshold_c: None,
            crankcase_heater_w: None,
        };
        let ec = typed_config(cfg.clone());
        let recovered: HeatPumpHeaterConfig = ec.typed().unwrap();
        assert!(
            (recovered.common.cooling_eir.unwrap() - cfg.common.cooling_eir.unwrap()).abs() < 1e-12
        );
        assert!(recovered.common.is_mini_split);
        assert_eq!(
            recovered.common.biquadratic_x1_min,
            cfg.common.biquadratic_x1_min
        );
        assert_eq!(recovered.common.ff_min, cfg.common.ff_min);
    }

    #[test]
    fn heat_pump_cooler_effective_control_mode_tracks_typed_intent() {
        let mut cfg = HeatPumpCoolerConfig {
            common: HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                cooling_capacity_w: Some(12_000.0),
                cooling_eir: Some(0.25),
                number_of_speeds: 2,
                ..HeatPumpCommonConfig::default()
            },
            stage_shrs: None,
            ..HeatPumpCoolerConfig::default()
        };

        assert_eq!(
            cfg.cooling_speed_control_mode(),
            SpeedControlMode::TwoSpeedSetpoint
        );
        assert_eq!(cfg.derived_cooling_startup_cd(), Some(0.11));

        cfg.common.number_of_speeds = 4;
        cfg.common.is_mini_split = true;

        assert_eq!(cfg.effective_number_of_speeds(), 4);
        assert_eq!(
            cfg.cooling_speed_control_mode(),
            SpeedControlMode::VariableSpeedIdeal
        );
        assert_eq!(cfg.derived_cooling_startup_cd(), Some(0.0));
    }

    #[test]
    fn heat_pump_cooler_config_round_trips() {
        let cfg = HeatPumpCoolerConfig {
            reject_unknown_keys: crate::RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: Some(2),
                zone_id: Some(1),
                heating_capacity_w: Some(9_000.0),
                heating_eir: Some(8.8),
                backup_capacity_w: Some(5_000.0),
                backup_eir: Some(1.0),
                fraction_heating_load_served: Some(1.0),
                cooling_capacity_w: Some(12_000.0),
                cooling_eir: Some(16.0),
                stage_cooling_capacities_w: Some(vec![6_000.0, 12_000.0]),
                stage_cooling_eirs: Some(vec![0.25, 0.22]),
                fraction_cooling_load_served: Some(1.0),
                number_of_speeds: 2,
                shr: Some(0.75),
                fan_power_w: Some(300.0),
                airflow_m3_s_per_w: Some(4.0e-5),
                setpoint: HvacSetpointConfig {
                    heating_setpoint_c: Some(21.0),
                    cooling_setpoint_c: Some(26.0),
                    ..Default::default()
                },
                hysteresis_c: Some(1.0),
                duct: DuctConfig::default(),
                biquadratic_x1_min: Some(12.0),
                biquadratic_x1_max: Some(24.0),
                biquadratic_x2_min: Some(18.0),
                biquadratic_x2_max: Some(46.0),
                ff_min: Some(0.6),
                ff_max: Some(1.2),
                plf_min: Some(0.7),
                plf_max: Some(1.0),
                ..HeatPumpCommonConfig::default()
            },
            stage_shrs: Some(vec![0.78, 0.72]),
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            min_oat_cooling_c: 10.0,
        };
        let ec =
            EquipmentConfig::from_typed("test".to_string(), "ASHP Cooler".to_string(), cfg.clone())
                .unwrap();
        let recovered: HeatPumpCoolerConfig = ec.typed().unwrap();
        assert!(
            (recovered.common.cooling_eir.unwrap() - cfg.common.cooling_eir.unwrap()).abs() < 1e-12
        );
        assert_eq!(recovered.common.number_of_speeds, 2);
        assert_eq!(recovered.stage_shrs, cfg.stage_shrs);
    }

    #[test]
    fn heat_pump_mini_split_effective_speeds() {
        let cfg = HeatPumpHeaterConfig {
            reject_unknown_keys: crate::RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                cooling_capacity_w: Some(12_000.0),
                cooling_eir: Some(16.0),
                is_mini_split: true,
                ..HeatPumpCommonConfig::default()
            },
            ..Default::default()
        };
        assert_eq!(cfg.effective_number_of_speeds(), 4);
    }

    #[test]
    fn heat_pump_number_of_speeds_defaults_to_one() {
        let json = serde_json::json!({
            "cooling_capacity_w": 12000.0,
            "cooling_eir": 16.0,
        });
        let cfg: HeatPumpHeaterConfig = serde_json::from_value(json).unwrap();
        assert_eq!(cfg.common.number_of_speeds, 1);
    }

    /// Unknown keys are rejected: the trailing flattened catcher turns any
    /// key no field consumed into a deserialization error naming it.
    #[test]
    fn heat_pump_heater_rejects_unknown_fields() {
        let data = serde_json::json!({
            "cooling_capacity_w": 12000.0,
            "cooling_eir": 16.0,
            "unknown_key": true,
        });
        let ec = EquipmentConfig::with_payload(
            "test".to_string(),
            "ASHP Heater".to_string(),
            ConfigPayload::Typed {
                type_name: "ASHP Heater".to_string(),
                version: 1,
                data,
            },
        );
        let err = ec
            .typed::<HeatPumpHeaterConfig>()
            .expect_err("unknown keys must fail deserialization");
        let msg = err.to_string();
        assert!(
            msg.contains("unknown_key"),
            "the error must name the unknown key, got: {msg}"
        );
    }

    #[test]
    fn heat_pump_heater_validate_rejects_negative_capacity() {
        let cfg = HeatPumpHeaterConfig {
            reject_unknown_keys: crate::RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                heating_capacity_w: Some(-1.0),
                ..HeatPumpCommonConfig::default()
            },
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn heat_pump_heater_capacity_retention_unifies_both_forms() {
        let none = HeatPumpHeaterConfig::default();
        assert_eq!(none.capacity_retention().unwrap(), None);

        let from_17f = HeatPumpHeaterConfig {
            capacity_ratio_at_17f: Some(0.6),
            ..Default::default()
        };
        let anchor = from_17f.capacity_retention().unwrap().unwrap();
        assert_eq!(anchor.fraction, 0.6);
        assert_eq!(anchor.temp_c, super::super::heat_pump::H3_OUTDOOR_TEMP_C);

        let from_pair = HeatPumpHeaterConfig {
            heating_capacity_retention_fraction: Some(0.425),
            heating_capacity_retention_temp_c: Some(-15.0),
            ..Default::default()
        };
        let anchor = from_pair.capacity_retention().unwrap().unwrap();
        assert_eq!(anchor.fraction, 0.425);
        assert_eq!(anchor.temp_c, -15.0);
    }

    #[test]
    fn heat_pump_heater_capacity_retention_rejects_conflict_and_partial() {
        let conflict = HeatPumpHeaterConfig {
            capacity_ratio_at_17f: Some(0.6),
            heating_capacity_retention_fraction: Some(0.5),
            heating_capacity_retention_temp_c: Some(-15.0),
            ..Default::default()
        };
        assert!(
            conflict.capacity_retention().is_err(),
            "both retention forms together must be a conflict"
        );

        let lone_fraction = HeatPumpHeaterConfig {
            heating_capacity_retention_fraction: Some(0.5),
            ..Default::default()
        };
        assert!(lone_fraction.capacity_retention().is_err());

        let lone_temperature = HeatPumpHeaterConfig {
            heating_capacity_retention_temp_c: Some(-15.0),
            ..Default::default()
        };
        assert!(lone_temperature.capacity_retention().is_err());
    }

    #[test]
    fn heat_pump_heater_capacity_retention_rejects_out_of_domain() {
        for (fraction, temp_c) in [
            (0.0, -15.0),
            (1.6, -15.0),
            (0.5, 8.0),
            (0.5, -60.0),
            (f64::NAN, -15.0),
            (0.5, f64::NAN),
        ] {
            let cfg = HeatPumpHeaterConfig {
                heating_capacity_retention_fraction: Some(fraction),
                heating_capacity_retention_temp_c: Some(temp_c),
                ..Default::default()
            };
            assert!(
                cfg.validate().is_err(),
                "({fraction}, {temp_c}) must fail validation"
            );
        }
    }

    #[test]
    fn heat_pump_heater_publishes_and_round_trips_capacity_retention() {
        use hares_types::DescribeFields;

        let cfg = HeatPumpHeaterConfig {
            heating_capacity_retention_fraction: Some(0.425),
            heating_capacity_retention_temp_c: Some(-15.0),
            ..Default::default()
        };
        let value = serde_json::to_value(&cfg).unwrap();
        let recovered: HeatPumpHeaterConfig = serde_json::from_value(value).unwrap();
        assert_eq!(recovered.heating_capacity_retention_fraction, Some(0.425));
        assert_eq!(recovered.heating_capacity_retention_temp_c, Some(-15.0));

        let names: Vec<String> = HeatPumpHeaterConfig::fields()
            .into_iter()
            .map(|field| field.name)
            .collect();
        assert!(
            names
                .iter()
                .any(|n| n == "heating_capacity_retention_fraction"),
            "the schema must publish heating_capacity_retention_fraction; got {names:?}"
        );
        assert!(
            names
                .iter()
                .any(|n| n == "heating_capacity_retention_temp_c"),
            "the schema must publish heating_capacity_retention_temp_c; got {names:?}"
        );
    }

    #[test]
    fn heat_pump_heater_config_serde_json_round_trip() {
        let cfg = HeatPumpHeaterConfig {
            reject_unknown_keys: crate::RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: Some(1),
                zone_id: Some(1),
                heating_capacity_w: Some(10_000.0),
                heating_eir: Some(9.0),
                stage_heating_capacities_w: Some(vec![5_000.0, 10_000.0]),
                stage_heating_eirs: Some(vec![0.28, 0.25]),
                backup_fuel: Some(FuelType::Electric),
                backup_capacity_w: Some(5_000.0),
                backup_eir: Some(1.0),
                fraction_heating_load_served: Some(1.0),
                cooling_capacity_w: Some(12_000.0),
                cooling_eir: Some(16.0),
                stage_cooling_capacities_w: Some(vec![6_000.0, 12_000.0]),
                stage_cooling_eirs: Some(vec![0.25, 0.22]),
                fraction_cooling_load_served: Some(1.0),
                number_of_speeds: 2,
                is_mini_split: false,
                shr: Some(0.75),
                fan_power_w: Some(300.0),
                fan_power_w_per_cfm: None,
                airflow_m3_s_per_w: Some(4.0e-5),
                setpoint: HvacSetpointConfig {
                    heating_setpoint_c: Some(21.0),
                    cooling_setpoint_c: Some(26.0),
                    ..Default::default()
                },
                hysteresis_c: Some(1.0),
                duct: DuctConfig::default(),
                biquadratic_x1_min: Some(12.0),
                biquadratic_x1_max: Some(24.0),
                biquadratic_x2_min: Some(18.0),
                biquadratic_x2_max: Some(46.0),
                ff_min: Some(0.6),
                ff_max: Some(1.2),
                plf_min: Some(0.7),
                plf_max: Some(1.0),
                min_compressor_fraction: Some(0.25),
                eir_part_load_benefit: None,
                er_stages: 1,
                charge_defect_ratio: None,
                ..Default::default()
            },
            hp_lockout_temp_c: Some(-17.8),
            er_lockout_temp_c: Some(4.4),
            max_oat_supplemental_c: Some(21.0),
            er_setpoint_offset_c: Some(1.6),
            er_hard_lockout_time_s: Some(600.0),
            er_soft_lockout_time_s: None,
            heating_shr: None,
            capacity_ratio_at_17f: None,
            heating_capacity_retention_fraction: None,
            heating_capacity_retention_temp_c: None,
            defrost: DefrostConfig::default(),
            crankcase_capacity_curve_coeffs: None,
            crankcase_heater_threshold_c: None,
            crankcase_heater_w: None,
        };
        let value = serde_json::to_value(&cfg).unwrap();
        let recovered: HeatPumpHeaterConfig = serde_json::from_value(value.clone()).unwrap();
        let reserialized = serde_json::to_value(&recovered).unwrap();
        assert_eq!(value, reserialized);
    }

    #[test]
    fn heat_pump_cooler_config_serde_json_round_trip() {
        let mut cfg = HeatPumpCoolerConfig {
            reject_unknown_keys: crate::RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: Some(2),
                zone_id: Some(1),
                heating_capacity_w: Some(9_000.0),
                heating_eir: Some(8.8),
                backup_capacity_w: Some(5_000.0),
                backup_eir: Some(1.0),
                fraction_heating_load_served: Some(1.0),
                cooling_capacity_w: Some(12_000.0),
                cooling_eir: Some(16.0),
                stage_cooling_capacities_w: Some(vec![6_000.0, 12_000.0]),
                stage_cooling_eirs: Some(vec![0.25, 0.22]),
                fraction_cooling_load_served: Some(1.0),
                number_of_speeds: 2,
                shr: Some(0.75),
                fan_power_w: Some(300.0),
                airflow_m3_s_per_w: Some(4.0e-5),
                setpoint: HvacSetpointConfig {
                    heating_setpoint_c: Some(21.0),
                    cooling_setpoint_c: Some(26.0),
                    ..Default::default()
                },
                hysteresis_c: Some(1.0),
                duct: DuctConfig::default(),
                biquadratic_x1_min: Some(12.0),
                biquadratic_x1_max: Some(24.0),
                biquadratic_x2_min: Some(18.0),
                biquadratic_x2_max: Some(46.0),
                ff_min: Some(0.6),
                ff_max: Some(1.2),
                plf_min: Some(0.7),
                plf_max: Some(1.0),
                ..HeatPumpCommonConfig::default()
            },
            stage_shrs: Some(vec![0.78, 0.72]),
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            min_oat_cooling_c: 10.0,
            crankcase_capacity_curve_coeffs: None,
        };
        cfg.common.capacity_biquadratic_coeffs =
            Some("[[1.0,0,0,0,0,0],[1.1,0,0,0,0,0]]".to_string());
        cfg.common.eir_biquadratic_coeffs = Some("[[0.3,0,0,0,0,0],[0.25,0,0,0,0,0]]".to_string());
        cfg.common.eir_plr_coefficients = Some("[0.72,0.28,0,0.8,0.2,0]".to_string());
        cfg.common.cap_ff_coeffs = Some("[[0.9,0.1,0],[1.0,0,0]]".to_string());
        cfg.common.eir_ff_coeffs = Some("[[1.0,0,0],[0.95,0.05,0]]".to_string());
        let value = serde_json::to_value(&cfg).unwrap();
        let recovered: HeatPumpCoolerConfig = serde_json::from_value(value.clone()).unwrap();
        let reserialized = serde_json::to_value(&recovered).unwrap();
        assert_eq!(value, reserialized);
    }

    // --- Regression tests for ticket 009 ---

    #[test]
    fn number_of_speeds_defaults_to_one_heater() {
        let json = serde_json::json!({ "cooling_capacity_w": 10_000.0, "cooling_eir": 16.0 });
        let cfg: HeatPumpHeaterConfig = serde_json::from_value(json).unwrap();
        assert_eq!(
            cfg.common.number_of_speeds, 1,
            "default_one() must return 1 for number_of_speeds"
        );
    }

    #[test]
    fn number_of_speeds_defaults_to_one_cooler() {
        let json = serde_json::json!({ "cooling_capacity_w": 10_000.0, "cooling_eir": 16.0 });
        let cfg: HeatPumpCoolerConfig = serde_json::from_value(json).unwrap();
        assert_eq!(
            cfg.common.number_of_speeds, 1,
            "default_one() must return 1 for number_of_speeds (cooler)"
        );
    }

    /// Cross-key leakage: the cooler-only field `stage_shrs` is an unknown
    /// key to the heater's schema and is a deserialization error naming it,
    /// never a silent drop.
    #[test]
    fn heater_rejects_cooler_only_field_stage_shrs() {
        let json = serde_json::json!({
            "cooling_capacity_w": 10_000.0,
            "cooling_eir": 16.0,
            "stage_shrs": [0.75, 0.72],
        });
        let err = serde_json::from_value::<HeatPumpHeaterConfig>(json)
            .expect_err("a cooler-only key must fail the heater's deserialization");
        assert!(
            err.to_string().contains("stage_shrs"),
            "the error must name the foreign key, got: {err}"
        );
    }

    /// Same constraint as above: heater-only field `hp_lockout_temp_c` is an
    /// unknown key to the cooler's schema and is a deserialization error
    /// naming it, never a silent drop.
    #[test]
    fn cooler_rejects_heater_only_field_hp_lockout() {
        let json = serde_json::json!({
            "cooling_capacity_w": 10_000.0,
            "cooling_eir": 16.0,
            "hp_lockout_temp_c": -17.8,
        });
        let err = serde_json::from_value::<HeatPumpCoolerConfig>(json)
            .expect_err("a heater-only key must fail the cooler's deserialization");
        assert!(
            err.to_string().contains("hp_lockout_temp_c"),
            "the error must name the foreign key, got: {err}"
        );
    }

    #[test]
    fn heat_pump_equipment_type_name_literals() {
        assert_eq!(HeatPumpHeaterConfig::equipment_type_name(), "ASHP Heater",);
        assert_eq!(HeatPumpCoolerConfig::equipment_type_name(), "ASHP Cooler",);
    }

    #[test]
    fn heat_pump_cooler_validate_rejects_min_compressor_fraction_out_of_range() {
        let mut cfg_below = HeatPumpCoolerConfig {
            reject_unknown_keys: crate::RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                cooling_capacity_w: Some(12_000.0),
                cooling_eir: Some(0.25),
                is_mini_split: true,
                min_compressor_fraction: Some(0.05),
                ..HeatPumpCommonConfig::default()
            },
            stage_shrs: None,
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            min_oat_cooling_c: 10.0,
        };
        let err = cfg_below.validate().unwrap_err();
        assert!(
            err.to_string()
                .contains("min_compressor_fraction must be in [0.1, 0.5]"),
            "cooler validation must reject min_compressor_fraction < 0.1; got: {err}",
        );

        cfg_below.common.min_compressor_fraction = Some(0.55);
        let err = cfg_below.validate().unwrap_err();
        assert!(
            err.to_string()
                .contains("min_compressor_fraction must be in [0.1, 0.5]"),
            "cooler validation must reject min_compressor_fraction > 0.5; got: {err}",
        );
    }

    #[test]
    fn heat_pump_validate_rejects_plf_cd_out_of_range() {
        let mut cooler = HeatPumpCoolerConfig {
            reject_unknown_keys: crate::RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                cooling_capacity_w: Some(12_000.0),
                cooling_eir: Some(0.25),
                ..HeatPumpCommonConfig::default()
            },
            stage_shrs: None,
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            min_oat_cooling_c: 10.0,
        };
        for bad in [-0.1, 1.5, f64::NAN, f64::INFINITY] {
            cooler.common.plf_cd = Some(bad);
            let err = cooler
                .validate()
                .expect_err("an invalid cooler plf_cd must be rejected");
            assert!(err.to_string().contains("plf_cd"), "{err}");
        }
        cooler.common.plf_cd = Some(0.25);
        cooler.validate().expect("a valid cooler plf_cd passes");

        let mut heater = HeatPumpHeaterConfig::default();
        heater.common.plf_cd = Some(1.5);
        assert!(heater.validate().is_err());
    }

    #[test]
    fn min_compressor_fraction_defaults_to_undeclared() {
        let json = serde_json::json!({
            "heating_capacity_w": 10_000.0,
            "heating_eir": 0.25,
        });
        let cfg: HeatPumpHeaterConfig = serde_json::from_value(json).unwrap();
        assert!(
            cfg.common.min_compressor_fraction.is_none(),
            "default min_compressor_fraction must be undeclared; got {:?}",
            cfg.common.min_compressor_fraction,
        );
    }

    #[test]
    fn min_compressor_fraction_declared_25_percent_round_trips() {
        // A declared 0.25 must survive as declared: it is not the undeclared
        // default. The declared value keeps the even stage family (D-020).
        let json = serde_json::json!({
            "heating_capacity_w": 10_000.0,
            "heating_eir": 0.25,
            "min_compressor_fraction": 0.25,
        });
        let cfg: HeatPumpHeaterConfig = serde_json::from_value(json).unwrap();
        assert_eq!(cfg.common.min_compressor_fraction, Some(0.25));
    }

    #[test]
    fn eir_part_load_benefit_defaults_to_none() {
        let json = serde_json::json!({
            "heating_capacity_w": 10_000.0,
            "heating_eir": 0.25,
        });
        let cfg: HeatPumpHeaterConfig = serde_json::from_value(json).unwrap();
        assert!(
            cfg.common.eir_part_load_benefit.is_none(),
            "default eir_part_load_benefit must be None; got {:?}",
            cfg.common.eir_part_load_benefit,
        );
    }

    #[test]
    fn three_speed_cooler_maps_to_multi_speed_interpolated() {
        let cfg = HeatPumpCoolerConfig {
            reject_unknown_keys: crate::RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                cooling_capacity_w: Some(12_000.0),
                cooling_eir: Some(0.25),
                number_of_speeds: 3,
                is_mini_split: false,
                ..HeatPumpCommonConfig::default()
            },
            stage_shrs: None,
            ..HeatPumpCoolerConfig::default()
        };
        assert_eq!(
            cfg.cooling_speed_control_mode(),
            SpeedControlMode::MultiSpeedInterpolated,
        );
    }

    #[test]
    fn two_speed_cooler_still_maps_to_two_speed_setpoint() {
        let cfg = HeatPumpCoolerConfig {
            reject_unknown_keys: crate::RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                cooling_capacity_w: Some(12_000.0),
                cooling_eir: Some(0.25),
                number_of_speeds: 2,
                is_mini_split: false,
                ..HeatPumpCommonConfig::default()
            },
            stage_shrs: None,
            ..HeatPumpCoolerConfig::default()
        };
        assert_eq!(
            cfg.cooling_speed_control_mode(),
            SpeedControlMode::TwoSpeedSetpoint,
        );
    }

    #[test]
    fn mini_split_cooler_still_maps_to_variable_speed_ideal() {
        let cfg = HeatPumpCoolerConfig {
            reject_unknown_keys: crate::RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                cooling_capacity_w: Some(12_000.0),
                cooling_eir: Some(0.25),
                number_of_speeds: 4,
                is_mini_split: true,
                ..HeatPumpCommonConfig::default()
            },
            stage_shrs: None,
            ..HeatPumpCoolerConfig::default()
        };
        assert_eq!(
            cfg.cooling_speed_control_mode(),
            SpeedControlMode::VariableSpeedIdeal,
        );
    }

    #[test]
    fn three_speed_mini_split_cooler_forces_variable_speed_ideal() {
        let cfg = HeatPumpCoolerConfig {
            reject_unknown_keys: crate::RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                cooling_capacity_w: Some(12_000.0),
                cooling_eir: Some(0.25),
                number_of_speeds: 3,
                is_mini_split: true,
                ..HeatPumpCommonConfig::default()
            },
            stage_shrs: None,
            ..HeatPumpCoolerConfig::default()
        };
        assert_eq!(cfg.effective_number_of_speeds(), 4);
        assert_eq!(
            cfg.cooling_speed_control_mode(),
            SpeedControlMode::VariableSpeedIdeal,
        );
    }

    #[test]
    fn heat_pump_effective_number_of_speeds_tracks_explicit_mini_split_ladder() {
        let mut heater = HeatPumpHeaterConfig {
            common: HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                is_mini_split: true,
                number_of_speeds: 1,
                ..HeatPumpCommonConfig::default()
            },
            ..HeatPumpHeaterConfig::default()
        };
        assert_eq!(heater.effective_number_of_speeds(), 4);

        // Single-entry table expands to 4 stages in heater init.
        heater.common.stage_heating_capacities_w = Some(vec![10_000.0]);
        assert_eq!(heater.effective_number_of_speeds(), 4);

        // Explicit multi-stage ladders govern the stage count directly.
        heater.common.stage_heating_capacities_w = Some(vec![4_000.0, 8_000.0]);
        assert_eq!(heater.effective_number_of_speeds(), 2);

        heater.common.stage_heating_capacities_w = Some(vec![3_000.0, 6_000.0, 9_000.0]);
        assert_eq!(heater.effective_number_of_speeds(), 3);

        // Non-mini-split uses declared number_of_speeds.
        heater.common.is_mini_split = false;
        heater.common.number_of_speeds = 2;
        assert_eq!(heater.effective_number_of_speeds(), 2);

        // Saturates at u8::MAX rather than wrapping on >255 entries.
        heater.common.is_mini_split = true;
        heater.common.stage_heating_capacities_w = Some(vec![1_000.0; 300]);
        assert_eq!(heater.effective_number_of_speeds(), u8::MAX);

        let mut cooler = HeatPumpCoolerConfig {
            common: HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                is_mini_split: true,
                stage_cooling_capacities_w: Some(vec![]),
                ..HeatPumpCommonConfig::default()
            },
            ..HeatPumpCoolerConfig::default()
        };
        assert_eq!(cooler.effective_number_of_speeds(), 4);

        cooler.common.stage_cooling_capacities_w = Some(vec![1_000.0; 300]);
        assert_eq!(cooler.effective_number_of_speeds(), u8::MAX);
    }

    /// The water-source entering water temperature must be finite: a NaN
    /// becomes `SourceTemperature::Constant(NaN)` at init and silently
    /// poisons the WSHP COP and every energy figure it feeds. The same
    /// validation class as the EV/Battery/ventilation temperature guards.
    #[test]
    fn heat_pump_configs_reject_non_finite_enter_water_temp() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut heater = HeatPumpHeaterConfig::default();
            heater.common.enter_water_temp_c = Some(bad);
            assert!(
                heater.validate().is_err(),
                "HeatPumpHeaterConfig: non-finite enter_water_temp_c ({bad}) \
                 must be rejected"
            );

            let mut cooler = HeatPumpCoolerConfig::default();
            cooler.common.enter_water_temp_c = Some(bad);
            assert!(
                cooler.validate().is_err(),
                "HeatPumpCoolerConfig: non-finite enter_water_temp_c ({bad}) \
                 must be rejected"
            );
        }

        // Boundary-legal: a physically plausible finite temperature passes
        // in both configs.
        let mut heater = HeatPumpHeaterConfig::default();
        heater.common.enter_water_temp_c = Some(20.0);
        assert!(heater.validate().is_ok());
        let mut cooler = HeatPumpCoolerConfig::default();
        cooler.common.enter_water_temp_c = Some(20.0);
        assert!(cooler.validate().is_ok());
    }

    /// Borehole inputs arrive through external equipment parameters and must
    /// fail at validation rather than poisoning the transient ground model.
    #[test]
    fn heat_pump_configs_reject_invalid_borehole_geometry() {
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let mut heater = HeatPumpHeaterConfig::default();
            heater.common.borehole_radius_m = Some(bad);
            let err = heater
                .validate()
                .expect_err("heater must reject invalid borehole_radius_m");
            assert!(
                err.to_string().contains("borehole_radius_m"),
                "heater rejected borehole_radius_m={bad} without naming it: {err}"
            );

            let mut cooler = HeatPumpCoolerConfig::default();
            cooler.common.borehole_radius_m = Some(bad);
            let err = cooler
                .validate()
                .expect_err("cooler must reject invalid borehole_radius_m");
            assert!(
                err.to_string().contains("borehole_radius_m"),
                "cooler rejected borehole_radius_m={bad} without naming it: {err}"
            );
        }

        let mut zero_count = HeatPumpHeaterConfig::default();
        zero_count.common.number_of_boreholes = Some(0);
        let err = zero_count
            .validate()
            .expect_err("zero number_of_boreholes must be rejected");
        assert!(
            err.to_string().contains("number_of_boreholes"),
            "error must name number_of_boreholes, got: {err}"
        );

        let mut reversed_pipe = HeatPumpCoolerConfig::default();
        reversed_pipe.common.borehole_pipe_outer_radius_m = Some(0.01);
        reversed_pipe.common.borehole_pipe_inner_radius_m = Some(0.02);
        let err = reversed_pipe
            .validate()
            .expect_err("pipe outer radius <= inner radius must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("borehole_pipe_outer_radius_m")
                && msg.contains("borehole_pipe_inner_radius_m"),
            "error must name both pipe radius fields, got: {msg}"
        );

        let mut pipe_outside_borehole = HeatPumpHeaterConfig::default();
        pipe_outside_borehole.common.borehole_radius_m = Some(0.01);
        let err = pipe_outside_borehole
            .validate()
            .expect_err("borehole radius <= pipe outer radius must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("borehole_radius_m") && msg.contains("borehole_pipe_outer_radius_m"),
            "error must name borehole_radius_m and borehole_pipe_outer_radius_m, got: {msg}"
        );

        // Overlapping U-tube shanks: 0.0254 m center-to-center is narrower than
        // the default 0.0267 m pipe outer diameter (2 * 0.01335 m).
        let mut overlapping_heater = HeatPumpHeaterConfig::default();
        overlapping_heater.common.borehole_shank_spacing_m = Some(0.0254);
        let err = overlapping_heater
            .validate()
            .expect_err("heater must reject overlapping U-tube shanks");
        let msg = err.to_string();
        assert!(
            matches!(err, hares_types::HaresError::Equipment(_)),
            "expected HaresError::Equipment, got {err:?}"
        );
        assert!(
            msg.contains("borehole_shank_spacing_m")
                && msg.contains("borehole_pipe_outer_radius_m"),
            "heater overlap error must name both fields, got: {msg}"
        );

        let mut overlapping_cooler = HeatPumpCoolerConfig::default();
        overlapping_cooler.common.borehole_shank_spacing_m = Some(0.0254);
        let err = overlapping_cooler
            .validate()
            .expect_err("cooler must reject overlapping U-tube shanks");
        let msg = err.to_string();
        assert!(
            matches!(err, hares_types::HaresError::Equipment(_)),
            "expected HaresError::Equipment, got {err:?}"
        );
        assert!(
            msg.contains("borehole_shank_spacing_m")
                && msg.contains("borehole_pipe_outer_radius_m"),
            "cooler overlap error must name both fields, got: {msg}"
        );

        // Touching U-tube shanks (s == 2 * r_po) remain physically valid.
        let touching_spacing = 2.0 * BoreholeConfig::default().pipe_outer_radius_m;
        let mut touching_heater = HeatPumpHeaterConfig::default();
        touching_heater.common.borehole_shank_spacing_m = Some(touching_spacing);
        touching_heater
            .validate()
            .expect("heater must accept touching U-tube shanks");

        let mut touching_cooler = HeatPumpCoolerConfig::default();
        touching_cooler.common.borehole_shank_spacing_m = Some(touching_spacing);
        touching_cooler
            .validate()
            .expect("cooler must accept touching U-tube shanks");

        let mut shanks_outside_borehole = HeatPumpCoolerConfig::default();
        shanks_outside_borehole.common.borehole_radius_m = Some(0.03);
        shanks_outside_borehole.common.borehole_shank_spacing_m = Some(0.04);
        let err = shanks_outside_borehole
            .validate()
            .expect_err("U-tube shanks extending outside borehole must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("borehole_shank_spacing_m")
                && msg.contains("borehole_pipe_outer_radius_m")
                && msg.contains("borehole_radius_m"),
            "error must name shank spacing, pipe outer radius, and borehole radius, got: {msg}"
        );
    }

    /// Every scalar borehole parameter must be finite and positive on both
    /// equipment configurations; omitted fields continue to use defaults.
    #[test]
    fn heat_pump_configs_validate_all_borehole_scalars() {
        // One setter per scalar field, so every field is refused by both
        // configuration entry points and the refusal names the field it saw.
        type BoreholeField = (&'static str, fn(&mut HeatPumpCommonConfig, f64));
        let fields: [BoreholeField; 9] = [
            ("borehole_depth_m", |c, v| c.borehole_depth_m = Some(v)),
            ("borehole_radius_m", |c, v| c.borehole_radius_m = Some(v)),
            ("borehole_shank_spacing_m", |c, v| {
                c.borehole_shank_spacing_m = Some(v)
            }),
            ("borehole_soil_conductivity_w_per_m_k", |c, v| {
                c.borehole_soil_conductivity_w_per_m_k = Some(v)
            }),
            ("borehole_soil_diffusivity_m2_per_day", |c, v| {
                c.borehole_soil_diffusivity_m2_per_day = Some(v)
            }),
            ("borehole_grout_conductivity_w_per_m_k", |c, v| {
                c.borehole_grout_conductivity_w_per_m_k = Some(v)
            }),
            ("borehole_pipe_outer_radius_m", |c, v| {
                c.borehole_pipe_outer_radius_m = Some(v)
            }),
            ("borehole_pipe_inner_radius_m", |c, v| {
                c.borehole_pipe_inner_radius_m = Some(v)
            }),
            ("borehole_pipe_conductivity_w_per_m_k", |c, v| {
                c.borehole_pipe_conductivity_w_per_m_k = Some(v)
            }),
        ];
        for bad in [0.0, f64::NAN] {
            for (field, set) in fields {
                let mut heater = HeatPumpHeaterConfig::default();
                set(&mut heater.common, bad);
                let err = heater
                    .validate()
                    .expect_err("heater must reject an invalid borehole scalar");
                assert!(
                    err.to_string().contains(field),
                    "heater rejected {field}={bad} without naming it: {err}"
                );

                let mut cooler = HeatPumpCoolerConfig::default();
                set(&mut cooler.common, bad);
                let err = cooler
                    .validate()
                    .expect_err("cooler must reject an invalid borehole scalar");
                assert!(
                    err.to_string().contains(field),
                    "cooler rejected {field}={bad} without naming it: {err}"
                );
            }
        }

        let valid = HeatPumpCommonConfig {
            design_airflow_m3_s: None,
            borehole_depth_m: Some(60.0),
            borehole_radius_m: Some(0.0762),
            borehole_shank_spacing_m: Some(0.062),
            number_of_boreholes: Some(4),
            borehole_soil_conductivity_w_per_m_k: Some(2.0),
            borehole_soil_diffusivity_m2_per_day: Some(0.05),
            borehole_grout_conductivity_w_per_m_k: Some(0.73),
            borehole_pipe_outer_radius_m: Some(0.01335),
            borehole_pipe_inner_radius_m: Some(0.01085),
            borehole_pipe_conductivity_w_per_m_k: Some(0.4),
            ..Default::default()
        };
        assert!(
            HeatPumpHeaterConfig {
                common: valid.clone(),
                ..Default::default()
            }
            .validate()
            .is_ok()
        );
        assert!(
            HeatPumpCoolerConfig {
                common: valid,
                ..Default::default()
            }
            .validate()
            .is_ok()
        );
    }

    /// Both heat-pump configs validate both load-fraction axes they carry: a
    /// non-finite or out-of-range value is rejected rather than clamped.
    #[test]
    fn heat_pump_configs_reject_non_finite_or_out_of_range_load_fraction() {
        for bad in [-0.1, 1.1, f64::NAN, f64::INFINITY] {
            let mut heater = HeatPumpHeaterConfig::default();
            heater.common.fraction_heating_load_served = Some(bad);
            let err = heater
                .validate()
                .expect_err("out-of-range heating load fraction must be rejected");
            assert!(
                matches!(err, hares_types::HaresError::Equipment(_)),
                "expected HaresError::Equipment, got {err:?}"
            );
            assert!(
                err.to_string().contains("fraction_heating_load_served"),
                "error must name the heating field, got: {err}"
            );

            let mut heater = HeatPumpHeaterConfig::default();
            heater.common.fraction_cooling_load_served = Some(bad);
            let err = heater
                .validate()
                .expect_err("out-of-range cooling load fraction must be rejected");
            assert!(
                err.to_string().contains("fraction_cooling_load_served"),
                "error must name the cooling field, got: {err}"
            );

            let mut cooler = HeatPumpCoolerConfig::default();
            cooler.common.fraction_heating_load_served = Some(bad);
            let err = cooler
                .validate()
                .expect_err("out-of-range heating load fraction must be rejected");
            assert!(
                err.to_string().contains("fraction_heating_load_served"),
                "error must name the heating field, got: {err}"
            );

            let mut cooler = HeatPumpCoolerConfig::default();
            cooler.common.fraction_cooling_load_served = Some(bad);
            let err = cooler
                .validate()
                .expect_err("out-of-range cooling load fraction must be rejected");
            assert!(
                err.to_string().contains("fraction_cooling_load_served"),
                "error must name the cooling field, got: {err}"
            );
        }
    }

    /// Absent and the inclusive `[0.0, 1.0]` endpoints validate on both
    /// heat-pump configs.
    #[test]
    fn heat_pump_configs_accept_in_range_load_fraction() {
        for good in [None, Some(0.0), Some(0.5), Some(1.0)] {
            let mut heater = HeatPumpHeaterConfig::default();
            heater.common.fraction_heating_load_served = good;
            heater.common.fraction_cooling_load_served = good;
            assert!(
                heater.validate().is_ok(),
                "heater load fraction {good:?} must validate"
            );

            let mut cooler = HeatPumpCoolerConfig::default();
            cooler.common.fraction_heating_load_served = good;
            cooler.common.fraction_cooling_load_served = good;
            assert!(
                cooler.validate().is_ok(),
                "cooler load fraction {good:?} must validate"
            );
        }
    }

    /// The explicit speed-control mode round-trips, and an absent one stays
    /// absent in the serialized form on both heat-pump configs.
    #[test]
    fn heat_pump_speed_control_mode_round_trips_and_stays_absent_when_unset() {
        let mut cooler = HeatPumpCoolerConfig::default();
        assert_eq!(cooler.common.speed_control_mode, None);
        let serialized = serde_json::to_value(&cooler).expect("serializes");
        assert!(
            serialized.get("speed_control_mode").is_none(),
            "an unset field must not be serialized: {serialized}"
        );

        cooler.common.speed_control_mode = Some(SpeedControlMode::TwoSpeedSetpoint);
        let round_tripped: HeatPumpCoolerConfig =
            serde_json::from_value(serde_json::to_value(&cooler).expect("serializes"))
                .expect("round-trips");
        assert_eq!(
            round_tripped.common.speed_control_mode,
            Some(SpeedControlMode::TwoSpeedSetpoint)
        );
    }

    /// A heat-pump `speed_control_mode` that contradicts the declared stage
    /// count or a per-stage table is rejected fail-closed.
    #[test]
    fn heat_pump_validate_rejects_contradictory_speed_control_mode() {
        let mut cooler = HeatPumpCoolerConfig::default();
        cooler.common.number_of_speeds = 4;
        cooler.common.speed_control_mode = Some(SpeedControlMode::TwoSpeedSetpoint);
        let err = cooler
            .validate()
            .expect_err("TwoSpeedSetpoint with four speeds must fail");
        assert!(
            err.to_string().contains("number_of_speeds"),
            "the error must name the contradiction: {err}"
        );

        let mut heater = HeatPumpHeaterConfig::default();
        heater.common.number_of_speeds = 2;
        heater.common.speed_control_mode = Some(SpeedControlMode::TwoSpeedTime);
        heater.common.stage_heating_capacities_w = Some(vec![5_000.0]);
        let err = heater
            .validate()
            .expect_err("a two-speed mode with a one-stage table must fail");
        assert!(
            err.to_string().contains("stage_heating_capacities_w"),
            "the error must name the offending table: {err}"
        );
    }

    /// Per-stage EIR tables participate in the same explicit-mode contract as
    /// capacity and SHR tables on both heat-pump axes.
    #[test]
    fn heat_pump_validate_rejects_eir_tables_contradicting_speed_control_mode() {
        let mut heater = HeatPumpHeaterConfig::default();
        heater.common.number_of_speeds = 1;
        heater.common.speed_control_mode = Some(SpeedControlMode::SingleSpeed);
        heater.common.stage_heating_eirs = Some(vec![0.3, 0.25]);
        let err = heater
            .validate()
            .expect_err("single-speed heating with two EIR stages must fail validation");
        assert!(
            err.to_string().contains("stage_heating_eirs"),
            "the error must name the offending table: {err}"
        );

        let mut cooler = HeatPumpCoolerConfig::default();
        cooler.common.number_of_speeds = 2;
        cooler.common.speed_control_mode = Some(SpeedControlMode::TwoSpeedSetpoint);
        cooler.common.stage_cooling_eirs = Some(vec![0.3]);
        let err = cooler
            .validate()
            .expect_err("two-speed cooling with one EIR stage must fail validation");
        assert!(
            err.to_string().contains("stage_cooling_eirs"),
            "the error must name the offending table: {err}"
        );
    }

    /// The DX heat-pump schemas publish `curves` as the object the override
    /// merge accepts, not the advisory `Number` an `Option`'s null probes as.
    #[test]
    fn dx_heat_pump_configs_publish_curves_as_an_object() {
        use hares_types::{DescribeFields, ValueType};
        for (class, fields) in [
            ("HeatPumpHeaterConfig", HeatPumpHeaterConfig::fields()),
            ("HeatPumpCoolerConfig", HeatPumpCoolerConfig::fields()),
        ] {
            let curves = fields
                .iter()
                .find(|field| field.name == "curves")
                .unwrap_or_else(|| panic!("{class}: the schema must publish the curves field"));
            assert_eq!(curves.value_type, ValueType::Object, "{class}");
        }
    }
}
