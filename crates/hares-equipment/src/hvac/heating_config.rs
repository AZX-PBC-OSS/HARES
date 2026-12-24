//! Typed configuration structs for heating equipment.

use hares_types::{FluidType, FuelType, ScheduleSourceConfig};
use serde::{Deserialize, Serialize};

use crate::config::EquipmentTypedConfig;

pub use super::core_config::DuctConfig;
use super::core_config::LOAD_FRACTION_BOUNDS;
use super::core_config::default_one;
use super::core_config::equipment_type_name;
use super::core_config::validate_design_airflow_m3_s;
use super::core_config::validate_eir;
use super::core_config::validate_fan_power_w;
use super::core_config::validate_load_fraction;
use super::core_config::validate_specific_fan_power;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HvacSetpointConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heating_setpoint_c: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heating_setpoint_source: Option<ScheduleSourceConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooling_setpoint_c: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooling_setpoint_source: Option<ScheduleSourceConfig>,
    /// Minimum seconds since the last thermostat mode switch before another
    /// transition is allowed. `None` leaves the consuming class's default
    /// (60 s for the unified cycling classes; `Ideal HVAC` rejects a
    /// configured value); nonzero values below the timestep clamp up to it at
    /// validation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_cycle_time_s: Option<f64>,
    /// Short-cycle protection: minimum seconds in an on mode before the
    /// thermostat may leave it. `None` disables the hold; `Ideal HVAC` rejects
    /// a configured value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_on_time_s: Option<f64>,
    /// Short-cycle protection: minimum seconds off before the thermostat may
    /// start a call again. `None` disables the hold; `Ideal HVAC` rejects a
    /// configured value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_off_time_s: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GasFurnaceConfig {
    pub equipment_id: Option<u32>,
    pub zone_id: Option<u16>,
    /// Required; resolver errors if absent.
    pub capacity_w: f64,
    /// Required; resolver errors if absent.
    pub afue: f64,
    /// The fuel the furnace burns. A combustion furnace accepts `Gas`,
    /// `Propane`, `Oil`, `Wood`, `Coal`, and `WoodPellet`; the electric and
    /// no-fuel variants are rejected fail-closed by [`Self::validate`].
    /// Defaults to natural gas.
    #[serde(default = "default_combustion_fuel_type")]
    pub fuel_type: FuelType,
    /// Fraction of the heating load this unit serves, sourced from HPXML
    /// `FractionHeatLoadServed`; absent means the whole load. Equipment
    /// initialization validates it fail-closed and stores it as the static
    /// `space_fraction` that gates `Standby` and feeds the sequential planner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fraction_load_served: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fan_power_w: Option<f64>,
    /// Specific fan power [W/(m^3/s)]: the blower's rated watts per unit
    /// supply airflow. HPXML's `<extension><FanPowerWattsPerCFM>` is
    /// converted to this SI value at the input boundary. `0.0` is a valid
    /// value (a gravity furnace has no blower); when set it takes precedence
    /// over [`Self::fan_power_w`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fan_power_w_per_m3_s: Option<f64>,
    /// Shared blower design airflow [m^3/s]. Defaults to the unit's own
    /// maximum primary-stage airflow when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub design_airflow_m3_s: Option<f64>,
    #[serde(default = "default_one")]
    pub number_of_speeds: u8,
    /// Per-stage heating capacities (W): the stage ladder the control's
    /// staging reads, beside [`Self::capacity_w`], the capacity the step
    /// delivers scaled by the duty cycle (the ladder shapes which stages
    /// cycle, not the delivered total). Both fields are live, so an
    /// override of either applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_heating_capacities_w: Option<Vec<f64>>,
    /// Per-stage energy input ratios (EIR = 1/AFUE per stage): the
    /// ladder's efficiency column, beside [`Self::afue`], the fuel
    /// efficiency the step's fuel input divides by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_heating_eirs: Option<Vec<f64>>,
    #[serde(default)]
    pub setpoint: HvacSetpointConfig,
    #[serde(default)]
    pub ducts: DuctConfig,
}

impl EquipmentTypedConfig for GasFurnaceConfig {
    fn equipment_type_name() -> &'static str {
        equipment_type_name::GAS_FURNACE
    }
}

impl Default for GasFurnaceConfig {
    fn default() -> Self {
        Self {
            equipment_id: None,
            zone_id: None,
            capacity_w: 0.0,
            afue: 0.80,
            fuel_type: default_combustion_fuel_type(),
            fraction_load_served: None,
            fan_power_w: None,
            fan_power_w_per_m3_s: None,
            design_airflow_m3_s: None,
            number_of_speeds: 1,
            stage_heating_capacities_w: None,
            stage_heating_eirs: None,
            setpoint: HvacSetpointConfig::default(),
            ducts: DuctConfig::default(),
        }
    }
}

impl GasFurnaceConfig {
    /// Validate that `afue` is finite and within the physically meaningful
    /// range [0.0, 1.0]. Values outside this range violate the Second Law of
    /// Thermodynamics (AFUE > 1.0) or are physically meaningless (AFUE < 0.0).
    /// References: HPXML 4.2 §3.8.2 AFUE data type with range [0, 1];
    /// EnergyPlus `Boilers.cc:296` warns when boiler efficiency exceeds 1.0.
    pub fn validate(&self) -> crate::Result<()> {
        use hares_types::HaresError;
        if !self.afue.is_finite() {
            return Err(HaresError::Equipment(format!(
                "GasFurnaceConfig: afue must be finite, got {}",
                self.afue
            )));
        }
        if self.afue < 0.0 || self.afue > 1.0 {
            return Err(HaresError::Equipment(format!(
                "GasFurnaceConfig: afue must be in [0.0, 1.0], got {}",
                self.afue
            )));
        }
        validate_combustion_fuel("GasFurnaceConfig", self.fuel_type)?;
        validate_load_fraction(
            "GasFurnaceConfig",
            "fraction_load_served",
            self.fraction_load_served,
        )?;
        validate_fan_power_w("GasFurnaceConfig", "fan_power_w", self.fan_power_w)?;
        validate_specific_fan_power(
            "GasFurnaceConfig",
            "fan_power_w_per_m3_s",
            self.fan_power_w_per_m3_s,
        )?;
        validate_design_airflow_m3_s("GasFurnaceConfig", self.design_airflow_m3_s)?;
        self.ducts.validate("GasFurnaceConfig")?;
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ElectricFurnaceConfig {
    pub equipment_id: Option<u32>,
    pub zone_id: Option<u16>,
    /// Required; resolver errors if absent.
    pub capacity_w: f64,
    /// Electric input ratio [W/W] = electric input power divided by delivered
    /// thermal output. Unity is ideal resistive conversion.
    pub eir: f64,
    /// Fraction of the heating load this unit serves, sourced from HPXML
    /// `FractionHeatLoadServed`; absent means the whole load. Equipment
    /// initialization validates it fail-closed and stores it as the static
    /// `space_fraction` that gates `Standby` and feeds the sequential planner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fraction_load_served: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fan_power_w: Option<f64>,
    /// Specific fan power [W/(m^3/s)]: the blower's rated watts per unit
    /// supply airflow. HPXML's `<extension><FanPowerWattsPerCFM>` is
    /// converted to this SI value at the input boundary. `0.0` is a valid
    /// value (a gravity furnace has no blower); when set it takes precedence
    /// over [`Self::fan_power_w`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fan_power_w_per_m3_s: Option<f64>,
    /// Shared blower design airflow [m^3/s]. Defaults to the unit's own
    /// maximum primary-stage airflow when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub design_airflow_m3_s: Option<f64>,
    #[serde(default = "default_one")]
    pub number_of_speeds: u8,
    pub setpoint: HvacSetpointConfig,
    #[serde(default)]
    pub ducts: DuctConfig,
    /// The blower fan motor's reactive power factor override, `fan` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary_pf: Option<super::core_config::SecondaryMotorPfConfig>,
}

impl EquipmentTypedConfig for ElectricFurnaceConfig {
    fn equipment_type_name() -> &'static str {
        equipment_type_name::ELECTRIC_FURNACE
    }
}

impl Default for ElectricFurnaceConfig {
    fn default() -> Self {
        Self {
            equipment_id: None,
            zone_id: None,
            capacity_w: 0.0,
            eir: 1.0,
            fraction_load_served: None,
            fan_power_w: None,
            fan_power_w_per_m3_s: None,
            design_airflow_m3_s: None,
            number_of_speeds: 1,
            setpoint: HvacSetpointConfig::default(),
            ducts: DuctConfig::default(),
            secondary_pf: None,
        }
    }
}

impl ElectricFurnaceConfig {
    /// Validate the resistance element's energy input ratio and the blower
    /// fan's optional `secondary_pf` override: `eir` is finite and positive,
    /// every present power factor is finite and in `(0.0, 1.0]`, and a `pump`
    /// override is refused (an electric furnace has no circulation pump).
    pub fn validate(&self) -> crate::Result<()> {
        validate_eir("ElectricFurnaceConfig", self.eir)?;
        validate_fan_power_w("ElectricFurnaceConfig", "fan_power_w", self.fan_power_w)?;
        validate_specific_fan_power(
            "ElectricFurnaceConfig",
            "fan_power_w_per_m3_s",
            self.fan_power_w_per_m3_s,
        )?;
        validate_design_airflow_m3_s("ElectricFurnaceConfig", self.design_airflow_m3_s)?;
        if let Some(pf) = &self.secondary_pf {
            pf.validate_fan_only("ElectricFurnaceConfig")?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GasBoilerConfig {
    pub equipment_id: Option<u32>,
    pub zone_id: Option<u16>,
    pub loop_id: Option<u16>,
    /// Required; resolver errors if absent.
    pub capacity_w: f64,
    /// Required; resolver errors if absent.
    pub afue: f64,
    /// The fuel the boiler burns. A combustion boiler accepts `Gas`,
    /// `Propane`, `Oil`, `Wood`, `Coal`, and `WoodPellet`; the electric and
    /// no-fuel variants are rejected fail-closed by [`Self::validate`].
    /// Defaults to natural gas.
    #[serde(default = "default_combustion_fuel_type")]
    pub fuel_type: FuelType,
    /// Fraction of the heating load this unit serves, sourced from HPXML
    /// `FractionHeatLoadServed`; absent means the whole load. Equipment
    /// initialization validates it fail-closed and stores it as the static
    /// `space_fraction` that gates `Standby` and feeds the sequential planner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fraction_load_served: Option<f64>,
    /// Hydronic loop design flow rate [kg/s]. Default 0.5 kg/s (~8 gpm),
    /// an engineering estimate from ASHRAE HVAC Systems and Equipment Ch.13
    /// residential hydronic sizing conventions (historical US standard:
    /// 1 gpm per 10 000 Btu/h). Not sourced from HPXML; applied as a
    /// configuration default when the HPXML file omits this field.
    #[serde(default = "default_flow_rate_kg_s")]
    pub flow_rate_kg_s: f64,
    /// Hydronic loop design return temperature [°C]. Default 70.0 °C, a
    /// safe non-condensing return temperature that avoids sustained flue-gas
    /// condensation and corrosion (ASHRAE HVAC Systems and Equipment Ch.32
    /// "Boilers": non-condensing boilers require return ≥ 70 °C).
    /// Not sourced from HPXML; applied as a configuration default when the
    /// HPXML file omits this field.
    #[serde(default = "default_return_temp_c")]
    pub return_temp_c: f64,
    #[serde(default = "default_fluid_type")]
    pub fluid_type: FluidType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fan_power_w: Option<f64>,
    #[serde(default = "default_one")]
    pub number_of_speeds: u8,
    #[serde(default)]
    pub setpoint: HvacSetpointConfig,
    /// Condensing boiler mode. Inferred from AFUE > 0.90 (OCHRE convention).
    /// Condensing boilers use a 6-coefficient efficiency curve and lower return
    /// water temperature (~65 °C / 150 °F); non-condensing boilers use 10
    /// coefficients and a higher outlet temperature (~82 °C / 180 °F).
    /// OCHRE HVAC.py GasBoiler class: `condensing = eir_max < 1 / 0.9`.
    #[serde(default)]
    pub condensing: bool,
    /// Share of the combustion residual that leaves through the flue,
    /// outdoors [0..1]. The complement is the jacket share that heats the
    /// boiler's surrounding space. ASHRAE: the flue carries the dominant
    /// share of a non-condensing boiler's loss (jacket losses are a few
    /// percent of the fuel input). Default 0.9.
    ///
    /// Not the gas water heater's same-named `flue_loss_fraction`
    /// (`water_heater::wh_config`): that one is a share of the gross
    /// combustion heat (default 0.10), this one a share of the residual.
    #[serde(default = "default_boiler_flue_loss_fraction")]
    pub flue_loss_fraction: f64,
}

fn default_boiler_flue_loss_fraction() -> f64 {
    0.9
}

impl EquipmentTypedConfig for GasBoilerConfig {
    fn equipment_type_name() -> &'static str {
        equipment_type_name::GAS_BOILER
    }
}

impl Default for GasBoilerConfig {
    fn default() -> Self {
        Self {
            equipment_id: None,
            zone_id: None,
            loop_id: None,
            capacity_w: 0.0,
            afue: 0.80,
            fuel_type: default_combustion_fuel_type(),
            fraction_load_served: None,
            flow_rate_kg_s: default_flow_rate_kg_s(),
            return_temp_c: default_return_temp_c(),
            fluid_type: default_fluid_type(),
            fan_power_w: None,
            number_of_speeds: 1,
            setpoint: HvacSetpointConfig::default(),
            condensing: false,
            flue_loss_fraction: default_boiler_flue_loss_fraction(),
        }
    }
}

impl GasBoilerConfig {
    /// Validate that `afue` is finite and within the physically meaningful
    /// range [0.0, 1.0]. Values outside this range violate the Second Law of
    /// Thermodynamics (AFUE > 1.0) or are physically meaningless (AFUE < 0.0).
    /// References: HPXML 4.2 §3.8.2 AFUE data type with range [0, 1];
    /// EnergyPlus `Boilers.cc:296` warns when boiler efficiency exceeds 1.0.
    pub fn validate(&self) -> crate::Result<()> {
        use hares_types::HaresError;
        if !self.afue.is_finite() {
            return Err(HaresError::Equipment(format!(
                "GasBoilerConfig: afue must be finite, got {}",
                self.afue
            )));
        }
        if self.afue < 0.0 || self.afue > 1.0 {
            return Err(HaresError::Equipment(format!(
                "GasBoilerConfig: afue must be in [0.0, 1.0], got {}",
                self.afue
            )));
        }
        // ASHRAE HVAC Systems and Equipment Ch.32: non-condensing boilers require
        // return temperature ≥ 70 °C to avoid flue-gas condensation and corrosion.
        // Condensing boilers operate with return temperature below the ~55 °C
        // flue-gas dewpoint. A contradictory (condensing, return_temp_c) pair is a
        // configuration error — the mismatch would produce physically invalid
        // results during simulation. Config validation runs in every build.
        if !self.condensing && self.return_temp_c < 55.0 {
            return Err(HaresError::Equipment(format!(
                "GasBoilerConfig: condensing=false requires return_temp_c >= 55 °C, got {} °C",
                self.return_temp_c
            )));
        }
        if self.condensing && self.return_temp_c >= 70.0 {
            return Err(HaresError::Equipment(format!(
                "GasBoilerConfig: condensing=true expects return_temp_c < 70 °C, got {} °C",
                self.return_temp_c
            )));
        }
        if !(0.0..=1.0).contains(&self.flue_loss_fraction) {
            return Err(HaresError::Equipment(format!(
                "GasBoilerConfig: flue_loss_fraction must be in [0.0, 1.0], got {}",
                self.flue_loss_fraction
            )));
        }
        validate_combustion_fuel("GasBoilerConfig", self.fuel_type)?;
        validate_load_fraction(
            "GasBoilerConfig",
            "fraction_load_served",
            self.fraction_load_served,
        )?;
        validate_fan_power_w("GasBoilerConfig", "fan_power_w", self.fan_power_w)?;
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ElectricBoilerConfig {
    pub equipment_id: Option<u32>,
    pub zone_id: Option<u16>,
    pub loop_id: Option<u16>,
    /// Required; resolver errors if absent.
    pub capacity_w: f64,
    /// Electric input ratio [W/W] = electric input power divided by delivered
    /// thermal output. Unity is ideal resistive conversion.
    pub eir: f64,
    /// Fraction of the heating load this unit serves, sourced from HPXML
    /// `FractionHeatLoadServed`; absent means the whole load. Equipment
    /// initialization validates it fail-closed and stores it as the static
    /// `space_fraction` that gates `Standby` and feeds the sequential planner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fraction_load_served: Option<f64>,
    /// Hydronic loop design flow rate [kg/s]. Default 0.5 kg/s (~8 gpm),
    /// an engineering estimate from ASHRAE HVAC Systems and Equipment Ch.13
    /// residential hydronic sizing conventions (historical US standard:
    /// 1 gpm per 10 000 Btu/h). Not sourced from HPXML; applied as a
    /// configuration default when the HPXML file omits this field.
    #[serde(default = "default_flow_rate_kg_s")]
    pub flow_rate_kg_s: f64,
    /// Hydronic loop design return temperature [°C]. Default 70.0 °C, a
    /// safe non-condensing return temperature that avoids sustained flue-gas
    /// condensation and corrosion (ASHRAE HVAC Systems and Equipment Ch.32
    /// "Boilers": non-condensing boilers require return ≥ 70 °C).
    /// Not sourced from HPXML; applied as a configuration default when the
    /// HPXML file omits this field.
    #[serde(default = "default_return_temp_c")]
    pub return_temp_c: f64,
    #[serde(default = "default_fluid_type")]
    pub fluid_type: FluidType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fan_power_w: Option<f64>,
    #[serde(default = "default_one")]
    pub number_of_speeds: u8,
    #[serde(default)]
    pub setpoint: HvacSetpointConfig,
    /// The circulation pump motor's reactive power factor override, `pump`
    /// only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary_pf: Option<super::core_config::SecondaryMotorPfConfig>,
}

impl EquipmentTypedConfig for ElectricBoilerConfig {
    fn equipment_type_name() -> &'static str {
        equipment_type_name::ELECTRIC_BOILER
    }
}

impl Default for ElectricBoilerConfig {
    fn default() -> Self {
        Self {
            equipment_id: None,
            zone_id: None,
            loop_id: None,
            capacity_w: 0.0,
            eir: 1.0,
            fraction_load_served: None,
            flow_rate_kg_s: default_flow_rate_kg_s(),
            return_temp_c: default_return_temp_c(),
            fluid_type: default_fluid_type(),
            fan_power_w: None,
            number_of_speeds: 1,
            setpoint: HvacSetpointConfig::default(),
            secondary_pf: None,
        }
    }
}

impl ElectricBoilerConfig {
    /// Validate the resistance element's energy input ratio and the
    /// circulation pump's optional `secondary_pf` override: `eir` is finite
    /// and positive, every present power factor is finite and in `(0.0, 1.0]`,
    /// and a `fan` override is refused (an electric boiler has no blower fan).
    pub fn validate(&self) -> crate::Result<()> {
        validate_eir("ElectricBoilerConfig", self.eir)?;
        validate_fan_power_w("ElectricBoilerConfig", "fan_power_w", self.fan_power_w)?;
        if let Some(pf) = &self.secondary_pf {
            pf.validate_pump_only("ElectricBoilerConfig")?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ElectricBaseboardConfig {
    pub equipment_id: Option<u32>,
    pub zone_id: Option<u16>,
    /// Required; resolver errors if absent.
    pub capacity_w: f64,
    /// Electric input ratio [W/W] = electric input power divided by delivered
    /// thermal output. Unity is ideal resistive conversion.
    pub eir: f64,
    /// Fraction of the heating load this unit serves, sourced from HPXML
    /// `FractionHeatLoadServed`; absent means the whole load. Equipment
    /// initialization validates it fail-closed and stores it as the static
    /// `space_fraction` that gates `Standby` and feeds the sequential planner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fraction_load_served: Option<f64>,
    #[serde(default)]
    pub setpoint: HvacSetpointConfig,
}

impl EquipmentTypedConfig for ElectricBaseboardConfig {
    fn equipment_type_name() -> &'static str {
        equipment_type_name::ELECTRIC_BASEBOARD
    }
}

impl ElectricBaseboardConfig {
    /// Validate the resistance element's energy input ratio: `eir` is finite
    /// and positive so the equipment cannot draw a non-finite or reversed
    /// power.
    pub fn validate(&self) -> crate::Result<()> {
        validate_eir("ElectricBaseboardConfig", self.eir)
    }
}

impl Default for ElectricBaseboardConfig {
    fn default() -> Self {
        Self {
            equipment_id: None,
            zone_id: None,
            capacity_w: 0.0,
            eir: 1.0,
            fraction_load_served: None,
            setpoint: HvacSetpointConfig::default(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdealHvacConfig {
    pub equipment_id: Option<u32>,
    pub zone_id: Option<u16>,
    #[serde(default)]
    pub setpoint: HvacSetpointConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadband_c: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n_speeds: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ideal_capacity_mode: Option<IdealCapacityModeConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heating_capacity_w: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooling_capacity_w: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shr: Option<f64>,
    /// The load-fraction control's resolution channel: the HPXML heating
    /// system's FractionHeatLoadServed lands here, and the init reads this
    /// field ahead of [`Self::fraction_cooling_load_served`]. The unit
    /// serves both modes with one fraction; a config carrying the two
    /// fields with different values is refused at init naming both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fraction_heating_load_served: Option<f64>,
    /// The load-fraction control's per-side channel: read when the heating
    /// field is absent, and the field an override of the fraction names.
    /// See [`Self::fraction_heating_load_served`] for the one-control
    /// contract.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fraction_cooling_load_served: Option<f64>,
    /// Rated fan power (W). When non-zero, fan electrical consumption is
    /// computed as `capacity * eir * fan_power_ratio` in ideal-capacity mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rated_fan_power_w: Option<f64>,
    /// Energy input ratio (1/COP). Defaults to 1.0 (ideal).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rated_eir: Option<f64>,
    /// Minimum capacity (W). Below this threshold the unit shuts off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity_min_w: Option<f64>,
    /// Override fuel type for the equipment descriptor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fuel_type: Option<FuelType>,
    /// Biquadratic capacity correction curve coefficients `[a,b,c,d,e,f]`.
    /// Default identity: CAP_FT = 1.0 (no correction).
    /// EnergyPlus: `Q_corrected = Q_rated × CAP_FT(T_indoor, T_outdoor)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity_biquadratic_coeffs: Option<String>,
    /// Biquadratic EIR correction curve coefficients `[a,b,c,d,e,f]`.
    /// Default identity: EIR_FT = 1.0 (no correction).
    /// EnergyPlus: `EIR_corrected = EIR_rated × EIR_FT(T_indoor, T_outdoor)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eir_biquadratic_coeffs: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IdealCapacityModeConfig {
    Auto,
    On,
    Off,
}

impl EquipmentTypedConfig for IdealHvacConfig {
    fn equipment_type_name() -> &'static str {
        equipment_type_name::IDEAL_HVAC
    }
}

fn default_flow_rate_kg_s() -> f64 {
    // ASHRAE HVAC Systems and Equipment Ch.13 "Hydronic Heating and Cooling":
    // historical US residential standard of 1 gpm per 10 000 Btu/h,
    // approximately 0.5 kg/s for a typical 60 000 Btu/h boiler.
    // Engineering estimate; not a canonical standard default.
    0.5
}

fn default_return_temp_c() -> f64 {
    // ASHRAE HVAC Systems and Equipment Ch.32 "Boilers": non-condensing boilers
    // must maintain return water temperature ≥ 70 °C to avoid sustained flue-gas
    // condensation and corrosion. 70.0 °C is a safe non-condensing default.
    // Engineering estimate; not a canonical standard default.
    70.0
}

fn default_fluid_type() -> FluidType {
    FluidType::Water
}

/// The default fuel for a combustion furnace or boiler: natural gas.
fn default_combustion_fuel_type() -> FuelType {
    FuelType::Gas
}

/// Reject a fuel that a combustion furnace or boiler cannot burn, naming
/// the equipment and the rejected fuel.
///
/// The shared contract between the typed configs' `validate()` and the HPXML
/// boundary: `Gas`, `Propane`, `Oil`, `Wood`, `Coal`, and `WoodPellet` are
/// combustion fuels; `Electric` and `None` fail closed.
pub fn validate_combustion_fuel(equipment: &str, fuel: FuelType) -> crate::Result<()> {
    use hares_types::HaresError;
    match fuel {
        FuelType::Gas
        | FuelType::Propane
        | FuelType::Oil
        | FuelType::Wood
        | FuelType::Coal
        | FuelType::WoodPellet => Ok(()),
        FuelType::Electric | FuelType::None => Err(HaresError::Equipment(format!(
            "{equipment}: fuel_type must be a combustion fuel \
             (Gas, Propane, Oil, Wood, Coal, WoodPellet), got {fuel:?}"
        ))),
    }
}

/// The the gas furnace's config's fields as the input schema publishes them.
impl hares_types::DescribeFields for GasFurnaceConfig {
    fn fields() -> Vec<hares_types::FieldSchema> {
        crate::describe_fields::field_schemas::<Self>(&[
            (
                "fraction_load_served",
                hares_types::FieldMeta {
                    description: Some("the fraction of the heating load the equipment serves"),
                    bounds: LOAD_FRACTION_BOUNDS,
                    ..Default::default()
                },
            ),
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
                "afue",
                hares_types::FieldMeta {
                    description: Some(
                        "the furnace's or boiler's annual fuel utilisation efficiency",
                    ),
                    ..Default::default()
                },
            ),
            (
                "fuel_type",
                hares_types::FieldMeta {
                    description: Some("the equipment's combustion fuel"),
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
                "fan_power_w_per_m3_s",
                hares_types::FieldMeta {
                    description: Some("the blower's specific fan power, W/(m^3/s)"),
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
                "number_of_speeds",
                hares_types::FieldMeta {
                    description: Some("the number of speed stages"),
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
                "setpoint",
                hares_types::FieldMeta {
                    description: Some("the thermostat setpoint configuration"),
                    ..Default::default()
                },
            ),
            (
                "ducts",
                hares_types::FieldMeta {
                    description: Some("the duct distribution configuration"),
                    ..Default::default()
                },
            ),
        ])
    }
}

/// The the electric furnace's config's fields as the input schema publishes them.
impl hares_types::DescribeFields for ElectricFurnaceConfig {
    fn fields() -> Vec<hares_types::FieldSchema> {
        let mut schemas = crate::describe_fields::field_schemas::<Self>(&[
            (
                "fraction_load_served",
                hares_types::FieldMeta {
                    description: Some("the fraction of the heating load the equipment serves"),
                    bounds: LOAD_FRACTION_BOUNDS,
                    ..Default::default()
                },
            ),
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
                "fan_power_w",
                hares_types::FieldMeta {
                    description: Some("the fan's rated power, watts"),
                    ..Default::default()
                },
            ),
            (
                "fan_power_w_per_m3_s",
                hares_types::FieldMeta {
                    description: Some("the blower's specific fan power, W/(m^3/s)"),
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
                "number_of_speeds",
                hares_types::FieldMeta {
                    description: Some("the number of speed stages"),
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
                "ducts",
                hares_types::FieldMeta {
                    description: Some("the duct distribution configuration"),
                    ..Default::default()
                },
            ),
            (
                "secondary_pf",
                hares_types::FieldMeta {
                    description: Some("the blower fan motor's reactive power factor override"),
                    ..Default::default()
                },
            ),
        ]);
        // `secondary_pf` is an `Option` whose null default resolves as a
        // number; the override merge accepts an object for it.
        crate::describe_fields::patch_object_field(&mut schemas, "secondary_pf");
        schemas
    }
}

/// The the gas boiler's config's fields as the input schema publishes them.
impl hares_types::DescribeFields for GasBoilerConfig {
    fn fields() -> Vec<hares_types::FieldSchema> {
        crate::describe_fields::field_schemas::<Self>(&[
            (
                "fraction_load_served",
                hares_types::FieldMeta {
                    description: Some("the fraction of the heating load the equipment serves"),
                    bounds: LOAD_FRACTION_BOUNDS,
                    ..Default::default()
                },
            ),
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
                "loop_id",
                hares_types::FieldMeta {
                    description: Some("the hydronic loop the equipment is wired to"),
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
                "afue",
                hares_types::FieldMeta {
                    description: Some(
                        "the furnace's or boiler's annual fuel utilisation efficiency",
                    ),
                    ..Default::default()
                },
            ),
            (
                "fuel_type",
                hares_types::FieldMeta {
                    description: Some("the equipment's combustion fuel"),
                    ..Default::default()
                },
            ),
            (
                "flow_rate_kg_s",
                hares_types::FieldMeta {
                    description: Some("the hydronic loop's design flow rate, kg/s"),
                    ..Default::default()
                },
            ),
            (
                "return_temp_c",
                hares_types::FieldMeta {
                    description: Some("the hydronic loop's design return temperature, Celsius"),
                    ..Default::default()
                },
            ),
            (
                "fluid_type",
                hares_types::FieldMeta {
                    description: Some("the hydronic loop's fluid"),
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
                "number_of_speeds",
                hares_types::FieldMeta {
                    description: Some("the number of speed stages"),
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
                "condensing",
                hares_types::FieldMeta {
                    description: Some("whether the boiler runs in condensing mode"),
                    ..Default::default()
                },
            ),
            (
                "flue_loss_fraction",
                hares_types::FieldMeta {
                    description: Some(
                        "the flue's share of the combustion residual (outdoors); \
                         the complement is the jacket share that heats the zone",
                    ),
                    ..Default::default()
                },
            ),
        ])
    }
}

/// The the electric boiler's config's fields as the input schema publishes them.
impl hares_types::DescribeFields for ElectricBoilerConfig {
    fn fields() -> Vec<hares_types::FieldSchema> {
        let mut schemas = crate::describe_fields::field_schemas::<Self>(&[
            (
                "fraction_load_served",
                hares_types::FieldMeta {
                    description: Some("the fraction of the heating load the equipment serves"),
                    bounds: LOAD_FRACTION_BOUNDS,
                    ..Default::default()
                },
            ),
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
                "loop_id",
                hares_types::FieldMeta {
                    description: Some("the hydronic loop the equipment is wired to"),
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
                "flow_rate_kg_s",
                hares_types::FieldMeta {
                    description: Some("the hydronic loop's design flow rate, kg/s"),
                    ..Default::default()
                },
            ),
            (
                "return_temp_c",
                hares_types::FieldMeta {
                    description: Some("the hydronic loop's design return temperature, Celsius"),
                    ..Default::default()
                },
            ),
            (
                "fluid_type",
                hares_types::FieldMeta {
                    description: Some("the hydronic loop's fluid"),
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
                "number_of_speeds",
                hares_types::FieldMeta {
                    description: Some("the number of speed stages"),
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
                "secondary_pf",
                hares_types::FieldMeta {
                    description: Some(
                        "the circulation pump motor's reactive power factor override",
                    ),
                    ..Default::default()
                },
            ),
        ]);
        // `secondary_pf` is an `Option` whose null default resolves as a
        // number; the override merge accepts an object for it.
        crate::describe_fields::patch_object_field(&mut schemas, "secondary_pf");
        schemas
    }
}

/// The the electric baseboard's config's fields as the input schema publishes them.
impl hares_types::DescribeFields for ElectricBaseboardConfig {
    fn fields() -> Vec<hares_types::FieldSchema> {
        crate::describe_fields::field_schemas::<Self>(&[
            (
                "fraction_load_served",
                hares_types::FieldMeta {
                    description: Some("the fraction of the heating load the equipment serves"),
                    bounds: LOAD_FRACTION_BOUNDS,
                    ..Default::default()
                },
            ),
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
        ])
    }
}

/// The the ideal HVAC's config's fields as the input schema publishes them.
impl hares_types::DescribeFields for IdealHvacConfig {
    fn fields() -> Vec<hares_types::FieldSchema> {
        crate::describe_fields::field_schemas::<Self>(&[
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
                "setpoint",
                hares_types::FieldMeta {
                    description: Some("the thermostat setpoint configuration"),
                    ..Default::default()
                },
            ),
            (
                "deadband_c",
                hares_types::FieldMeta {
                    description: Some("the tank's deadband, Celsius"),
                    ..Default::default()
                },
            ),
            (
                "n_speeds",
                hares_types::FieldMeta {
                    description: Some("the ideal unit's speed count"),
                    ..Default::default()
                },
            ),
            (
                "ideal_capacity_mode",
                hares_types::FieldMeta {
                    description: Some("the ideal unit's capacity mode"),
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
                "cooling_capacity_w",
                hares_types::FieldMeta {
                    description: Some("the rated cooling capacity, watts"),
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
                "fraction_heating_load_served",
                hares_types::FieldMeta {
                    description: Some("the fraction of the heating load the equipment serves"),
                    bounds: LOAD_FRACTION_BOUNDS,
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
                "rated_fan_power_w",
                hares_types::FieldMeta {
                    description: Some("the rated fan power, watts"),
                    ..Default::default()
                },
            ),
            (
                "rated_eir",
                hares_types::FieldMeta {
                    description: Some("the rated energy input ratio"),
                    ..Default::default()
                },
            ),
            (
                "capacity_min_w",
                hares_types::FieldMeta {
                    description: Some("the minimum capacity before shutdown, watts"),
                    ..Default::default()
                },
            ),
            (
                "fuel_type",
                hares_types::FieldMeta {
                    description: Some("the equipment's fuel"),
                    ..Default::default()
                },
            ),
            (
                "capacity_biquadratic_coeffs",
                hares_types::FieldMeta {
                    description: Some("the capacity correction curve's coefficients"),
                    ..Default::default()
                },
            ),
            (
                "eir_biquadratic_coeffs",
                hares_types::FieldMeta {
                    description: Some("the EIR correction curve's coefficients"),
                    ..Default::default()
                },
            ),
        ])
    }
}

/// The the thermostat setpoint config's fields as the input schema publishes them.
impl hares_types::DescribeFields for HvacSetpointConfig {
    fn fields() -> Vec<hares_types::FieldSchema> {
        crate::describe_fields::field_schemas::<Self>(&[
            (
                "heating_setpoint_c",
                hares_types::FieldMeta {
                    description: Some("the constant heating setpoint, Celsius"),
                    ..Default::default()
                },
            ),
            (
                "heating_setpoint_source",
                hares_types::FieldMeta {
                    description: Some("the heating setpoint's active source"),
                    ..Default::default()
                },
            ),
            (
                "cooling_setpoint_c",
                hares_types::FieldMeta {
                    description: Some("the constant cooling setpoint, Celsius"),
                    ..Default::default()
                },
            ),
            (
                "cooling_setpoint_source",
                hares_types::FieldMeta {
                    description: Some("the cooling setpoint's active source"),
                    ..Default::default()
                },
            ),
            (
                "min_cycle_time_s",
                hares_types::FieldMeta {
                    description: Some("the minimum time between thermostat mode switches, seconds"),
                    ..Default::default()
                },
            ),
            (
                "min_on_time_s",
                hares_types::FieldMeta {
                    description: Some("the thermostat's minimum on time, seconds"),
                    ..Default::default()
                },
            ),
            (
                "min_off_time_s",
                hares_types::FieldMeta {
                    description: Some("the thermostat's minimum off time, seconds"),
                    ..Default::default()
                },
            ),
        ])
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ConfigPayload, EquipmentConfig};

    #[test]
    fn setpoint_schema_publishes_thermostat_lockout_fields() {
        use hares_types::DescribeFields;

        let fields = HvacSetpointConfig::fields();
        for name in ["min_cycle_time_s", "min_on_time_s", "min_off_time_s"] {
            let field = fields
                .iter()
                .find(|field| field.name == name)
                .unwrap_or_else(|| panic!("the setpoint schema must publish {name}"));
            assert_eq!(field.value_type, hares_types::ValueType::Number);
            assert_eq!(field.default, serde_json::Value::Null);
        }
    }

    #[test]
    fn setpoint_config_unknown_fields_are_rejected() {
        // HvacSetpointConfig deserializes from override JSON nested inside
        // the heating configs: a mistyped key must not be silently dropped.
        let with_typo = r#"{"heating_setpoint_c":21.0,"heating_setpoin_c":21.0}"#;
        let err = serde_json::from_str::<HvacSetpointConfig>(with_typo)
            .expect_err("unknown HvacSetpointConfig fields must be rejected");
        assert!(
            format!("{err}").contains("heating_setpoin_c"),
            "error must name the unknown field, got {err}"
        );
    }

    #[test]
    fn all_configs_round_trip_via_serde_json() {
        let gf = GasFurnaceConfig {
            design_airflow_m3_s: None,
            capacity_w: 12_000.0,
            afue: 0.95,
            ducts: DuctConfig {
                dse_heat: Some(0.85),
                ..DuctConfig::default()
            },
            ..GasFurnaceConfig::default()
        };
        let ef = ElectricFurnaceConfig {
            design_airflow_m3_s: None,
            capacity_w: 8_000.0,
            eir: 1.0,
            ..ElectricFurnaceConfig::default()
        };
        let gb = GasBoilerConfig {
            capacity_w: 15_000.0,
            afue: 0.88,
            ..GasBoilerConfig::default()
        };
        let eb = ElectricBoilerConfig {
            capacity_w: 10_000.0,
            eir: 0.98,
            ..ElectricBoilerConfig::default()
        };
        let bb = ElectricBaseboardConfig {
            capacity_w: 5_000.0,
            eir: 1.0,
            ..ElectricBaseboardConfig::default()
        };
        let ih = IdealHvacConfig {
            heating_capacity_w: Some(10_000.0),
            cooling_capacity_w: Some(8_000.0),
            shr: Some(0.75),
            rated_fan_power_w: Some(200.0),
            rated_eir: Some(1.0),
            capacity_min_w: Some(500.0),
            fuel_type: Some(FuelType::Electric),
            ..IdealHvacConfig::default()
        };

        fn assert_round_trip<T>(config: T)
        where
            T: EquipmentTypedConfig,
        {
            let value = serde_json::to_value(&config).unwrap();
            let recovered: T = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(serde_json::to_value(recovered).unwrap(), value);
        }

        assert_round_trip(gf);
        assert_round_trip(ef);
        assert_round_trip(gb);
        assert_round_trip(eb);
        assert_round_trip(bb);
        assert_round_trip(ih);
    }

    /// Regression: heating setpoint fields must round-trip through JSON for
    /// every heating config so that HPXML-supplied setpoints reach
    /// `HvacEquipment::init` via the typed payload (resolve_hvac.rs populates
    /// these fields from the HPXML `HVACControl` element).
    #[test]
    fn heating_configs_preserve_setpoint_fields_through_json_round_trip() {
        let setpoint = 18.33; // 65 °F, a common HPXML setback value
        let gf = GasFurnaceConfig {
            design_airflow_m3_s: None,
            capacity_w: 12_000.0,
            afue: 0.92,
            setpoint: HvacSetpointConfig {
                heating_setpoint_c: Some(setpoint),
                ..Default::default()
            },
            ..GasFurnaceConfig::default()
        };
        let ef = ElectricFurnaceConfig {
            design_airflow_m3_s: None,
            capacity_w: 8_000.0,
            eir: 1.0,
            setpoint: HvacSetpointConfig {
                heating_setpoint_c: Some(setpoint),
                ..Default::default()
            },
            ..ElectricFurnaceConfig::default()
        };
        let gb = GasBoilerConfig {
            capacity_w: 15_000.0,
            afue: 0.88,
            setpoint: HvacSetpointConfig {
                heating_setpoint_c: Some(setpoint),
                ..Default::default()
            },
            ..GasBoilerConfig::default()
        };
        let eb = ElectricBoilerConfig {
            capacity_w: 10_000.0,
            eir: 1.0,
            setpoint: HvacSetpointConfig {
                heating_setpoint_c: Some(setpoint),
                ..Default::default()
            },
            ..ElectricBoilerConfig::default()
        };
        let bb = ElectricBaseboardConfig {
            capacity_w: 5_000.0,
            eir: 1.0,
            setpoint: HvacSetpointConfig {
                heating_setpoint_c: Some(setpoint),
                ..Default::default()
            },
            ..ElectricBaseboardConfig::default()
        };

        fn assert_setpoint_round_trip<T>(config: T, expected_setpoint: f64)
        where
            T: EquipmentTypedConfig + std::fmt::Debug,
        {
            let value = serde_json::to_value(&config).expect("serialize");
            let field = value
                .get("setpoint")
                .and_then(|s| s.get("heating_setpoint_c"))
                .and_then(serde_json::Value::as_f64)
                .expect("setpoint.heating_setpoint_c must appear in serialized form");
            assert!(
                (field - expected_setpoint).abs() < 1e-9,
                "setpoint.heating_setpoint_c must round-trip for {}: got {field}, expected {expected_setpoint}",
                T::equipment_type_name()
            );
            let recovered: T = serde_json::from_value(value.clone()).expect("deserialize");
            let reserialized = serde_json::to_value(&recovered).expect("reserialize");
            assert_eq!(reserialized, value);
        }

        assert_setpoint_round_trip(gf, setpoint);
        assert_setpoint_round_trip(ef, setpoint);
        assert_setpoint_round_trip(gb, setpoint);
        assert_setpoint_round_trip(eb, setpoint);
        assert_setpoint_round_trip(bb, setpoint);
    }

    #[test]
    fn gas_furnace_rejects_unknown_fields_with_key_name() {
        let data = serde_json::json!({
            "capacity_w": 12000.0,
            "afue": 0.96,
            "unknown_key": true,
        });
        let ec = EquipmentConfig::with_payload(
            "test".to_string(),
            "Gas Furnace".to_string(),
            ConfigPayload::Typed {
                type_name: "Gas Furnace".to_string(),
                version: 1,
                data,
            },
        );
        let result: crate::Result<GasFurnaceConfig> = ec.typed();
        let err = result.expect_err("unknown fields must be rejected");
        assert!(
            err.to_string().contains("unknown_key"),
            "error should name unknown key; got {err}"
        );
    }

    #[test]
    fn gas_furnace_validate_accepts_valid_afue() {
        for afue in [0.0_f64, 0.80, 1.0] {
            let cfg = GasFurnaceConfig {
                design_airflow_m3_s: None,
                afue,
                capacity_w: 10_000.0,
                ..GasFurnaceConfig::default()
            };
            cfg.validate()
                .unwrap_or_else(|e| panic!("afue={afue} should be valid, got {e}"));
        }
    }

    #[test]
    fn gas_furnace_validate_rejects_invalid_afue() {
        for (afue, expected_substring) in [
            (-0.1_f64, "[0.0, 1.0]"),
            (1.1_f64, "[0.0, 1.0]"),
            (f64::NAN, "finite"),
            (f64::INFINITY, "finite"),
            (f64::NEG_INFINITY, "finite"),
        ] {
            let cfg = GasFurnaceConfig {
                design_airflow_m3_s: None,
                afue,
                capacity_w: 10_000.0,
                ..GasFurnaceConfig::default()
            };
            let err = cfg
                .validate()
                .expect_err(&format!("afue={afue} should be invalid"));
            let msg = err.to_string();
            assert!(
                msg.contains(expected_substring),
                "error for afue={afue} should mention '{expected_substring}', got: {msg}",
            );
        }
    }

    #[test]
    fn gas_boiler_validate_accepts_valid_afue() {
        for afue in [0.0_f64, 0.80, 1.0] {
            let cfg = GasBoilerConfig {
                afue,
                capacity_w: 10_000.0,
                ..GasBoilerConfig::default()
            };
            cfg.validate()
                .unwrap_or_else(|e| panic!("afue={afue} should be valid, got {e}"));
        }
    }

    #[test]
    fn gas_boiler_validate_rejects_invalid_afue() {
        for (afue, expected_substring) in [
            (-0.1_f64, "[0.0, 1.0]"),
            (1.1_f64, "[0.0, 1.0]"),
            (f64::NAN, "finite"),
            (f64::INFINITY, "finite"),
            (f64::NEG_INFINITY, "finite"),
        ] {
            let cfg = GasBoilerConfig {
                afue,
                capacity_w: 10_000.0,
                ..GasBoilerConfig::default()
            };
            let err = cfg
                .validate()
                .expect_err(&format!("afue={afue} should be invalid"));
            let msg = err.to_string();
            assert!(
                msg.contains(expected_substring),
                "error for afue={afue} should mention '{expected_substring}', got: {msg}",
            );
        }
    }

    #[test]
    fn gas_boiler_default_condensing_and_return_temp_c_are_consistent() {
        let cfg = GasBoilerConfig::default();
        assert!(!cfg.condensing, "default must be non-condensing");
        assert!(
            cfg.return_temp_c >= 70.0,
            "non-condensing default return temp must be >= 70 °C, got {}",
            cfg.return_temp_c
        );
    }

    #[test]
    fn gas_boiler_validate_rejects_contradictory_condensing_return_temp() {
        let base = GasBoilerConfig {
            capacity_w: 10_000.0,
            afue: 0.90,
            ..GasBoilerConfig::default()
        };
        // Non-condensing with condensing-level return temp
        let cfg = GasBoilerConfig {
            condensing: false,
            return_temp_c: 40.0,
            ..base.clone()
        };
        let err = cfg
            .validate()
            .expect_err("condensing=false + return_temp_c=40.0 must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("condensing=false") || msg.contains("return_temp_c"),
            "error must mention condensing and return_temp_c, got: {msg}"
        );
        // Condensing with non-condensing return temp
        let cfg2 = GasBoilerConfig {
            condensing: true,
            return_temp_c: 75.0,
            ..base
        };
        let err2 = cfg2
            .validate()
            .expect_err("condensing=true + return_temp_c=75.0 must be rejected");
        let msg2 = err2.to_string();
        assert!(
            msg2.contains("condensing=true") || msg2.contains("return_temp_c"),
            "error must mention condensing and return_temp_c, got: {msg2}"
        );
    }

    #[test]
    fn electric_boiler_default_return_temp_c_matches_non_condensing() {
        let cfg = ElectricBoilerConfig::default();
        assert!(
            cfg.return_temp_c >= 70.0,
            "ElectricBoilerConfig default return temp must be >= 70 °C, got {}",
            cfg.return_temp_c
        );
    }

    /// Every electric resistance config rejects a non-finite or non-positive
    /// `eir` fail-closed and names the field, while a finite positive ratio
    /// stays valid.
    #[test]
    fn electric_resistance_configs_validate_eir() {
        use hares_types::HaresError;

        for eir in [1e-9_f64, 0.90, 1.0, 1.15] {
            ElectricFurnaceConfig {
                design_airflow_m3_s: None,
                capacity_w: 10_000.0,
                eir,
                ..ElectricFurnaceConfig::default()
            }
            .validate()
            .unwrap_or_else(|e| panic!("ElectricFurnaceConfig eir={eir} must be valid: {e}"));
            ElectricBoilerConfig {
                capacity_w: 10_000.0,
                eir,
                ..ElectricBoilerConfig::default()
            }
            .validate()
            .unwrap_or_else(|e| panic!("ElectricBoilerConfig eir={eir} must be valid: {e}"));
            ElectricBaseboardConfig {
                capacity_w: 5_000.0,
                eir,
                ..ElectricBaseboardConfig::default()
            }
            .validate()
            .unwrap_or_else(|e| panic!("ElectricBaseboardConfig eir={eir} must be valid: {e}"));
        }

        for eir in [0.0_f64, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let err = ElectricFurnaceConfig {
                design_airflow_m3_s: None,
                capacity_w: 10_000.0,
                eir,
                ..ElectricFurnaceConfig::default()
            }
            .validate()
            .expect_err("an invalid ElectricFurnaceConfig eir is rejected");
            assert!(matches!(err, HaresError::Equipment(_)), "{err}");
            assert!(
                err.to_string().contains("eir"),
                "the error names eir: {err}"
            );

            let err = ElectricBoilerConfig {
                capacity_w: 10_000.0,
                eir,
                ..ElectricBoilerConfig::default()
            }
            .validate()
            .expect_err("an invalid ElectricBoilerConfig eir is rejected");
            assert!(matches!(err, HaresError::Equipment(_)), "{err}");
            assert!(
                err.to_string().contains("eir"),
                "the error names eir: {err}"
            );

            let err = ElectricBaseboardConfig {
                capacity_w: 5_000.0,
                eir,
                ..ElectricBaseboardConfig::default()
            }
            .validate()
            .expect_err("an invalid ElectricBaseboardConfig eir is rejected");
            assert!(matches!(err, HaresError::Equipment(_)), "{err}");
            assert!(
                err.to_string().contains("eir"),
                "the error names eir: {err}"
            );
        }
    }

    /// The two combustion heating configs with a `validate()` method reject a
    /// non-finite or out-of-range load fraction fail-closed and name the
    /// field, while absent and the inclusive endpoints stay valid.
    #[test]
    fn combustion_heating_configs_validate_load_fraction() {
        use hares_types::HaresError;
        for fraction in [-0.1_f64, 1.1, f64::NAN, f64::INFINITY] {
            let furnace = GasFurnaceConfig {
                design_airflow_m3_s: None,
                capacity_w: 10_000.0,
                afue: 0.80,
                fraction_load_served: Some(fraction),
                ..GasFurnaceConfig::default()
            };
            let err = furnace
                .validate()
                .expect_err("an out-of-range GasFurnaceConfig fraction is rejected");
            assert!(matches!(err, HaresError::Equipment(_)), "{err}");
            assert!(
                err.to_string().contains("fraction_load_served"),
                "the error names the field: {err}"
            );

            let boiler = GasBoilerConfig {
                capacity_w: 10_000.0,
                afue: 0.80,
                fraction_load_served: Some(fraction),
                ..GasBoilerConfig::default()
            };
            let err = boiler
                .validate()
                .expect_err("an out-of-range GasBoilerConfig fraction is rejected");
            assert!(matches!(err, HaresError::Equipment(_)), "{err}");
            assert!(
                err.to_string().contains("fraction_load_served"),
                "the error names the field: {err}"
            );
        }

        for fraction in [None, Some(0.0), Some(0.5), Some(1.0)] {
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                capacity_w: 10_000.0,
                afue: 0.80,
                fraction_load_served: fraction,
                ..GasFurnaceConfig::default()
            }
            .validate()
            .unwrap_or_else(|e| {
                panic!("GasFurnaceConfig fraction {fraction:?} must be valid: {e}")
            });
            GasBoilerConfig {
                capacity_w: 10_000.0,
                afue: 0.80,
                fraction_load_served: fraction,
                ..GasBoilerConfig::default()
            }
            .validate()
            .unwrap_or_else(|e| panic!("GasBoilerConfig fraction {fraction:?} must be valid: {e}"));
        }
    }

    /// Every heating config omits an absent load fraction from its serialised
    /// form and round-trips a present one, so the HPXML-derived value reaches
    /// the static `space_fraction` without a spurious `null` between them.
    #[test]
    fn heating_configs_round_trip_the_load_fraction() {
        fn assert_fraction<T>(absent: T, present: T)
        where
            T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
        {
            let absent_value = serde_json::to_value(&absent).expect("serialize");
            assert!(
                absent_value.get("fraction_load_served").is_none(),
                "an absent fraction is omitted: {absent_value}"
            );
            let recovered_absent: T =
                serde_json::from_value(absent_value).expect("deserialize an absent fraction");
            assert_eq!(recovered_absent, absent);
            let present_value = serde_json::to_value(&present).expect("serialize");
            assert_eq!(
                present_value
                    .get("fraction_load_served")
                    .and_then(serde_json::Value::as_f64),
                Some(0.5),
                "a present fraction is serialised: {present_value}"
            );
            let recovered: T = serde_json::from_value(present_value.clone()).expect("deserialize");
            assert_eq!(recovered, present);
            assert_eq!(
                serde_json::to_value(&recovered).expect("reserialize"),
                present_value
            );
        }

        assert_fraction(
            GasFurnaceConfig::default(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                fraction_load_served: Some(0.5),
                ..GasFurnaceConfig::default()
            },
        );
        assert_fraction(
            ElectricFurnaceConfig::default(),
            ElectricFurnaceConfig {
                design_airflow_m3_s: None,
                fraction_load_served: Some(0.5),
                ..ElectricFurnaceConfig::default()
            },
        );
        assert_fraction(
            GasBoilerConfig::default(),
            GasBoilerConfig {
                fraction_load_served: Some(0.5),
                ..GasBoilerConfig::default()
            },
        );
        assert_fraction(
            ElectricBoilerConfig::default(),
            ElectricBoilerConfig {
                fraction_load_served: Some(0.5),
                ..ElectricBoilerConfig::default()
            },
        );
        assert_fraction(
            ElectricBaseboardConfig::default(),
            ElectricBaseboardConfig {
                fraction_load_served: Some(0.5),
                ..ElectricBaseboardConfig::default()
            },
        );
    }

    /// Both furnace configs accept an absent, zero, or positive specific fan
    /// power (a gravity furnace's `0.0` must stay valid) and reject a negative
    /// or non-finite one fail-closed, naming the field.
    #[test]
    fn furnace_configs_validate_specific_fan_power() {
        use hares_types::HaresError;

        for value in [None, Some(0.0), Some(0.5), Some(1_059.44)] {
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                capacity_w: 10_000.0,
                afue: 0.80,
                fan_power_w_per_m3_s: value,
                ..GasFurnaceConfig::default()
            }
            .validate()
            .unwrap_or_else(|e| panic!("GasFurnaceConfig fan power {value:?} must be valid: {e}"));
            ElectricFurnaceConfig {
                design_airflow_m3_s: None,
                capacity_w: 10_000.0,
                eir: 1.0,
                fan_power_w_per_m3_s: value,
                ..ElectricFurnaceConfig::default()
            }
            .validate()
            .unwrap_or_else(|e| {
                panic!("ElectricFurnaceConfig fan power {value:?} must be valid: {e}")
            });
        }

        for value in [
            Some(-0.1),
            Some(f64::NAN),
            Some(f64::INFINITY),
            Some(f64::NEG_INFINITY),
        ] {
            let err = GasFurnaceConfig {
                design_airflow_m3_s: None,
                capacity_w: 10_000.0,
                afue: 0.80,
                fan_power_w_per_m3_s: value,
                ..GasFurnaceConfig::default()
            }
            .validate()
            .expect_err("an invalid GasFurnaceConfig specific fan power is rejected");
            assert!(matches!(err, HaresError::Equipment(_)), "{err}");
            assert!(
                err.to_string().contains("fan_power_w_per_m3_s"),
                "the error names the field: {err}"
            );

            let err = ElectricFurnaceConfig {
                design_airflow_m3_s: None,
                capacity_w: 10_000.0,
                eir: 1.0,
                fan_power_w_per_m3_s: value,
                ..ElectricFurnaceConfig::default()
            }
            .validate()
            .expect_err("an invalid ElectricFurnaceConfig specific fan power is rejected");
            assert!(matches!(err, HaresError::Equipment(_)), "{err}");
            assert!(
                err.to_string().contains("fan_power_w_per_m3_s"),
                "the error names the field: {err}"
            );
        }
    }

    /// All four heating configs carrying an absolute `fan_power_w` accept
    /// absent, zero, and positive values (preserving `0.0` for no blower/pump)
    /// and reject negative or non-finite values fail-closed, naming the field.
    #[test]
    fn heating_configs_validate_absolute_fan_power() {
        use hares_types::HaresError;

        for value in [None, Some(0.0), Some(0.5), Some(350.0)] {
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                capacity_w: 10_000.0,
                afue: 0.80,
                fan_power_w: value,
                ..GasFurnaceConfig::default()
            }
            .validate()
            .unwrap_or_else(|e| {
                panic!("GasFurnaceConfig fan_power_w {value:?} must be valid: {e}")
            });
            ElectricFurnaceConfig {
                design_airflow_m3_s: None,
                capacity_w: 10_000.0,
                eir: 1.0,
                fan_power_w: value,
                ..ElectricFurnaceConfig::default()
            }
            .validate()
            .unwrap_or_else(|e| {
                panic!("ElectricFurnaceConfig fan_power_w {value:?} must be valid: {e}")
            });
            GasBoilerConfig {
                capacity_w: 20_000.0,
                afue: 0.80,
                fan_power_w: value,
                ..GasBoilerConfig::default()
            }
            .validate()
            .unwrap_or_else(|e| panic!("GasBoilerConfig fan_power_w {value:?} must be valid: {e}"));
            ElectricBoilerConfig {
                capacity_w: 20_000.0,
                eir: 1.0,
                fan_power_w: value,
                ..ElectricBoilerConfig::default()
            }
            .validate()
            .unwrap_or_else(|e| {
                panic!("ElectricBoilerConfig fan_power_w {value:?} must be valid: {e}")
            });
        }

        for value in [
            Some(-0.1),
            Some(-150.0),
            Some(f64::NAN),
            Some(f64::INFINITY),
            Some(f64::NEG_INFINITY),
        ] {
            for (label, res) in [
                (
                    "GasFurnaceConfig",
                    GasFurnaceConfig {
                        design_airflow_m3_s: None,
                        capacity_w: 10_000.0,
                        afue: 0.80,
                        fan_power_w: value,
                        ..GasFurnaceConfig::default()
                    }
                    .validate(),
                ),
                (
                    "ElectricFurnaceConfig",
                    ElectricFurnaceConfig {
                        design_airflow_m3_s: None,
                        capacity_w: 10_000.0,
                        eir: 1.0,
                        fan_power_w: value,
                        ..ElectricFurnaceConfig::default()
                    }
                    .validate(),
                ),
                (
                    "GasBoilerConfig",
                    GasBoilerConfig {
                        capacity_w: 20_000.0,
                        afue: 0.80,
                        fan_power_w: value,
                        ..GasBoilerConfig::default()
                    }
                    .validate(),
                ),
                (
                    "ElectricBoilerConfig",
                    ElectricBoilerConfig {
                        capacity_w: 20_000.0,
                        eir: 1.0,
                        fan_power_w: value,
                        ..ElectricBoilerConfig::default()
                    }
                    .validate(),
                ),
            ] {
                let err = res.expect_err(&format!(
                    "an invalid {label} fan_power_w={value:?} must be rejected"
                ));
                assert!(matches!(err, HaresError::Equipment(_)), "{label}: {err}");
                assert!(
                    err.to_string().contains("fan_power_w"),
                    "{label}: the error names the field: {err}"
                );
                assert!(
                    err.to_string().contains(label),
                    "{label}: the error names the config: {err}"
                );
            }
        }
    }

    /// Both combustion heating configs accept every combustion fuel and
    /// reject the electric and no-fuel variants fail-closed, naming the
    /// equipment and the rejected fuel.
    #[test]
    fn combustion_heating_configs_validate_fuel() {
        use hares_types::HaresError;

        for fuel in [
            FuelType::Gas,
            FuelType::Propane,
            FuelType::Oil,
            FuelType::Wood,
            FuelType::Coal,
            FuelType::WoodPellet,
        ] {
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                capacity_w: 10_000.0,
                afue: 0.80,
                fuel_type: fuel,
                ..GasFurnaceConfig::default()
            }
            .validate()
            .unwrap_or_else(|e| panic!("GasFurnaceConfig fuel {fuel:?} must be valid: {e}"));
            GasBoilerConfig {
                capacity_w: 10_000.0,
                afue: 0.80,
                fuel_type: fuel,
                ..GasBoilerConfig::default()
            }
            .validate()
            .unwrap_or_else(|e| panic!("GasBoilerConfig fuel {fuel:?} must be valid: {e}"));
        }

        for fuel in [FuelType::Electric, FuelType::None] {
            let err = GasFurnaceConfig {
                design_airflow_m3_s: None,
                capacity_w: 10_000.0,
                afue: 0.80,
                fuel_type: fuel,
                ..GasFurnaceConfig::default()
            }
            .validate()
            .expect_err("an electric GasFurnaceConfig is rejected");
            assert!(matches!(err, HaresError::Equipment(_)), "{err}");
            assert!(err.to_string().contains("GasFurnaceConfig"), "{err}");
            assert!(err.to_string().contains(&format!("{fuel:?}")), "{err}");

            let err = GasBoilerConfig {
                capacity_w: 10_000.0,
                afue: 0.80,
                fuel_type: fuel,
                ..GasBoilerConfig::default()
            }
            .validate()
            .expect_err("an electric GasBoilerConfig is rejected");
            assert!(matches!(err, HaresError::Equipment(_)), "{err}");
            assert!(err.to_string().contains("GasBoilerConfig"), "{err}");
            assert!(err.to_string().contains(&format!("{fuel:?}")), "{err}");
        }
    }

    /// An absent `fuel_type` defaults to natural gas and a present one
    /// round-trips through serde, so the HPXML/Python boundaries carry the
    /// combustion fuel without a spurious default.
    #[test]
    fn combustion_configs_default_and_round_trip_the_fuel_type() {
        let absent: GasFurnaceConfig =
            serde_json::from_value(serde_json::json!({"capacity_w": 1000.0, "afue": 0.8}))
                .expect("an absent fuel_type deserializes");
        assert_eq!(absent.fuel_type, FuelType::Gas);
        let absent: GasBoilerConfig =
            serde_json::from_value(serde_json::json!({"capacity_w": 1000.0, "afue": 0.8}))
                .expect("an absent fuel_type deserializes");
        assert_eq!(absent.fuel_type, FuelType::Gas);

        for fuel in [
            FuelType::Gas,
            FuelType::Propane,
            FuelType::Oil,
            FuelType::Wood,
            FuelType::Coal,
            FuelType::WoodPellet,
        ] {
            let gf = GasFurnaceConfig {
                design_airflow_m3_s: None,
                capacity_w: 1000.0,
                afue: 0.8,
                fuel_type: fuel,
                ..GasFurnaceConfig::default()
            };
            let expected = serde_json::to_value(fuel).expect("fuel serializes");
            let value = serde_json::to_value(&gf).expect("serialize");
            assert_eq!(
                value.get("fuel_type"),
                Some(&expected),
                "the furnace's fuel is serialized"
            );
            let recovered: GasFurnaceConfig = serde_json::from_value(value).expect("deserialize");
            assert_eq!(recovered.fuel_type, fuel);

            let gb = GasBoilerConfig {
                capacity_w: 1000.0,
                afue: 0.8,
                fuel_type: fuel,
                ..GasBoilerConfig::default()
            };
            let value = serde_json::to_value(&gb).expect("serialize");
            assert_eq!(
                value.get("fuel_type"),
                Some(&expected),
                "the boiler's fuel is serialized"
            );
            let recovered: GasBoilerConfig = serde_json::from_value(value).expect("deserialize");
            assert_eq!(recovered.fuel_type, fuel);
        }
    }
}
