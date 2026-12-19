//! Typed configuration structs for cooling HVAC equipment.

use serde::{Deserialize, Serialize};

use hares_physics::constants::BTU_PER_HR_PER_W;

use super::core_config::LOAD_FRACTION_BOUNDS;
use super::core_config::default_one;
use super::core_config::equipment_type_name;
use super::core_config::validate_load_fraction;
use super::dehumidifier_defaults::{DEFAULT_MAX_OPERATING_TEMP_C, DEFAULT_MIN_OPERATING_TEMP_C};
use super::heating_config::DuctConfig;
use super::speed_control::SpeedControlMode;
use crate::config::EquipmentTypedConfig;
use crate::hvac::heating_config::HvacSetpointConfig;

/// The compressor's minimum operating outdoor temperature when the config
/// leaves the field blank: EnergyPlus `DXCoils.cc:731`,
/// `minOATCompDXCooling = -25.0`.
pub(crate) const DEFAULT_MIN_OAT_COMPRESSOR_COOLING_C: f64 = -25.0;

/// Typed configuration for central air conditioners.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CentralAirConditionerConfig {
    pub equipment_id: Option<u32>,
    pub zone_id: Option<u16>,
    /// Required; resolver errors if absent.
    pub capacity_w: f64,
    /// Required; resolver errors if absent.
    pub eir: f64,
    /// Sensible heat ratio at rated conditions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shr: Option<f64>,
    /// Number of compressor speeds (1, 2, or 4 for variable-speed).
    #[serde(default = "default_one")]
    pub number_of_speeds: u8,
    /// The speed-control mode the input declared, when it stated one.
    ///
    /// `None` (the serde default) keeps the established derivation from
    /// [`Self::number_of_speeds`] and the mini-split `system_type`. An
    /// explicit value wins, so an HPXML `<CompressorType>` reaches the
    /// equipment unchanged; it must agree with `number_of_speeds` and any
    /// per-stage tables or [`Self::validate`] refuses the config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed_control_mode: Option<SpeedControlMode>,
    /// Per-stage cooling capacities (W), the unit's capacity ladder when
    /// present: the init builds the stage table from it and reads
    /// [`Self::capacity_w`] only as the fallback a no-table config takes.
    /// An override of the table applies per stage; an override of the
    /// scalar beside a table the config carries is refused at the merge,
    /// naming this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_capacities_w: Option<Vec<f64>>,
    /// Per-stage energy input ratios (EIR = 1/COP), read ahead of
    /// [`Self::eir`] the same way [`Self::stage_capacities_w`] is read
    /// ahead of [`Self::capacity_w`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_eirs: Option<Vec<f64>>,
    /// Per-stage sensible heat ratios: the last stage's value is the
    /// unit's rated SHR when the table is present, ahead of [`Self::shr`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_shrs: Option<Vec<f64>>,
    /// Fan power in watts (constant).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fan_power_w: Option<f64>,
    /// Fan power per CFM of airflow (W/CFM).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fan_power_w_per_cfm: Option<f64>,
    #[serde(default)]
    pub setpoint: HvacSetpointConfig,
    /// Thermostat hysteresis around the setpoints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hysteresis_c: Option<f64>,
    /// Airflow in m^3/s/W for the HVAC wrapper.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub airflow_m3_s_per_w: Option<f64>,
    /// Shared blower design airflow [m^3/s]. Defaults to the unit's own
    /// maximum primary-stage airflow when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub design_airflow_m3_s: Option<f64>,
    /// Fraction of zone load served by this equipment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fraction_load_served: Option<f64>,
    /// Crankcase heater rated power (W).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crankcase_heater_w: Option<f64>,
    /// Crankcase activation threshold (C).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crankcase_heater_threshold_c: Option<f64>,
    /// Outdoor-temperature capacity curve coefficients `[c0, c1, c2]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crankcase_capacity_curve_coeffs: Option<[f64; 3]>,
    /// Duct configuration (distribution system efficiency).
    #[serde(default)]
    pub duct: DuctConfig,
    /// System type string (e.g., "split", "packaged").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_type: Option<String>,
    /// Startup capacity degradation coefficient (Cd).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_cd: Option<f64>,
    /// Explicit part-load-factor cycling degradation coefficient (PLF Cd).
    ///
    /// Overrides only [`Self::derived_plf_cd`], so an ISO 16358-1 fixed-speed
    /// `CSPF` rating can carry `C_D = 0.25` without disturbing the Winkler
    /// startup ramp Cd in [`Self::startup_cd`]. Must be a finite fraction in
    /// `[0.0, 1.0]` when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plf_cd: Option<f64>,
    /// Biquadratic curve x1 (wet-bulb) lower bound (C).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub biquadratic_x1_min: Option<f64>,
    /// Biquadratic curve x1 (wet-bulb) upper bound (C).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub biquadratic_x1_max: Option<f64>,
    /// Biquadratic curve x2 (outdoor dry-bulb) lower bound (C).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub biquadratic_x2_min: Option<f64>,
    /// Biquadratic curve x2 (outdoor dry-bulb) upper bound (C).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub biquadratic_x2_max: Option<f64>,
    /// Flow-fraction lower clamp bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ff_min: Option<f64>,
    /// Flow-fraction upper clamp bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ff_max: Option<f64>,
    /// Part-load fraction (PLF) lower clamp bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plf_min: Option<f64>,
    /// Part-load fraction (PLF) upper clamp bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plf_max: Option<f64>,
    /// Per-stage cooling capacity biquadratic coefficients, as a flat list of
    /// 6-element curves (`[[a,b,c,d,e,f], ...]`). The legacy resolver field the
    /// shared split-key loader reads; one curve per speed stage, lowest stage
    /// first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity_biquadratic_coeffs: Option<String>,
    /// Per-stage cooling EIR biquadratic coefficients, one curve per speed
    /// stage; must pair with [`Self::capacity_biquadratic_coeffs`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eir_biquadratic_coeffs: Option<String>,
    /// Per-stage EIR part-load-ratio quadratic coefficients, as a flat list of
    /// 3-element curves, lowest stage first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eir_plr_coefficients: Option<String>,
    /// Per-stage capacity flow-fraction quadratic coefficients, as a flat list
    /// of 3-element curves. One entry broadcasts across every stage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cap_ff_coeffs: Option<String>,
    /// Per-stage EIR flow-fraction quadratic coefficients, as a flat list of
    /// 3-element curves. One entry broadcasts across every stage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eir_ff_coeffs: Option<String>,
    /// Refrigerant charge defect ratio `(InstalledCharge - DesignCharge) / DesignCharge`.
    /// Applied multiplicatively to all rated capacity and EIR values during equipment init.
    /// Correction factors: ANSI/RESNET/ACCA 310-2020.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charge_defect_ratio: Option<f64>,
    /// Minimum outdoor air temperature for DX cooling compressor operation [°C].
    /// Below this temperature the compressor is locked out to prevent liquid slugging
    /// and oil foaming. EnergyPlus `DXCoils.cc:731`: `minOATCompDXCooling = -25.0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_oat_compressor_cooling_c: Option<f64>,
    /// The outdoor-air economizer: the dry-bulb changeover over the OA
    /// damper's two positions and lockouts. `None` (the default) configures
    /// no damper and no economizer state: the unit's frames carry no
    /// economizer surface.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub economizer: Option<crate::hvac::oa_damper::EconomizerConfig>,
    /// Typed performance-curve set: temperature, flow-fraction and part-load
    /// curves plus their declared bounds and rated anchor. Mutually exclusive
    /// with the legacy coefficient strings above; the init refuses a config
    /// that declares both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub curves: Option<super::curve_config::HvacCurveSetConfig>,
    /// The condenser fan motor's reactive power factor override, `fan` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary_pf: Option<super::core_config::SecondaryMotorPfConfig>,
}

impl EquipmentTypedConfig for CentralAirConditionerConfig {
    fn equipment_type_name() -> &'static str {
        equipment_type_name::CENTRAL_AC
    }
}

impl CentralAirConditionerConfig {
    pub fn cooling_speed_control_mode(&self) -> SpeedControlMode {
        if let Some(mode) = self.speed_control_mode {
            return mode;
        }
        if self.system_type.as_deref() == Some("mini-split") {
            return SpeedControlMode::VariableSpeedIdeal;
        }
        match self.number_of_speeds {
            1 => SpeedControlMode::SingleSpeed,
            2 => SpeedControlMode::TwoSpeedSetpoint,
            4 => SpeedControlMode::VariableSpeedIdeal,
            _ => SpeedControlMode::MultiSpeedInterpolated,
        }
    }

    pub fn derived_cooling_startup_cd(&self) -> Option<f64> {
        self.startup_cd.or(match self.cooling_speed_control_mode() {
            SpeedControlMode::VariableSpeedIdeal => Some(0.0),
            SpeedControlMode::TwoSpeedSetpoint
            | SpeedControlMode::TwoSpeedTime
            | SpeedControlMode::TwoSpeedAlternating => Some(0.11),
            SpeedControlMode::SingleSpeed | SpeedControlMode::MultiSpeedInterpolated => {
                let seer = BTU_PER_HR_PER_W / self.eir.max(1e-6);
                Some(if seer < 13.0 { 0.20 } else { 0.07 })
            }
        })
    }

    pub fn derived_plf_cd(&self) -> Option<f64> {
        if let Some(plf_cd) = self.plf_cd {
            return Some(plf_cd);
        }
        match self.cooling_speed_control_mode() {
            SpeedControlMode::VariableSpeedIdeal => Some(0.0),
            SpeedControlMode::TwoSpeedSetpoint
            | SpeedControlMode::TwoSpeedTime
            | SpeedControlMode::TwoSpeedAlternating => Some(0.11),
            SpeedControlMode::SingleSpeed | SpeedControlMode::MultiSpeedInterpolated => {
                let seer = BTU_PER_HR_PER_W / self.eir.max(1e-6);
                Some(if seer < 13.0 { 0.20 } else { 0.07 })
            }
        }
    }

    /// Validate that efficiency and capacity fields are finite and positive.
    pub fn validate(&self) -> crate::Result<()> {
        use hares_types::HaresError;
        if !self.capacity_w.is_finite() || self.capacity_w <= 0.0 {
            return Err(HaresError::Equipment(format!(
                "CentralAirConditionerConfig: capacity_w must be finite and positive, got {}",
                self.capacity_w
            )));
        }
        if !self.eir.is_finite() || self.eir <= 0.0 {
            return Err(HaresError::Equipment(format!(
                "CentralAirConditionerConfig: eir must be finite and positive, got {}",
                self.eir
            )));
        }
        if !matches!(self.number_of_speeds, 1 | 2 | 4) {
            return Err(HaresError::Equipment(format!(
                "CentralAirConditionerConfig: number_of_speeds must be 1, 2, or 4, got {}",
                self.number_of_speeds
            )));
        }
        super::core_config::validate_speed_control_consistency(
            "CentralAirConditionerConfig",
            self.speed_control_mode,
            self.number_of_speeds,
            &[
                ("stage_capacities_w", self.stage_capacities_w.as_deref()),
                ("stage_eirs", self.stage_eirs.as_deref()),
                ("stage_shrs", self.stage_shrs.as_deref()),
            ],
        )?;
        for (name, value) in [
            ("cooling_setpoint_c", self.setpoint.cooling_setpoint_c),
            ("heating_setpoint_c", self.setpoint.heating_setpoint_c),
            ("hysteresis_c", self.hysteresis_c),
            ("airflow_m3_s_per_w", self.airflow_m3_s_per_w),
            ("design_airflow_m3_s", self.design_airflow_m3_s),
            (
                "crankcase_heater_threshold_c",
                self.crankcase_heater_threshold_c,
            ),
            ("startup_cd", self.startup_cd),
        ] {
            if let Some(v) = value
                && !v.is_finite()
            {
                return Err(HaresError::Equipment(format!(
                    "CentralAirConditionerConfig: {name} must be finite, got {v}"
                )));
            }
        }
        super::core_config::validate_plf_cd("CentralAirConditionerConfig", self.plf_cd)?;
        self.duct.validate("CentralAirConditionerConfig")?;
        if let Some(pf) = &self.secondary_pf {
            pf.validate_fan_only("CentralAirConditionerConfig")?;
        }
        if let Some(v) = self.airflow_m3_s_per_w
            && v <= 0.0
        {
            return Err(HaresError::Equipment(
                "CentralAirConditionerConfig: airflow_m3_s_per_w must be > 0".to_string(),
            ));
        }
        super::core_config::validate_design_airflow_m3_s(
            "CentralAirConditionerConfig",
            self.design_airflow_m3_s,
        )?;
        if let Some(v) = self.startup_cd
            && v < 0.0
        {
            return Err(HaresError::Equipment(
                "CentralAirConditionerConfig: startup_cd must be >= 0".to_string(),
            ));
        }
        if let Some(v) = self.crankcase_heater_w
            && (!v.is_finite() || v < 0.0)
        {
            return Err(HaresError::Equipment(
                "CentralAirConditionerConfig: crankcase_heater_w must be finite and >= 0"
                    .to_string(),
            ));
        }
        if let Some(coeffs) = self.crankcase_capacity_curve_coeffs
            && coeffs.iter().any(|v| !v.is_finite())
        {
            return Err(HaresError::Equipment(
                "CentralAirConditionerConfig: crankcase_capacity_curve_coeffs must be finite"
                    .to_string(),
            ));
        }
        if let Some(stage_capacities_w) = &self.stage_capacities_w {
            if stage_capacities_w.len() != self.number_of_speeds as usize {
                return Err(HaresError::Equipment(format!(
                    "CentralAirConditionerConfig: stage_capacities_w length {} must match number_of_speeds {}",
                    stage_capacities_w.len(),
                    self.number_of_speeds
                )));
            }
            if stage_capacities_w
                .iter()
                .any(|value| !value.is_finite() || *value <= 0.0)
            {
                return Err(HaresError::Equipment(
                    "CentralAirConditionerConfig: stage_capacities_w must be finite and positive"
                        .to_string(),
                ));
            }
        }
        if let Some(stage_eirs) = &self.stage_eirs {
            let expected_len = self
                .stage_capacities_w
                .as_ref()
                .map_or(self.number_of_speeds as usize, Vec::len);
            if stage_eirs.len() != expected_len {
                return Err(HaresError::Equipment(format!(
                    "CentralAirConditionerConfig: stage_eirs length {} must match stage count {}",
                    stage_eirs.len(),
                    expected_len
                )));
            }
            if stage_eirs
                .iter()
                .any(|value| !value.is_finite() || *value <= 0.0)
            {
                return Err(HaresError::Equipment(
                    "CentralAirConditionerConfig: stage_eirs must be finite and positive"
                        .to_string(),
                ));
            }
        }
        if let Some(stage_shrs) = &self.stage_shrs {
            let expected_len = self
                .stage_capacities_w
                .as_ref()
                .map_or(self.number_of_speeds as usize, Vec::len);
            if stage_shrs.len() != expected_len {
                return Err(HaresError::Equipment(format!(
                    "CentralAirConditionerConfig: stage_shrs length {} must match stage count {}",
                    stage_shrs.len(),
                    expected_len
                )));
            }
            if stage_shrs
                .iter()
                .any(|value| !value.is_finite() || !(0.0..=1.0).contains(value))
            {
                return Err(HaresError::Equipment(
                    "CentralAirConditionerConfig: stage_shrs must be finite and within [0, 1]"
                        .to_string(),
                ));
            }
        }
        if let Some(economizer) = &self.economizer {
            economizer.validate()?;
            // The compressor's minimum-OAT lockout suppresses the whole
            // unit below its floor, and the economizer's changeover opens
            // the damper only below its own setpoint. A floor at or above
            // the changeover leaves the free-cooling band empty: the
            // declaration would be accepted and silently never fire, so it
            // is a typed error naming both fields.
            let min_oat_c = self
                .min_oat_compressor_cooling_c
                .unwrap_or(DEFAULT_MIN_OAT_COMPRESSOR_COOLING_C);
            if min_oat_c >= economizer.changeover_setpoint_c {
                return Err(HaresError::Equipment(format!(
                    "CentralAirConditionerConfig: the economizer's changeover_setpoint_c {} \
                     must exceed the compressor's minimum-OAT lockout {} (the free-cooling \
                     band is empty)",
                    economizer.changeover_setpoint_c, min_oat_c
                )));
            }
        }
        validate_load_fraction(
            "CentralAirConditionerConfig",
            "fraction_load_served",
            self.fraction_load_served,
        )?;
        Ok(())
    }
}

/// Typed configuration for room air conditioners (window/through-wall units).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoomAcConfig {
    pub equipment_id: Option<u32>,
    pub zone_id: Option<u16>,
    /// Required; resolver errors if absent.
    pub capacity_w: f64,
    /// Required; resolver errors if absent.
    pub eir: f64,
    #[serde(default)]
    pub setpoint: HvacSetpointConfig,
    /// Thermostat hysteresis around the setpoints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hysteresis_c: Option<f64>,
    /// Airflow in m^3/s/W for the HVAC wrapper.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub airflow_m3_s_per_w: Option<f64>,
    /// Shared blower design airflow [m^3/s]. Defaults to the unit's own
    /// maximum primary-stage airflow when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub design_airflow_m3_s: Option<f64>,
    /// Specific fan power [W/(m^3/s)]: the blower's rated watts per unit
    /// supply airflow. Room AC nameplate EER/CEER ratings already account for
    /// the evaporator and condenser fans, so an absent value injects no
    /// separate blower power (`0.0`); an explicit value overrides it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fan_power_w_per_m3_s: Option<f64>,
    /// Fraction of zone load served by this equipment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fraction_load_served: Option<f64>,
    /// Biquadratic curve x1 (wet-bulb) lower bound (C).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub biquadratic_x1_min: Option<f64>,
    /// Biquadratic curve x1 (wet-bulb) upper bound (C).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub biquadratic_x1_max: Option<f64>,
    /// Biquadratic curve x2 (outdoor dry-bulb) lower bound (C).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub biquadratic_x2_min: Option<f64>,
    /// Biquadratic curve x2 (outdoor dry-bulb) upper bound (C).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub biquadratic_x2_max: Option<f64>,
    /// Flow-fraction lower clamp bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ff_min: Option<f64>,
    /// Flow-fraction upper clamp bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ff_max: Option<f64>,
    /// Part-load fraction (PLF) lower clamp bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plf_min: Option<f64>,
    /// Part-load fraction (PLF) upper clamp bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plf_max: Option<f64>,
    /// Sensible heat ratio at rated conditions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shr: Option<f64>,
    /// Startup capacity degradation coefficient (Cd).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_cd: Option<f64>,
    /// Explicit part-load-factor cycling degradation coefficient (PLF Cd).
    ///
    /// Overrides only [`Self::derived_plf_cd`], so an ISO 16358-1 fixed-speed
    /// `CSPF` rating can carry `C_D = 0.25` without disturbing the Winkler
    /// startup ramp Cd in [`Self::startup_cd`]. Must be a finite fraction in
    /// `[0.0, 1.0]` when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plf_cd: Option<f64>,
    /// Crankcase heater rated power (W).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crankcase_heater_w: Option<f64>,
    /// Crankcase activation threshold (C).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crankcase_heater_threshold_c: Option<f64>,
    /// Outdoor-temperature capacity curve coefficients `[c0, c1, c2]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crankcase_capacity_curve_coeffs: Option<[f64; 3]>,
    /// Minimum outdoor air temperature for DX cooling compressor operation [°C].
    /// Below this temperature the compressor is locked out to prevent liquid slugging
    /// and oil foaming. EnergyPlus `DXCoils.cc:731`: `minOATCompDXCooling = -25.0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_oat_compressor_cooling_c: Option<f64>,
    /// Typed performance-curve set. `RoomAcConfig` carries none of the legacy
    /// coefficient strings, so no legacy conflict is possible; the field is
    /// present for a uniform DX surface.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub curves: Option<super::curve_config::HvacCurveSetConfig>,
    /// The condenser fan motor's reactive power factor override, `fan` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary_pf: Option<super::core_config::SecondaryMotorPfConfig>,
}

impl EquipmentTypedConfig for RoomAcConfig {
    fn equipment_type_name() -> &'static str {
        equipment_type_name::ROOM_AC
    }
}

impl RoomAcConfig {
    /// Validate that efficiency and capacity fields are finite and positive.
    pub fn validate(&self) -> crate::Result<()> {
        use hares_types::HaresError;
        if !self.capacity_w.is_finite() || self.capacity_w <= 0.0 {
            return Err(HaresError::Equipment(format!(
                "RoomAcConfig: capacity_w must be finite and positive, got {}",
                self.capacity_w
            )));
        }
        if !self.eir.is_finite() || self.eir <= 0.0 {
            return Err(HaresError::Equipment(format!(
                "RoomAcConfig: eir must be finite and positive, got {}",
                self.eir
            )));
        }
        for (name, value) in [
            ("cooling_setpoint_c", self.setpoint.cooling_setpoint_c),
            ("heating_setpoint_c", self.setpoint.heating_setpoint_c),
            ("hysteresis_c", self.hysteresis_c),
            ("airflow_m3_s_per_w", self.airflow_m3_s_per_w),
            ("design_airflow_m3_s", self.design_airflow_m3_s),
            (
                "crankcase_heater_threshold_c",
                self.crankcase_heater_threshold_c,
            ),
            ("startup_cd", self.startup_cd),
        ] {
            if let Some(v) = value
                && !v.is_finite()
            {
                return Err(HaresError::Equipment(format!(
                    "RoomAcConfig: {name} must be finite, got {v}"
                )));
            }
        }
        super::core_config::validate_plf_cd("RoomAcConfig", self.plf_cd)?;
        if let Some(pf) = &self.secondary_pf {
            pf.validate_fan_only("RoomAcConfig")?;
        }
        if let Some(v) = self.airflow_m3_s_per_w
            && v <= 0.0
        {
            return Err(HaresError::Equipment(
                "RoomAcConfig: airflow_m3_s_per_w must be > 0".to_string(),
            ));
        }
        super::core_config::validate_design_airflow_m3_s("RoomAcConfig", self.design_airflow_m3_s)?;
        super::core_config::validate_specific_fan_power(
            "RoomAcConfig",
            "fan_power_w_per_m3_s",
            self.fan_power_w_per_m3_s,
        )?;
        if let Some(v) = self.startup_cd
            && v < 0.0
        {
            return Err(HaresError::Equipment(
                "RoomAcConfig: startup_cd must be >= 0".to_string(),
            ));
        }
        if let Some(v) = self.crankcase_heater_w
            && (!v.is_finite() || v < 0.0)
        {
            return Err(HaresError::Equipment(
                "RoomAcConfig: crankcase_heater_w must be finite and >= 0".to_string(),
            ));
        }
        if let Some(coeffs) = self.crankcase_capacity_curve_coeffs
            && coeffs.iter().any(|v| !v.is_finite())
        {
            return Err(HaresError::Equipment(
                "RoomAcConfig: crankcase_capacity_curve_coeffs must be finite".to_string(),
            ));
        }
        validate_load_fraction(
            "RoomAcConfig",
            "fraction_load_served",
            self.fraction_load_served,
        )?;
        Ok(())
    }

    /// Derive the cycling degradation coefficient (Cd) from the unit's EIR-based
    /// SEER-equivalent rating.
    ///
    /// Returns `None` when `eir` is zero or non-finite, leaving the caller to
    /// choose a static fallback.
    ///
    /// Thresholds match EnergyPlus `StandardRatings.cc:177-180`:
    /// - SEER ≥ 13 → Cd = 0.07 (high-efficiency, lower cycling penalty)
    /// - SEER < 13  → Cd = 0.20 (standard-efficiency)
    pub fn derived_cooling_startup_cd(&self) -> Option<f64> {
        self.startup_cd.or_else(|| {
            if !self.eir.is_finite() || self.eir <= 0.0 {
                return None;
            }
            let seer = BTU_PER_HR_PER_W / self.eir;
            Some(if seer < 13.0 { 0.20 } else { 0.07 })
        })
    }

    pub fn derived_plf_cd(&self) -> Option<f64> {
        if let Some(plf_cd) = self.plf_cd {
            return Some(plf_cd);
        }
        if !self.eir.is_finite() || self.eir <= 0.0 {
            return None;
        }
        let seer = BTU_PER_HR_PER_W / self.eir;
        Some(if seer < 13.0 { 0.20 } else { 0.07 })
    }
}

/// The dehumidifier product class, which fixes the 10 CFR 430 Appendix X1
/// integrated-energy-factor test condition used to convert an `IEF` rating to
/// the AHAM 80 F energy factor and rated capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DehumidifierType {
    /// A portable unit, rated at 65 F (10 CFR 430 Appendix X1 Table 1).
    Portable,
    /// A whole-home unit, rated at 73 F (10 CFR 430 Appendix X1 Table 1).
    WholeHome,
}

/// Deserialize a dehumidifier operating-temperature limit that distinguishes
/// an omitted field from an explicit disable.
///
/// `serde`'s `default` supplies the outer `None` when the key is absent, so the
/// documented default limit applies. A present `null` deserializes to
/// `Some(None)`, which disables the lockout on that side; a present number
/// deserializes to `Some(Some(limit_c))`, which overrides the limit. The
/// workspace has no `serde_with` dependency. The outer option keeps
/// `skip_serializing_if`, so an omitted default is never written back into a
/// TOML config; TOML has no `null`, so the disabled state is reachable through
/// a JSON or programmatic config only.
fn deserialize_operating_limit<'de, D>(deserializer: D) -> Result<Option<Option<f64>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<f64>::deserialize(deserializer).map(Some)
}

/// Typed configuration for standalone dehumidifiers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DehumidifierConfig {
    pub equipment_id: Option<u32>,
    pub zone_id: Option<u16>,
    /// Rated water removal capacity in liters per day.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity_liters_per_day: Option<f64>,
    /// Energy factor in L/kWh at the AHAM DH-1-2008 rated condition
    /// (26.7 C / 60 % RH). When present this takes precedence over
    /// [`Self::integrated_energy_factor`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub energy_factor: Option<f64>,
    /// Integrated energy factor in L/kWh (composite rating per 10 CFR Part 430
    /// Appendix X1). When `energy_factor` is absent, the conversion at
    /// [`Self::dehumidifier_type`]'s 10 CFR 430 Appendix X1 test condition
    /// recovers the AHAM 80 F rated capacity and energy factor from this
    /// value using the raw Winkler (2011) curves, matching OpenStudio-HPXML's
    /// `convert_dehumidifier_ief_to_ef`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integrated_energy_factor: Option<f64>,
    /// The unit's product class (`portable` or `whole-home`). Required to
    /// convert an `integrated_energy_factor`-only rating; optional when an
    /// explicit `energy_factor` is present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dehumidifier_type: Option<DehumidifierType>,
    /// Fraction of dehumidification load served.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fraction_served: Option<f64>,
    /// Target relative humidity setpoint (fraction 0-1 or percent 0-100).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_rh: Option<f64>,
    /// Cubic part-load curve coefficients [C0, C1, C2, C3] mapping PLR → PLF.
    ///
    /// When `Some`, the PLF is computed as `cubic(&coeffs, plr)`; when `None`,
    /// the default below applies. EnergyPlus `ZoneDehumidifier.cc` supports an
    /// optional `PartLoadCurve` (Curve:Cubic or Curve:Quadratic) on the
    /// `ZoneHVAC:Dehumidifier:DX` object.
    ///
    /// Default: the OpenStudio-HPXML linear curve `[0.90, 0.10, 0.0, 0.0]`
    /// (PLF = 0.90 + 0.10 PLR, clamped to [0.7, 1.0]), modelling the cycling
    /// loss of a single-speed dehumidifier. EnergyPlus applies PLF = 1.0 when
    /// no `PartLoadCurve` is configured; HARES defaults to the OpenStudio-HPXML
    /// curve instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part_load_curve_coeffs: Option<[f64; 4]>,
    /// Lower clamp for PLF (part-load factor). Defaults to 0.7 per
    /// EnergyPlus `ZoneDehumidifier.cc` lines 769-808.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plf_min: Option<f64>,
    /// Off-cycle parasitic electric load (W).
    ///
    /// When the unit is off, this constant load (standby electronics, controls,
    /// crankcase heater) is drawn continuously. EnergyPlus
    /// `ZoneDehumidifier.hh:93` accepts `OffCycleParasiticLoad` as user input
    /// and applies it to the off-cycle portion of each timestep
    /// (`ZoneDehumidifier.cc:852, 880-886`).
    ///
    /// When `is_on == true`, the on-cycle rated power (via energy factor) already
    /// includes the parasitic implicitly; the parasitic is only applied to the
    /// off-cycle fraction `(1 - RTF)` to avoid double-counting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub off_cycle_parasitic_load_w: Option<f64>,
    /// Minimum inlet air dry-bulb temperature for compressor operation [°C].
    ///
    /// Below this temperature the unit is locked out to prevent evaporator
    /// freeze-up. EnergyPlus `ZoneDehumidifier.cc:687-688` gates on
    /// `MinInletAirTemp` / `MaxInletAirTemp`.
    ///
    /// Omitted applies the 10.0°C default, matching the EnergyPlus IDD schema
    /// v4.2 default for `ZoneHVAC:Dehumidifier:DX` field N4; an explicit
    /// `null` disables the low-temperature lockout; a number overrides it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_operating_limit"
    )]
    pub min_operating_temp_c: Option<Option<f64>>,
    /// Maximum inlet air dry-bulb temperature for compressor operation [°C].
    ///
    /// Above this temperature the unit is locked out for compressor thermal
    /// protection. EnergyPlus `ZoneDehumidifier.cc:687-688` gates on
    /// `MinInletAirTemp` / `MaxInletAirTemp`.
    ///
    /// Omitted applies the 40.0 C default, matching OpenStudio-HPXML
    /// (`hvac.rb` sets `setMaximumDryBulbTemperatureforDehumidifierOperation(40)`);
    /// an explicit `null` disables the high-temperature lockout; a number
    /// overrides it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_operating_limit"
    )]
    pub max_operating_temp_c: Option<Option<f64>>,
}

impl EquipmentTypedConfig for DehumidifierConfig {
    fn equipment_type_name() -> &'static str {
        equipment_type_name::DEHUMIDIFIER
    }
}

impl DehumidifierConfig {
    /// Validate that capacity and efficiency fields are finite and positive when present.
    pub fn validate(&self) -> crate::Result<()> {
        use hares_types::HaresError;
        if let Some(cap) = self.capacity_liters_per_day
            && (!cap.is_finite() || cap <= 0.0)
        {
            return Err(HaresError::Equipment(format!(
                "DehumidifierConfig: capacity_liters_per_day must be finite and positive, got {cap}"
            )));
        }
        if let Some(ef) = self.energy_factor
            && (!ef.is_finite() || ef <= 0.0)
        {
            return Err(HaresError::Equipment(format!(
                "DehumidifierConfig: energy_factor must be finite and positive, got {ef}"
            )));
        }
        if let Some(ief) = self.integrated_energy_factor
            && (!ief.is_finite() || ief <= 0.0)
        {
            return Err(HaresError::Equipment(format!(
                "DehumidifierConfig: integrated_energy_factor must be finite and positive, got {ief}"
            )));
        }
        if self.energy_factor.is_none()
            && self.integrated_energy_factor.is_some()
            && self.dehumidifier_type.is_none()
        {
            return Err(HaresError::Equipment(
                "DehumidifierConfig: dehumidifier_type (`portable` or `whole-home`) is \
                 required to convert an integrated_energy_factor rating per 10 CFR 430 \
                 Appendix X1"
                    .to_string(),
            ));
        }
        if let Some(coeffs) = self.part_load_curve_coeffs
            && coeffs.iter().any(|v| !v.is_finite())
        {
            return Err(HaresError::Equipment(
                "DehumidifierConfig: part_load_curve_coeffs must be finite".to_string(),
            ));
        }
        if let Some(plf_min) = self.plf_min
            && (!plf_min.is_finite() || !(0.0..=1.0).contains(&plf_min))
        {
            return Err(HaresError::Equipment(format!(
                "DehumidifierConfig: plf_min must be finite and in [0.0, 1.0], got {plf_min}"
            )));
        }
        validate_load_fraction(
            "DehumidifierConfig",
            "fraction_served",
            self.fraction_served,
        )?;
        if let Some(target_rh) = self.target_rh
            && (!target_rh.is_finite()
                || !((0.0..=1.0).contains(&target_rh) || (1.0..=100.0).contains(&target_rh)))
        {
            return Err(HaresError::Equipment(format!(
                "DehumidifierConfig: target_rh must be finite and in [0.0, 1.0] fraction \
                 or (1.0, 100.0] percent, got {target_rh}"
            )));
        }
        if let Some(parasitic) = self.off_cycle_parasitic_load_w
            && (!parasitic.is_finite() || parasitic < 0.0)
        {
            return Err(HaresError::Equipment(format!(
                "DehumidifierConfig: off_cycle_parasitic_load_w must be finite and >= 0, got {parasitic}"
            )));
        }
        if let Some(Some(min_temp)) = self.min_operating_temp_c
            && !min_temp.is_finite()
        {
            return Err(HaresError::Equipment(format!(
                "DehumidifierConfig: min_operating_temp_c must be finite, got {min_temp}"
            )));
        }
        if let Some(Some(max_temp)) = self.max_operating_temp_c
            && !max_temp.is_finite()
        {
            return Err(HaresError::Equipment(format!(
                "DehumidifierConfig: max_operating_temp_c must be finite, got {max_temp}"
            )));
        }
        let min_temp = self
            .min_operating_temp_c
            .unwrap_or(Some(DEFAULT_MIN_OPERATING_TEMP_C));
        let max_temp = self
            .max_operating_temp_c
            .unwrap_or(Some(DEFAULT_MAX_OPERATING_TEMP_C));
        if let (Some(min_temp), Some(max_temp)) = (min_temp, max_temp)
            && min_temp >= max_temp
        {
            return Err(HaresError::Equipment(format!(
                "DehumidifierConfig: min_operating_temp_c ({min_temp}) must be less than max_operating_temp_c ({max_temp})"
            )));
        }
        Ok(())
    }
}

/// The the central air conditioner's config's fields as the input schema publishes them.
impl hares_types::DescribeFields for CentralAirConditionerConfig {
    fn fields() -> Vec<hares_types::FieldSchema> {
        let mut schemas = crate::describe_fields::field_schemas::<Self>(&[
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
                "capacity_w",
                hares_types::FieldMeta {
                    description: Some("the rated heating or cooling capacity, watts"),
                    ..Default::default()
                },
            ),
            (
                "eir",
                hares_types::FieldMeta {
                    description: Some("the electric input ratio (W/W)"),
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
                "stage_capacities_w",
                hares_types::FieldMeta {
                    description: Some("the per-stage capacities, watts"),
                    ..Default::default()
                },
            ),
            (
                "stage_eirs",
                hares_types::FieldMeta {
                    description: Some("the per-stage energy input ratios"),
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
                "fraction_load_served",
                hares_types::FieldMeta {
                    description: Some("the fraction of the load the equipment serves"),
                    bounds: LOAD_FRACTION_BOUNDS,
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
                "duct",
                hares_types::FieldMeta {
                    description: Some("the duct distribution configuration"),
                    ..Default::default()
                },
            ),
            (
                "system_type",
                hares_types::FieldMeta {
                    description: Some("the system's type discriminator"),
                    ..Default::default()
                },
            ),
            (
                "startup_cd",
                hares_types::FieldMeta {
                    description: Some("the startup coefficient of performance degradation"),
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
                        "the per-stage cooling capacity biquadratic coefficients, \
                         a flat list of 6-element curves",
                    ),
                    ..Default::default()
                },
            ),
            (
                "eir_biquadratic_coeffs",
                hares_types::FieldMeta {
                    description: Some(
                        "the per-stage cooling EIR biquadratic coefficients, \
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
                "charge_defect_ratio",
                hares_types::FieldMeta {
                    description: Some("the refrigerant charge defect ratio"),
                    ..Default::default()
                },
            ),
            (
                "min_oat_compressor_cooling_c",
                hares_types::FieldMeta {
                    description: Some(
                        "the compressor's minimum outdoor temperature for cooling, Celsius",
                    ),
                    ..Default::default()
                },
            ),
            (
                "economizer",
                hares_types::FieldMeta {
                    description: Some(
                        "the outdoor-air economizer's declaration: the dry-bulb changeover \
                         over the OA damper's minimum and full-open positions and lockouts",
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
                    description: Some("the condenser fan motor's reactive power factor override"),
                    ..Default::default()
                },
            ),
        ]);
        // `curves` is an `Option<HvacCurveSetConfig>` whose null default probes
        // as `Number`; the schema must publish the object the override merge
        // accepts. `secondary_pf` is the same shape.
        crate::describe_fields::patch_object_field(&mut schemas, "curves");
        crate::describe_fields::patch_object_field(&mut schemas, "secondary_pf");
        schemas
    }
}

/// The the room AC's config's fields as the input schema publishes them.
impl hares_types::DescribeFields for RoomAcConfig {
    fn fields() -> Vec<hares_types::FieldSchema> {
        let mut schemas = crate::describe_fields::field_schemas::<Self>(&[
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
                "capacity_w",
                hares_types::FieldMeta {
                    description: Some("the rated heating or cooling capacity, watts"),
                    ..Default::default()
                },
            ),
            (
                "eir",
                hares_types::FieldMeta {
                    description: Some("the electric input ratio (W/W)"),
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
                "fan_power_w_per_m3_s",
                hares_types::FieldMeta {
                    description: Some(
                        "the blower's specific fan power, W/(m^3/s); absent means no separate blower draw",
                    ),
                    ..Default::default()
                },
            ),
            (
                "fraction_load_served",
                hares_types::FieldMeta {
                    description: Some("the fraction of the load the equipment serves"),
                    bounds: LOAD_FRACTION_BOUNDS,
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
                "shr",
                hares_types::FieldMeta {
                    description: Some("the sensible heat ratio"),
                    ..Default::default()
                },
            ),
            (
                "startup_cd",
                hares_types::FieldMeta {
                    description: Some("the startup coefficient of performance degradation"),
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
                "min_oat_compressor_cooling_c",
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
                    description: Some("the condenser fan motor's reactive power factor override"),
                    ..Default::default()
                },
            ),
        ]);
        // `curves` is an `Option<HvacCurveSetConfig>` whose null default probes
        // as `Number`; the schema must publish the object the override merge
        // accepts. `secondary_pf` is the same shape.
        crate::describe_fields::patch_object_field(&mut schemas, "curves");
        crate::describe_fields::patch_object_field(&mut schemas, "secondary_pf");
        schemas
    }
}

/// The the dehumidifier's config's fields as the input schema publishes them.
impl hares_types::DescribeFields for DehumidifierConfig {
    fn fields() -> Vec<hares_types::FieldSchema> {
        let mut schemas = crate::describe_fields::field_schemas::<Self>(&[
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
                "capacity_liters_per_day",
                hares_types::FieldMeta {
                    description: Some("the dehumidifier's rated capacity, litres per day"),
                    ..Default::default()
                },
            ),
            (
                "energy_factor",
                hares_types::FieldMeta {
                    description: Some("the unit's energy factor"),
                    ..Default::default()
                },
            ),
            (
                "integrated_energy_factor",
                hares_types::FieldMeta {
                    description: Some("the unit's integrated energy factor"),
                    ..Default::default()
                },
            ),
            (
                "dehumidifier_type",
                hares_types::FieldMeta {
                    description: Some(
                        "the unit's product class (`portable` or `whole-home`); fixes the \
                         integrated-energy-factor test condition",
                    ),
                    ..Default::default()
                },
            ),
            (
                "fraction_served",
                hares_types::FieldMeta {
                    description: Some("the fraction of the dehumidification load the unit serves"),
                    ..Default::default()
                },
            ),
            (
                "target_rh",
                hares_types::FieldMeta {
                    description: Some("the dehumidifier's target relative humidity"),
                    ..Default::default()
                },
            ),
            (
                "part_load_curve_coeffs",
                hares_types::FieldMeta {
                    description: Some("the part-load curve's coefficients"),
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
                "off_cycle_parasitic_load_w",
                hares_types::FieldMeta {
                    description: Some("the off-cycle parasitic load, watts"),
                    ..Default::default()
                },
            ),
            (
                "min_operating_temp_c",
                hares_types::FieldMeta {
                    description: Some(
                        "the unit's minimum operating temperature in Celsius; omit for the \
                         default, null disables the lockout",
                    ),
                    ..Default::default()
                },
            ),
            (
                "max_operating_temp_c",
                hares_types::FieldMeta {
                    description: Some(
                        "the unit's maximum operating temperature in Celsius; omit for the \
                         default, null disables the lockout",
                    ),
                    ..Default::default()
                },
            ),
        ]);
        // The empty object defaults `dehumidifier_type` to `None`, which the
        // schema inference publishes as the advisory `Number`; the override merge
        // accepts the kebab-case string the enum serializes to, so the
        // published schema must say so.
        crate::describe_fields::patch_field_type(
            &mut schemas,
            "dehumidifier_type",
            hares_types::ValueType::String,
        );
        schemas
    }
}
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
    fn central_ac_config_round_trips() {
        let cfg = CentralAirConditionerConfig {
            design_airflow_m3_s: None,
            plf_cd: None,
            speed_control_mode: None,
            equipment_id: Some(1),
            zone_id: Some(1),
            capacity_w: 12_000.0,
            eir: 16.0,
            shr: Some(0.75),
            number_of_speeds: 2,
            stage_capacities_w: Some(vec![6_000.0, 12_000.0]),
            stage_eirs: Some(vec![0.25, 0.22]),
            stage_shrs: Some(vec![0.78, 0.72]),
            fan_power_w: Some(300.0),
            fan_power_w_per_cfm: None,
            setpoint: HvacSetpointConfig::default(),
            hysteresis_c: None,
            airflow_m3_s_per_w: Some(crate::hvac::hvac_core::AIRFLOW_CENTRAL_AC_M3_S_PER_W),
            fraction_load_served: Some(1.0),
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            duct: DuctConfig {
                dse_heat: Some(0.8),
                dse_cool: Some(0.85),
                ..DuctConfig::default()
            },
            system_type: Some("split".to_string()),
            startup_cd: None,
            biquadratic_x1_min: Some(12.0),
            biquadratic_x1_max: Some(24.0),
            biquadratic_x2_min: Some(18.0),
            biquadratic_x2_max: Some(46.0),
            ff_min: Some(0.6),
            ff_max: Some(1.2),
            plf_min: Some(0.7),
            plf_max: Some(1.0),
            capacity_biquadratic_coeffs: None,
            eir_biquadratic_coeffs: None,
            eir_plr_coefficients: None,
            cap_ff_coeffs: None,
            eir_ff_coeffs: None,
            charge_defect_ratio: None,
            min_oat_compressor_cooling_c: None,
            economizer: None,
            curves: None,
            secondary_pf: None,
        };
        let ec = typed_config(cfg.clone());
        assert!(ec.is_typed());
        let recovered: CentralAirConditionerConfig = ec.typed().unwrap();
        assert!((recovered.eir - cfg.eir).abs() < 1e-12);
        assert!((recovered.capacity_w - cfg.capacity_w).abs() < 1e-12);
        assert_eq!(recovered.stage_shrs, cfg.stage_shrs);
        assert_eq!(recovered.biquadratic_x1_min, cfg.biquadratic_x1_min);
        assert_eq!(recovered.ff_min, cfg.ff_min);
        assert_eq!(recovered.plf_max, cfg.plf_max);
    }

    #[test]
    fn central_ac_rejects_unknown_fields() {
        let data = serde_json::json!({
            "capacity_w": 12000.0,
            "eir": 16.0,
            "unknown_key": true,
        });
        let ec = EquipmentConfig::with_payload(
            "test".to_string(),
            "Central AC".to_string(),
            ConfigPayload::Typed {
                type_name: "Central AC".to_string(),
                version: 1,
                data,
            },
        );
        let result: crate::Result<CentralAirConditionerConfig> = ec.typed();
        assert!(result.is_err());
    }

    #[test]
    fn central_ac_rejects_zero_capacity() {
        let cfg = CentralAirConditionerConfig {
            design_airflow_m3_s: None,
            plf_cd: None,
            speed_control_mode: None,
            equipment_id: None,
            zone_id: None,
            capacity_w: 0.0,
            eir: 16.0,
            shr: None,
            number_of_speeds: 1,
            stage_capacities_w: None,
            stage_eirs: None,
            stage_shrs: None,
            fan_power_w: None,
            fan_power_w_per_cfm: None,
            setpoint: HvacSetpointConfig::default(),
            hysteresis_c: None,
            airflow_m3_s_per_w: None,
            fraction_load_served: None,
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            duct: DuctConfig::default(),
            system_type: None,
            startup_cd: None,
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
            charge_defect_ratio: None,
            min_oat_compressor_cooling_c: None,
            economizer: None,
            curves: None,
            secondary_pf: None,
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn central_ac_rejects_negative_seer() {
        let cfg = CentralAirConditionerConfig {
            design_airflow_m3_s: None,
            plf_cd: None,
            speed_control_mode: None,
            equipment_id: None,
            zone_id: None,
            capacity_w: 12_000.0,
            eir: -1.0,
            shr: None,
            number_of_speeds: 1,
            stage_capacities_w: None,
            stage_eirs: None,
            stage_shrs: None,
            fan_power_w: None,
            fan_power_w_per_cfm: None,
            setpoint: HvacSetpointConfig::default(),
            hysteresis_c: None,
            airflow_m3_s_per_w: None,
            fraction_load_served: None,
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            duct: DuctConfig::default(),
            system_type: None,
            startup_cd: None,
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
            charge_defect_ratio: None,
            min_oat_compressor_cooling_c: None,
            economizer: None,
            curves: None,
            secondary_pf: None,
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn central_ac_rejects_unsupported_speed_count() {
        let cfg = CentralAirConditionerConfig {
            design_airflow_m3_s: None,
            plf_cd: None,
            speed_control_mode: None,
            equipment_id: None,
            zone_id: None,
            capacity_w: 12_000.0,
            eir: 0.25,
            shr: None,
            number_of_speeds: 3,
            stage_capacities_w: None,
            stage_eirs: None,
            stage_shrs: None,
            fan_power_w: None,
            fan_power_w_per_cfm: None,
            setpoint: HvacSetpointConfig::default(),
            hysteresis_c: None,
            airflow_m3_s_per_w: None,
            fraction_load_served: None,
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            duct: DuctConfig::default(),
            system_type: None,
            startup_cd: None,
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
            charge_defect_ratio: None,
            min_oat_compressor_cooling_c: None,
            economizer: None,
            curves: None,
            secondary_pf: None,
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn central_ac_rejects_stage_length_mismatch() {
        let cfg = CentralAirConditionerConfig {
            design_airflow_m3_s: None,
            plf_cd: None,
            speed_control_mode: None,
            equipment_id: None,
            zone_id: None,
            capacity_w: 12_000.0,
            eir: 0.25,
            shr: None,
            number_of_speeds: 4,
            stage_capacities_w: Some(vec![3_000.0, 6_000.0, 9_000.0]),
            stage_eirs: Some(vec![0.20, 0.22, 0.24, 0.26]),
            stage_shrs: None,
            fan_power_w: None,
            fan_power_w_per_cfm: None,
            setpoint: HvacSetpointConfig::default(),
            hysteresis_c: None,
            airflow_m3_s_per_w: None,
            fraction_load_served: None,
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            duct: DuctConfig::default(),
            system_type: None,
            startup_cd: None,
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
            charge_defect_ratio: None,
            min_oat_compressor_cooling_c: None,
            economizer: None,
            curves: None,
            secondary_pf: None,
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn central_ac_typed_speed_mode_and_cd_follow_speed_count() {
        let mut cfg = CentralAirConditionerConfig {
            design_airflow_m3_s: None,
            plf_cd: None,
            speed_control_mode: None,
            equipment_id: None,
            zone_id: None,
            capacity_w: 12_000.0,
            eir: 0.25,
            shr: None,
            number_of_speeds: 2,
            stage_capacities_w: Some(vec![6_000.0, 12_000.0]),
            stage_eirs: None,
            stage_shrs: None,
            fan_power_w: None,
            fan_power_w_per_cfm: None,
            setpoint: HvacSetpointConfig::default(),
            hysteresis_c: None,
            airflow_m3_s_per_w: None,
            fraction_load_served: None,
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            duct: DuctConfig::default(),
            system_type: None,
            startup_cd: None,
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
            charge_defect_ratio: None,
            min_oat_compressor_cooling_c: None,
            economizer: None,
            curves: None,
            secondary_pf: None,
        };

        assert_eq!(
            cfg.cooling_speed_control_mode(),
            SpeedControlMode::TwoSpeedSetpoint
        );
        assert_eq!(cfg.derived_cooling_startup_cd(), Some(0.11));

        cfg.number_of_speeds = 4;
        cfg.stage_capacities_w = Some(vec![3_000.0, 6_000.0, 9_000.0, 12_000.0]);
        assert_eq!(
            cfg.cooling_speed_control_mode(),
            SpeedControlMode::VariableSpeedIdeal
        );
        assert_eq!(cfg.derived_cooling_startup_cd(), Some(0.0));
    }

    #[test]
    fn single_speed_ac_cd_derived_from_seer() {
        fn make_single_speed(eir: f64) -> CentralAirConditionerConfig {
            CentralAirConditionerConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: None,
                capacity_w: 10_000.0,
                eir,
                shr: None,
                number_of_speeds: 1,
                stage_capacities_w: None,
                stage_eirs: None,
                stage_shrs: None,
                fan_power_w: None,
                fan_power_w_per_cfm: None,
                setpoint: HvacSetpointConfig::default(),
                hysteresis_c: None,
                airflow_m3_s_per_w: None,
                fraction_load_served: None,
                crankcase_heater_w: None,
                crankcase_heater_threshold_c: None,
                crankcase_capacity_curve_coeffs: None,
                duct: DuctConfig::default(),
                system_type: None,
                startup_cd: None,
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
                charge_defect_ratio: None,
                min_oat_compressor_cooling_c: None,
                economizer: None,
                curves: None,
                secondary_pf: None,
            }
        }

        // SEER 13 → eir = 3.412141633 / 13 ≈ 0.2624
        let eir_seer13 = 3.412_141_633 / 13.0;
        let cfg_13 = make_single_speed(eir_seer13);
        assert_eq!(cfg_13.derived_cooling_startup_cd(), Some(0.07));

        // SEER 16 (high efficiency) → c_d = 0.07
        let eir_seer16 = 3.412_141_633 / 16.0;
        let cfg_16 = make_single_speed(eir_seer16);
        assert_eq!(cfg_16.derived_cooling_startup_cd(), Some(0.07));

        // SEER 10 (older unit) → c_d = 0.20
        let eir_seer10 = 3.412_141_633 / 10.0;
        let cfg_10 = make_single_speed(eir_seer10);
        assert_eq!(cfg_10.derived_cooling_startup_cd(), Some(0.20));

        // Explicit startup_cd overrides the SEER-derived default.
        let mut cfg_override = make_single_speed(eir_seer16);
        cfg_override.startup_cd = Some(0.15);
        assert_eq!(cfg_override.derived_cooling_startup_cd(), Some(0.15));
    }

    #[test]
    fn room_ac_config_round_trips() {
        let cfg = RoomAcConfig {
            design_airflow_m3_s: None,
            fan_power_w_per_m3_s: None,
            plf_cd: None,
            equipment_id: Some(2),
            zone_id: Some(1),
            capacity_w: 3_500.0,
            eir: 10.0,
            setpoint: HvacSetpointConfig::default(),
            hysteresis_c: None,
            airflow_m3_s_per_w: Some(crate::hvac::hvac_core::AIRFLOW_ROOM_AC_M3_S_PER_W),
            biquadratic_x1_min: Some(10.0),
            biquadratic_x1_max: Some(25.0),
            biquadratic_x2_min: None,
            biquadratic_x2_max: None,
            ff_min: None,
            ff_max: None,
            plf_min: None,
            plf_max: None,
            shr: None,
            startup_cd: None,
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            min_oat_compressor_cooling_c: None,
            fraction_load_served: None,
            curves: None,
            secondary_pf: None,
        };
        let ec = typed_config(cfg.clone());
        let recovered: RoomAcConfig = ec.typed().unwrap();
        assert!((recovered.eir - cfg.eir).abs() < 1e-12);
        assert!((recovered.capacity_w - cfg.capacity_w).abs() < 1e-12);
        assert_eq!(recovered.biquadratic_x1_min, cfg.biquadratic_x1_min);
    }

    #[test]
    fn room_ac_rejects_zero_eer() {
        let cfg = RoomAcConfig {
            design_airflow_m3_s: None,
            fan_power_w_per_m3_s: None,
            plf_cd: None,
            equipment_id: None,
            zone_id: None,
            capacity_w: 3_500.0,
            eir: 0.0,
            setpoint: HvacSetpointConfig::default(),
            hysteresis_c: None,
            airflow_m3_s_per_w: None,
            biquadratic_x1_min: None,
            biquadratic_x1_max: None,
            biquadratic_x2_min: None,
            biquadratic_x2_max: None,
            ff_min: None,
            ff_max: None,
            plf_min: None,
            plf_max: None,
            shr: None,
            startup_cd: None,
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            min_oat_compressor_cooling_c: None,
            fraction_load_served: None,
            curves: None,
            secondary_pf: None,
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn room_ac_rejects_nan_capacity() {
        let cfg = RoomAcConfig {
            design_airflow_m3_s: None,
            fan_power_w_per_m3_s: None,
            plf_cd: None,
            equipment_id: None,
            zone_id: None,
            capacity_w: f64::NAN,
            eir: 10.0,
            setpoint: HvacSetpointConfig::default(),
            hysteresis_c: None,
            airflow_m3_s_per_w: None,
            biquadratic_x1_min: None,
            biquadratic_x1_max: None,
            biquadratic_x2_min: None,
            biquadratic_x2_max: None,
            ff_min: None,
            ff_max: None,
            plf_min: None,
            plf_max: None,
            shr: None,
            startup_cd: None,
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            min_oat_compressor_cooling_c: None,
            fraction_load_served: None,
            curves: None,
            secondary_pf: None,
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn room_ac_derived_cd_from_high_seer_eir() {
        // SEER 14 → eir = BTU_PER_HR_PER_W / 14.0
        let eir = BTU_PER_HR_PER_W / 14.0;
        let cfg = RoomAcConfig {
            design_airflow_m3_s: None,
            fan_power_w_per_m3_s: None,
            plf_cd: None,
            equipment_id: None,
            zone_id: None,
            capacity_w: 3_500.0,
            eir,
            setpoint: HvacSetpointConfig::default(),
            hysteresis_c: None,
            airflow_m3_s_per_w: None,
            biquadratic_x1_min: None,
            biquadratic_x1_max: None,
            biquadratic_x2_min: None,
            biquadratic_x2_max: None,
            ff_min: None,
            ff_max: None,
            plf_min: None,
            plf_max: None,
            shr: None,
            startup_cd: None,
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            min_oat_compressor_cooling_c: None,
            fraction_load_served: None,
            curves: None,
            secondary_pf: None,
        };
        assert_eq!(cfg.derived_cooling_startup_cd(), Some(0.07));
    }

    #[test]
    fn room_ac_derived_cd_from_low_seer_eir() {
        // SEER 9 → eir = BTU_PER_HR_PER_W / 9.0
        let eir = BTU_PER_HR_PER_W / 9.0;
        let cfg = RoomAcConfig {
            design_airflow_m3_s: None,
            fan_power_w_per_m3_s: None,
            plf_cd: None,
            equipment_id: None,
            zone_id: None,
            capacity_w: 3_500.0,
            eir,
            setpoint: HvacSetpointConfig::default(),
            hysteresis_c: None,
            airflow_m3_s_per_w: None,
            biquadratic_x1_min: None,
            biquadratic_x1_max: None,
            biquadratic_x2_min: None,
            biquadratic_x2_max: None,
            ff_min: None,
            ff_max: None,
            plf_min: None,
            plf_max: None,
            shr: None,
            startup_cd: None,
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            min_oat_compressor_cooling_c: None,
            fraction_load_served: None,
            curves: None,
            secondary_pf: None,
        };
        assert_eq!(cfg.derived_cooling_startup_cd(), Some(0.20));
    }

    #[test]
    fn room_ac_explicit_startup_cd_overrides_derived() {
        let eir = BTU_PER_HR_PER_W / 14.0;
        let cfg = RoomAcConfig {
            design_airflow_m3_s: None,
            fan_power_w_per_m3_s: None,
            plf_cd: None,
            equipment_id: None,
            zone_id: None,
            capacity_w: 3_500.0,
            eir,
            setpoint: HvacSetpointConfig::default(),
            hysteresis_c: None,
            airflow_m3_s_per_w: None,
            biquadratic_x1_min: None,
            biquadratic_x1_max: None,
            biquadratic_x2_min: None,
            biquadratic_x2_max: None,
            ff_min: None,
            ff_max: None,
            plf_min: None,
            plf_max: None,
            shr: None,
            startup_cd: Some(0.15),
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            min_oat_compressor_cooling_c: None,
            fraction_load_served: None,
            curves: None,
            secondary_pf: None,
        };
        assert_eq!(cfg.derived_cooling_startup_cd(), Some(0.15));
    }

    #[test]
    fn room_ac_derived_cd_returns_none_for_invalid_eir() {
        let cfg = RoomAcConfig {
            design_airflow_m3_s: None,
            fan_power_w_per_m3_s: None,
            plf_cd: None,
            equipment_id: None,
            zone_id: None,
            capacity_w: 3_500.0,
            eir: 0.0,
            setpoint: HvacSetpointConfig::default(),
            hysteresis_c: None,
            airflow_m3_s_per_w: None,
            biquadratic_x1_min: None,
            biquadratic_x1_max: None,
            biquadratic_x2_min: None,
            biquadratic_x2_max: None,
            ff_min: None,
            ff_max: None,
            plf_min: None,
            plf_max: None,
            shr: None,
            startup_cd: None,
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            min_oat_compressor_cooling_c: None,
            fraction_load_served: None,
            curves: None,
            secondary_pf: None,
        };
        assert_eq!(cfg.derived_cooling_startup_cd(), None);
    }

    #[test]
    fn dehumidifier_config_round_trips() {
        let cfg = DehumidifierConfig {
            equipment_id: Some(1),
            zone_id: Some(1),
            capacity_liters_per_day: Some(33.1223531),
            energy_factor: Some(2.0),
            integrated_energy_factor: None,
            dehumidifier_type: None,
            fraction_served: Some(1.0),
            target_rh: Some(0.50),
            part_load_curve_coeffs: None,
            plf_min: None,
            off_cycle_parasitic_load_w: Some(5.0),
            min_operating_temp_c: None,
            max_operating_temp_c: None,
        };
        let ec = typed_config(cfg.clone());
        let recovered: DehumidifierConfig = ec.typed().unwrap();
        assert!(
            (recovered.capacity_liters_per_day.unwrap() - cfg.capacity_liters_per_day.unwrap())
                .abs()
                < 1e-12
        );
        assert!(
            (recovered.off_cycle_parasitic_load_w.unwrap()
                - cfg.off_cycle_parasitic_load_w.unwrap())
            .abs()
                < 1e-12
        );
    }

    #[test]
    fn dehumidifier_rejects_zero_capacity() {
        let cfg = DehumidifierConfig {
            equipment_id: None,
            zone_id: None,
            capacity_liters_per_day: Some(0.0),
            energy_factor: None,
            integrated_energy_factor: None,
            dehumidifier_type: None,
            fraction_served: None,
            target_rh: None,
            part_load_curve_coeffs: None,
            plf_min: None,
            off_cycle_parasitic_load_w: None,
            min_operating_temp_c: None,
            max_operating_temp_c: None,
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn dehumidifier_rejects_infinite_energy_factor() {
        let cfg = DehumidifierConfig {
            equipment_id: None,
            zone_id: None,
            capacity_liters_per_day: Some(14.195),
            energy_factor: Some(f64::INFINITY),
            integrated_energy_factor: None,
            dehumidifier_type: None,
            fraction_served: None,
            target_rh: None,
            part_load_curve_coeffs: None,
            plf_min: None,
            off_cycle_parasitic_load_w: None,
            min_operating_temp_c: None,
            max_operating_temp_c: None,
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn dehumidifier_rejects_unknown_fields() {
        let data = serde_json::json!({
            "capacity_liters_per_day": 33.1223531,
            "unknown_field": true,
        });
        let ec = EquipmentConfig::with_payload(
            "test".to_string(),
            "Dehumidifier".to_string(),
            ConfigPayload::Typed {
                type_name: "Dehumidifier".to_string(),
                version: 1,
                data,
            },
        );
        let result: crate::Result<DehumidifierConfig> = ec.typed();
        assert!(result.is_err());
    }

    #[test]
    fn dehumidifier_rejects_negative_parasitic() {
        let cfg = DehumidifierConfig {
            equipment_id: None,
            zone_id: None,
            capacity_liters_per_day: Some(14.195),
            energy_factor: Some(2.0),
            integrated_energy_factor: None,
            dehumidifier_type: None,
            fraction_served: None,
            target_rh: None,
            part_load_curve_coeffs: None,
            plf_min: None,
            off_cycle_parasitic_load_w: Some(-1.0),
            min_operating_temp_c: None,
            max_operating_temp_c: None,
        };
        assert!(cfg.validate().is_err());
    }

    fn valid_dehumidifier_config() -> DehumidifierConfig {
        DehumidifierConfig {
            equipment_id: None,
            zone_id: None,
            capacity_liters_per_day: Some(14.195),
            energy_factor: Some(2.0),
            integrated_energy_factor: None,
            dehumidifier_type: None,
            fraction_served: None,
            target_rh: None,
            part_load_curve_coeffs: None,
            plf_min: None,
            off_cycle_parasitic_load_w: None,
            min_operating_temp_c: None,
            max_operating_temp_c: None,
        }
    }

    #[test]
    fn dehumidifier_rejects_invalid_plf_min() {
        for bad in [f64::NAN, f64::INFINITY, -0.1, 1.1] {
            let mut cfg = valid_dehumidifier_config();
            cfg.plf_min = Some(bad);
            assert!(cfg.validate().is_err(), "plf_min {bad} must be rejected");
        }
        let mut cfg = valid_dehumidifier_config();
        cfg.plf_min = Some(0.7);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn dehumidifier_rejects_invalid_fraction_served() {
        for bad in [f64::NAN, f64::INFINITY, -0.1, 1.1] {
            let mut cfg = valid_dehumidifier_config();
            cfg.fraction_served = Some(bad);
            assert!(
                cfg.validate().is_err(),
                "fraction_served {bad} must be rejected"
            );
        }
    }

    #[test]
    fn dehumidifier_rejects_invalid_target_rh() {
        for bad in [f64::NAN, f64::INFINITY, -0.1, 100.1] {
            let mut cfg = valid_dehumidifier_config();
            cfg.target_rh = Some(bad);
            assert!(cfg.validate().is_err(), "target_rh {bad} must be rejected");
        }
        for ok in [0.0, 0.5, 1.0, 50.0, 100.0] {
            let mut cfg = valid_dehumidifier_config();
            cfg.target_rh = Some(ok);
            assert!(cfg.validate().is_ok(), "target_rh {ok} must be accepted");
        }
    }

    #[test]
    fn dehumidifier_ief_without_type_is_rejected() {
        let mut cfg = valid_dehumidifier_config();
        cfg.energy_factor = None;
        cfg.integrated_energy_factor = Some(2.0);
        cfg.dehumidifier_type = None;
        let err = cfg
            .validate()
            .expect_err("IEF without dehumidifier_type must be rejected");
        assert!(
            err.to_string().contains("dehumidifier_type"),
            "the error must name dehumidifier_type: {err}"
        );
        cfg.dehumidifier_type = Some(DehumidifierType::Portable);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn dehumidifier_type_serializes_as_kebab_case() {
        assert_eq!(
            serde_json::to_value(DehumidifierType::Portable).unwrap(),
            serde_json::json!("portable")
        );
        assert_eq!(
            serde_json::to_value(DehumidifierType::WholeHome).unwrap(),
            serde_json::json!("whole-home")
        );
        let parsed: DehumidifierType =
            serde_json::from_value(serde_json::json!("whole-home")).unwrap();
        assert_eq!(parsed, DehumidifierType::WholeHome);
    }

    #[test]
    fn dehumidifier_schema_publishes_dehumidifier_type_as_string() {
        use hares_types::{DescribeFields, ValueType};
        let fields = DehumidifierConfig::fields();
        let field = fields
            .iter()
            .find(|field| field.name == "dehumidifier_type")
            .expect("the schema must publish dehumidifier_type");
        assert_eq!(field.value_type, ValueType::String);
    }

    #[test]
    fn dehumidifier_operating_limit_distinguishes_omitted_null_and_value() {
        // Omitted: the outer `None` keeps the documented default limit.
        let omitted: DehumidifierConfig = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(omitted.min_operating_temp_c, None);
        assert_eq!(omitted.max_operating_temp_c, None);

        // Explicit null: `Some(None)` disables the lockout on that side.
        let disabled: DehumidifierConfig = serde_json::from_value(serde_json::json!({
            "min_operating_temp_c": null,
            "max_operating_temp_c": null,
        }))
        .unwrap();
        assert_eq!(disabled.min_operating_temp_c, Some(None));
        assert_eq!(disabled.max_operating_temp_c, Some(None));

        // A number overrides the limit.
        let overridden: DehumidifierConfig = serde_json::from_value(serde_json::json!({
            "min_operating_temp_c": 5.0,
            "max_operating_temp_c": 45.0,
        }))
        .unwrap();
        assert_eq!(overridden.min_operating_temp_c, Some(Some(5.0)));
        assert_eq!(overridden.max_operating_temp_c, Some(Some(45.0)));
    }

    #[test]
    fn dehumidifier_operating_limit_round_trips_through_typed_config() {
        let mut cfg = valid_dehumidifier_config();
        cfg.min_operating_temp_c = Some(None);
        cfg.max_operating_temp_c = Some(Some(45.0));
        let recovered: DehumidifierConfig = typed_config(cfg).typed().unwrap();
        assert_eq!(recovered.min_operating_temp_c, Some(None));
        assert_eq!(recovered.max_operating_temp_c, Some(Some(45.0)));

        // An omitted limit stays omitted, so the runtime default applies.
        let defaulted: DehumidifierConfig =
            typed_config(valid_dehumidifier_config()).typed().unwrap();
        assert_eq!(defaulted.min_operating_temp_c, None);
        assert_eq!(defaulted.max_operating_temp_c, None);
    }

    #[test]
    fn dehumidifier_rejects_non_finite_operating_limit_override() {
        for bad in [f64::NAN, f64::INFINITY] {
            let mut cfg = valid_dehumidifier_config();
            cfg.min_operating_temp_c = Some(Some(bad));
            assert!(
                cfg.validate().is_err(),
                "min_operating_temp_c override {bad} must be rejected"
            );
            // `from_typed` must reject it before serde_json maps the override
            // to null and silently collapses it into a disabled limit.
            let rejected =
                EquipmentConfig::from_typed("test".to_string(), "Dehumidifier".to_string(), cfg);
            assert!(
                rejected.is_err(),
                "from_typed must reject a non-finite min_operating_temp_c override"
            );
        }
    }

    #[test]
    fn dehumidifier_rejects_inverted_explicit_operating_limits() {
        let mut cfg = valid_dehumidifier_config();
        cfg.min_operating_temp_c = Some(Some(40.0));
        cfg.max_operating_temp_c = Some(Some(10.0));
        assert!(cfg.validate().is_err());
        // A disabled side imposes no ordering constraint.
        cfg.max_operating_temp_c = Some(None);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn dehumidifier_rejects_override_inverted_with_default_limit() {
        let mut high_minimum = valid_dehumidifier_config();
        high_minimum.min_operating_temp_c = Some(Some(45.0));
        assert!(
            high_minimum.validate().is_err(),
            "a 45 C minimum conflicts with the default 40 C maximum"
        );

        let mut low_maximum = valid_dehumidifier_config();
        low_maximum.max_operating_temp_c = Some(Some(5.0));
        assert!(
            low_maximum.validate().is_err(),
            "a 5 C maximum conflicts with the default 10 C minimum"
        );

        let mut valid = valid_dehumidifier_config();
        valid.min_operating_temp_c = Some(Some(5.0));
        assert!(valid.validate().is_ok());
        valid.min_operating_temp_c = None;
        valid.max_operating_temp_c = Some(Some(45.0));
        assert!(valid.validate().is_ok());
    }

    // --- Shared default and validation regression tests ---

    #[test]
    fn central_ac_number_of_speeds_defaults_to_one() {
        let json = serde_json::json!({ "capacity_w": 10_000.0, "eir": 0.25 });
        let cfg: CentralAirConditionerConfig = serde_json::from_value(json).unwrap();
        assert_eq!(
            cfg.number_of_speeds, 1,
            "default_one() must return 1 for CentralAirConditionerConfig.number_of_speeds"
        );
    }

    #[test]
    fn cooling_equipment_type_name_literals() {
        assert_eq!(
            CentralAirConditionerConfig::equipment_type_name(),
            "Central AC",
            "CentralAirConditionerConfig type name must be 'Central AC'"
        );
        assert_eq!(
            RoomAcConfig::equipment_type_name(),
            "Room AC",
            "RoomAcConfig type name must be 'Room AC'"
        );
        assert_eq!(
            DehumidifierConfig::equipment_type_name(),
            "Dehumidifier",
            "DehumidifierConfig type name must be 'Dehumidifier'"
        );
    }

    #[test]
    fn room_ac_rejects_nan_startup_cd() {
        let cfg = RoomAcConfig {
            design_airflow_m3_s: None,
            fan_power_w_per_m3_s: None,
            plf_cd: None,
            startup_cd: Some(f64::NAN),
            equipment_id: None,
            zone_id: None,
            capacity_w: 3_500.0,
            eir: 10.0,
            setpoint: HvacSetpointConfig::default(),
            hysteresis_c: None,
            airflow_m3_s_per_w: None,
            biquadratic_x1_min: None,
            biquadratic_x1_max: None,
            biquadratic_x2_min: None,
            biquadratic_x2_max: None,
            ff_min: None,
            ff_max: None,
            plf_min: None,
            plf_max: None,
            shr: None,
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            min_oat_compressor_cooling_c: None,
            fraction_load_served: None,
            curves: None,
            secondary_pf: None,
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn room_ac_rejects_negative_startup_cd() {
        let cfg = RoomAcConfig {
            design_airflow_m3_s: None,
            fan_power_w_per_m3_s: None,
            plf_cd: None,
            startup_cd: Some(-0.5),
            equipment_id: None,
            zone_id: None,
            capacity_w: 3_500.0,
            eir: 10.0,
            setpoint: HvacSetpointConfig::default(),
            hysteresis_c: None,
            airflow_m3_s_per_w: None,
            biquadratic_x1_min: None,
            biquadratic_x1_max: None,
            biquadratic_x2_min: None,
            biquadratic_x2_max: None,
            ff_min: None,
            ff_max: None,
            plf_min: None,
            plf_max: None,
            shr: None,
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            min_oat_compressor_cooling_c: None,
            fraction_load_served: None,
            curves: None,
            secondary_pf: None,
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn central_ac_derived_plf_cd_ignores_explicit_startup_cd() {
        let eir = 3.412_141_633 / 10.0;
        let cfg = CentralAirConditionerConfig {
            design_airflow_m3_s: None,
            plf_cd: None,
            speed_control_mode: None,
            equipment_id: None,
            zone_id: None,
            capacity_w: 10_000.0,
            eir,
            shr: None,
            number_of_speeds: 1,
            stage_capacities_w: None,
            stage_eirs: None,
            stage_shrs: None,
            fan_power_w: None,
            fan_power_w_per_cfm: None,
            setpoint: HvacSetpointConfig::default(),
            hysteresis_c: None,
            airflow_m3_s_per_w: None,
            fraction_load_served: None,
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            duct: DuctConfig::default(),
            system_type: None,
            startup_cd: Some(0.15),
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
            charge_defect_ratio: None,
            min_oat_compressor_cooling_c: None,
            economizer: None,
            curves: None,
            secondary_pf: None,
        };
        // derived_plf_cd ignores startup_cd; returns SEER-derived value (SEER=10 → 0.20).
        assert_eq!(cfg.derived_plf_cd(), Some(0.20));
        // derived_cooling_startup_cd still returns the explicit override.
        assert_eq!(cfg.derived_cooling_startup_cd(), Some(0.15));
    }

    #[test]
    fn room_ac_derived_plf_cd_ignores_explicit_startup_cd() {
        let eir = BTU_PER_HR_PER_W / 14.0;
        let cfg = RoomAcConfig {
            design_airflow_m3_s: None,
            fan_power_w_per_m3_s: None,
            plf_cd: None,
            equipment_id: None,
            zone_id: None,
            capacity_w: 3_500.0,
            eir,
            setpoint: HvacSetpointConfig::default(),
            hysteresis_c: None,
            airflow_m3_s_per_w: None,
            biquadratic_x1_min: None,
            biquadratic_x1_max: None,
            biquadratic_x2_min: None,
            biquadratic_x2_max: None,
            ff_min: None,
            ff_max: None,
            plf_min: None,
            plf_max: None,
            shr: None,
            startup_cd: Some(0.15),
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            min_oat_compressor_cooling_c: None,
            fraction_load_served: None,
            curves: None,
            secondary_pf: None,
        };
        // derived_plf_cd ignores startup_cd; returns SEER-derived value (SEER=14 → 0.07).
        assert_eq!(cfg.derived_plf_cd(), Some(0.07));
        // derived_cooling_startup_cd still returns the explicit override.
        assert_eq!(cfg.derived_cooling_startup_cd(), Some(0.15));
    }

    /// An explicit `plf_cd` overrides the speed/SEER-derived cycling
    /// coefficient without touching the Winkler startup ramp.
    #[test]
    fn explicit_plf_cd_overrides_the_derived_coefficient() {
        let room: RoomAcConfig = serde_json::from_value(serde_json::json!({
            "capacity_w": 3_500.0,
            "eir": 0.3,
            "plf_cd": 0.25,
        }))
        .expect("minimal room AC config deserializes");
        assert_eq!(room.derived_plf_cd(), Some(0.25));
        // The startup ramp Cd still derives from the EIR (SEER 11.4 → 0.20).
        assert_eq!(room.derived_cooling_startup_cd(), Some(0.20));

        let central: CentralAirConditionerConfig = serde_json::from_value(serde_json::json!({
            "capacity_w": 10_000.0,
            "eir": 0.34,
            "number_of_speeds": 1,
            "plf_cd": 0.25,
        }))
        .expect("minimal central AC config deserializes");
        assert_eq!(central.derived_plf_cd(), Some(0.25));
        assert_eq!(central.derived_cooling_startup_cd(), Some(0.20));
        assert_eq!(central.startup_cd, None);
    }

    /// A `plf_cd` outside the fraction range (or non-finite) is refused at
    /// validation rather than silently clamped.
    #[test]
    fn plf_cd_out_of_range_is_rejected() {
        let mut central: CentralAirConditionerConfig = serde_json::from_value(serde_json::json!({
            "capacity_w": 10_000.0,
            "eir": 0.34,
        }))
        .expect("minimal central AC config deserializes");
        for bad in [-0.1, 1.5, f64::NAN, f64::INFINITY] {
            central.plf_cd = Some(bad);
            let err = central
                .validate()
                .expect_err("an invalid plf_cd must be rejected");
            assert!(err.to_string().contains("plf_cd"), "{err}");
        }

        let mut room: RoomAcConfig = serde_json::from_value(serde_json::json!({
            "capacity_w": 3_500.0,
            "eir": 0.3,
        }))
        .expect("minimal room AC config deserializes");
        room.plf_cd = Some(2.0);
        let err = room
            .validate()
            .expect_err("an invalid room AC plf_cd must be rejected");
        assert!(err.to_string().contains("plf_cd"), "{err}");
    }

    /// The load fraction controls metered output while zone delivery remains
    /// unscaled, so a non-finite or out-of-range value is a configuration
    /// error rather than a value to clamp. The inclusive endpoints are valid.
    #[test]
    fn central_ac_validate_rejects_non_finite_or_out_of_range_load_fraction() {
        let mut cfg: CentralAirConditionerConfig = serde_json::from_value(serde_json::json!({
            "capacity_w": 12_000.0,
            "eir": 16.0,
        }))
        .expect("minimal central AC config deserializes");

        for bad in [-0.1, 1.1, f64::NAN, f64::INFINITY] {
            cfg.fraction_load_served = Some(bad);
            let err = cfg
                .validate()
                .expect_err("out-of-range load fraction must be rejected");
            assert!(
                matches!(err, hares_types::HaresError::Equipment(_)),
                "expected HaresError::Equipment, got {err:?}"
            );
            assert!(
                err.to_string().contains("fraction_load_served"),
                "error must name the field, got: {err}"
            );
        }

        for good in [None, Some(0.0), Some(0.5), Some(1.0)] {
            cfg.fraction_load_served = good;
            assert!(
                cfg.validate().is_ok(),
                "load fraction {good:?} must validate"
            );
        }
    }

    /// A room AC's load fraction round-trips: an absent fraction is omitted
    /// from the serialised form and a present value survives unchanged.
    #[test]
    fn room_ac_config_round_trips_the_load_fraction() {
        let mut cfg: RoomAcConfig = serde_json::from_value(serde_json::json!({
            "capacity_w": 3_500.0,
            "eir": 10.0,
        }))
        .expect("minimal room AC config deserializes");

        let absent = serde_json::to_value(&cfg).expect("serialize");
        assert!(
            absent.get("fraction_load_served").is_none(),
            "an absent fraction is omitted: {absent}"
        );

        cfg.fraction_load_served = Some(0.5);
        let present = serde_json::to_value(&cfg).expect("serialize");
        assert_eq!(
            present
                .get("fraction_load_served")
                .and_then(serde_json::Value::as_f64),
            Some(0.5),
            "a present fraction is serialised: {present}"
        );
        let recovered: RoomAcConfig =
            serde_json::from_value(present).expect("deserialize a present fraction");
        assert_eq!(recovered.fraction_load_served, Some(0.5));
    }

    /// A room AC's load fraction is validated fail-closed and names the field,
    /// while absent and the inclusive endpoints stay valid.
    #[test]
    fn room_ac_validate_rejects_non_finite_or_out_of_range_load_fraction() {
        let mut cfg: RoomAcConfig = serde_json::from_value(serde_json::json!({
            "capacity_w": 3_500.0,
            "eir": 10.0,
        }))
        .expect("minimal room AC config deserializes");

        for bad in [-0.1, 1.1, f64::NAN, f64::INFINITY] {
            cfg.fraction_load_served = Some(bad);
            let err = cfg
                .validate()
                .expect_err("out-of-range load fraction must be rejected");
            assert!(
                matches!(err, hares_types::HaresError::Equipment(_)),
                "expected HaresError::Equipment, got {err:?}"
            );
            assert!(
                err.to_string().contains("fraction_load_served"),
                "error must name the field, got: {err}"
            );
        }

        for good in [None, Some(0.0), Some(0.5), Some(1.0)] {
            cfg.fraction_load_served = good;
            assert!(
                cfg.validate().is_ok(),
                "load fraction {good:?} must validate"
            );
        }
    }

    /// A room AC's optional SI specific fan power defaults to absent, omits
    /// the field when unset, and round-trips an explicit override unchanged.
    #[test]
    fn room_ac_config_round_trips_specific_fan_power() {
        let mut cfg: RoomAcConfig = serde_json::from_value(serde_json::json!({
            "capacity_w": 3_500.0,
            "eir": 10.0,
        }))
        .expect("minimal room AC config deserializes");
        assert_eq!(cfg.fan_power_w_per_m3_s, None);

        let absent = serde_json::to_value(&cfg).expect("serialize");
        assert!(
            absent.get("fan_power_w_per_m3_s").is_none(),
            "an absent specific fan power is omitted: {absent}"
        );

        cfg.fan_power_w_per_m3_s = Some(500.0);
        let present = serde_json::to_value(&cfg).expect("serialize");
        assert_eq!(
            present
                .get("fan_power_w_per_m3_s")
                .and_then(serde_json::Value::as_f64),
            Some(500.0),
            "an explicit specific fan power is serialised: {present}"
        );
        let recovered: RoomAcConfig =
            serde_json::from_value(present).expect("deserialize a present specific fan power");
        assert_eq!(recovered.fan_power_w_per_m3_s, Some(500.0));
    }

    /// A room AC's specific fan power accepts absent, zero, and positive SI
    /// values and rejects negative or non-finite ones fail-closed, naming the
    /// field.
    #[test]
    fn room_ac_validate_specific_fan_power_fails_closed() {
        let mut cfg: RoomAcConfig = serde_json::from_value(serde_json::json!({
            "capacity_w": 3_500.0,
            "eir": 10.0,
        }))
        .expect("minimal room AC config deserializes");

        for good in [None, Some(0.0), Some(0.5), Some(500.0)] {
            cfg.fan_power_w_per_m3_s = good;
            assert!(
                cfg.validate().is_ok(),
                "specific fan power {good:?} must validate"
            );
        }

        for bad in [
            Some(-0.5),
            Some(f64::NAN),
            Some(f64::INFINITY),
            Some(f64::NEG_INFINITY),
        ] {
            cfg.fan_power_w_per_m3_s = bad;
            let err = cfg
                .validate()
                .expect_err("an invalid specific fan power must be rejected");
            assert!(
                matches!(err, hares_types::HaresError::Equipment(_)),
                "expected HaresError::Equipment, got {err:?}"
            );
            assert!(
                err.to_string().contains("fan_power_w_per_m3_s"),
                "error must name the field, got: {err}"
            );
        }
    }

    /// An explicit `speed_control_mode` round-trips, and an absent one
    /// deserializes to `None` without appearing in the serialized form.
    #[test]
    fn speed_control_mode_round_trips_and_stays_absent_when_unset() {
        let absent: CentralAirConditionerConfig = serde_json::from_value(serde_json::json!({
            "capacity_w": 10_000.0,
            "eir": 0.3,
            "number_of_speeds": 4,
        }))
        .expect("a config without the field deserializes");
        assert_eq!(absent.speed_control_mode, None);
        let serialized = serde_json::to_value(&absent).expect("serializes");
        assert!(
            serialized.get("speed_control_mode").is_none(),
            "an unset field must not be serialized: {serialized}"
        );

        let present: CentralAirConditionerConfig = serde_json::from_value(serde_json::json!({
            "capacity_w": 10_000.0,
            "eir": 0.3,
            "number_of_speeds": 2,
            "speed_control_mode": "TwoSpeedSetpoint",
        }))
        .expect("a config with the field deserializes");
        assert_eq!(
            present.speed_control_mode,
            Some(SpeedControlMode::TwoSpeedSetpoint)
        );
        assert_eq!(
            present.cooling_speed_control_mode(),
            SpeedControlMode::TwoSpeedSetpoint,
            "the explicit mode wins over the mini-split/system derivation"
        );
        let round_tripped: CentralAirConditionerConfig =
            serde_json::from_value(serde_json::to_value(&present).expect("serializes"))
                .expect("round-trips");
        assert_eq!(round_tripped.speed_control_mode, present.speed_control_mode);
    }

    /// A `speed_control_mode` that contradicts the declared stage count or a
    /// per-stage table is rejected fail-closed.
    #[test]
    fn validate_rejects_contradictory_speed_control_mode() {
        let cfg: CentralAirConditionerConfig = serde_json::from_value(serde_json::json!({
            "capacity_w": 10_000.0,
            "eir": 0.3,
            "number_of_speeds": 4,
            "speed_control_mode": "SingleSpeed",
        }))
        .expect("deserializes");
        let err = cfg
            .validate()
            .expect_err("SingleSpeed with four declared speeds must fail");
        assert!(
            err.to_string().contains("SingleSpeed") && err.to_string().contains("number_of_speeds"),
            "the error must name the mode and the contradiction: {err}"
        );

        let cfg: CentralAirConditionerConfig = serde_json::from_value(serde_json::json!({
            "capacity_w": 10_000.0,
            "eir": 0.3,
            "number_of_speeds": 2,
            "speed_control_mode": "TwoSpeedSetpoint",
            "stage_capacities_w": [5_000.0],
        }))
        .expect("deserializes");
        let err = cfg
            .validate()
            .expect_err("a two-speed mode with a one-stage table must fail");
        assert!(
            err.to_string().contains("stage_capacities_w"),
            "the error must name the offending table: {err}"
        );
    }

    /// The DX cooling schemas publish `curves` as the object the override
    /// merge accepts, not the advisory `Number` an `Option`'s null probes as.
    #[test]
    fn dx_cooling_configs_publish_curves_as_an_object() {
        use hares_types::{DescribeFields, ValueType};
        for (class, fields) in [
            (
                "CentralAirConditionerConfig",
                CentralAirConditionerConfig::fields(),
            ),
            ("RoomAcConfig", RoomAcConfig::fields()),
        ] {
            let curves = fields
                .iter()
                .find(|field| field.name == "curves")
                .unwrap_or_else(|| panic!("{class}: the schema must publish the curves field"));
            assert_eq!(curves.value_type, ValueType::Object, "{class}");
        }
    }
}
