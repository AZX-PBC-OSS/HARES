//! Mechanical ventilation equipment: exhaust fans, supply fans, balanced fans, HRV, and ERV.
//!
//! Models residential mechanical ventilation per ASHRAE 62.2 with optional
//! heat/energy recovery. Better than OCHRE (which uses ScheduledLoad) by
//! computing actual supply air conditions from recovery effectiveness.
//!
//! EnergyPlus-grade physics:
//! - `T_supply = T_outdoor + ε_sensible × (T_indoor - T_outdoor)`
//! - `W_supply = W_outdoor + ε_latent × (W_indoor - W_outdoor)` (ERV only)
//! - Bypass mode for free cooling when outdoor conditions are favorable
//! - Defrost derating at low outdoor temperatures

use std::borrow::Cow;
use std::time::Duration;

use hares_physics::air_properties::dry_air_density_kg_m3;
use hares_physics::constants::{
    CP_DRY_AIR_J_KG_K, LATENT_HEAT_VAPORISATION_0C_J_KG, SEA_LEVEL_PRESSURE_PA,
};
use hares_physics::duct_model::MechanicalVentilationDirection;
use hares_physics::psychrometrics::moist_air_enthalpy;
use hares_physics::zip::{PowerFactorCache, ResolvedZip, ZipLoad};
use hares_types::{
    BusAvailability, ControlCapabilities, ControlSignal, CoreCapabilities, CoreFlows, CoreOutput,
    CorePerformance, CoreState, DRLevel, ElectricPower, EndUse, EnvironmentState,
    EquipmentDescriptor, EquipmentId, ExecutionStage, FuelType, HaresError, OperatingMode,
    PortContribution, PortDeclaration, PortSlots, ScheduleSource, Telemetry, TelemetryField,
    TelemetrySlotCache, ZoneId, demand_response_command,
};
use serde::{Deserialize, Serialize};
use tracing::error;

use hares_types::telemetry_keys as tk;

use crate::config::EquipmentTypedConfig;
use crate::schedule_helpers::{
    ScheduleSourceState, capture_schedule_source_state, restore_schedule_source_state,
};
use crate::{Equipment, EquipmentConfig, EquipmentRegistry, load_versioned, try_save_versioned};

// ---------------------------------------------------------------------------
// Typed config
// ---------------------------------------------------------------------------

/// Typed configuration for mechanical ventilation (exhaust fan, balanced fan, HRV, ERV).
///
/// `flow_rate_m3_s` must be provided in SI units (m³/s). Convert CFM at the
/// parse boundary using `hares_physics::constants::CFM_TO_M3_S`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VentilationConfig {
    pub equipment_id: Option<u32>,
    pub zone_id: Option<u16>,
    pub flow_rate_m3_s: f64,
    /// Total combined fan power (W) for exhaust + supply fans.
    /// For balanced systems (balanced fan, HRV, or ERV) when supply/exhaust
    /// fan power is not provided separately, this is assumed to be the total
    /// and is split equally between supply and exhaust fans. For exhaust-only systems
    /// this is the single exhaust fan power.
    pub fan_power_w: Option<f64>,
    /// Rated supply fan power (W).
    /// When both supply and exhaust fan power are provided, fan_power_w
    /// is ignored. A lone supply_fan_power_w is accepted only for a supply-only
    /// fan (exhaust side 0 W); any other single-sided combination fails closed.
    /// For exhaust-only systems this should be None or 0.
    pub supply_fan_power_w: Option<f64>,
    /// Rated exhaust fan power (W). See supply_fan_power_w for interaction rules.
    /// A lone exhaust_fan_power_w is accepted only for an exhaust-only fan
    /// (supply side 0 W).
    pub exhaust_fan_power_w: Option<f64>,
    pub sensible_effectiveness: Option<f64>,
    pub latent_effectiveness: Option<f64>,
    /// Opt-in economizer bypass, all three fields together or none.
    ///
    /// The bypass is disabled unless `bypass_temp_min_c`,
    /// `bypass_temp_max_c` and `bypass_indoor_min_temp_c` are all supplied:
    /// the outdoor band alone cannot protect a heating load or a cool zone,
    /// so an incomplete triple fails closed rather than actuating a damper.
    pub bypass_temp_min_c: Option<f64>,
    pub bypass_temp_max_c: Option<f64>,
    /// Indoor comfort floor [°C] the bypass requires the zone to exceed:
    /// below it the recovery core stays in circuit (no free cooling while
    /// the zone already wants heat).
    pub bypass_indoor_min_temp_c: Option<f64>,
    pub defrost_temp_c: Option<f64>,
    /// Initial defrost time fraction at exactly the threshold temperature [—].
    ///
    /// EnergyPlus ExhaustOnly / ExhaustAirRecirculation frost control:
    /// `InitialDefrostTime = 0.083` (IDD default). HARES defaults to 0.0
    /// so that at the threshold temperature the recovery operates at full
    /// rated effectiveness with no defrost derating — a practical
    /// residential default that corresponds to frost-control strategies
    /// that do not cycle the supply fan at the initiation temperature
    /// (EnergyPlus HeatRecovery.cc:2996–2997,3034–3035).
    pub defrost_initial_time_fraction: Option<f64>,
    /// Rate of defrost time fraction increase per Kelvin below the threshold [1/K].
    ///
    /// EnergyPlus ExhaustOnly / ExhaustAirRecirculation frost control:
    /// `RateofDefrostTimeIncrease = 0.012` (IDD default). HARES uses
    /// 0.05 as a conservative residential default that reaches full
    /// defrost at 20 K below threshold — consistent with the observation
    /// that residential HRVs in cold climates reach DFFraction ≈ 1.0
    /// at roughly −25 °C outdoor air temperature.
    /// EnergyPlus HeatRecovery.cc:2997,3035.
    pub defrost_time_increase_rate_per_k: Option<f64>,
    /// Ventilation type: "exhaust_fan", "supply only" (also "supply_fan" or
    /// "supply fan"), "balanced", "hrv", or "erv".
    pub ventilation_type: Option<String>,
    /// Whether the system is balanced (balanced fan, HRV, or ERV: supply and
    /// exhaust) or one-directional (exhaust/supply). When unset, resolved from
    /// `ventilation_type` through [`VentilationConfig::resolved_balanced`],
    /// the one derivation the envelope's recovery gate reads; the HPXML
    /// path sets the field to the document's own declared balance.
    pub balanced: Option<bool>,
    /// Daily hours of operation (0-24). Used by the EA-001 energy audit model.
    pub hours_in_operation: Option<f64>,
}

/// The solver-wide balance, mechanical direction, and rated recovery
/// efficiencies a ventilation device declares and shared multi-zone fan
/// roster validation compares.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VentilationRosterPhysics {
    /// Whether the system exchanges supply and exhaust air in balance.
    pub balanced: bool,
    /// The mechanical supply/exhaust direction the duct model classifies.
    pub direction: hares_physics::duct_model::MechanicalVentilationDirection,
    /// Rated sensible heat-recovery effectiveness after no-core normalization.
    pub sensible_recovery_efficiency: f64,
    /// Rated latent heat-recovery effectiveness after no-core normalization.
    pub latent_recovery_efficiency: f64,
}

impl VentilationConfig {
    /// Resolve the ventilation roster physics this configuration declares.
    ///
    /// Recovery efficiencies are normalized to the fields the runtime unit
    /// actually applies: no-recovery types report zero, an HRV reports its
    /// sensible effectiveness (defaulting as the unit does), and an ERV
    /// additionally reports its latent effectiveness. Invalid type spellings
    /// fall back to the runtime constructor's HRV default and are rejected at
    /// equipment init.
    #[must_use]
    pub fn roster_physics(&self) -> VentilationRosterPhysics {
        let ventilation_type = parse_ventilation_type(self.ventilation_type.as_deref())
            .unwrap_or(VentilationType::Hrv);
        let mut physics =
            ventilation_type.roster_physics(self.sensible_effectiveness, self.latent_effectiveness);
        physics.balanced = self.resolved_balanced();
        physics.direction = self.resolved_mechanical_direction();
        physics
    }

    /// The balance the envelope's recovery gate reads: the field when
    /// set, else the ventilation type's own balance (a balanced fan, an
    /// HRV, or an ERV exchanges supply and exhaust; an exhaust or supply
    /// fan moves air one way). A type string the equipment would reject
    /// resolves as unbalanced here: the equipment's init fails the build
    /// with the typed error naming the accepted spellings, so this fallback
    /// is never the simulation's answer.
    pub fn resolved_balanced(&self) -> bool {
        self.resolved_mechanical_direction() == MechanicalVentilationDirection::Balanced
    }

    /// The mechanical supply/exhaust direction the dynamic duct model reads,
    /// derived from the same configuration fields as [`Self::resolved_balanced`]:
    /// a balanced system is [`MechanicalVentilationDirection::Balanced`]; an
    /// unbalanced system is `Supply` for a supply-only declaration and
    /// `Exhaust` for the exhaust aliases. An explicit unbalanced declaration
    /// with no ventilation type cannot establish a direction and falls back to
    /// `Unknown`, which makes the dynamic duct model fail closed to its static
    /// path rather than guess a baseline.
    #[must_use]
    pub fn resolved_mechanical_direction(&self) -> MechanicalVentilationDirection {
        Self::resolve_mechanical_direction(self.balanced, self.ventilation_type.as_deref())
    }

    /// Resolve the mechanical direction from the two fields that carry it:
    /// the explicit balance flag and the ventilation-type spelling. A balanced
    /// resolution always wins; an unbalanced one reads a supply-only spelling
    /// as `Supply`, the exhaust aliases as `Exhaust`, and anything else
    /// (including an explicit unbalanced flag with no type) as `Unknown`.
    #[must_use]
    pub fn resolve_mechanical_direction(
        balanced: Option<bool>,
        ventilation_type: Option<&str>,
    ) -> MechanicalVentilationDirection {
        let parsed = parse_ventilation_type(ventilation_type);
        let resolved_balanced = match balanced {
            Some(balanced) => balanced,
            None => matches!(
                parsed,
                Ok(VentilationType::Balanced) | Ok(VentilationType::Hrv) | Ok(VentilationType::Erv)
            ),
        };
        if resolved_balanced {
            return MechanicalVentilationDirection::Balanced;
        }
        match parsed {
            Ok(VentilationType::SupplyFan) => MechanicalVentilationDirection::Supply,
            Ok(VentilationType::ExhaustFan) => MechanicalVentilationDirection::Exhaust,
            _ => MechanicalVentilationDirection::Unknown,
        }
    }
}

impl EquipmentTypedConfig for VentilationConfig {
    fn equipment_type_name() -> &'static str {
        "Ventilation"
    }
}

impl VentilationConfig {
    /// Validate fields for physical plausibility.
    pub fn validate(&self) -> crate::Result<()> {
        self.validate_non_bypass_fields()?;
        let ventilation_type = parse_ventilation_type(self.ventilation_type.as_deref())?;
        self.resolve_bypass_for(ventilation_type, None)?;
        Ok(())
    }

    /// Validate every field other than the opt-in bypass triple.
    fn validate_non_bypass_fields(&self) -> crate::Result<()> {
        if !self.flow_rate_m3_s.is_finite() || self.flow_rate_m3_s < 0.0 {
            return Err(HaresError::Equipment(
                "ventilation flow_rate_m3_s must be finite and >= 0".to_string(),
            ));
        }
        if let Some(power) = self.fan_power_w
            && (!power.is_finite() || power < 0.0)
        {
            return Err(HaresError::Equipment(
                "ventilation fan_power_w must be finite and >= 0".to_string(),
            ));
        }
        for (name, val) in [
            ("supply_fan_power_w", self.supply_fan_power_w),
            ("exhaust_fan_power_w", self.exhaust_fan_power_w),
        ] {
            if let Some(v) = val
                && (!v.is_finite() || v < 0.0)
            {
                return Err(HaresError::Equipment(format!(
                    "ventilation {name} must be finite and >= 0"
                )));
            }
        }
        // The defrost threshold must be finite: a NaN makes
        // `compute_defrost_fraction`'s `deficit <= 0.0` guard compare false
        // forever, so the NaN flows into the defrost-time interpolation and
        // silently poisons the ventilation power and energy totals.
        if let Some(t) = self.defrost_temp_c
            && !t.is_finite()
        {
            return Err(HaresError::Equipment(format!(
                "ventilation defrost_temp_c must be finite, got {t}"
            )));
        }
        for (name, val) in [
            ("sensible_effectiveness", self.sensible_effectiveness),
            ("latent_effectiveness", self.latent_effectiveness),
            (
                "defrost_initial_time_fraction",
                self.defrost_initial_time_fraction,
            ),
        ] {
            if let Some(v) = val
                && (!v.is_finite() || !(0.0..=1.0).contains(&v))
            {
                return Err(HaresError::Equipment(format!(
                    "ventilation {name} must be finite and within [0, 1]"
                )));
            }
        }
        if let Some(rate) = self.defrost_time_increase_rate_per_k
            && (!rate.is_finite() || rate < 0.0)
        {
            return Err(HaresError::Equipment(
                "ventilation defrost_time_increase_rate_per_k must be finite and >= 0".to_string(),
            ));
        }
        if let Some(hours) = self.hours_in_operation
            && (!hours.is_finite() || !(0.0..=24.0).contains(&hours))
        {
            return Err(HaresError::Equipment(
                "ventilation hours_in_operation must be finite and within [0, 24]".to_string(),
            ));
        }
        Ok(())
    }

    /// The three opt-in bypass fields, in declaration order, each with the
    /// name its error messages use.
    fn bypass_fields(&self) -> [(&'static str, Option<f64>); 3] {
        [
            ("bypass_temp_min_c", self.bypass_temp_min_c),
            ("bypass_temp_max_c", self.bypass_temp_max_c),
            ("bypass_indoor_min_temp_c", self.bypass_indoor_min_temp_c),
        ]
    }

    /// Validate and resolve the opt-in economizer bypass for
    /// `ventilation_type`, returning `None` when all three fields are absent.
    ///
    /// Fails closed on a coreless type (`ExhaustFan`, `SupplyFan`, or
    /// `Balanced`, prefixing `unit_name` when called from init), on an
    /// incomplete triple naming every missing field, on any non-finite field
    /// naming the field and value, and on an inverted outdoor range
    /// (`bypass_temp_min_c > bypass_temp_max_c`, allowing `min == max` as the
    /// legal single-point band).
    fn resolve_bypass_for(
        &self,
        ventilation_type: VentilationType,
        unit_name: Option<&str>,
    ) -> crate::Result<Option<BypassControl>> {
        let fields = self.bypass_fields();
        let present = fields.iter().filter(|(_, value)| value.is_some()).count();
        if present == 0 {
            return Ok(None);
        }
        match ventilation_type {
            VentilationType::ExhaustFan
            | VentilationType::SupplyFan
            | VentilationType::Balanced => {
                let prefix = match unit_name {
                    Some(name) => format!("{name}: "),
                    None => String::new(),
                };
                return Err(HaresError::Equipment(format!(
                    "{prefix}{} ventilation has no heat-recovery core to bypass; \
                     remove bypass_temp_min_c, bypass_temp_max_c and bypass_indoor_min_temp_c",
                    ventilation_type.equipment_type_name()
                )));
            }
            VentilationType::Hrv | VentilationType::Erv => {}
        }
        if present < fields.len() {
            let all: Vec<&str> = fields.iter().map(|(name, _)| *name).collect();
            let missing: Vec<&str> = fields
                .iter()
                .filter(|(_, value)| value.is_none())
                .map(|(name, _)| *name)
                .collect();
            return Err(HaresError::Equipment(format!(
                "the economizer bypass requires all three fields ({}); missing {}",
                all.join(", "),
                missing.join(", ")
            )));
        }
        for (name, value) in fields {
            let value = value.expect("all three fields are present");
            if !value.is_finite() {
                return Err(HaresError::Equipment(format!(
                    "ventilation {name} must be finite, got {value}"
                )));
            }
        }
        let min = self.bypass_temp_min_c.expect("present");
        let max = self.bypass_temp_max_c.expect("present");
        // Both bounds are finite here, so a direct `>` is the exact negation.
        if min > max {
            return Err(HaresError::Equipment(format!(
                "ventilation bypass_temp_min_c ({min}) must be <= bypass_temp_max_c ({max})"
            )));
        }
        Ok(Some(BypassControl {
            min_outdoor_temp_c: min,
            max_outdoor_temp_c: max,
            min_indoor_temp_c: self.bypass_indoor_min_temp_c.expect("present"),
        }))
    }
}

use crate::config::{constructor_equipment_id, constructor_zone_id};
use crate::hvac::helpers::{resolve_served_zone, served_zone_ports};

/// Default rated fan power [W].
///
/// ASHRAE 62.2-2016 §4.1 Table 1: minimum fan efficacy 1.4 cfm/W for
/// non-HRV/ERV mechanical exhaust. At the default 75 CFM whole-house
/// ventilation rate, the minimum allowable fan power is 75/1.4 ≈ 54 W.
/// 50 W exceeds this minimum and represents a reasonably efficient
/// residential exhaust fan.
const DEFAULT_FAN_POWER_W: f64 = 50.0;

/// Default ventilation flow rate [m³/s].
///
/// ASHRAE 62.2-2016 §4.1 Eq.1: Q_fan = 0.01×A_floor + 7.5×(N_br+1) CFM.
/// For a typical 3-bedroom 2000 ft² home the minimum is 50 CFM (0.024 m³/s).
/// 0.035 m³/s (~75 CFM) provides a practical margin above the code minimum
/// that matches common residential installer practice and the typical
/// 0.35 ACH for a 350 m³ volume home.
const DEFAULT_FLOW_RATE_M3_S: f64 = 0.035;

/// Default sensible heat recovery effectiveness [—].
///
/// ASHRAE HoF 2021 Ch.25 Table 3: typical residential HRV sensible
/// effectiveness at balanced flow is 0.65–0.80 under CSA-C439
/// (now ASHRAE 84) test conditions. 0.70 is a conservative midpoint.
const DEFAULT_SENSIBLE_EFFECTIVENESS: f64 = 0.70;

/// Default latent heat recovery effectiveness [—].
///
/// HRV default: no latent recovery. An ERV configuration would
/// set a positive value, typically 0.45–0.65 per the same ASHRAE
/// HoF 2021 Ch.25 Table 3 range for ERV latent effectiveness.
const DEFAULT_LATENT_EFFECTIVENESS: f64 = 0.0;

/// Default outdoor air temperature below which defrost derating is
/// applied [°C].
///
/// Residential HRV manufacturers typically set exhaust-air defrost
/// initiation at −5 to −10 °C to prevent core frosting. −5 °C is the
/// default outdoor-air defrost threshold in Canadian and northern
/// U.S. residential compliance modelling. (EnergyPlus HeatExchanger:
/// AirToAir:SensibleAndLatent uses a 1.7 °C default threshold for
/// commercial systems; HARES uses −5 °C for residential HRV where
/// higher indoor exhaust temperatures delay frost formation.)
const DEFAULT_DEFROST_TEMP_C: f64 = -5.0;

/// Default defrost initiation time fraction at the threshold temperature [—].
///
/// Zero is a practical residential default: at exactly the threshold
/// temperature the recovery core operates at full rated effectiveness with
/// no defrost derating. This corresponds to frost-control strategies that
/// begin cycling the supply fan only below the initiation temperature.
/// EnergyPlus ExhaustOnly frost control uses InitialDefrostTime = 0.083
/// (HeatRecovery.cc:2996–2997); HARES defaults to 0.0 for a more
/// conservative onset of derating in residential compliance modelling.
const DEFAULT_DEFROST_INITIAL_TIME_FRACTION: f64 = 0.0;

/// Default defrost time increase rate per Kelvin below threshold [1/K].
///
/// At 0.05 1/K the defrost fraction reaches 1.0 at 20 K below the
/// threshold, e.g. at −25 °C with the default threshold of −5 °C.
/// EnergyPlus ExhaustOnly default is 0.012 1/K (HeatRecovery.cc:2997),
/// which reaches full defrost at ~76 K below threshold. The steeper HARES
/// rate is chosen because residential HRVs in cold climates (ASHRAE
/// climate zones 6–8) are observed to reach continuous defrost at
/// approximately −25 °C to −30 °C outdoor air temperature per
/// manufacturer field data (Venmar, Lifebreath, Zehnder).
const DEFAULT_DEFROST_TIME_INCREASE_RATE_PER_K: f64 = 0.05;

/// Fraction of rated supply fan power consumed during bypass [—].
///
/// Fan affinity laws: for a fixed-speed fan operating against a duct
/// system, shaft power P ∝ ΔP³´² where ΔP is the system pressure drop.
/// The HX core typically accounts for ~40 % of total system pressure
/// drop in a residential HRV (ASHRAE HoF 2021 Ch.21 Fig.4: ~60–80 Pa
/// core drop out of ~150 Pa total). Bypassing the core reduces ΔP to
/// ~60 % of rated, so P_bypass / P_rated = 0.60³´² ≈ 0.46–0.54.
/// 0.6 is a conservative value that slightly overestimates fan power
/// during bypass, which is safe for energy-consumption estimates.
const BYPASS_SUPPLY_FAN_POWER_FRACTION: f64 = 0.6;

/// Ventilation type determines whether latent recovery is modeled.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum VentilationType {
    /// Simple exhaust fan -- no recovery.
    ExhaustFan,
    /// Supply-only fan -- no recovery, supply-side fan power, no defrost.
    SupplyFan,
    /// Balanced supply/exhaust fan with no heat-recovery core: equal supply
    /// and exhaust flow, zero sensible and latent recovery, no bypass and no
    /// defrost. Distinct from `Hrv` so a coreless balanced fan never
    /// inherits the 70% sensible default, bypass, or frost derating.
    Balanced,
    /// Heat recovery ventilator -- sensible recovery only.
    Hrv,
    /// Energy recovery ventilator -- sensible + latent recovery.
    Erv,
}

impl VentilationType {
    /// The descriptor's `equipment_type` spelling for this ventilation type.
    fn equipment_type_name(self) -> &'static str {
        match self {
            VentilationType::ExhaustFan => "ExhaustFan",
            VentilationType::SupplyFan => "SupplyFan",
            VentilationType::Balanced => "Balanced",
            VentilationType::Hrv => "HRV",
            VentilationType::Erv => "ERV",
        }
    }
}

impl VentilationType {
    /// Build the roster physics for this unit type from configured
    /// effectiveness values, using the same defaults the runtime initializer
    /// resolves. No-recovery types report zero recovery because the runtime
    /// effectiveness derivation never applies one.
    fn roster_physics(
        self,
        sensible_effectiveness: Option<f64>,
        latent_effectiveness: Option<f64>,
    ) -> VentilationRosterPhysics {
        let (balanced, direction) = match self {
            VentilationType::ExhaustFan => (
                false,
                hares_physics::duct_model::MechanicalVentilationDirection::Exhaust,
            ),
            VentilationType::SupplyFan => (
                false,
                hares_physics::duct_model::MechanicalVentilationDirection::Supply,
            ),
            VentilationType::Balanced | VentilationType::Hrv | VentilationType::Erv => (
                true,
                hares_physics::duct_model::MechanicalVentilationDirection::Balanced,
            ),
        };
        let sensible_recovery_efficiency = match self {
            VentilationType::Hrv | VentilationType::Erv => sensible_effectiveness
                .unwrap_or(DEFAULT_SENSIBLE_EFFECTIVENESS)
                .clamp(0.0, 1.0),
            VentilationType::ExhaustFan
            | VentilationType::SupplyFan
            | VentilationType::Balanced => 0.0,
        };
        let latent_recovery_efficiency = match self {
            VentilationType::Erv => latent_effectiveness
                .unwrap_or(DEFAULT_LATENT_EFFECTIVENESS)
                .clamp(0.0, 1.0),
            VentilationType::ExhaustFan
            | VentilationType::SupplyFan
            | VentilationType::Balanced
            | VentilationType::Hrv => 0.0,
        };
        VentilationRosterPhysics {
            balanced,
            direction,
            sensible_recovery_efficiency,
            latent_recovery_efficiency,
        }
    }
}

/// A validated, allocation-free economizer bypass configuration.
///
/// Built once at init from the three required config fields and read by the
/// single [`Ventilation::is_bypass_active`] predicate on every running step.
#[derive(Clone, Copy, Debug, PartialEq)]
struct BypassControl {
    /// Inclusive outdoor band [°C] free cooling may run in.
    min_outdoor_temp_c: f64,
    max_outdoor_temp_c: f64,
    /// Strict indoor comfort floor [°C] the zone must exceed.
    min_indoor_temp_c: f64,
}

fn parse_ventilation_type(raw: Option<&str>) -> crate::Result<VentilationType> {
    let Some(raw) = raw else {
        return Ok(VentilationType::Hrv);
    };
    let value = raw.trim().to_ascii_lowercase();
    match value.as_str() {
        "exhaust_fan" | "exhaust fan" | "exhaust only" | "whole house fan" => {
            Ok(VentilationType::ExhaustFan)
        }
        "supply only" | "supply_fan" | "supply fan" => Ok(VentilationType::SupplyFan),
        "balanced" => Ok(VentilationType::Balanced),
        "hrv" | "heat recovery ventilator" => Ok(VentilationType::Hrv),
        "erv" | "energy recovery ventilator" => Ok(VentilationType::Erv),
        _ => Err(HaresError::Equipment(format!(
            "unrecognised ventilation_type '{value}'; \
             expected one of: exhaust_fan, exhaust fan, exhaust only, supply only, \
             supply_fan, supply fan, whole house fan, balanced, hrv, \
             heat recovery ventilator, erv, energy recovery ventilator"
        ))),
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct VentilationCheckpoint {
    mode: OperatingMode,
    dr_level: DRLevel,
    dr_duration_remaining_s: Option<f64>,
    schedule_source_state: ScheduleSourceState,
}

pub struct Ventilation {
    descriptor: EquipmentDescriptor,
    ports: Vec<PortDeclaration>,
    telemetry: Telemetry,
    core_output: CoreOutput,
    /// The class ZIP row (resolved via `crate::config::resolve_reactive_zip`):
    /// the fan motor's draw evaluates the row's real polynomial at the bus
    /// voltage through the recorded deep-sag form; Q comes from
    /// `ZipLoad::reactive_var`. Ventilation fan pf 0.87.
    zip: ResolvedZip,
    /// Memo of `zip.pf`'s tangent, refreshed when `zip` is (re)assigned.
    zip_pf_cache: PowerFactorCache,

    ventilation_type: VentilationType,
    /// The configured roster physics resolved at init, retained so live
    /// multi-zone roster validation reads the same profile as construction.
    roster_physics: VentilationRosterPhysics,
    /// The zone the unit exchanges air with; `None` until `init` resolves it.
    zone_id: Option<ZoneId>,
    /// Rated supply fan power [W] for balanced systems; 0 for exhaust-only.
    supply_fan_power_w: f64,
    /// Rated exhaust fan power [W].
    exhaust_fan_power_w: f64,
    flow_rate_m3_s: f64,
    sensible_effectiveness: f64,
    latent_effectiveness: f64,

    // Per-timestep effective values (accounting for bypass and defrost).
    // Initialised to rated values; overwritten each step by step().
    // Read by the dwelling orchestration layer to update ThermalSolverConfig.ventilation
    // before the thermal solver integrates.
    effective_sensible_effectiveness: f64,
    effective_latent_effectiveness: f64,
    /// The step's effective forced flow (m³/s): the rated flow times the
    /// schedule fraction, zero on the off and zero-flow branches. The
    /// dwelling propagates it to the envelope's forced ventilation beside
    /// the recovery effectiveness, so the load, the fan energy and the
    /// reported flow move together.
    effective_flow_rate_m3_s: f64,

    // Opt-in economizer bypass: when configured and thermodynamically
    // favorable, bypass the recovery core (free cooling). `None` (the
    // default for every HPXML HRV/ERV) disables it entirely.
    bypass: Option<BypassControl>,

    // Defrost: at low outdoor temps, reduce effectiveness continuously
    // per EnergyPlus frost-control fraction formula.
    defrost_temp_c: f64,
    defrost_initial_time_fraction: f64,
    defrost_time_increase_rate_per_k: f64,

    schedule_source: ScheduleSource,

    mode: OperatingMode,
    dr_level: DRLevel,
    dr_duration_remaining_s: Option<f64>,
    telemetry_caches: VentilationTelemetryCaches,
    /// The unavailable-period kinds that zero the `house_fan` row this unit
    /// answers to, precomputed from the name and refreshed in `init` and
    /// `rename` so a re-init or rename never steps on a stale mask; see
    /// `UnavailablePeriodMask`.
    unavailable_mask: crate::UnavailablePeriodMask,
}

/// Slot caches for the ventilation unit's per-step telemetry writes, so a
/// steady-state step resolves each dense slot without hashing its key. A
/// schema change (re-init or restore) refreshes a cache in place.
#[derive(Debug, Default)]
struct VentilationTelemetryCaches {
    electric_kw: TelemetrySlotCache,
    reactive_power_kvar: TelemetrySlotCache,
    fan_power_w: TelemetrySlotCache,
    vent_supply_fan_power_w: TelemetrySlotCache,
    vent_exhaust_fan_power_w: TelemetrySlotCache,
    sensible_recovery_w: TelemetrySlotCache,
    latent_recovery_w: TelemetrySlotCache,
    vent_defrost_fraction: TelemetrySlotCache,
    bypass_active: TelemetrySlotCache,
    supply_temp_c: TelemetrySlotCache,
}

impl Ventilation {
    #[must_use]
    pub fn new(config: EquipmentConfig) -> Self {
        let equipment_id = constructor_equipment_id(&config);
        // The zone resolves at init, where the dwelling's zone map is
        // available; the constructor knows only an explicit zone_id.
        let zone_id = constructor_zone_id(&config);

        let ventilation_type = match parse_ventilation_type(config.get_str("ventilation_type")) {
            Ok(vt) => vt,
            Err(e) => {
                error!("{e}");
                VentilationType::Hrv
            }
        };

        let end_use = EndUse::VENTILATION;

        let descriptor = EquipmentDescriptor {
            id: EquipmentId(equipment_id),
            name: config.name.clone(),
            end_use,
            equipment_type: Cow::Borrowed(ventilation_type.equipment_type_name()),
            zone: zone_id,
            fuel: FuelType::Electric,
            stage: ExecutionStage::Thermal,
            control_capabilities: ControlCapabilities::MODE_OVERRIDE
                | ControlCapabilities::DEMAND_RESPONSE
                | ControlCapabilities::LOAD_FRACTION,
            core_capabilities: CoreCapabilities::ELECTRIC
                | CoreCapabilities::REACTIVE
                | CoreCapabilities::HAS_MODE,
            telemetry_fields: telemetry_fields(),
            zone_type: None,
        };

        let ports = served_zone_ports(&[PortDeclaration::electrical()], zone_id, false);

        Self {
            descriptor,
            ports,
            telemetry: default_telemetry(),
            core_output: CoreOutput::default(),
            zip: ResolvedZip::reactive_only(ZipLoad::constant_power()),
            zip_pf_cache: PowerFactorCache::new(0.0),
            ventilation_type,
            roster_physics: ventilation_type.roster_physics(None, None),
            zone_id,
            // Default type is HRV (balanced): pre-init split is 25 W / 25 W.
            // init_typed() overrides with actual config values.
            supply_fan_power_w: DEFAULT_FAN_POWER_W / 2.0,
            exhaust_fan_power_w: DEFAULT_FAN_POWER_W / 2.0,
            flow_rate_m3_s: DEFAULT_FLOW_RATE_M3_S,
            sensible_effectiveness: DEFAULT_SENSIBLE_EFFECTIVENESS,
            latent_effectiveness: DEFAULT_LATENT_EFFECTIVENESS,
            effective_sensible_effectiveness: DEFAULT_SENSIBLE_EFFECTIVENESS,
            effective_flow_rate_m3_s: DEFAULT_FLOW_RATE_M3_S,
            effective_latent_effectiveness: DEFAULT_LATENT_EFFECTIVENESS,
            bypass: None,
            defrost_temp_c: DEFAULT_DEFROST_TEMP_C,
            defrost_initial_time_fraction: DEFAULT_DEFROST_INITIAL_TIME_FRACTION,
            defrost_time_increase_rate_per_k: DEFAULT_DEFROST_TIME_INCREASE_RATE_PER_K,
            schedule_source: ScheduleSource::Constant(1.0),
            mode: OperatingMode::Off,
            dr_level: DRLevel::Normal,
            dr_duration_remaining_s: None,
            telemetry_caches: VentilationTelemetryCaches::default(),
            unavailable_mask: crate::UnavailablePeriodMask::for_equipment(&config.name),
        }
    }

    /// Continuous defrost time fraction per EnergyPlus `ExhaustOnly` /
    /// `ExhaustAirRecirculation` frost control.
    ///
    /// EnergyPlus HeatRecovery.cc:2996,3034:
    ///   DFFraction = max(0, min(initial_defrost_time
    ///     + rate_of_increase × (threshold − T_outdoor), 1))
    fn compute_defrost_fraction(&self, t_outdoor_c: f64) -> f64 {
        let deficit = self.defrost_temp_c - t_outdoor_c;
        if deficit <= 0.0 {
            return 0.0;
        }
        (self.defrost_initial_time_fraction + self.defrost_time_increase_rate_per_k * deficit)
            .clamp(0.0, 1.0)
    }

    /// The single-source economizer bypass predicate, evaluated once per
    /// running positive-flow step.
    ///
    /// Non-finite temperatures and humidity ratios are rejected explicitly,
    /// and every comparison is written in negated positive form so a `NaN`
    /// reaching a comparison fails closed to `false`: `NaN` compares false
    /// against every bound, so the negation returns early. The explicit
    /// humidity check is necessary because `moist_air_enthalpy` floors `w`
    /// with `f64::max`, where
    /// `NaN.max(MIN_HUMIDITY_RATIO)` yields the floor (a dry, low enthalpy)
    /// instead of `NaN` and would otherwise fail open.
    #[expect(
        clippy::neg_cmp_op_on_partial_ord,
        reason = "the negated form is the NaN fail-closed guard; clippy's positive rewrite \
                  would let NaN through to the next check"
    )]
    fn is_bypass_active(
        &self,
        t_outdoor_c: f64,
        w_outdoor: f64,
        t_indoor_c: f64,
        w_indoor: f64,
    ) -> bool {
        let Some(bypass) = self.bypass else {
            return false;
        };
        if !matches!(
            self.ventilation_type,
            VentilationType::Hrv | VentilationType::Erv
        ) {
            return false;
        }
        if !t_outdoor_c.is_finite() || !t_indoor_c.is_finite() {
            return false;
        }
        if !w_outdoor.is_finite() || !w_indoor.is_finite() {
            return false;
        }
        // Inclusive outdoor band.
        if !(t_outdoor_c >= bypass.min_outdoor_temp_c && t_outdoor_c <= bypass.max_outdoor_temp_c) {
            return false;
        }
        // Strict sensible free-cooling direction: outdoor air must be cooler
        // than the zone (equality never actuates the damper).
        if !(t_outdoor_c < t_indoor_c) {
            return false;
        }
        // Strict indoor comfort floor: protects heating mode and keeps the
        // furnace deadband from fighting the bypass.
        if !(t_indoor_c > bypass.min_indoor_temp_c) {
            return false;
        }
        // ERVs with latent recovery gate on moist-air enthalpy too: humid
        // outdoor air can raise the zone's cooling enthalpy even when it is
        // cooler, so recovery must stay in circuit.
        if self.ventilation_type == VentilationType::Erv && self.latent_effectiveness > 0.0 {
            let h_outdoor = moist_air_enthalpy(t_outdoor_c, w_outdoor);
            let h_indoor = moist_air_enthalpy(t_indoor_c, w_indoor);
            if !(h_outdoor < h_indoor) {
                return false;
            }
        }
        true
    }

    /// Effective sensible effectiveness after bypass and defrost adjustments.
    fn compute_effective_sensible_effectiveness(
        &self,
        t_outdoor_c: f64,
        bypass_active: bool,
    ) -> f64 {
        match self.ventilation_type {
            VentilationType::ExhaustFan
            | VentilationType::SupplyFan
            | VentilationType::Balanced => return 0.0,
            VentilationType::Hrv | VentilationType::Erv => {}
        }
        if bypass_active {
            return 0.0;
        }
        self.sensible_effectiveness * (1.0 - self.compute_defrost_fraction(t_outdoor_c))
    }

    /// Effective latent effectiveness (ERV only).
    fn compute_effective_latent_effectiveness(&self, t_outdoor_c: f64, bypass_active: bool) -> f64 {
        match self.ventilation_type {
            VentilationType::Erv => {}
            VentilationType::ExhaustFan
            | VentilationType::SupplyFan
            | VentilationType::Balanced
            | VentilationType::Hrv => {
                return 0.0;
            }
        }
        if bypass_active {
            return 0.0;
        }
        self.latent_effectiveness * (1.0 - self.compute_defrost_fraction(t_outdoor_c))
    }

    /// Runtime range invariants for the effective recovery effectiveness the
    /// envelope consumes: each effective value must lie within
    /// `0.0..=rated` for the types that model recovery. Bypass and defrost
    /// only ever lower an effective value, so a value outside that range
    /// means the derivation went wrong.
    fn check_effective_effectiveness_range(&self) -> crate::Result<()> {
        match self.ventilation_type {
            VentilationType::ExhaustFan => {}
            VentilationType::SupplyFan
            | VentilationType::Balanced
            | VentilationType::Hrv
            | VentilationType::Erv => {
                let rated = self.sensible_effectiveness;
                if !(0.0..=rated).contains(&self.effective_sensible_effectiveness) {
                    return Err(HaresError::InvariantViolation {
                        check_name: "ventilation_effective_sensible_effectiveness_range"
                            .to_string(),
                        value: self.effective_sensible_effectiveness,
                        tolerance: 1e-12,
                    });
                }
            }
        }
        if matches!(self.ventilation_type, VentilationType::Erv) {
            let rated = self.latent_effectiveness;
            if !(0.0..=rated).contains(&self.effective_latent_effectiveness) {
                return Err(HaresError::InvariantViolation {
                    check_name: "ventilation_effective_latent_effectiveness_range".to_string(),
                    value: self.effective_latent_effectiveness,
                    tolerance: 1e-12,
                });
            }
        }
        Ok(())
    }
}

impl Ventilation {
    fn init_typed(&mut self, config: &EquipmentConfig) -> crate::Result<()> {
        let c = config.require_typed::<VentilationConfig>("Ventilation")?;
        self.ventilation_type = parse_ventilation_type(c.ventilation_type.as_deref())?;
        self.roster_physics = c.roster_physics();
        self.descriptor.equipment_type = Cow::Borrowed(self.ventilation_type.equipment_type_name());
        // Resolve the opt-in bypass before the remaining field checks: a
        // non-null bypass field on a coreless type names the unit and type
        // whether or not the triple is complete, so the caller hears the real
        // problem.
        self.bypass = c.resolve_bypass_for(self.ventilation_type, Some(&self.descriptor.name))?;
        c.validate_non_bypass_fields()?;
        self.zip = crate::config::resolve_reactive_zip(config)?;
        self.zip_pf_cache = PowerFactorCache::new(self.zip.pf);

        self.flow_rate_m3_s = c.flow_rate_m3_s;

        // A coreless fan has no heat-recovery core: a supplied non-zero
        // sensible or latent rating cannot be honoured, so fail closed
        // rather than silently dropping the recovery the caller asked for.
        let coreless = matches!(
            self.ventilation_type,
            VentilationType::Balanced | VentilationType::SupplyFan
        );
        if coreless {
            let sensible_supplied = c.sensible_effectiveness.unwrap_or(0.0);
            let latent_supplied = c.latent_effectiveness.unwrap_or(0.0);
            if sensible_supplied != 0.0 || latent_supplied != 0.0 {
                let label = match self.ventilation_type {
                    VentilationType::Balanced => "balanced",
                    VentilationType::SupplyFan => "supply-only",
                    _ => unreachable!("coreless check covers only balanced and supply fans"),
                };
                return Err(HaresError::Equipment(format!(
                    "{}: {label} ventilation has no heat-recovery core; \
                     sensible_effectiveness and latent_effectiveness must be omitted \
                     or zero, got sensible_effectiveness={sensible_supplied}, \
                     latent_effectiveness={latent_supplied}",
                    self.descriptor.name
                )));
            }
        }

        // Resolve fan power: prefer explicit supply/exhaust, fall back to
        // fan_power_w. A lone per-side value is valid only on its matching
        // single-fan type; anything else fails closed rather than silently
        // discarding the explicit watts.
        match (c.supply_fan_power_w, c.exhaust_fan_power_w) {
            (Some(s), Some(e)) => {
                self.supply_fan_power_w = s;
                self.exhaust_fan_power_w = e;
            }
            (Some(s), None) if self.ventilation_type == VentilationType::SupplyFan => {
                self.supply_fan_power_w = s;
                self.exhaust_fan_power_w = 0.0;
            }
            (None, Some(e)) if self.ventilation_type == VentilationType::ExhaustFan => {
                self.supply_fan_power_w = 0.0;
                self.exhaust_fan_power_w = e;
            }
            (Some(_), None) => {
                return Err(HaresError::Equipment(format!(
                    "{}: {} ventilation received supply_fan_power_w without \
                     exhaust_fan_power_w; provide both sides or use fan_power_w",
                    self.descriptor.name,
                    self.ventilation_type.equipment_type_name()
                )));
            }
            (None, Some(_)) => {
                return Err(HaresError::Equipment(format!(
                    "{}: {} ventilation received exhaust_fan_power_w without \
                     supply_fan_power_w; provide both sides or use fan_power_w",
                    self.descriptor.name,
                    self.ventilation_type.equipment_type_name()
                )));
            }
            (None, None) => {
                let total = c.fan_power_w.unwrap_or(DEFAULT_FAN_POWER_W);
                match self.ventilation_type {
                    VentilationType::Balanced | VentilationType::Hrv | VentilationType::Erv => {
                        tracing::info!(
                            total_fan_power_w = total,
                            "fan_power_w used as total for balanced system; \
                             splitting equally between supply and exhaust"
                        );
                        self.supply_fan_power_w = total / 2.0;
                        self.exhaust_fan_power_w = total / 2.0;
                    }
                    VentilationType::SupplyFan => {
                        self.supply_fan_power_w = total;
                        self.exhaust_fan_power_w = 0.0;
                    }
                    VentilationType::ExhaustFan => {
                        self.supply_fan_power_w = 0.0;
                        self.exhaust_fan_power_w = total;
                    }
                }
            }
        }
        let default_sensible_effectiveness = match self.ventilation_type {
            VentilationType::Balanced | VentilationType::SupplyFan => 0.0,
            VentilationType::ExhaustFan | VentilationType::Hrv | VentilationType::Erv => {
                DEFAULT_SENSIBLE_EFFECTIVENESS
            }
        };
        self.sensible_effectiveness = c
            .sensible_effectiveness
            .unwrap_or(default_sensible_effectiveness)
            .clamp(0.0, 1.0);
        self.latent_effectiveness = c
            .latent_effectiveness
            .unwrap_or(DEFAULT_LATENT_EFFECTIVENESS)
            .clamp(0.0, 1.0);
        self.defrost_temp_c = c.defrost_temp_c.unwrap_or(DEFAULT_DEFROST_TEMP_C);
        self.defrost_initial_time_fraction = c
            .defrost_initial_time_fraction
            .unwrap_or(DEFAULT_DEFROST_INITIAL_TIME_FRACTION)
            .clamp(0.0, 1.0);
        self.defrost_time_increase_rate_per_k = c
            .defrost_time_increase_rate_per_k
            .unwrap_or(DEFAULT_DEFROST_TIME_INCREASE_RATE_PER_K)
            .max(0.0);

        // hours_in_operation is already validated by c.validate_non_bypass_fields() above.
        let schedule_frac = c
            .hours_in_operation
            .map(|hours| (hours / 24.0).clamp(0.0, 1.0))
            .unwrap_or(1.0);
        self.schedule_source = ScheduleSource::Constant(schedule_frac);

        self.mode = OperatingMode::Standby;
        self.core_output = CoreOutput::default();

        // Sync effective fields to the configured rated values so that
        // consumers calling effective_ventilation_effectiveness() before
        // the first step() (e.g. during pre-run diagnostics) see the
        // correct rated defaults rather than the hard-coded new() values.
        self.effective_sensible_effectiveness = self.sensible_effectiveness;
        self.effective_latent_effectiveness = self.latent_effectiveness;
        // The flow's pre-first-step form is the rated flow: no schedule
        // fraction has been read yet, and the constant source's fraction
        // below is what the first step's propagation will carry.
        self.effective_flow_rate_m3_s = self.flow_rate_m3_s * schedule_frac;

        // Ventilation exchanges the conditioned zone's air with outdoors.
        let zone = resolve_served_zone(config, self.zone_id)?;
        self.zone_id = Some(zone);
        self.descriptor.zone = Some(zone);
        self.ports = served_zone_ports(&[PortDeclaration::electrical()], Some(zone), false);
        self.unavailable_mask = crate::UnavailablePeriodMask::for_equipment(&self.descriptor.name);

        Ok(())
    }

    /// The forced flow the committing step computes from its current control,
    /// schedule, bus availability, and unavailable-period gates, without
    /// advancing any equipment state.
    fn flow_rate_for(&self, env: &EnvironmentState) -> crate::Result<f64> {
        let period_zeroed = self.unavailable_mask.is_zeroed(env.unavailable_periods);
        if self.mode == OperatingMode::Off
            || self.dr_level == DRLevel::GridEmergency
            || !env.grid.bus_energized(self.electrical_bus_id())
            || period_zeroed
        {
            return Ok(0.0);
        }
        let schedule_frac = self.schedule_source.value_at_stateless(env)?;
        let availability = BusAvailability::of(&env.grid, self.electrical_bus_id());
        let flow = availability.served(self.flow_rate_m3_s * schedule_frac);
        Ok(if flow > 0.0 { flow } else { 0.0 })
    }
}

impl Equipment for Ventilation {
    fn writes_only_declared_ports(&self) -> bool {
        true
    }

    fn reset_stochastic_state(&mut self) {
        // The schedule source at its seed and cursor: the production phase
        // reads it from the construction position, whatever the warm-up
        // drew.
        self.schedule_source.reset();
    }

    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        let mut parameters = vec![
            hares_types::ResolvedParameter::new(
                "supply_fan_power_w",
                self.supply_fan_power_w,
                hares_types::Unit::Watt,
            ),
            hares_types::ResolvedParameter::new(
                "exhaust_fan_power_w",
                self.exhaust_fan_power_w,
                hares_types::Unit::Watt,
            ),
            hares_types::ResolvedParameter::new(
                "flow_rate_m3_s",
                self.flow_rate_m3_s,
                hares_types::Unit::CubicMeterPerSecond,
            ),
        ];
        match self.ventilation_type {
            VentilationType::Hrv | VentilationType::Erv => {
                parameters.push(hares_types::ResolvedParameter::new(
                    "bypass_configured",
                    if self.bypass.is_some() { 1.0 } else { 0.0 },
                    hares_types::Unit::Dimensionless,
                ));
                if let Some(bypass) = self.bypass {
                    parameters.push(hares_types::ResolvedParameter::new(
                        "bypass_temp_min_c",
                        bypass.min_outdoor_temp_c,
                        hares_types::Unit::Celsius,
                    ));
                    parameters.push(hares_types::ResolvedParameter::new(
                        "bypass_temp_max_c",
                        bypass.max_outdoor_temp_c,
                        hares_types::Unit::Celsius,
                    ));
                    parameters.push(hares_types::ResolvedParameter::new(
                        "bypass_indoor_min_temp_c",
                        bypass.min_indoor_temp_c,
                        hares_types::Unit::Celsius,
                    ));
                }
            }
            VentilationType::ExhaustFan
            | VentilationType::SupplyFan
            | VentilationType::Balanced => {}
        }
        parameters
    }

    fn descriptor(&self) -> &EquipmentDescriptor {
        &self.descriptor
    }

    fn rename(&mut self, name: String) {
        self.descriptor.name = name;
        self.unavailable_mask = crate::UnavailablePeriodMask::for_equipment(&self.descriptor.name);
    }

    fn set_equipment_id(&mut self, id: EquipmentId) -> crate::Result<()> {
        crate::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
    }

    fn ports(&self) -> &[PortDeclaration] {
        &self.ports
    }

    fn init(&mut self, config: &EquipmentConfig, _env: &EnvironmentState) -> crate::Result<()> {
        self.init_typed(config)?;
        crate::config::stamp_electrical_bus(&mut self.ports, config)?;
        Ok(())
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
        let zone_id = self.zone_id.ok_or_else(|| {
            HaresError::Equipment(format!(
                "{}: zone not resolved; init must run before stepping",
                self.descriptor.name
            ))
        })?;
        let zone = env.zones.iter().find(|z| z.id == zone_id).ok_or_else(|| {
            HaresError::Equipment(format!(
                "{}: zone {} is not in this step's environment",
                self.descriptor.name, zone_id.0
            ))
        })?;
        // Grid outage: a de-energized bus removes the fan supply, so the unit
        // cannot run (no airflow, no recovery, no draw) — gated at the root
        // of the on/off decision (WH precedent). Islanded homes keep an
        // energized bus and are not affected. See docs/outage-behavior.md.
        // An unavailable period zeroing the `house_fan` row (a Power
        // Outage) stops the unit the same way for the step.
        let period_zeroed = self.unavailable_mask.is_zeroed(env.unavailable_periods);
        if period_zeroed {
            tracing::debug!(
                unit = %self.descriptor.name,
                "the step's unavailable periods zero the house_fan row: the \
                 mechanical ventilation is off for the step"
            );
        }
        let is_running = self.mode != OperatingMode::Off
            && self.dr_level != DRLevel::GridEmergency
            && env.grid.bus_energized(self.electrical_bus_id())
            && !period_zeroed;

        // Advance the DR duration once per step, at this step's own on/off
        // decision (the paths below return early): the thermal pipeline
        // calls `update_control` before the control dispatch and again
        // after it, so a countdown that lived there burned two timesteps
        // of the event per step. The step whose interval the event covers
        // stays shed, and the release lands on the next step's control
        // pass.
        if let Some(remaining) = self.dr_duration_remaining_s.as_mut() {
            *remaining -= dt.as_secs_f64();
            if *remaining <= 0.0 {
                self.dr_level = DRLevel::Normal;
                self.dr_duration_remaining_s = None;
            }
        }

        if !is_running {
            // Clear stored effective effectiveness so that the thermal solver
            // computes the full unconditioned ventilation load when the equipment
            // is off or in GridEmergency. Without this reset, stale values from
            // the most recent running timestep persist and are returned by
            // effective_ventilation_effectiveness(), causing the solver to
            // under-estimate the ventilation load by deducting recovery that
            // is not occurring.
            self.effective_sensible_effectiveness = 0.0;
            self.effective_latent_effectiveness = 0.0;
            // A stopped fan moves no air: the envelope's forced flow goes
            // with the effectiveness to zero.
            self.effective_flow_rate_m3_s = 0.0;

            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.electric_kw,
                tk::ELECTRIC_KW,
                0.0,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.reactive_power_kvar,
                tk::REACTIVE_POWER_KVAR,
                0.0,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.fan_power_w,
                tk::FAN_POWER_W,
                0.0,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.vent_supply_fan_power_w,
                tk::VENT_SUPPLY_FAN_POWER_W,
                0.0,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.vent_exhaust_fan_power_w,
                tk::VENT_EXHAUST_FAN_POWER_W,
                0.0,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.sensible_recovery_w,
                tk::SENSIBLE_RECOVERY_W,
                0.0,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.latent_recovery_w,
                tk::LATENT_RECOVERY_W,
                0.0,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.vent_defrost_fraction,
                tk::VENT_DEFROST_FRACTION,
                0.0,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.supply_temp_c,
                tk::SUPPLY_TEMP_C,
                env.weather.outdoor_temp_c,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.bypass_active,
                tk::BYPASS_ACTIVE,
                0.0,
            );
            self.mode = self.mode.resolve_idle(false, None);
            self.core_output = CoreOutput {
                flows: CoreFlows {
                    electric_w: Some(ElectricPower::Consumption(0.0)),
                    reactive_power_var: Some(0.0),
                    fuel_w: None,
                    thermal_output_w: None,
                    sensible_cooling_w: None,
                    latent_cooling_w: None,
                },
                state: CoreState {
                    operating_mode: Some(self.mode),
                    soc: None,
                    speed_index: None,
                    setpoint_c: None,
                },
                performance: CorePerformance::default(),
            };

            #[cfg(debug_assertions)]
            {
                if self.effective_sensible_effectiveness != 0.0 {
                    return Err(HaresError::InvariantViolation {
                        check_name: "ventilation_effectiveness_zero_when_off".to_string(),
                        value: self.effective_sensible_effectiveness,
                        tolerance: 0.0,
                    });
                }
                if self.effective_latent_effectiveness != 0.0 {
                    return Err(HaresError::InvariantViolation {
                        check_name: "ventilation_effectiveness_zero_when_off".to_string(),
                        value: self.effective_latent_effectiveness,
                        tolerance: 0.0,
                    });
                }
            }

            #[cfg(feature = "observe")]
            {
                tracing::debug!(
                    mode = ?self.mode,
                    dr_level = ?self.dr_level,
                    effective_sensible_effectiveness = self.effective_sensible_effectiveness,
                    effective_latent_effectiveness = self.effective_latent_effectiveness,
                    "Ventilation not running: effectiveness cleared"
                );
            }

            return Ok(());
        }

        let schedule_frac = self.schedule_source.value_at(env)?.clamp(0.0, 1.0);
        let availability = BusAvailability::of(&env.grid, self.electrical_bus_id());
        let effective_flow_rate_m3_s = availability.served(self.flow_rate_m3_s * schedule_frac);
        // The step's forced flow the dwelling propagates to the envelope:
        // one value governs the fan energy, the reported flow and the
        // ventilation load.
        self.effective_flow_rate_m3_s = effective_flow_rate_m3_s;

        if effective_flow_rate_m3_s <= 0.0 {
            // A zero flow moves no air: the effective flow is exactly zero
            // for the propagation, whatever the rated-times-fraction product
            // rounded to.
            self.effective_flow_rate_m3_s = 0.0;
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.electric_kw,
                tk::ELECTRIC_KW,
                0.0,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.reactive_power_kvar,
                tk::REACTIVE_POWER_KVAR,
                0.0,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.fan_power_w,
                tk::FAN_POWER_W,
                0.0,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.vent_supply_fan_power_w,
                tk::VENT_SUPPLY_FAN_POWER_W,
                0.0,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.vent_exhaust_fan_power_w,
                tk::VENT_EXHAUST_FAN_POWER_W,
                0.0,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.sensible_recovery_w,
                tk::SENSIBLE_RECOVERY_W,
                0.0,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.latent_recovery_w,
                tk::LATENT_RECOVERY_W,
                0.0,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.vent_defrost_fraction,
                tk::VENT_DEFROST_FRACTION,
                0.0,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.supply_temp_c,
                tk::SUPPLY_TEMP_C,
                env.weather.outdoor_temp_c,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.bypass_active,
                tk::BYPASS_ACTIVE,
                0.0,
            );
            self.effective_sensible_effectiveness = 0.0;
            self.effective_latent_effectiveness = 0.0;
            self.mode = self.mode.resolve_idle(false, None);
            self.core_output = CoreOutput {
                flows: CoreFlows {
                    electric_w: Some(ElectricPower::Consumption(0.0)),
                    reactive_power_var: Some(0.0),
                    fuel_w: None,
                    thermal_output_w: None,
                    sensible_cooling_w: None,
                    latent_cooling_w: None,
                },
                state: CoreState {
                    operating_mode: Some(self.mode),
                    soc: None,
                    speed_index: None,
                    setpoint_c: None,
                },
                performance: CorePerformance::default(),
            };
            return Ok(());
        }

        let t_outdoor_c = env.weather.outdoor_temp_c;
        let t_indoor_c = zone.temperature_c;
        let w_indoor = zone.humidity_ratio;
        let w_outdoor = env.weather.outdoor_humidity_ratio;

        // One predicate decides the step's bypass state; the recovery
        // effectiveness and the supply-fan power scaling below all read it.
        let bypass_active = self.is_bypass_active(t_outdoor_c, w_outdoor, t_indoor_c, w_indoor);
        let eff_s = self.compute_effective_sensible_effectiveness(t_outdoor_c, bypass_active);
        let eff_l = self.compute_effective_latent_effectiveness(t_outdoor_c, bypass_active);

        // A coreless fan has no recovery core to frost-protect, so it
        // reports no defrost derating and takes no supply-fan power
        // reduction. The recovering types and the exhaust fan keep their
        // existing defrost behavior.
        let defrost_fraction = match self.ventilation_type {
            VentilationType::Balanced | VentilationType::SupplyFan => 0.0,
            VentilationType::ExhaustFan | VentilationType::Hrv | VentilationType::Erv => {
                self.compute_defrost_fraction(t_outdoor_c)
            }
        };

        // Effective fan power per fan, scaled by schedule and operating conditions.
        let mut effective_supply_fan_power_w = self.supply_fan_power_w * schedule_frac;
        let effective_exhaust_fan_power_w = self.exhaust_fan_power_w * schedule_frac;

        if bypass_active {
            // Supply fan sees reduced pressure drop when air bypasses the HX core.
            effective_supply_fan_power_w *= BYPASS_SUPPLY_FAN_POWER_FRACTION;
        }
        if defrost_fraction > 0.0 {
            // Known approximation: supply fan power is scaled by
            // `(1 - defrost_fraction)` as a proxy for reduced supply-side
            // operation duration, because HARES does not yet model per-fan
            // defrost mass flow fractions (time-fraction-based frost control
            // with supply/exhaust modulation). Until that lands, the continuous
            // defrost fraction is used as a conservative first-order proxy.
            effective_supply_fan_power_w *= 1.0 - defrost_fraction;
        }

        let effective_fan_power_w = effective_supply_fan_power_w + effective_exhaust_fan_power_w;

        // Store effective values so the dwelling orchestration can propagate them
        // to ThermalSolverConfig.ventilation before the thermal solver integrates.
        self.effective_sensible_effectiveness = eff_s;
        self.effective_latent_effectiveness = eff_l;

        // Supply air conditions after heat recovery
        let t_supply_c = t_outdoor_c + eff_s * (t_indoor_c - t_outdoor_c);
        let w_supply = w_outdoor + eff_l * (w_indoor - w_outdoor);

        // Mass flow rate [kg/s]. Density computed from outdoor T, P each timestep
        // so mass flow is altitude-aware. Falls back to sea-level pressure when
        // pressure data is not available (pressure_kpa <= 0).
        // ASHRAE HoF 2021 Ch.1 Eq.28: ρ = P / (R_da × T)
        let pressure_pa = if env.weather.pressure_kpa > 0.0 {
            env.weather.pressure_kpa * 1000.0
        } else {
            SEA_LEVEL_PRESSURE_PA
        };
        let rho_kg_m3 = dry_air_density_kg_m3(pressure_pa, env.weather.outdoor_temp_c);
        let m_dot_kg_s = effective_flow_rate_m3_s * rho_kg_m3;

        // Sensible ventilation load to zone [W]:
        // Positive = heating the zone (supply warmer than outdoor but still cooler than indoor).
        // Sensible/latent ventilation loads are computed for diagnostic telemetry
        // but NOT pushed to thermal ports -- the envelope solver handles ventilation
        // heat exchange via apply_infiltration_and_ventilation().
        let _q_sensible_w = m_dot_kg_s * CP_DRY_AIR_J_KG_K * (t_supply_c - t_indoor_c);
        let _q_latent_w = m_dot_kg_s * LATENT_HEAT_VAPORISATION_0C_J_KG * (w_supply - w_indoor);

        // Sensible recovery [W] -- how much the HRV/ERV saved vs raw ventilation
        let q_recovery_sensible_w =
            m_dot_kg_s * CP_DRY_AIR_J_KG_K * eff_s * (t_indoor_c - t_outdoor_c);
        let q_recovery_latent_w =
            m_dot_kg_s * LATENT_HEAT_VAPORISATION_0C_J_KG * eff_l * (w_indoor - w_outdoor);

        // Fan electrical power [kW]
        // The declared deep-sag response (docs/PHYSICS_DECISIONS.md, the
        // deep-sag entry): the fan motor's draw evaluates the unit row at
        // the ACTUAL bus voltage. The step-average airflow follows the same
        // energized fraction as the fan's electrical service.
        let bus_voltage_pu = env.grid.bus_voltage_pu(self.electrical_bus_id());
        let fan_w = effective_fan_power_w * self.zip.deep_sag_real_multiplier(bus_voltage_pu);
        let reactive_power_var =
            self.zip
                .reactive_var_cached(&self.zip_pf_cache, fan_w, bus_voltage_pu);
        // An immediate island transfer energizes the bus for only part of
        // the outage's first step: serve the energized fraction and book the
        // remainder as switchover energy.
        let switchover_unserved_w = availability.unserved(fan_w);
        let effective_supply_fan_power_w = availability.served(effective_supply_fan_power_w);
        let effective_exhaust_fan_power_w = availability.served(effective_exhaust_fan_power_w);
        let effective_fan_power_w = availability.served(effective_fan_power_w);
        let fan_w = availability.served(fan_w);
        let reactive_power_var = availability.served(reactive_power_var);

        // Write ports
        ports.accumulate(&PortContribution::Electrical {
            active_power_w: fan_w,
            reactive_power_var,
            bus_id: self.electrical_bus_id(),
            switchover_unserved_w,
        })?;

        // Ventilation thermal load is handled by the envelope solver's
        // apply_infiltration_and_ventilation() -- do NOT add it here to avoid
        // double-counting. Equipment reports fan power and telemetry only.

        // Telemetry
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.electric_kw,
            tk::ELECTRIC_KW,
            fan_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.reactive_power_kvar,
            tk::REACTIVE_POWER_KVAR,
            reactive_power_var,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.fan_power_w,
            tk::FAN_POWER_W,
            effective_fan_power_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.vent_supply_fan_power_w,
            tk::VENT_SUPPLY_FAN_POWER_W,
            effective_supply_fan_power_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.vent_exhaust_fan_power_w,
            tk::VENT_EXHAUST_FAN_POWER_W,
            effective_exhaust_fan_power_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.sensible_recovery_w,
            tk::SENSIBLE_RECOVERY_W,
            q_recovery_sensible_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.latent_recovery_w,
            tk::LATENT_RECOVERY_W,
            q_recovery_latent_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.supply_temp_c,
            tk::SUPPLY_TEMP_C,
            t_supply_c,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.bypass_active,
            tk::BYPASS_ACTIVE,
            if bypass_active { 1.0 } else { 0.0 },
        );

        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.vent_defrost_fraction,
            tk::VENT_DEFROST_FRACTION,
            defrost_fraction,
        );

        #[cfg(feature = "observe")]
        {
            tracing::debug!(
                mode = ?self.mode,
                dr_level = ?self.dr_level,
                t_outdoor_c,
                t_indoor_c,
                w_outdoor,
                w_indoor,
                defrost_fraction,
                eff_s,
                eff_l,
                bypass_active,
                bypass_configured = self.bypass.is_some(),
                "Ventilation running: effective effectiveness and mode"
            );
        }

        {
            if !(0.0..=1.0).contains(&defrost_fraction) {
                return Err(HaresError::InvariantViolation {
                    check_name: "ventilation_defrost_fraction_range".to_string(),
                    value: defrost_fraction,
                    tolerance: 1e-12,
                });
            }
            self.check_effective_effectiveness_range()?;
        }

        self.mode = self.mode.resolve_idle(true, None);
        self.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(fan_w.max(0.0))),
                reactive_power_var: Some(reactive_power_var),
                fuel_w: None,
                thermal_output_w: None,
                sensible_cooling_w: None,
                latent_cooling_w: None,
            },
            state: CoreState {
                operating_mode: Some(self.mode),
                soc: None,
                speed_index: None,
                setpoint_c: None,
            },
            performance: CorePerformance::default(),
        };

        Ok(())
    }

    fn telemetry(&self) -> &Telemetry {
        &self.telemetry
    }

    fn core_output(&self) -> &CoreOutput {
        &self.core_output
    }

    fn ventilation_roster_physics(&self) -> Option<VentilationRosterPhysics> {
        Some(self.roster_physics)
    }

    fn effective_ventilation_effectiveness(&self) -> Option<(f64, f64)> {
        Some((
            self.effective_sensible_effectiveness,
            self.effective_latent_effectiveness,
        ))
    }

    fn effective_ventilation_flow_m3_s(&self) -> Option<f64> {
        Some(self.effective_flow_rate_m3_s)
    }

    fn declared_ventilation_flow_m3_s(&self) -> Option<f64> {
        Some(self.flow_rate_m3_s)
    }

    fn preview_effective_ventilation_flow_m3_s(
        &self,
        env: &EnvironmentState,
    ) -> Option<crate::Result<f64>> {
        Some(self.flow_rate_for(env))
    }

    fn resolved_zip(&self) -> Option<ResolvedZip> {
        Some(self.zip)
    }

    fn save_state(&self) -> crate::Result<Vec<u8>> {
        try_save_versioned(
            &VentilationCheckpoint {
                mode: self.mode,
                dr_level: self.dr_level,
                dr_duration_remaining_s: self.dr_duration_remaining_s,
                schedule_source_state: capture_schedule_source_state(&self.schedule_source),
            },
            Self::checkpoint_version(),
            "Ventilation",
        )
    }

    fn save_rollback_state(&self) -> crate::Result<crate::EquipmentRollback> {
        Ok(crate::serial::save_core_rollback(
            self.save_state()?,
            &self.core_output,
            &self.telemetry,
            crate::serial::RollbackExtra::OperatingMode(self.mode),
        ))
    }

    fn rollback_state(&mut self, state: &crate::EquipmentRollback) -> crate::ComponentRollback {
        crate::serial::rollback_core_snapshot(state, "Ventilation", self.descriptor().id, |snap| {
            let mode = snap.extra_mode("Ventilation", self.descriptor().id)?;
            self.load_state(&snap.checkpoint)?;
            self.mode = mode;
            self.telemetry.clone_from(&snap.telemetry);
            self.core_output.clone_from(&snap.core_output);
            Ok(())
        })
    }

    fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
        let cp: VentilationCheckpoint = load_versioned(
            state,
            Self::checkpoint_version(),
            "Ventilation",
            self.descriptor().id,
        )?;
        self.mode = cp.mode;
        self.dr_level = cp.dr_level;
        self.dr_duration_remaining_s = cp.dr_duration_remaining_s;
        restore_schedule_source_state(&mut self.schedule_source, &cp.schedule_source_state)?;
        // Reconstruct core_output structure: the per-step fan power depends
        // conditions (outdoor/indoor temp, humidity, schedule fraction) not
        // stored in the checkpoint, so electric_w is
        // set to Consumption(0.0) — the next step() recalculates the correct
        // value. The mode must be consistent with those zero flows: an `On`
        // checkpoint (running fan, nonzero flow at save) restored verbatim
        // would pair an active mode with zero flows — a Rule 1 violation.
        // The step's own not-running branch applies
        // `self.mode = self.mode.resolve_idle(false, None)` (active →
        // `Standby`, which the guard does not count as active) — the
        // restore applies the same mapping, so `update_control` (which
        // reports `self.mode`) and the published output agree on the
        // restore-instant state, and the next step re-derives from
        // ambient (`Standby` is a non-Off mode, so the unit still runs).
        self.mode = self.mode.resolve_idle(false, None);
        self.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(0.0)),
                reactive_power_var: Some(0.0),
                fuel_w: None,
                thermal_output_w: None,
                sensible_cooling_w: None,
                latent_cooling_w: None,
            },
            state: CoreState {
                operating_mode: Some(self.mode),
                soc: None,
                speed_index: None,
                setpoint_c: None,
            },
            performance: CorePerformance::default(),
        };
        Ok(())
    }

    fn apply_signal(&mut self, signal: &ControlSignal) -> crate::Result<()> {
        match signal {
            ControlSignal::ModeOverride { mode } => {
                self.mode = *mode;
            }
            ControlSignal::ModeOverrideRelease => {
                // The unit's own control is its schedule-driven state: the
                // mode init establishes when no external command holds it.
                self.mode = OperatingMode::Standby;
            }
            ControlSignal::DemandResponse { level, duration_s } => {
                let (level, duration_s) = demand_response_command(*level, *duration_s);
                self.dr_level = level;
                self.dr_duration_remaining_s = duration_s;
            }
            ControlSignal::LoadFraction { fraction } => {
                if *fraction <= 0.0 {
                    self.mode = OperatingMode::Off;
                } else {
                    self.mode = OperatingMode::On;
                }
            }
            _ => {
                return Err(HaresError::Control(format!(
                    "Ventilation does not handle control signal: {signal:?}"
                )));
            }
        }
        Ok(())
    }
}

pub fn register_with_registry(registry: &mut EquipmentRegistry) {
    registry.register(
        "Ventilation Fan",
        Box::new(|config| Box::new(Ventilation::new(config))),
    );
    registry.register("HRV", Box::new(|config| Box::new(Ventilation::new(config))));
    registry.register("ERV", Box::new(|config| Box::new(Ventilation::new(config))));
}

fn default_telemetry() -> Telemetry {
    let mut t = Telemetry::with_capacity(10);
    t.insert(tk::ELECTRIC_KW, 0.0);
    t.insert(tk::REACTIVE_POWER_KVAR, 0.0);
    t.insert(tk::FAN_POWER_W, 0.0);
    t.insert(tk::VENT_SUPPLY_FAN_POWER_W, 0.0);
    t.insert(tk::VENT_EXHAUST_FAN_POWER_W, 0.0);
    t.insert(tk::SENSIBLE_RECOVERY_W, 0.0);
    t.insert(tk::LATENT_RECOVERY_W, 0.0);
    t.insert(tk::SUPPLY_TEMP_C, 20.0);
    t.insert(tk::BYPASS_ACTIVE, 0.0);
    t.insert(tk::VENT_DEFROST_FRACTION, 0.0);
    t
}

fn telemetry_fields() -> Vec<TelemetryField> {
    vec![
        TelemetryField::power_kw(tk::ELECTRIC_KW, "Total electrical power draw"),
        TelemetryField::power_kvar(
            tk::REACTIVE_POWER_KVAR,
            "Reactive power (positive = inductive/lagging)",
        ),
        TelemetryField::power_w(tk::FAN_POWER_W, "Total fan electrical power consumption"),
        TelemetryField::power_w(
            tk::VENT_SUPPLY_FAN_POWER_W,
            "Supply-side fan electrical power",
        ),
        TelemetryField::power_w(
            tk::VENT_EXHAUST_FAN_POWER_W,
            "Exhaust-side fan electrical power",
        ),
        TelemetryField::power_w(
            tk::SENSIBLE_RECOVERY_W,
            "Sensible heat recovered by HRV/ERV",
        ),
        TelemetryField::power_w(tk::LATENT_RECOVERY_W, "Latent heat recovered by ERV"),
        TelemetryField::temp_c(tk::SUPPLY_TEMP_C, "Supply air temperature after recovery"),
        TelemetryField::state_flag(
            tk::BYPASS_ACTIVE,
            "Bypass mode active (1 = bypassing recovery)",
        ),
        TelemetryField::ratio(
            tk::VENT_DEFROST_FRACTION,
            "Continuous defrost fraction for HRV/ERV recovery derating",
        ),
    ]
}

/// The the ventilation unit's config's fields as the input schema publishes them.
impl hares_types::DescribeFields for VentilationConfig {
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
                "flow_rate_m3_s",
                hares_types::FieldMeta {
                    description: Some("the ventilation's flow rate, m3/s"),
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
                "supply_fan_power_w",
                hares_types::FieldMeta {
                    description: Some("the supply fan's power, watts"),
                    ..Default::default()
                },
            ),
            (
                "exhaust_fan_power_w",
                hares_types::FieldMeta {
                    description: Some("the exhaust fan's power, watts"),
                    ..Default::default()
                },
            ),
            (
                "sensible_effectiveness",
                hares_types::FieldMeta {
                    description: Some("the heat exchanger's sensible effectiveness"),
                    ..Default::default()
                },
            ),
            (
                "latent_effectiveness",
                hares_types::FieldMeta {
                    description: Some("the heat exchanger's latent effectiveness"),
                    ..Default::default()
                },
            ),
            (
                "bypass_temp_min_c",
                hares_types::FieldMeta {
                    description: Some(
                        "the opt-in economizer bypass's minimum outdoor temperature, Celsius; \
                         requires bypass_temp_max_c and bypass_indoor_min_temp_c too",
                    ),
                    ..Default::default()
                },
            ),
            (
                "bypass_temp_max_c",
                hares_types::FieldMeta {
                    description: Some(
                        "the opt-in economizer bypass's maximum outdoor temperature, Celsius; \
                         requires bypass_temp_min_c and bypass_indoor_min_temp_c too",
                    ),
                    ..Default::default()
                },
            ),
            (
                "bypass_indoor_min_temp_c",
                hares_types::FieldMeta {
                    description: Some(
                        "the opt-in economizer bypass's minimum indoor temperature, Celsius; \
                         requires bypass_temp_min_c and bypass_temp_max_c too",
                    ),
                    ..Default::default()
                },
            ),
            (
                "defrost_temp_c",
                hares_types::FieldMeta {
                    description: Some("the defrost's outdoor threshold, Celsius"),
                    ..Default::default()
                },
            ),
            (
                "defrost_initial_time_fraction",
                hares_types::FieldMeta {
                    description: Some("the defrost's initial time fraction"),
                    ..Default::default()
                },
            ),
            (
                "defrost_time_increase_rate_per_k",
                hares_types::FieldMeta {
                    description: Some("the defrost time's increase per kelvin below the threshold"),
                    ..Default::default()
                },
            ),
            (
                "ventilation_type",
                hares_types::FieldMeta {
                    description: Some("the ventilation's type"),
                    ..Default::default()
                },
            ),
            (
                "balanced",
                hares_types::FieldMeta {
                    description: Some("whether the unit is balanced"),
                    ..Default::default()
                },
            ),
            (
                "hours_in_operation",
                hares_types::FieldMeta {
                    description: Some("the operating hours per day"),
                    ..Default::default()
                },
            ),
        ])
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigPayload;
    use chrono::{FixedOffset, TimeZone};
    use hares_physics::psychrometrics::humidity_ratio_from_enthalpy;
    use hares_types::{
        GridState, PortSlots, ThermalAccumulator, WeatherState, ZoneId, ZoneMap, ZoneState,
    };

    fn env(outdoor_c: f64, indoor_c: f64) -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: indoor_c,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: outdoor_c,
                outdoor_humidity_ratio: 0.003,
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
                .expect("UTC")
                .with_ymd_and_hms(2026, 1, 15, 12, 0, 0)
                .single()
                .expect("valid time"),
            time_res: chrono::TimeDelta::minutes(5),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    fn hrv_config() -> EquipmentConfig {
        EquipmentConfig::from_typed(
            "HRV".to_string(),
            "HRV".to_string(),
            VentilationConfig {
                equipment_id: None,
                zone_id: Some(1),
                flow_rate_m3_s: 0.035,
                fan_power_w: Some(50.0),
                supply_fan_power_w: None,
                exhaust_fan_power_w: None,
                sensible_effectiveness: Some(0.70),
                latent_effectiveness: Some(0.0),
                bypass_temp_min_c: None,
                bypass_temp_max_c: None,
                bypass_indoor_min_temp_c: None,
                defrost_temp_c: None,
                defrost_initial_time_fraction: None,
                defrost_time_increase_rate_per_k: None,
                ventilation_type: Some("hrv".to_string()),
                balanced: None,
                hours_in_operation: None,
            },
        )
        .unwrap()
    }

    fn erv_config() -> EquipmentConfig {
        EquipmentConfig::from_typed(
            "ERV".to_string(),
            "ERV".to_string(),
            VentilationConfig {
                equipment_id: None,
                zone_id: Some(1),
                flow_rate_m3_s: 0.035,
                fan_power_w: Some(60.0),
                supply_fan_power_w: None,
                exhaust_fan_power_w: None,
                sensible_effectiveness: Some(0.70),
                latent_effectiveness: Some(0.50),
                bypass_temp_min_c: None,
                bypass_temp_max_c: None,
                bypass_indoor_min_temp_c: None,
                defrost_temp_c: None,
                defrost_initial_time_fraction: None,
                defrost_time_increase_rate_per_k: None,
                ventilation_type: Some("erv".to_string()),
                balanced: None,
                hours_in_operation: None,
            },
        )
        .unwrap()
    }

    /// The HRV config with the opt-in bypass triple set, so tests exercise
    /// the configured branch without repeating the literal.
    fn hrv_config_with_bypass(
        min_outdoor_c: f64,
        max_outdoor_c: f64,
        min_indoor_c: f64,
    ) -> EquipmentConfig {
        let mut cfg: VentilationConfig = hrv_config().typed().expect("typed HRV config");
        cfg.bypass_temp_min_c = Some(min_outdoor_c);
        cfg.bypass_temp_max_c = Some(max_outdoor_c);
        cfg.bypass_indoor_min_temp_c = Some(min_indoor_c);
        EquipmentConfig::from_typed("HRV".to_string(), "HRV".to_string(), cfg).expect("HRV config")
    }

    /// The HRV config at the named rated sensible effectiveness, bypass
    /// disabled: the default-disabled reproducer's near- and full-recovery
    /// pair.
    fn hrv_config_with_sensible_effectiveness(sensible_effectiveness: f64) -> EquipmentConfig {
        let mut cfg: VentilationConfig = hrv_config().typed().expect("typed HRV config");
        cfg.sensible_effectiveness = Some(sensible_effectiveness);
        EquipmentConfig::from_typed("HRV".to_string(), "HRV".to_string(), cfg).expect("HRV config")
    }

    /// The ERV config with the opt-in bypass triple set.
    fn erv_config_with_bypass(
        min_outdoor_c: f64,
        max_outdoor_c: f64,
        min_indoor_c: f64,
    ) -> EquipmentConfig {
        let mut cfg: VentilationConfig = erv_config().typed().expect("typed ERV config");
        cfg.bypass_temp_min_c = Some(min_outdoor_c);
        cfg.bypass_temp_max_c = Some(max_outdoor_c);
        cfg.bypass_indoor_min_temp_c = Some(min_indoor_c);
        EquipmentConfig::from_typed("ERV".to_string(), "ERV".to_string(), cfg).expect("ERV config")
    }

    /// `env` with the outdoor and indoor humidity ratios set explicitly, for
    /// the ERV moist-air enthalpy gate.
    fn env_with_humidity(
        t_outdoor_c: f64,
        w_outdoor: f64,
        t_indoor_c: f64,
        w_indoor: f64,
    ) -> EnvironmentState {
        let mut e = env(t_outdoor_c, t_indoor_c);
        e.weather.outdoor_humidity_ratio = w_outdoor;
        e.zones[0].humidity_ratio = w_indoor;
        e
    }

    /// One 300 s step of `unit`, returning the effective sensible and latent
    /// effectiveness, the bypass telemetry, the supply temperature and the
    /// supply-fan power the step published.
    fn step_and_read(unit: &mut Ventilation, e: &EnvironmentState) -> (f64, f64, f64, f64, f64) {
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        unit.step(e, Duration::from_secs(300), &mut ports)
            .expect("step");
        let (eff_s, eff_l) = unit
            .effective_ventilation_effectiveness()
            .expect("ventilation provides effectiveness");
        let channel = |key: &str| unit.telemetry().get(key).expect("telemetry channel");
        (
            eff_s,
            eff_l,
            channel(tk::BYPASS_ACTIVE),
            channel(tk::SUPPLY_TEMP_C),
            channel(tk::VENT_SUPPLY_FAN_POWER_W),
        )
    }

    fn balanced_config() -> EquipmentConfig {
        EquipmentConfig::from_typed(
            "Balanced".to_string(),
            "Ventilation Fan".to_string(),
            VentilationConfig {
                fan_power_w: Some(60.0),
                ventilation_type: Some("balanced".to_string()),
                ..minimal_ventilation_config()
            },
        )
        .unwrap()
    }

    fn balanced_config_with_recovery(
        sensible_effectiveness: Option<f64>,
        latent_effectiveness: Option<f64>,
    ) -> EquipmentConfig {
        EquipmentConfig::from_typed(
            "Balanced".to_string(),
            "Ventilation Fan".to_string(),
            VentilationConfig {
                ventilation_type: Some("balanced".to_string()),
                sensible_effectiveness,
                latent_effectiveness,
                ..minimal_ventilation_config()
            },
        )
        .unwrap()
    }

    #[test]
    fn parse_ventilation_type_rejects_unrecognised_text_value() {
        let err = parse_ventilation_type(Some("hrv_plus")).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("hrv_plus"),
            "error must name the unrecognised value, got: {msg}"
        );
        assert!(
            msg.contains("unrecognised"),
            "error must indicate the value was unrecognised, got: {msg}"
        );
        assert!(
            msg.contains("balanced"),
            "the accepted-type list must name balanced, got: {msg}"
        );
    }

    #[test]
    fn parse_ventilation_type_accepts_known_string_aliases() {
        for text in [
            "exhaust_fan",
            "exhaust fan",
            "exhaust only",
            "whole house fan",
        ] {
            assert_eq!(
                parse_ventilation_type(Some(text)).unwrap(),
                VentilationType::ExhaustFan,
                "text '{text}' must map to ExhaustFan"
            );
        }
        for text in ["supply only", "supply_fan", "supply fan"] {
            assert_eq!(
                parse_ventilation_type(Some(text)).unwrap(),
                VentilationType::SupplyFan,
                "text '{text}' must map to SupplyFan"
            );
        }
        for text in ["hrv", "heat recovery ventilator"] {
            assert_eq!(
                parse_ventilation_type(Some(text)).unwrap(),
                VentilationType::Hrv,
                "text '{text}' must map to Hrv"
            );
        }
        for text in ["erv", "energy recovery ventilator"] {
            assert_eq!(
                parse_ventilation_type(Some(text)).unwrap(),
                VentilationType::Erv,
                "text '{text}' must map to Erv"
            );
        }
        for text in ["balanced", " Balanced ", "BALANCED"] {
            assert_eq!(
                parse_ventilation_type(Some(text)).unwrap(),
                VentilationType::Balanced,
                "text '{text}' must map to Balanced"
            );
        }
    }

    #[test]
    fn parse_ventilation_type_none_defaults_to_hrv() {
        assert_eq!(
            parse_ventilation_type(None).unwrap(),
            VentilationType::Hrv,
            "absent ventilation_type must default to Hrv"
        );
    }

    /// Out-of-domain LoadFraction must be rejected, not silently turned
    /// into fan-on, on the unchecked path.
    #[test]
    fn load_fraction_rejects_non_finite_on_unchecked_path() {
        // The arm treats LoadFraction as a bare on/off gate (`<= 0.0` →
        // Off, else On); a NaN fraction compares false against `<= 0.0`, so
        // the fan silently turns On. The central validator rejects NaN on
        // the checked path — the arm must not be the surface where garbage
        // becomes full ventilation.
        let cfg = hrv_config();
        let mut hrv = Ventilation::new(cfg.clone());
        hrv.init(&cfg, &env(0.0, 20.0)).unwrap();

        for bad in [f64::NAN, 5.0, -0.5] {
            let err = hrv
                .apply_control_unchecked(&ControlSignal::LoadFraction { fraction: bad })
                .expect_err("out-of-domain LoadFraction must be rejected");
            assert!(
                format!("{err:?}").to_lowercase().contains("fraction"),
                "error must name the signal for {bad}, got {err:?}"
            );
        }
    }

    #[test]
    fn hrv_supply_temp_with_70pct_effectiveness_no_defrost() {
        // Use 0°C outdoor (above defrost threshold of -5°C) so full 70% effectiveness applies.
        let cfg = hrv_config();
        let mut hrv = Ventilation::new(cfg.clone());
        let e = env(0.0, 20.0);
        hrv.init(&cfg, &e).expect("init");

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        hrv.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step");

        // T_supply = 0 + 0.70 * (20 - 0) = 14°C
        let t_supply = hrv
            .telemetry()
            .get(tk::SUPPLY_TEMP_C)
            .expect("supply_temp_c");
        assert!(
            (t_supply - 14.0).abs() < 0.5,
            "HRV supply at 0°C outdoor / 20°C indoor / 70% eff should be ~14°C, got {t_supply}"
        );
    }

    /// F2's second witness: the ventilation fan's draw evaluates its unit
    /// row (the OCHRE fans row) at the ACTUAL bus voltage. At the parent
    /// the fan drew 19.950000 W, bitwise, at both 1.0 and 0.5 pu, against
    /// a row predicting 0.355 at 0.5 pu (7.08 W on this fan).
    #[test]
    fn ventilation_fan_draw_follows_its_row_at_deep_sag() {
        let cfg = hrv_config();
        let e = env(0.0, 20.0);

        let step_once = |voltage_pu: f64| -> f64 {
            let mut hrv = Ventilation::new(cfg.clone());
            hrv.init(&cfg, &e).expect("init");
            let mut env_run = env(0.0, 20.0);
            env_run.grid.voltage_pu = voltage_pu;
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            hrv.step(&env_run, Duration::from_secs(300), &mut ports)
                .expect("step");
            ports.electrical.load_power_w
        };

        let p_nominal = step_once(1.0);
        let p_half = step_once(0.5);
        assert!(p_nominal > 0.0, "fixture: the fan must draw power");
        let row = hares_physics::zip::zip_defaults_for_class("Ventilation Fan").expect("class row");
        let raw_multiplier = row.zp * 0.5 * 0.5 + row.ip * 0.5 + row.pp;
        let expected = p_nominal * raw_multiplier;
        assert_eq!(
            p_half.to_bits(),
            expected.to_bits(),
            "the fan at 0.5 pu must draw the row's evaluated response \
             ({expected} W), got {p_half} W (the pinned constant-power draw)"
        );
    }

    #[test]
    fn partial_bus_availability_scales_flow_and_recovery_with_fan_power() {
        let cfg = erv_config();
        let run = |state: &EnvironmentState| {
            let mut unit = Ventilation::new(cfg.clone());
            unit.init(&cfg, state).expect("init");
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            unit.step(state, Duration::from_secs(300), &mut ports)
                .expect("step");
            (unit, ports)
        };

        let full = run(&env(0.0, 20.0));
        let mut transfer_env = env(0.0, 20.0);
        transfer_env.grid.voltage_pu = 0.0;
        transfer_env.grid.island_bus_voltage_pu = Some(1.0);
        transfer_env.grid.main_energized_fraction = 0.5;
        let partial = run(&transfer_env);

        let full_flow = full.0.effective_ventilation_flow_m3_s().unwrap();
        let partial_flow = partial.0.effective_ventilation_flow_m3_s().unwrap();
        assert!(full_flow > 0.0);
        assert!((partial_flow - full_flow * 0.5).abs() < 1e-12);
        for key in [
            tk::FAN_POWER_W,
            tk::VENT_SUPPLY_FAN_POWER_W,
            tk::VENT_EXHAUST_FAN_POWER_W,
            tk::SENSIBLE_RECOVERY_W,
            tk::LATENT_RECOVERY_W,
        ] {
            let full_value = full.0.telemetry().get(key).unwrap();
            let partial_value = partial.0.telemetry().get(key).unwrap();
            assert!(full_value > 0.0, "fixture: {key} must be active");
            assert!(
                (partial_value - full_value * 0.5).abs() < 1e-9 * full_value,
                "{key} must follow the energized fraction: full {full_value}, partial {partial_value}"
            );
        }
        assert!(
            (partial.1.electrical.switchover_unserved_w
                - (full.1.electrical.load_power_w - partial.1.electrical.load_power_w))
                .abs()
                < 1e-9
        );
    }

    /// Grid outage (de-energized bus): the fans have no supply — no airflow,
    /// no recovery, no draw. Islanded homes keep ventilating; operation
    /// resumes on restoration.
    #[test]
    fn grid_outage_stops_ventilation_and_islanded_home_keeps_running() {
        let cfg = hrv_config();
        let mut hrv = Ventilation::new(cfg.clone());
        let e = env(0.0, 20.0);
        hrv.init(&cfg, &e).expect("init");

        // Baseline: fan draws power.
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        hrv.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step");
        assert!(ports.electrical.load_power_w > 0.0);

        // Utility outage: zero draw, zero recovery.
        let mut e_outage = env(0.0, 20.0);
        e_outage.grid.voltage_pu = 0.0;
        ports.zero();
        hrv.step(&e_outage, Duration::from_secs(300), &mut ports)
            .expect("step");
        assert_eq!(ports.electrical.load_power_w, 0.0);
        assert_eq!(hrv.telemetry().get(tk::FAN_POWER_W), Some(0.0));
        assert_eq!(hrv.telemetry().get(tk::SENSIBLE_RECOVERY_W), Some(0.0));

        // Islanded: bus energized by a backup source → fans run.
        let mut e_islanded = env(0.0, 20.0);
        e_islanded.grid.voltage_pu = 0.0;
        e_islanded.grid.island_bus_voltage_pu = Some(1.0);
        ports.zero();
        hrv.step(&e_islanded, Duration::from_secs(300), &mut ports)
            .expect("step");
        assert!(ports.electrical.load_power_w > 0.0);

        // Restoration: operation resumes.
        ports.zero();
        hrv.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step");
        assert!(ports.electrical.load_power_w > 0.0);
    }

    #[test]
    fn hrv_supply_temp_at_minus_20c_with_defrost_derating() {
        // At -25°C (20 K below threshold), defrost_fraction = 0.0 + 0.05 × 20 = 1.0.
        // Effectiveness = 0.70 × (1 − 1.0) = 0.0 → no recovery, T_supply = T_outdoor.
        let cfg = hrv_config();
        let mut hrv = Ventilation::new(cfg.clone());
        let e = env(-25.0, 20.0);
        hrv.init(&cfg, &e).expect("init");

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        hrv.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step");

        let t_supply = hrv
            .telemetry()
            .get(tk::SUPPLY_TEMP_C)
            .expect("supply_temp_c");
        assert!(
            (t_supply - (-25.0)).abs() < 0.5,
            "at -25°C with full defrost, T_supply should be ~-25°C (no recovery), got {t_supply}"
        );
        assert!(
            (hrv.telemetry()
                .get(tk::VENT_DEFROST_FRACTION)
                .unwrap_or(0.0)
                - 1.0)
                .abs()
                < 0.01,
            "defrost fraction should be 1.0 at 20 K below threshold"
        );
    }

    #[test]
    fn hrv_reduces_ventilation_heating_load() {
        // Use 0°C outdoor (above defrost threshold) so full 70% effectiveness.
        let cfg = hrv_config();
        let mut hrv = Ventilation::new(cfg.clone());
        let e = env(0.0, 20.0);
        hrv.init(&cfg, &e).expect("init");

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        hrv.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step");

        // Thermal port is no longer written by ventilation equipment;
        // the envelope solver handles ventilation heat exchange. Verify via telemetry instead.
        let supply_temp = hrv
            .telemetry()
            .get(tk::SUPPLY_TEMP_C)
            .expect("supply_temp_c");
        assert!(
            supply_temp < 20.0,
            "supply air should be cooler than indoor (outdoor is 0°C), got {supply_temp}"
        );

        let recovery = hrv
            .telemetry()
            .get(tk::SENSIBLE_RECOVERY_W)
            .expect("recovery");
        assert!(recovery > 0.0, "HRV should recover positive sensible heat");

        // Density computed at default pressure (101.325 kPa = SEA_LEVEL_PRESSURE_PA)
        // and 0 °C outdoor, consistent with the env() used in step().
        let rho = dry_air_density_kg_m3(SEA_LEVEL_PRESSURE_PA, 0.0);
        let m_dot = 0.035 * rho;
        let raw_load = m_dot * CP_DRY_AIR_J_KG_K * 20.0;
        let reduction = recovery / raw_load;
        assert!(
            reduction > 0.6 && reduction < 0.8,
            "HRV should reduce heating load by 60-80%, got {:.0}%",
            reduction * 100.0
        );
    }

    #[test]
    fn erv_also_reduces_latent_load() {
        let cfg = erv_config();
        let mut erv = Ventilation::new(cfg.clone());
        let e = env(0.0, 20.0); // above defrost threshold
        erv.init(&cfg, &e).expect("init");

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        erv.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step");

        let latent_recovery = erv.telemetry().get(tk::LATENT_RECOVERY_W).expect("latent");
        assert!(
            latent_recovery > 0.0,
            "ERV should recover positive latent heat, got {latent_recovery}"
        );
    }

    #[test]
    fn fan_power_appears_in_electrical_port() {
        let cfg = hrv_config();
        let mut hrv = Ventilation::new(cfg.clone());
        let e = env(5.0, 20.0);
        hrv.init(&cfg, &e).expect("init");

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        hrv.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step");

        let electric_w = ports.electrical.net_active_w();
        assert!(
            (electric_w - 50.0).abs() < 1.0,
            "fan power should be 50 W, got {electric_w}"
        );
    }

    #[test]
    fn bypass_activates_in_comfort_range() {
        let cfg = hrv_config_with_bypass(18.0, 24.0, 18.0);
        let mut hrv = Ventilation::new(cfg.clone());
        let e = env(21.0, 22.0); // outdoor within [18, 24] comfort range
        hrv.init(&cfg, &e).expect("init");

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        hrv.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step");

        let bypass = hrv.telemetry().get(tk::BYPASS_ACTIVE).expect("bypass");
        assert!(
            (bypass - 1.0).abs() < 0.01,
            "bypass should be active when outdoor is in comfort range"
        );
        let recovery = hrv
            .telemetry()
            .get(tk::SENSIBLE_RECOVERY_W)
            .expect("recovery");
        assert!(
            recovery.abs() < 0.1,
            "no recovery expected during bypass, got {recovery}"
        );
    }

    /// The default-disabled reproducer: with no bypass configured (the default
    /// for every HPXML HRV/ERV), a warm outdoor temperature the old 18..24 °C
    /// default would have bypassed leaves the rated recovery in circuit. The
    /// supply temperature is the recovery's own, the fan runs at full power,
    /// and `bypass_active` stays zero.
    #[test]
    fn default_configuration_keeps_bypass_disabled_and_recovery_intact() {
        for (rated_sensible, cases) in [
            (0.76, [(23.5, 21.60), (24.5, 21.84)]),
            (0.01, [(23.5, 23.475), (24.5, 24.465)]),
        ] {
            let cfg = hrv_config_with_sensible_effectiveness(rated_sensible);
            for (t_outdoor, expected_supply_c) in cases {
                let e = env(t_outdoor, 21.0);
                let mut hrv = Ventilation::new(cfg.clone());
                hrv.init(&cfg, &e).expect("init");
                let (eff_s, _eff_l, bypass, supply_temp_c, supply_fan_w) =
                    step_and_read(&mut hrv, &e);
                assert_eq!(
                    bypass, 0.0,
                    "T_out {t_outdoor} C: an unconfigured bypass must stay off"
                );
                assert!(
                    (eff_s - rated_sensible).abs() < 1e-12,
                    "T_out {t_outdoor} C: rated sensible effectiveness {rated_sensible} \
                     must survive, got {eff_s}"
                );
                assert!(
                    (supply_temp_c - expected_supply_c).abs() < 1e-9,
                    "T_out {t_outdoor} C: supply must follow the rated recovery, \
                     got {supply_temp_c} C"
                );
                assert!(
                    (supply_fan_w - 25.0).abs() < 1e-9,
                    "T_out {t_outdoor} C: the supply fan must run at full power, \
                     got {supply_fan_w} W"
                );
            }
        }
    }

    /// An explicit complete triple is the only way to opt in: favorable
    /// conditions then zero both effectiveness channels, supply raw outdoor
    /// air, and scale the supply fan to 60 % of rated.
    #[test]
    fn explicit_bypass_activates_and_zeroes_recovery_and_scales_supply_fan() {
        let cfg = hrv_config_with_bypass(18.0, 24.0, 18.0);
        let mut hrv = Ventilation::new(cfg.clone());
        let e = env(21.0, 22.0);
        hrv.init(&cfg, &e).expect("init");
        let (eff_s, eff_l, bypass, supply_temp_c, supply_fan_w) = step_and_read(&mut hrv, &e);
        assert_eq!(bypass, 1.0, "favorable conditions must actuate the bypass");
        assert_eq!(eff_s, 0.0, "bypass must zero sensible recovery");
        assert_eq!(eff_l, 0.0, "bypass must zero latent recovery");
        assert!(
            (supply_temp_c - 21.0).abs() < 1e-9,
            "bypass supplies raw outdoor air, got {supply_temp_c} C"
        );
        assert!(
            (supply_fan_w - 25.0 * BYPASS_SUPPLY_FAN_POWER_FRACTION).abs() < 1e-9,
            "the supply fan must scale to 60 % of rated, got {supply_fan_w} W"
        );
    }

    /// The outdoor band is inclusive at both edges and exclusive just
    /// outside it.
    #[test]
    fn bypass_respects_inclusive_outdoor_bounds() {
        let cfg = hrv_config_with_bypass(18.0, 24.0, 18.0);
        for (t_outdoor, expected_bypass) in [(18.0, 1.0), (24.0, 1.0), (17.999, 0.0), (24.001, 0.0)]
        {
            let e = env(t_outdoor, 26.0);
            let mut hrv = Ventilation::new(cfg.clone());
            hrv.init(&cfg, &e).expect("init");
            let (_, _, bypass, _, _) = step_and_read(&mut hrv, &e);
            assert_eq!(
                bypass, expected_bypass,
                "T_out {t_outdoor} C must give bypass {expected_bypass}"
            );
        }
    }

    /// The direction guard is strict: outdoor air must be strictly cooler
    /// than the zone, so equal or warmer outdoor air never actuates the
    /// damper (a warmer outdoor stream would add load, not free cooling).
    #[test]
    fn bypass_requires_outdoor_cooler_than_indoor() {
        let cfg = hrv_config_with_bypass(18.0, 24.0, 18.0);
        for (t_outdoor, t_indoor, expected_bypass) in
            [(21.0, 21.0, 0.0), (21.5, 21.0, 0.0), (21.0, 22.0, 1.0)]
        {
            let e = env(t_outdoor, t_indoor);
            let mut hrv = Ventilation::new(cfg.clone());
            hrv.init(&cfg, &e).expect("init");
            let (eff_s, _, bypass, _, supply_fan_w) = step_and_read(&mut hrv, &e);
            assert_eq!(
                bypass, expected_bypass,
                "T_out {t_outdoor} C / T_in {t_indoor} C must give bypass {expected_bypass}"
            );
            let active = expected_bypass == 1.0;
            assert_eq!(eff_s, if active { 0.0 } else { 0.70 });
            assert_eq!(
                supply_fan_w,
                25.0 * if active {
                    BYPASS_SUPPLY_FAN_POWER_FRACTION
                } else {
                    1.0
                },
                "recovery and fan power must follow the same direction decision"
            );
        }
    }

    /// The indoor comfort floor is strict: the zone must be strictly above
    /// it, so a zone at or below the floor keeps its recovery (protecting a
    /// heating call and the furnace deadband).
    #[test]
    fn bypass_requires_indoor_above_the_comfort_floor() {
        let cfg = hrv_config_with_bypass(18.0, 24.0, 22.5);
        for (t_indoor, expected_bypass) in [(22.4, 0.0), (22.5, 0.0), (22.6, 1.0)] {
            let e = env(21.0, t_indoor);
            let mut hrv = Ventilation::new(cfg.clone());
            hrv.init(&cfg, &e).expect("init");
            let (eff_s, _, bypass, _, supply_fan_w) = step_and_read(&mut hrv, &e);
            assert_eq!(
                bypass, expected_bypass,
                "T_in {t_indoor} C against floor 22.5 C must give bypass {expected_bypass}"
            );
            let active = expected_bypass == 1.0;
            assert_eq!(eff_s, if active { 0.0 } else { 0.70 });
            assert_eq!(
                supply_fan_w,
                25.0 * if active {
                    BYPASS_SUPPLY_FAN_POWER_FRACTION
                } else {
                    1.0
                },
                "recovery and fan power must follow the same comfort-floor decision"
            );
        }
    }

    /// An ERV with latent recovery additionally requires outdoor moist-air
    /// enthalpy strictly below the zone's: cool but humid outdoor air keeps
    /// the core in circuit, and equal enthalpies never actuate the bypass.
    #[test]
    fn erv_bypass_requires_outdoor_enthalpy_below_indoor() {
        let cfg = erv_config_with_bypass(18.0, 26.0, 18.0);

        // Favorable: outdoor air cooler and drier than the zone.
        let favorable = env_with_humidity(22.0, 0.008, 24.0, 0.009);
        let mut erv = Ventilation::new(cfg.clone());
        erv.init(&cfg, &favorable).expect("init");
        let (eff_s, eff_l, bypass, supply_temp_c, _) = step_and_read(&mut erv, &favorable);
        assert_eq!(bypass, 1.0, "cooler, drier outdoor air must bypass");
        assert_eq!(eff_s, 0.0, "bypass zeroes sensible recovery");
        assert_eq!(eff_l, 0.0, "bypass zeroes latent recovery");
        assert!((supply_temp_c - 22.0).abs() < 1e-9);

        // Humid lockout: outdoor air cooler but wet enough to raise enthalpy.
        let humid = env_with_humidity(22.0, 0.016, 24.0, 0.009);
        let mut erv = Ventilation::new(cfg.clone());
        erv.init(&cfg, &humid).expect("init");
        let (eff_s, eff_l, bypass, _, supply_fan_w) = step_and_read(&mut erv, &humid);
        assert_eq!(
            bypass, 0.0,
            "humid outdoor air must keep the ERV recovery in circuit"
        );
        assert_eq!(eff_s, 0.70, "sensible recovery must survive the lockout");
        assert_eq!(eff_l, 0.50, "latent recovery must survive the lockout");
        assert_eq!(supply_fan_w, 30.0, "the lockout must not cut fan power");

        // Exactly equal enthalpy: the strict guard must not actuate.
        let w_indoor = 0.009;
        let h_indoor = moist_air_enthalpy(24.0, w_indoor);
        let w_outdoor = humidity_ratio_from_enthalpy(22.0, h_indoor);
        assert_eq!(
            moist_air_enthalpy(22.0, w_outdoor),
            h_indoor,
            "fixture: the chosen humidity ratio makes the enthalpies exactly equal"
        );
        let equal = env_with_humidity(22.0, w_outdoor, 24.0, w_indoor);
        let mut erv = Ventilation::new(cfg.clone());
        erv.init(&cfg, &equal).expect("init");
        let (eff_s, eff_l, bypass, _, supply_fan_w) = step_and_read(&mut erv, &equal);
        assert_eq!(bypass, 0.0, "equal enthalpies must not actuate the bypass");
        assert_eq!((eff_s, eff_l, supply_fan_w), (0.70, 0.50, 30.0));
    }

    /// An ERV configured without latent recovery has no enthalpy gate: cool
    /// outdoor air can bypass its sensible core even when its moisture would
    /// make the enthalpy comparison unfavorable to a latent-recovering ERV.
    #[test]
    fn erv_without_latent_recovery_bypasses_on_sensible_conditions_alone() {
        let mut typed: VentilationConfig = erv_config().typed().expect("typed ERV config");
        typed.latent_effectiveness = Some(0.0);
        typed.bypass_temp_min_c = Some(18.0);
        typed.bypass_temp_max_c = Some(26.0);
        typed.bypass_indoor_min_temp_c = Some(18.0);
        let cfg = EquipmentConfig::from_typed("ERV".to_string(), "ERV".to_string(), typed)
            .expect("ERV config");
        let humid = env_with_humidity(22.0, 0.016, 24.0, 0.009);
        let mut erv = Ventilation::new(cfg.clone());
        erv.init(&cfg, &humid).expect("init");

        let (eff_s, eff_l, bypass, supply_temp_c, supply_fan_w) = step_and_read(&mut erv, &humid);
        assert_eq!(bypass, 1.0);
        assert_eq!((eff_s, eff_l), (0.0, 0.0));
        assert_eq!(supply_temp_c, 22.0);
        assert_eq!(supply_fan_w, 30.0 * BYPASS_SUPPLY_FAN_POWER_FRACTION);
    }

    /// Every non-finite runtime input fails closed: the predicate returns
    /// false rather than comparing its way to a permissive branch. The
    /// humidity-ratio checks are explicit because `moist_air_enthalpy` floors
    /// a `NaN` ratio to a dry, low value instead of propagating the `NaN`.
    #[test]
    fn bypass_predicate_fails_closed_on_non_finite_inputs() {
        let hrv_cfg = hrv_config_with_bypass(18.0, 26.0, 18.0);
        let mut hrv = Ventilation::new(hrv_cfg.clone());
        hrv.init(&hrv_cfg, &env(22.0, 24.0)).expect("init");
        assert!(
            hrv.is_bypass_active(22.0, 0.008, 24.0, 0.009),
            "fixture: the finite baseline activates"
        );
        for (t_outdoor, t_indoor) in [
            (f64::NAN, 24.0),
            (22.0, f64::NAN),
            (f64::INFINITY, 24.0),
            (f64::NEG_INFINITY, 24.0),
            (22.0, f64::INFINITY),
        ] {
            assert!(
                !hrv.is_bypass_active(t_outdoor, 0.008, t_indoor, 0.009),
                "non-finite temperature ({t_outdoor}, {t_indoor}) must fail closed"
            );
        }
        for (w_outdoor, w_indoor) in [
            (f64::NAN, 0.009),
            (0.008, f64::NAN),
            (f64::INFINITY, 0.009),
            (0.008, f64::INFINITY),
            (f64::NEG_INFINITY, 0.009),
            (0.008, f64::NEG_INFINITY),
        ] {
            assert!(
                !hrv.is_bypass_active(22.0, w_outdoor, 24.0, w_indoor),
                "HRV humidity ratio ({w_outdoor}, {w_indoor}) must fail closed"
            );
        }

        let erv_cfg = erv_config_with_bypass(18.0, 26.0, 18.0);
        let mut erv = Ventilation::new(erv_cfg.clone());
        erv.init(&erv_cfg, &env(22.0, 24.0)).expect("init");
        assert!(erv.is_bypass_active(22.0, 0.008, 24.0, 0.009));
        for (w_outdoor, w_indoor) in [
            (f64::NAN, 0.009),
            (0.008, f64::NAN),
            (f64::INFINITY, 0.009),
            (0.008, f64::INFINITY),
            (f64::NEG_INFINITY, 0.009),
            (0.008, f64::NEG_INFINITY),
        ] {
            assert!(
                !erv.is_bypass_active(22.0, w_outdoor, 24.0, w_indoor),
                "a non-finite humidity ratio ({w_outdoor}, {w_indoor}) must fail closed"
            );
        }

        // The full step path: a NaN humidity ratio on either stream leaves
        // the ERV's rated recovery in circuit with the bypass off.
        for (w_outdoor, w_indoor) in [(f64::NAN, 0.009), (0.008, f64::NAN)] {
            let nan_env = env_with_humidity(22.0, w_outdoor, 24.0, w_indoor);
            let (eff_s, eff_l, bypass, _, _) = step_and_read(&mut erv, &nan_env);
            assert_eq!(bypass, 0.0);
            assert!((eff_s - 0.70).abs() < 1e-12, "sensible recovery preserved");
            assert!((eff_l - 0.50).abs() < 1e-12, "latent recovery preserved");
        }

        // The full step path: a NaN indoor temperature leaves the bypass off
        // and the rated recovery in circuit, because the defrost derivation
        // reads only the finite outdoor temperature.
        let nan_indoor = env(22.0, f64::NAN);
        let (eff_s, _, bypass, _, _) = step_and_read(&mut hrv, &nan_indoor);
        assert_eq!(bypass, 0.0, "a NaN indoor temperature must not bypass");
        assert!((eff_s - 0.70).abs() < 1e-12, "rated recovery preserved");
    }

    /// A configured bypass must not disturb defrost: cold outdoor air sits
    /// outside the bypass band, so the core still frost-derates.
    #[test]
    fn defrost_is_unaffected_by_a_configured_bypass() {
        let cfg = hrv_config_with_bypass(18.0, 24.0, 18.0);
        let mut hrv = Ventilation::new(cfg.clone());
        let e = env(-25.0, 20.0);
        hrv.init(&cfg, &e).expect("init");
        let (eff_s, _, bypass, _, _) = step_and_read(&mut hrv, &e);
        assert_eq!(bypass, 0.0, "cold outdoor air is outside the bypass band");
        assert!(
            hrv.telemetry()
                .get(tk::VENT_DEFROST_FRACTION)
                .is_some_and(|fraction| fraction > 0.99),
            "the configured bypass must not suppress defrost derating"
        );
        assert_eq!(eff_s, 0.0, "full defrost still zeroes recovery");
    }

    /// Bypass and defrost are independent controls: a caller may configure a
    /// band that includes cold air, and the supply fan must receive both the
    /// bypass pressure fraction and the defrost time-fraction derating.
    #[test]
    fn active_bypass_preserves_defrost_fan_derating() {
        let cfg = hrv_config_with_bypass(-20.0, 0.0, 18.0);
        let mut hrv = Ventilation::new(cfg.clone());
        let e = env(-10.0, 20.0);
        hrv.init(&cfg, &e).expect("init");

        let (eff_s, _, bypass, _, supply_fan_w) = step_and_read(&mut hrv, &e);

        assert_eq!(bypass, 1.0, "the cold in-band step must actuate bypass");
        assert_eq!(eff_s, 0.0, "bypass still zeroes recovery");
        assert_eq!(
            hrv.telemetry().get(tk::VENT_DEFROST_FRACTION),
            Some(0.25),
            "the independent defrost calculation must still run"
        );
        assert_eq!(
            supply_fan_w,
            25.0 * 0.6 * 0.75,
            "supply power must include both independent reductions"
        );
    }

    /// The bypass triple's own validation: all absent or all present, finite
    /// and non-inverted. `min == max` is a legal single-point band.
    #[test]
    fn bypass_validation_accepts_only_a_complete_finite_non_inverted_triple() {
        let cfg = minimal_ventilation_config();
        assert!(
            cfg.validate().is_ok(),
            "all three fields absent must be the disabled default"
        );

        let mut cfg = minimal_ventilation_config();
        cfg.bypass_temp_min_c = Some(18.0);
        cfg.bypass_temp_max_c = Some(24.0);
        cfg.bypass_indoor_min_temp_c = Some(20.0);
        assert!(cfg.validate().is_ok(), "a complete finite triple is valid");

        cfg.bypass_temp_max_c = Some(18.0);
        assert!(
            cfg.validate().is_ok(),
            "min == max is a legal single-point inclusive band"
        );

        cfg.bypass_temp_min_c = Some(25.0);
        cfg.bypass_temp_max_c = Some(24.0);
        let err = cfg.validate().unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("bypass_temp_min_c")
                && msg.contains("bypass_temp_max_c")
                && msg.contains("25")
                && msg.contains("24"),
            "an inverted range must name both fields and values, got: {msg}"
        );
    }

    /// Every incomplete triple fails closed and names each missing field, so
    /// a legacy two-field band cannot silently drop the heating-load guard.
    #[test]
    fn bypass_validation_rejects_every_incomplete_triple_naming_missing_fields() {
        let fields = [
            "bypass_temp_min_c",
            "bypass_temp_max_c",
            "bypass_indoor_min_temp_c",
        ];
        for mask in 1u8..7 {
            let mut cfg = minimal_ventilation_config();
            if mask & 1 != 0 {
                cfg.bypass_temp_min_c = Some(18.0);
            }
            if mask & 2 != 0 {
                cfg.bypass_temp_max_c = Some(24.0);
            }
            if mask & 4 != 0 {
                cfg.bypass_indoor_min_temp_c = Some(20.0);
            }
            let err = cfg.validate().unwrap_err();
            let msg = err.to_string();
            let missing: Vec<&str> = fields
                .iter()
                .enumerate()
                .filter(|(index, _)| mask & (1 << index) == 0)
                .map(|(_, field)| *field)
                .collect();
            assert!(
                msg.ends_with(&format!("missing {}", missing.join(", "))),
                "mask {mask:b}: the error must name exactly the missing fields {missing:?}, got: {msg}"
            );
        }
    }

    /// A non-finite bound fails closed naming the field and the value.
    #[test]
    fn bypass_validation_rejects_non_finite_fields_naming_field_and_value() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            for index in 0..3 {
                let mut cfg = minimal_ventilation_config();
                cfg.bypass_temp_min_c = Some(18.0);
                cfg.bypass_temp_max_c = Some(24.0);
                cfg.bypass_indoor_min_temp_c = Some(20.0);
                let field = match index {
                    0 => {
                        cfg.bypass_temp_min_c = Some(bad);
                        "bypass_temp_min_c"
                    }
                    1 => {
                        cfg.bypass_temp_max_c = Some(bad);
                        "bypass_temp_max_c"
                    }
                    _ => {
                        cfg.bypass_indoor_min_temp_c = Some(bad);
                        "bypass_indoor_min_temp_c"
                    }
                };
                let err = cfg.validate().unwrap_err();
                let msg = err.to_string();
                assert!(
                    msg.contains(field) && msg.contains(&bad.to_string()),
                    "{field} = {bad} must fail naming field and value, got: {msg}"
                );
            }
        }
    }

    /// Any non-null bypass field on a coreless type fails validation and init,
    /// with init naming the unit and its type, whether or not the triple is complete.
    #[test]
    fn bypass_config_on_a_coreless_type_fails_validation_and_init_naming_unit_and_type() {
        for (class, ventilation_type, type_name) in [
            ("Balanced", "balanced", "Balanced"),
            ("Ventilation Fan", "exhaust_fan", "ExhaustFan"),
        ] {
            for fields in [1u8, 3, 7] {
                let mut cfg = minimal_ventilation_config();
                cfg.ventilation_type = Some(ventilation_type.to_string());
                if fields & 1 != 0 {
                    cfg.bypass_temp_min_c = Some(18.0);
                }
                if fields & 2 != 0 {
                    cfg.bypass_temp_max_c = Some(24.0);
                }
                if fields & 4 != 0 {
                    cfg.bypass_indoor_min_temp_c = Some(20.0);
                }
                let err = cfg
                    .validate()
                    .expect_err("a coreless bypass must fail config validation");
                assert!(
                    err.to_string().contains(type_name),
                    "fields {fields:b}: validation must name the type {type_name}, got: {err}"
                );
                let ec =
                    EquipmentConfig::from_typed(class.to_string(), class.to_string(), cfg).unwrap();
                let mut unit = Ventilation::new(ec.clone());
                let err = unit
                    .init(&ec, &env(10.0, 20.0))
                    .expect_err("a coreless bypass must fail init");
                let msg = err.to_string();
                assert!(
                    msg.contains(class) && msg.contains(type_name),
                    "fields {fields:b}: the error must name the unit {class} and type \
                     {type_name}, got: {msg}"
                );
            }
        }
    }

    /// `resolved_parameters()` reports `bypass_configured` only for
    /// heat-recovery types (`Hrv` and `Erv`), plus the three thresholds when
    /// configured. Coreless types (`ExhaustFan` and `Balanced`) omit all
    /// bypass parameters.
    #[test]
    fn resolved_parameters_report_the_bypass_configuration() {
        let resolve = |cfg: &EquipmentConfig| {
            let mut unit = Ventilation::new(cfg.clone());
            unit.init(cfg, &env(10.0, 20.0)).expect("init");
            let map: std::collections::HashMap<&str, (f64, hares_types::Unit)> = unit
                .resolved_parameters()
                .iter()
                .map(|parameter| (parameter.name, (parameter.value, parameter.unit)))
                .collect();
            map
        };

        let threshold_fields = [
            "bypass_temp_min_c",
            "bypass_temp_max_c",
            "bypass_indoor_min_temp_c",
        ];

        for (label, cfg) in [("HRV", hrv_config()), ("ERV", erv_config())] {
            let reported = resolve(&cfg);
            assert_eq!(
                reported.get("bypass_configured"),
                Some(&(0.0, hares_types::Unit::Dimensionless)),
                "{label} with bypass disabled must publish bypass_configured = 0.0"
            );
            for field in threshold_fields {
                assert!(
                    !reported.contains_key(field),
                    "{label} with disabled bypass must not publish {field}"
                );
            }
        }

        for (label, cfg) in [
            ("HRV", hrv_config_with_bypass(18.0, 24.0, 20.0)),
            ("ERV", erv_config_with_bypass(18.0, 24.0, 20.0)),
        ] {
            let reported = resolve(&cfg);
            assert_eq!(
                reported.get("bypass_configured"),
                Some(&(1.0, hares_types::Unit::Dimensionless)),
                "{label} with bypass configured must publish bypass_configured = 1.0"
            );
            assert_eq!(
                reported.get("bypass_temp_min_c"),
                Some(&(18.0, hares_types::Unit::Celsius)),
                "{label} bypass_temp_min_c"
            );
            assert_eq!(
                reported.get("bypass_temp_max_c"),
                Some(&(24.0, hares_types::Unit::Celsius)),
                "{label} bypass_temp_max_c"
            );
            assert_eq!(
                reported.get("bypass_indoor_min_temp_c"),
                Some(&(20.0, hares_types::Unit::Celsius)),
                "{label} bypass_indoor_min_temp_c"
            );
        }

        let exhaust_cfg = EquipmentConfig::from_typed(
            "Exhaust".to_string(),
            "Ventilation Fan".to_string(),
            VentilationConfig {
                ventilation_type: Some("exhaust_fan".to_string()),
                ..minimal_ventilation_config()
            },
        )
        .unwrap();
        for (label, cfg) in [("ExhaustFan", exhaust_cfg), ("Balanced", balanced_config())] {
            let reported = resolve(&cfg);
            assert!(
                !reported.contains_key("bypass_configured"),
                "coreless {label} must not publish bypass_configured"
            );
            for field in threshold_fields {
                assert!(
                    !reported.contains_key(field),
                    "coreless {label} must not publish {field}"
                );
            }
        }
    }

    #[test]
    fn defrost_reduces_effectiveness_at_low_temps() {
        let cfg = hrv_config();
        let mut hrv = Ventilation::new(cfg.clone());
        let cold_env = env(-20.0, 20.0); // below defrost threshold (-5°C)
        let mild_env = env(0.0, 20.0); // above defrost threshold
        hrv.init(&cfg, &cold_env).expect("init");

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        hrv.step(&cold_env, Duration::from_secs(300), &mut ports)
            .expect("step cold");
        let eff_cold = hrv
            .effective_ventilation_effectiveness()
            .expect("effectiveness after cold step")
            .0;

        hrv.step(&mild_env, Duration::from_secs(300), &mut ports)
            .expect("step mild");
        let eff_mild = hrv
            .effective_ventilation_effectiveness()
            .expect("effectiveness after mild step")
            .0;

        assert!(
            eff_cold < eff_mild,
            "defrost should reduce effectiveness: cold={eff_cold}, mild={eff_mild}"
        );
    }

    #[test]
    fn exhaust_fan_has_no_recovery() {
        let cfg = EquipmentConfig::from_typed(
            "Exhaust".to_string(),
            "Ventilation Fan".to_string(),
            VentilationConfig {
                equipment_id: None,
                zone_id: Some(1),
                flow_rate_m3_s: 0.025,
                fan_power_w: Some(30.0),
                supply_fan_power_w: None,
                exhaust_fan_power_w: None,
                sensible_effectiveness: Some(0.0),
                latent_effectiveness: Some(0.0),
                bypass_temp_min_c: None,
                bypass_temp_max_c: None,
                bypass_indoor_min_temp_c: None,
                defrost_temp_c: None,
                defrost_initial_time_fraction: None,
                defrost_time_increase_rate_per_k: None,
                ventilation_type: Some("exhaust_fan".to_string()),
                balanced: None,
                hours_in_operation: None,
            },
        )
        .unwrap();
        let mut fan = Ventilation::new(cfg.clone());
        let e = env(-10.0, 20.0);
        fan.init(&cfg, &e).expect("init");

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        fan.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step");

        let recovery = fan
            .telemetry()
            .get(tk::SENSIBLE_RECOVERY_W)
            .expect("recovery");
        assert!(
            recovery.abs() < 0.01,
            "exhaust fan should have zero recovery, got {recovery}"
        );
    }

    #[test]
    fn registry_includes_ventilation_types() {
        let registry = EquipmentRegistry::new();
        assert!(registry.get("HRV").is_some());
        assert!(registry.get("ERV").is_some());
        assert!(registry.get("Ventilation Fan").is_some());
    }

    #[test]
    fn declared_ventilation_flow_stays_rated_under_schedule_and_off() {
        let e = env(0.0, 20.0);
        let half_config = VentilationConfig {
            hours_in_operation: Some(12.0),
            sensible_effectiveness: Some(0.70),
            latent_effectiveness: Some(0.0),
            fan_power_w: Some(50.0),
            ventilation_type: Some("hrv".to_string()),
            balanced: None,
            ..minimal_ventilation_config()
        };
        let cfg =
            EquipmentConfig::from_typed("HRV-half".to_string(), "HRV".to_string(), half_config)
                .unwrap();
        let rated = 0.035_f64;
        let mut hrv = Ventilation::new(cfg.clone());
        hrv.init(&cfg, &e).expect("init");
        assert_eq!(hrv.declared_ventilation_flow_m3_s(), Some(rated));

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        hrv.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step half");
        let effective = hrv
            .effective_ventilation_flow_m3_s()
            .expect("the fan reports its effective flow");
        assert!(
            (effective - rated * 0.5).abs() < 1e-12,
            "partial-hour operation halves the effective flow: {effective}"
        );
        assert_eq!(
            hrv.declared_ventilation_flow_m3_s(),
            Some(rated),
            "the declared flow stays at the rated flow under a partial-hour schedule"
        );

        hrv.apply_control_unchecked(&ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        })
        .expect("mode override off");
        hrv.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step off");
        assert_eq!(hrv.effective_ventilation_flow_m3_s(), Some(0.0));
        assert_eq!(
            hrv.declared_ventilation_flow_m3_s(),
            Some(rated),
            "the declared flow stays at the rated flow while the fan is off"
        );

        let detached = crate::DetachedEquipment::new(Box::new(hrv), Box::new(()));
        assert_eq!(
            detached.declared_ventilation_flow_m3_s(),
            Some(rated),
            "the detached roster wrapper forwards the rated declaration, not the stopped effective flow"
        );
        assert_eq!(detached.effective_ventilation_flow_m3_s(), Some(0.0));
    }

    #[test]
    fn detached_ventilation_forwards_roster_physics() {
        let hrv = Ventilation::new(hrv_config());
        let expected = hrv
            .ventilation_roster_physics()
            .expect("the underlying ventilation device declares roster physics");
        let detached = crate::DetachedEquipment::new(Box::new(hrv), Box::new(()));
        assert_eq!(
            detached.ventilation_roster_physics(),
            Some(expected),
            "DetachedEquipment must forward ventilation_roster_physics"
        );
    }

    #[test]
    fn constant_half_schedule_halves_flow_and_power() {
        let e = env(0.0, 20.0);

        // Half-schedule instance: hours_in_operation = 12 → schedule_frac = 0.5.
        let half_config = VentilationConfig {
            hours_in_operation: Some(12.0),
            sensible_effectiveness: Some(0.70),
            latent_effectiveness: Some(0.0),
            fan_power_w: Some(50.0),
            ventilation_type: Some("hrv".to_string()),
            balanced: None,
            ..minimal_ventilation_config()
        };
        let cfg_half =
            EquipmentConfig::from_typed("HRV-half".to_string(), "HRV".to_string(), half_config)
                .unwrap();
        let mut hrv = Ventilation::new(cfg_half.clone());
        hrv.init(&cfg_half, &e).expect("init");

        // Full-schedule reference: hours_in_operation = None → schedule_frac = 1.0.
        let cfg_full = hrv_config();
        let mut hrv_full = Ventilation::new(cfg_full.clone());
        hrv_full.init(&cfg_full, &e).expect("init full");

        let mut ports_half = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        hrv.step(&e, Duration::from_secs(300), &mut ports_half)
            .expect("step half");

        let mut ports_full = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        hrv_full
            .step(&e, Duration::from_secs(300), &mut ports_full)
            .expect("step full");

        let power_half = hrv
            .telemetry()
            .get(tk::FAN_POWER_W)
            .expect("fan_power_w half");
        let power_full = hrv_full
            .telemetry()
            .get(tk::FAN_POWER_W)
            .expect("fan_power_w full");
        assert!(
            (power_half - power_full * 0.5).abs() < 0.01,
            "half-schedule should halve fan power: got {power_half}, expected {}",
            power_full * 0.5
        );

        // Thermal port no longer written; verify recovery telemetry scales instead
        let recovery_half = hrv
            .telemetry()
            .get(tk::SENSIBLE_RECOVERY_W)
            .expect("recovery half");
        let recovery_full = hrv_full
            .telemetry()
            .get(tk::SENSIBLE_RECOVERY_W)
            .expect("recovery full");
        assert!(
            (recovery_half - recovery_full * 0.5).abs() < 0.1,
            "half-schedule should halve sensible recovery: got {recovery_half}, expected {}",
            recovery_full * 0.5
        );

        // Electrical port should also be halved
        let elec_half = ports_half.electrical.net_active_w();
        let elec_full = ports_full.electrical.net_active_w();
        assert!(
            (elec_half - elec_full * 0.5).abs() < 0.001,
            "half-schedule should halve electrical draw: got {elec_half}, expected {}",
            elec_full * 0.5
        );
    }

    // VentilationConfig typed round-trip and validation tests

    fn minimal_ventilation_config() -> VentilationConfig {
        VentilationConfig {
            equipment_id: None,
            zone_id: Some(1),
            flow_rate_m3_s: 0.035,
            fan_power_w: None,
            supply_fan_power_w: None,
            exhaust_fan_power_w: None,
            sensible_effectiveness: None,
            latent_effectiveness: None,
            bypass_temp_min_c: None,
            bypass_temp_max_c: None,
            bypass_indoor_min_temp_c: None,
            defrost_temp_c: None,
            defrost_initial_time_fraction: None,
            defrost_time_increase_rate_per_k: None,
            ventilation_type: None,
            balanced: None,
            hours_in_operation: None,
        }
    }

    #[test]
    fn ventilation_config_round_trips_via_equipment_config() {
        let cfg = minimal_ventilation_config();
        let ec = EquipmentConfig::from_typed(
            "test_vent".to_string(),
            "Ventilation Fan".to_string(),
            cfg.clone(),
        )
        .unwrap();
        assert!(ec.is_typed());
        let recovered: VentilationConfig = ec.typed().unwrap();
        assert_eq!(recovered.flow_rate_m3_s, cfg.flow_rate_m3_s);
    }

    #[test]
    fn ventilation_config_rejects_unknown_fields() {
        let json = serde_json::json!({
            "flow_rate_m3_s": 0.035,
            "mystery_key": 99
        });
        let ec = EquipmentConfig::with_payload(
            "vent".to_string(),
            "Ventilation Fan".to_string(),
            ConfigPayload::Typed {
                type_name: "Ventilation".to_string(),
                version: 1,
                data: json,
            },
        );
        let result: crate::Result<VentilationConfig> = ec.typed();
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("unknown field"));
    }

    #[test]
    fn ventilation_config_validate_rejects_negative_flow_rate() {
        let mut cfg = minimal_ventilation_config();
        cfg.flow_rate_m3_s = -0.01;
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn ventilation_config_validate_rejects_out_of_range_effectiveness() {
        let mut cfg = minimal_ventilation_config();
        cfg.sensible_effectiveness = Some(1.5);
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn ventilation_config_validate_rejects_non_finite_defrost_temp() {
        // A NaN defrost threshold makes `compute_defrost_fraction`'s
        // `deficit <= 0.0` guard compare false forever, so the NaN flows
        // into the defrost-time interpolation and silently poisons the
        // ventilation power and energy totals.
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut cfg = minimal_ventilation_config();
            cfg.defrost_temp_c = Some(bad);
            assert!(
                cfg.validate().is_err(),
                "non-finite defrost_temp_c ({bad}) must be rejected"
            );
        }
        // Boundary-legal: a physically extreme but finite threshold passes.
        let mut cfg = minimal_ventilation_config();
        cfg.defrost_temp_c = Some(-40.0);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn ventilation_config_validate_passes_for_valid_config() {
        let cfg = minimal_ventilation_config();
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn ventilation_config_validate_allows_defrost_rate_above_one() {
        let mut cfg = minimal_ventilation_config();
        cfg.defrost_time_increase_rate_per_k = Some(2.0);
        assert!(
            cfg.validate().is_ok(),
            "defrost_time_increase_rate_per_k is a rate (1/K), not a fraction; \
             values > 1.0 must be accepted"
        );
    }

    #[test]
    fn ventilation_config_validate_rejects_negative_defrost_rate() {
        let mut cfg = minimal_ventilation_config();
        cfg.defrost_time_increase_rate_per_k = Some(-0.1);
        let err = cfg.validate().unwrap_err();
        assert!(
            err.to_string().contains("defrost_time_increase_rate_per_k"),
            "negative defrost_time_increase_rate_per_k must fail validation; got: {err}"
        );
    }

    #[test]
    fn typed_init_uses_hours_in_operation_and_ventilation_type() {
        let cfg = VentilationConfig {
            hours_in_operation: Some(8.0),
            ventilation_type: Some("erv".to_string()),
            fan_power_w: Some(40.0),
            supply_fan_power_w: None,
            exhaust_fan_power_w: None,
            sensible_effectiveness: Some(0.75),
            latent_effectiveness: Some(0.10),
            balanced: Some(true),
            ..minimal_ventilation_config()
        };
        let ec = EquipmentConfig::from_typed(
            "typed_vent".to_string(),
            "Ventilation Fan".to_string(),
            cfg,
        )
        .unwrap();
        let env = env(0.0, 20.0);
        let mut fan = Ventilation::new(ec.clone());
        fan.init(&ec, &env).expect("typed init");

        assert_eq!(fan.ventilation_type, VentilationType::Erv);
        assert!((fan.flow_rate_m3_s - 0.035).abs() < 1e-9);
        assert!(
            (fan.supply_fan_power_w + fan.exhaust_fan_power_w - 40.0).abs() < 1e-9,
            "total fan power from config fan_power_w=40 should be 40W for balanced ERV"
        );
        assert_eq!(fan.sensible_effectiveness, 0.75);
        assert_eq!(fan.latent_effectiveness, 0.10);
        assert!((fan.schedule_source.value_at(&env).unwrap() - (8.0 / 24.0)).abs() < 1e-9);
    }

    #[test]
    fn resolved_mechanical_direction_maps_types_and_falls_back_to_unknown() {
        use hares_physics::duct_model::MechanicalVentilationDirection as Direction;

        let direction = |balanced: Option<bool>, ventilation_type: Option<&str>| {
            let mut cfg = minimal_ventilation_config();
            cfg.balanced = balanced;
            cfg.ventilation_type = ventilation_type.map(str::to_string);
            cfg.resolved_mechanical_direction()
        };

        assert_eq!(direction(None, Some("hrv")), Direction::Balanced);
        assert_eq!(direction(None, Some("erv")), Direction::Balanced);
        assert_eq!(direction(None, Some("balanced")), Direction::Balanced);
        assert_eq!(
            direction(Some(true), Some("exhaust_fan")),
            Direction::Balanced
        );
        assert_eq!(direction(None, Some("exhaust_fan")), Direction::Exhaust);
        assert_eq!(direction(None, Some("exhaust only")), Direction::Exhaust);
        assert_eq!(
            direction(Some(false), Some("whole house fan")),
            Direction::Exhaust
        );
        assert_eq!(direction(None, Some("supply only")), Direction::Supply);
        assert_eq!(
            direction(Some(false), Some("supply only")),
            Direction::Supply
        );
        assert_eq!(direction(Some(false), None), Direction::Unknown);
        assert_eq!(direction(Some(false), Some("hrv")), Direction::Unknown);
    }

    /// A balanced fan is a 50/50 supply/exhaust pair with no heat-recovery
    /// core: `fan_power_w` splits equally, both ratings default to zero, and
    /// the type resolves as balanced for the envelope's recovery gate.
    #[test]
    fn balanced_init_splits_fan_power_and_zeroes_recovery() {
        let cfg = balanced_config();
        let typed: VentilationConfig = cfg.typed().expect("typed config");
        let mut fan = Ventilation::new(cfg.clone());
        let e = env(10.0, 20.0);
        fan.init(&cfg, &e).expect("init");

        assert_eq!(fan.ventilation_type, VentilationType::Balanced);
        assert_eq!(fan.descriptor().equipment_type, "Balanced");
        assert!(
            (fan.supply_fan_power_w - 30.0).abs() < 1e-9,
            "balanced fan_power_w=60 must split 30 W to supply, got {}",
            fan.supply_fan_power_w
        );
        assert!(
            (fan.exhaust_fan_power_w - 30.0).abs() < 1e-9,
            "balanced fan_power_w=60 must split 30 W to exhaust, got {}",
            fan.exhaust_fan_power_w
        );
        assert_eq!(fan.sensible_effectiveness, 0.0);
        assert_eq!(fan.latent_effectiveness, 0.0);
        assert!(
            typed.resolved_balanced(),
            "balanced ventilation type must resolve as a balanced system"
        );
    }

    /// Across cold, shoulder, and hot outdoor temperatures a balanced fan
    /// reports zero recovery, no bypass, no defrost derating, and the full
    /// 50/50 fan power split. The cold and 21 C cases would activate HRV
    /// defrost and bypass respectively, proving the type never inherits them.
    #[test]
    fn balanced_has_no_recovery_bypass_or_defrost_across_seasons() {
        let cfg = balanced_config();
        for t_outdoor in [-25.0, 10.0, 21.0, 35.0] {
            let mut fan = Ventilation::new(cfg.clone());
            let e = env(t_outdoor, 22.0);
            fan.init(&cfg, &e).expect("init");
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            fan.step(&e, Duration::from_secs(300), &mut ports)
                .expect("step");

            let (eff_s, eff_l) = fan
                .effective_ventilation_effectiveness()
                .expect("balanced provides effectiveness");
            assert_eq!(eff_s, 0.0, "sensible effectiveness at {t_outdoor} C");
            assert_eq!(eff_l, 0.0, "latent effectiveness at {t_outdoor} C");
            assert_eq!(
                fan.telemetry().get(tk::BYPASS_ACTIVE),
                Some(0.0),
                "balanced must never bypass at {t_outdoor} C"
            );
            assert_eq!(
                fan.telemetry().get(tk::VENT_DEFROST_FRACTION),
                Some(0.0),
                "balanced must never derate for defrost at {t_outdoor} C"
            );
            assert_eq!(
                fan.telemetry().get(tk::VENT_SUPPLY_FAN_POWER_W),
                Some(30.0),
                "supply fan power not derated at {t_outdoor} C"
            );
            assert_eq!(
                fan.telemetry().get(tk::VENT_EXHAUST_FAN_POWER_W),
                Some(30.0),
                "exhaust fan power at {t_outdoor} C"
            );
            assert_eq!(
                fan.telemetry().get(tk::FAN_POWER_W),
                Some(60.0),
                "total fan power at {t_outdoor} C"
            );
            assert_eq!(fan.telemetry().get(tk::SENSIBLE_RECOVERY_W), Some(0.0));
            assert_eq!(fan.telemetry().get(tk::LATENT_RECOVERY_W), Some(0.0));
        }
    }

    #[test]
    fn supply_only_ventilation_assigns_supply_fan_power_and_skips_defrost() {
        for spelling in ["supply only", "supply_fan", "supply fan"] {
            let typed_cfg = VentilationConfig {
                ventilation_type: Some(spelling.to_string()),
                balanced: Some(false),
                fan_power_w: Some(40.0),
                supply_fan_power_w: None,
                exhaust_fan_power_w: None,
                ..minimal_ventilation_config()
            };
            assert_eq!(
                typed_cfg.resolved_mechanical_direction(),
                MechanicalVentilationDirection::Supply,
                "spelling '{spelling}' must resolve Supply mechanical direction"
            );
            let cfg = EquipmentConfig::from_typed(
                "Supply Fan".to_string(),
                "Ventilation Fan".to_string(),
                typed_cfg,
            )
            .expect("supply-only config builds");
            for t_outdoor in [10.0, -20.0] {
                let mut fan = Ventilation::new(cfg.clone());
                let e = env(t_outdoor, 20.0);
                fan.init(&cfg, &e).unwrap_or_else(|err| {
                    panic!("spelling '{spelling}' must initialize as a supply fan, got: {err}")
                });
                assert_ne!(
                    fan.descriptor().equipment_type,
                    "ExhaustFan",
                    "spelling '{spelling}' must not classify as ExhaustFan"
                );
                assert!(
                    (fan.supply_fan_power_w - 40.0).abs() < 1e-9,
                    "spelling '{spelling}': expected 40 W supply fan power, got {}",
                    fan.supply_fan_power_w
                );
                assert!(
                    fan.exhaust_fan_power_w.abs() < 1e-9,
                    "spelling '{spelling}': expected 0 W exhaust fan power, got {}",
                    fan.exhaust_fan_power_w
                );
                let mut ports = PortSlots {
                    thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                    ..PortSlots::default()
                };
                fan.step(&e, Duration::from_secs(300), &mut ports)
                    .expect("supply fan step");
                assert_eq!(
                    fan.telemetry().get(tk::VENT_SUPPLY_FAN_POWER_W),
                    Some(40.0),
                    "spelling '{spelling}' at {t_outdoor} C must publish full supply fan power \
                     without core defrost derating"
                );
                assert_eq!(
                    fan.telemetry().get(tk::VENT_EXHAUST_FAN_POWER_W),
                    Some(0.0),
                    "spelling '{spelling}' at {t_outdoor} C must publish 0 W exhaust fan power"
                );
                assert_eq!(
                    fan.telemetry().get(tk::FAN_POWER_W),
                    Some(40.0),
                    "spelling '{spelling}' at {t_outdoor} C must preserve total fan power"
                );
            }
        }
    }

    /// A supply-only fan is coreless just like a balanced fan: a supplied
    /// non-zero recovery rating must fail closed rather than being dropped.
    #[test]
    fn supply_only_ventilation_rejects_non_zero_recovery_effectiveness() {
        let e = env(10.0, 20.0);
        for (sensible, latent) in [(Some(0.5), None), (None, Some(0.1)), (Some(0.1), Some(0.2))] {
            let cfg = EquipmentConfig::from_typed(
                "Supply Fan".to_string(),
                "Ventilation Fan".to_string(),
                VentilationConfig {
                    ventilation_type: Some("supply only".to_string()),
                    sensible_effectiveness: sensible,
                    latent_effectiveness: latent,
                    ..minimal_ventilation_config()
                },
            )
            .unwrap();
            let mut fan = Ventilation::new(cfg.clone());
            let err = fan
                .init(&cfg, &e)
                .expect_err("non-zero recovery on a supply-only fan must fail init");
            match err {
                HaresError::Equipment(msg) => assert!(
                    msg.contains("supply"),
                    "the error must name the supply-only type, got: {msg}"
                ),
                other => panic!("expected Equipment error, got {other:?}"),
            }
        }
    }

    /// A lone per-side fan power is accepted only on its matching single-fan
    /// type; every mismatch fails closed naming the unit, type, and side.
    #[test]
    fn single_sided_fan_power_accepts_only_matching_single_fan_type() {
        let build =
            |name: &str, ventilation_type: &str, supply: Option<f64>, exhaust: Option<f64>| {
                EquipmentConfig::from_typed(
                    name.to_string(),
                    "Ventilation Fan".to_string(),
                    VentilationConfig {
                        ventilation_type: Some(ventilation_type.to_string()),
                        fan_power_w: None,
                        supply_fan_power_w: supply,
                        exhaust_fan_power_w: exhaust,
                        ..minimal_ventilation_config()
                    },
                )
                .unwrap()
            };

        let supply_cfg = build("Supply Fan", "supply only", Some(45.0), None);
        let mut supply_fan = Ventilation::new(supply_cfg.clone());
        supply_fan
            .init(&supply_cfg, &env(10.0, 20.0))
            .expect("lone supply power on a supply-only fan must initialize");
        assert_eq!(supply_fan.supply_fan_power_w, 45.0);
        assert_eq!(supply_fan.exhaust_fan_power_w, 0.0);

        let exhaust_cfg = build("Exhaust Fan", "exhaust_fan", None, Some(45.0));
        let mut exhaust_fan = Ventilation::new(exhaust_cfg.clone());
        exhaust_fan
            .init(&exhaust_cfg, &env(10.0, 20.0))
            .expect("lone exhaust power on an exhaust-only fan must initialize");
        assert_eq!(exhaust_fan.supply_fan_power_w, 0.0);
        assert_eq!(exhaust_fan.exhaust_fan_power_w, 45.0);

        for (label, ventilation_type, supply, exhaust, side) in [
            (
                "Supply Fan",
                "supply only",
                None,
                Some(45.0),
                "exhaust_fan_power_w",
            ),
            (
                "Exhaust Fan",
                "exhaust_fan",
                Some(45.0),
                None,
                "supply_fan_power_w",
            ),
            (
                "Balanced Fan",
                "balanced",
                Some(45.0),
                None,
                "supply_fan_power_w",
            ),
            (
                "Balanced Fan",
                "balanced",
                None,
                Some(45.0),
                "exhaust_fan_power_w",
            ),
            ("HRV", "hrv", Some(45.0), None, "supply_fan_power_w"),
            ("ERV", "erv", None, Some(45.0), "exhaust_fan_power_w"),
        ] {
            let cfg = build(label, ventilation_type, supply, exhaust);
            let mut fan = Ventilation::new(cfg.clone());
            let err = fan
                .init(&cfg, &env(10.0, 20.0))
                .expect_err("mismatched lone fan power must fail closed");
            match err {
                HaresError::Equipment(msg) => {
                    assert!(
                        msg.contains(label),
                        "error must name the unit '{label}', got: {msg}"
                    );
                    assert!(
                        msg.contains(side),
                        "error must name the supplied side '{side}', got: {msg}"
                    );
                }
                other => panic!("expected Equipment error, got {other:?}"),
            }
        }
    }

    /// A supplied non-zero sensible or latent rating cannot be honoured by a
    /// coreless balanced fan, so init must fail closed rather than silently
    /// dropping it. Explicit zeroes are the only accepted recovery input.
    #[test]
    fn balanced_rejects_non_zero_recovery_effectiveness() {
        let e = env(10.0, 20.0);
        for (sensible, latent) in [(Some(0.5), None), (None, Some(0.1)), (Some(0.1), Some(0.2))] {
            let cfg = balanced_config_with_recovery(sensible, latent);
            let mut fan = Ventilation::new(cfg.clone());
            let err = fan
                .init(&cfg, &e)
                .expect_err("non-zero recovery on a balanced fan must fail init");
            match err {
                HaresError::Equipment(msg) => assert!(
                    msg.contains("balanced"),
                    "the error must name the balanced type, got: {msg}"
                ),
                other => panic!("expected Equipment error, got {other:?}"),
            }
        }

        let cfg = balanced_config_with_recovery(Some(0.0), Some(0.0));
        let mut fan = Ventilation::new(cfg.clone());
        fan.init(&cfg, &e)
            .expect("explicit zero recovery must be accepted");
        assert_eq!(fan.sensible_effectiveness, 0.0);
        assert_eq!(fan.latent_effectiveness, 0.0);
    }

    /// A balanced unit's checkpoint restores a state the core contract
    /// accepts, and a step after the restore reproduces the same zero
    /// recovery, zero defrost, zero bypass, and full fan power.
    #[test]
    fn balanced_checkpoint_round_trip_preserves_running_state() {
        let cfg = balanced_config();
        let e = env(-10.0, 20.0);
        let mut fan = Ventilation::new(cfg.clone());
        fan.init(&cfg, &e).expect("init");
        fan.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::On,
        })
        .expect("mode on");
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        fan.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step");
        let checkpoint = fan.save_state().expect("save balanced checkpoint");

        let restored_cfg = balanced_config();
        let mut restored = Ventilation::new(restored_cfg.clone());
        restored.init(&restored_cfg, &e).expect("init restored");
        restored
            .load_state(&checkpoint)
            .expect("restore balanced checkpoint");
        hares_types::equipment::validate_core_contract(
            restored.descriptor(),
            restored.core_output(),
            &mut Vec::new(),
        )
        .expect("restored balanced state must satisfy the core contract");

        let mut restored_ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        restored
            .step(&e, Duration::from_secs(300), &mut restored_ports)
            .expect("step restored");
        let (eff_s, eff_l) = restored
            .effective_ventilation_effectiveness()
            .expect("restored balanced provides effectiveness");
        assert_eq!(eff_s, 0.0);
        assert_eq!(eff_l, 0.0);
        assert_eq!(restored.telemetry().get(tk::FAN_POWER_W), Some(60.0));
        assert_eq!(
            restored.telemetry().get(tk::VENT_DEFROST_FRACTION),
            Some(0.0)
        );
        assert_eq!(restored.telemetry().get(tk::BYPASS_ACTIVE), Some(0.0));
    }

    /// The ERV latent range invariant mirrors the sensible one: a valid ERV
    /// step passes, and a step whose effective latent value leaves
    /// `0.0..=rated` returns the named `InvariantViolation`. The rated value
    /// is driven below zero because valid derivations only ever lower the
    /// effective value, so this is the violating state the guard exists to
    /// catch.
    #[test]
    fn erv_effective_latent_effectiveness_range_invariant_fires_when_violated() {
        let cfg = erv_config();
        let mut erv = Ventilation::new(cfg.clone());
        let e = env(5.0, 20.0);
        erv.init(&cfg, &e).expect("init");

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        erv.step(&e, Duration::from_secs(300), &mut ports)
            .expect("a valid ERV step must satisfy the latent range invariant");

        // Rated latent below zero puts the effective value outside
        // `0.0..=rated`; valid inputs never do this, which is why the guard
        // is defensive.
        erv.latent_effectiveness = -0.1;
        let err = erv
            .step(&e, Duration::from_secs(300), &mut ports)
            .expect_err("latent effectiveness outside 0..=rated must fail the step");
        match err {
            HaresError::InvariantViolation { check_name, .. } => assert_eq!(
                check_name, "ventilation_effective_latent_effectiveness_range",
                "the invariant must name the latent effectiveness range check"
            ),
            other => panic!("expected InvariantViolation, got {other:?}"),
        }
    }

    #[test]
    fn erv_effective_latent_effectiveness_range_rejects_effective_above_rated() {
        let cfg = erv_config();
        let mut erv = Ventilation::new(cfg.clone());
        erv.init(&cfg, &env(5.0, 20.0)).expect("init");
        erv.latent_effectiveness = 0.5;
        erv.effective_latent_effectiveness = 0.6;

        let err = erv
            .check_effective_effectiveness_range()
            .expect_err("effective latent effectiveness above rated must violate the range");
        match err {
            HaresError::InvariantViolation { check_name, .. } => {
                assert_eq!(
                    check_name,
                    "ventilation_effective_latent_effectiveness_range"
                )
            }
            other => panic!("expected InvariantViolation, got {other:?}"),
        }
    }

    #[test]
    fn exhaust_fan_no_bypass_at_mild_outdoor_temp() {
        let cfg = EquipmentConfig::from_typed(
            "Exhaust".to_string(),
            "Ventilation Fan".to_string(),
            VentilationConfig {
                equipment_id: None,
                zone_id: Some(1),
                flow_rate_m3_s: 0.025,
                fan_power_w: Some(30.0),
                supply_fan_power_w: None,
                exhaust_fan_power_w: None,
                sensible_effectiveness: Some(0.0),
                latent_effectiveness: Some(0.0),
                bypass_temp_min_c: None,
                bypass_temp_max_c: None,
                bypass_indoor_min_temp_c: None,
                defrost_temp_c: None,
                defrost_initial_time_fraction: None,
                defrost_time_increase_rate_per_k: None,
                ventilation_type: Some("exhaust_fan".to_string()),
                balanced: None,
                hours_in_operation: None,
            },
        )
        .unwrap();
        let mut fan = Ventilation::new(cfg.clone());
        // A mild 21 °C outdoor temperature that an HRV would bypass, if the
        // exhaust fan had a recovery core to bypass at all.
        let e = env(21.0, 22.0);
        fan.init(&cfg, &e).expect("init");

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        fan.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step");

        let bypass = fan
            .telemetry()
            .get(tk::BYPASS_ACTIVE)
            .expect("bypass_active");
        assert!(
            (bypass - 0.0).abs() < 1e-9,
            "exhaust fan should never report bypass active, got {bypass}"
        );
    }

    /// Verifies that after `step()` the stored effective effectiveness fields
    /// match the expected per-timestep values — zero during bypass, derated
    /// during defrost, and rated otherwise.
    #[test]
    fn effective_effectiveness_stored_after_step() {
        // Mild outdoor temp (above defrost, outside bypass range): rated effectiveness.
        let cfg = hrv_config_with_bypass(18.0, 24.0, 18.0);
        let mut hrv = Ventilation::new(cfg.clone());
        let e_mild = env(10.0, 20.0); // below bypass min (18°C), above defrost (-5°C)
        hrv.init(&cfg, &e_mild).expect("init");
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        hrv.step(&e_mild, Duration::from_secs(300), &mut ports)
            .expect("step");
        let (eff_s, eff_l) = hrv
            .effective_ventilation_effectiveness()
            .expect("HRV provides effectiveness");
        assert!(
            (eff_s - 0.70).abs() < 0.01,
            "mild weather: rated sensible eff should be 0.70, got {eff_s}"
        );
        assert!(
            (eff_l - 0.0).abs() < 0.01,
            "HRV: latent eff should be 0.0, got {eff_l}"
        );

        // Bypass range: effectiveness must be zero.
        let e_bypass = env(21.0, 22.0);
        hrv.step(&e_bypass, Duration::from_secs(300), &mut ports)
            .expect("step bypass");
        let (eff_s, eff_l) = hrv
            .effective_ventilation_effectiveness()
            .expect("HRV provides effectiveness");
        assert!(
            (eff_s - 0.0).abs() < 0.01,
            "bypass: sensible eff should be 0.0, got {eff_s}"
        );
        assert!(
            (eff_l - 0.0).abs() < 0.01,
            "bypass: latent eff should be 0.0, got {eff_l}"
        );

        // Defrost range: at -25°C (20 K below threshold) defrost_fraction = 1.0,
        // so effectiveness = 0.70 × (1.0 − 1.0) = 0.0.
        let e_cold = env(-25.0, 20.0);
        hrv.step(&e_cold, Duration::from_secs(300), &mut ports)
            .expect("step defrost");
        let (eff_s, _eff_l) = hrv
            .effective_ventilation_effectiveness()
            .expect("HRV provides effectiveness");
        assert!(
            (eff_s - 0.0).abs() < 0.01,
            "deep defrost: sensible eff should be ~0.0 (full defrost), got {eff_s}"
        );
    }

    /// Ventilation equipment returns Some(eff_s, eff_l) via the trait method.
    #[test]
    fn ventilation_effectiveness_returns_some_for_hrv() {
        let cfg = hrv_config();
        let mut hrv = Ventilation::new(cfg.clone());
        let e = env(10.0, 20.0);
        hrv.init(&cfg, &e).expect("init");
        let result = hrv.effective_ventilation_effectiveness();
        assert!(result.is_some(), "Ventilation must return Some");
        let (eff_s, _eff_l) = result.unwrap();
        assert!(
            (0.0..=1.0).contains(&eff_s),
            "sensible effectiveness in range"
        );
    }

    #[test]
    fn validate_rejects_non_finite_supply_fan_power() {
        let mut cfg = minimal_ventilation_config();
        cfg.supply_fan_power_w = Some(f64::NAN);
        assert!(cfg.validate().is_err());
        cfg.supply_fan_power_w = Some(f64::NEG_INFINITY);
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn validate_rejects_negative_supply_fan_power() {
        let mut cfg = minimal_ventilation_config();
        cfg.supply_fan_power_w = Some(-1.0);
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn validate_rejects_negative_exhaust_fan_power() {
        let mut cfg = minimal_ventilation_config();
        cfg.exhaust_fan_power_w = Some(-5.0);
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn separate_supply_and_exhaust_fan_power_sum_to_total() {
        let cfg = EquipmentConfig::from_typed(
            "HRV-separate".to_string(),
            "HRV".to_string(),
            VentilationConfig {
                equipment_id: None,
                zone_id: Some(1),
                flow_rate_m3_s: 0.035,
                fan_power_w: None,
                supply_fan_power_w: Some(30.0),
                exhaust_fan_power_w: Some(25.0),
                sensible_effectiveness: Some(0.70),
                latent_effectiveness: Some(0.0),
                bypass_temp_min_c: None,
                bypass_temp_max_c: None,
                bypass_indoor_min_temp_c: None,
                defrost_temp_c: None,
                defrost_initial_time_fraction: None,
                defrost_time_increase_rate_per_k: None,
                ventilation_type: Some("hrv".to_string()),
                balanced: None,
                hours_in_operation: None,
            },
        )
        .unwrap();
        let e = env(5.0, 20.0);
        let mut hrv = Ventilation::new(cfg.clone());
        hrv.init(&cfg, &e).expect("init");

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        hrv.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step");

        let electric_w = ports.electrical.net_active_w();
        let expected_w = 30.0 + 25.0;
        assert!(
            (electric_w - expected_w).abs() < 1.0,
            "total fan power should be {expected_w} W, got {electric_w}"
        );

        let supply_w = hrv
            .telemetry()
            .get(tk::VENT_SUPPLY_FAN_POWER_W)
            .expect("supply_fan_power_w");
        let exhaust_w = hrv
            .telemetry()
            .get(tk::VENT_EXHAUST_FAN_POWER_W)
            .expect("exhaust_fan_power_w");
        assert!(
            (supply_w - 30.0).abs() < 0.01,
            "supply fan power should be 30W, got {supply_w}"
        );
        assert!(
            (exhaust_w - 25.0).abs() < 0.01,
            "exhaust fan power should be 25W, got {exhaust_w}"
        );
    }

    #[test]
    fn fan_power_w_alone_retains_backward_compat_for_balanced_hrv() {
        let cfg = hrv_config(); // fan_power_w = 50, balanced HRV
        let e = env(5.0, 20.0);
        let mut hrv = Ventilation::new(cfg.clone());
        hrv.init(&cfg, &e).expect("init");

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        hrv.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step");

        let electric_w = ports.electrical.net_active_w();
        assert!(
            (electric_w - 50.0).abs() < 1.0,
            "total fan power should still be 50 W with fan_power_w alone, got {electric_w}"
        );

        let total_telemetry = hrv
            .telemetry()
            .get(tk::FAN_POWER_W)
            .expect("fan_power_w telemetry");
        assert!(
            (total_telemetry - 50.0).abs() < 0.01,
            "total fan power telemetry should be 50W, got {total_telemetry}"
        );
    }

    #[test]
    fn fan_power_w_alone_works_for_exhaust_only_system() {
        let cfg = EquipmentConfig::from_typed(
            "Exhaust".to_string(),
            "Ventilation Fan".to_string(),
            VentilationConfig {
                equipment_id: None,
                zone_id: Some(1),
                flow_rate_m3_s: 0.025,
                fan_power_w: Some(60.0),
                supply_fan_power_w: None,
                exhaust_fan_power_w: None,
                sensible_effectiveness: Some(0.0),
                latent_effectiveness: Some(0.0),
                bypass_temp_min_c: None,
                bypass_temp_max_c: None,
                bypass_indoor_min_temp_c: None,
                defrost_temp_c: None,
                defrost_initial_time_fraction: None,
                defrost_time_increase_rate_per_k: None,
                ventilation_type: Some("exhaust_fan".to_string()),
                balanced: None,
                hours_in_operation: None,
            },
        )
        .unwrap();
        let e = env(5.0, 20.0);
        let mut fan = Ventilation::new(cfg.clone());
        fan.init(&cfg, &e).expect("init");

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        fan.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step");

        let electric_w = ports.electrical.net_active_w();
        assert!(
            (electric_w - 60.0).abs() < 1.0,
            "exhaust fan power should be 60 W, got {electric_w}"
        );

        let supply_w = fan
            .telemetry()
            .get(tk::VENT_SUPPLY_FAN_POWER_W)
            .expect("supply_fan_power_w");
        assert!(
            supply_w.abs() < 0.01,
            "exhaust-only system should have zero supply fan power, got {supply_w}"
        );
    }

    #[test]
    fn supply_fan_power_scaled_during_bypass() {
        let cfg = EquipmentConfig::from_typed(
            "HRV-bypass".to_string(),
            "HRV".to_string(),
            VentilationConfig {
                equipment_id: None,
                zone_id: Some(1),
                flow_rate_m3_s: 0.035,
                fan_power_w: None,
                supply_fan_power_w: Some(40.0),
                exhaust_fan_power_w: Some(40.0),
                sensible_effectiveness: Some(0.70),
                latent_effectiveness: Some(0.0),
                bypass_temp_min_c: Some(18.0),
                bypass_temp_max_c: Some(24.0),
                bypass_indoor_min_temp_c: Some(18.0),
                defrost_temp_c: None,
                defrost_initial_time_fraction: None,
                defrost_time_increase_rate_per_k: None,
                ventilation_type: Some("hrv".to_string()),
                balanced: None,
                hours_in_operation: None,
            },
        )
        .unwrap();
        let e_bypass = env(21.0, 22.0); // within bypass comfort range
        let e_normal = env(10.0, 20.0); // outside bypass range

        let mut hrv = Ventilation::new(cfg.clone());
        hrv.init(&cfg, &e_normal).expect("init");

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };

        // Normal operation: supply + exhaust both at rated
        hrv.step(&e_normal, Duration::from_secs(300), &mut ports)
            .expect("step normal");
        let normal_total_w = ports.electrical.net_active_w();

        // Bypass: supply fan power scaled down
        let mut ports_bypass = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        hrv.step(&e_bypass, Duration::from_secs(300), &mut ports_bypass)
            .expect("step bypass");
        let bypass_total_w = ports_bypass.electrical.net_active_w();

        assert!(
            bypass_total_w < normal_total_w,
            "bypass total power ({bypass_total_w:.6} kW) should be less than normal ({normal_total_w:.6} kW)"
        );

        let bypass_supply_w = hrv
            .telemetry()
            .get(tk::VENT_SUPPLY_FAN_POWER_W)
            .expect("supply_fan_power_w during bypass");
        let expected_supply_bypass = 40.0 * BYPASS_SUPPLY_FAN_POWER_FRACTION;
        assert!(
            (bypass_supply_w - expected_supply_bypass).abs() < 0.5,
            "supply fan power during bypass should be ~{expected_supply_bypass}W, got {bypass_supply_w}"
        );
    }

    #[test]
    fn regression_split_vs_combined_total_matches() {
        // Original model: fan_power_w = 80 (combined)
        let cfg_combined = EquipmentConfig::from_typed(
            "HRV-combined".to_string(),
            "HRV".to_string(),
            VentilationConfig {
                equipment_id: None,
                zone_id: Some(1),
                flow_rate_m3_s: 0.035,
                fan_power_w: Some(80.0),
                supply_fan_power_w: None,
                exhaust_fan_power_w: None,
                sensible_effectiveness: Some(0.70),
                latent_effectiveness: Some(0.0),
                bypass_temp_min_c: None,
                bypass_temp_max_c: None,
                bypass_indoor_min_temp_c: None,
                defrost_temp_c: None,
                defrost_initial_time_fraction: None,
                defrost_time_increase_rate_per_k: None,
                ventilation_type: Some("hrv".to_string()),
                balanced: None,
                hours_in_operation: None,
            },
        )
        .unwrap();
        let cfg_split = EquipmentConfig::from_typed(
            "HRV-split".to_string(),
            "HRV".to_string(),
            VentilationConfig {
                equipment_id: None,
                zone_id: Some(1),
                flow_rate_m3_s: 0.035,
                fan_power_w: None,
                supply_fan_power_w: Some(40.0),
                exhaust_fan_power_w: Some(40.0),
                sensible_effectiveness: Some(0.70),
                latent_effectiveness: Some(0.0),
                bypass_temp_min_c: None,
                bypass_temp_max_c: None,
                bypass_indoor_min_temp_c: None,
                defrost_temp_c: None,
                defrost_initial_time_fraction: None,
                defrost_time_increase_rate_per_k: None,
                ventilation_type: Some("hrv".to_string()),
                balanced: None,
                hours_in_operation: None,
            },
        )
        .unwrap();

        let e = env(10.0, 20.0); // normal operation, no bypass/defrost
        let mut combined = Ventilation::new(cfg_combined.clone());
        combined.init(&cfg_combined, &e).expect("init combined");
        let mut split = Ventilation::new(cfg_split.clone());
        split.init(&cfg_split, &e).expect("init split");

        let mut ports_combined = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        let mut ports_split = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };

        combined
            .step(&e, Duration::from_secs(300), &mut ports_combined)
            .expect("step combined");
        split
            .step(&e, Duration::from_secs(300), &mut ports_split)
            .expect("step split");

        let combined_w = ports_combined.electrical.net_active_w();
        let split_w = ports_split.electrical.net_active_w();
        assert!(
            (combined_w - split_w).abs() < 0.001,
            "combined model ({combined_w:.6} kW) and split model ({split_w:.6} kW) should match when supply+exhaust sum equals old total"
        );
    }

    #[test]
    fn ventilation_resolves_zone_via_zone_map_with_non_standard_numbering() {
        // Regression: Ventilation should use ZoneMap to resolve the indoor
        // conditioned zone rather than hardcoding ZoneId(1). This test uses
        // ZoneId(5) for the conditioned zone to prove the mapping works
        // independent of zone sort order.
        let mut cfg = hrv_config_without_zone();
        let mut zone_map = ZoneMap::new();
        zone_map
            .insert(hares_types::ZoneRecord::new(
                ZoneId(5),
                "conditioned",
                hares_types::SpaceKind::Indoor,
                hares_types::Conditioning::Conditioned,
            ))
            .expect("unique zone record");
        cfg.zone_map = Some(zone_map);

        let mut hrv = Ventilation::new(cfg.clone());
        let e = env(0.0, 20.0);
        hrv.init(&cfg, &e).expect("init");

        assert_eq!(
            hrv.descriptor().zone,
            Some(ZoneId(5)),
            "ventilation zone should be resolved from ZoneMap Indoor role (ZoneId(5))"
        );
        let has_thermal_port_for_zone_5 = hrv.ports().iter().any(|p| p.zone == Some(ZoneId(5)));
        assert!(
            has_thermal_port_for_zone_5,
            "ventilation ports should include thermal port for resolved ZoneId(5)"
        );
    }

    fn hrv_config_without_zone() -> EquipmentConfig {
        let mut cfg = hrv_config();
        if let crate::ConfigPayload::Typed { data, .. } = &mut cfg.payload {
            data["zone_id"] = serde_json::Value::Null;
        }
        cfg
    }

    /// With neither a zone_id nor a zone map the unit has no zone to
    /// exchange air with: init must fail naming it.
    #[test]
    fn ventilation_init_errors_without_a_zone() {
        let cfg = hrv_config_without_zone();
        let mut hrv = Ventilation::new(cfg.clone());
        let err = hrv
            .init(&cfg, &env(0.0, 20.0))
            .expect_err("no zone_id and no zone map must fail init");
        assert!(
            err.to_string().contains("HRV"),
            "the error must name the unit, got: {err}"
        );
    }

    /// A step whose environment does not carry the unit's zone must fail
    /// instead of exchanging air with an assumed 20 °C indoor state.
    #[test]
    fn ventilation_step_errors_when_its_zone_is_missing() {
        let cfg = hrv_config();
        let mut hrv = Ventilation::new(cfg.clone());
        let e = env(0.0, 20.0);
        hrv.init(&cfg, &e).expect("init");
        let mut missing = e.clone();
        missing.zones.clear();
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        hrv.update_control(&missing);
        hrv.step(&missing, Duration::from_secs(300), &mut ports)
            .expect_err("a missing zone must fail the step");
    }

    #[test]
    fn reactive_power_blended_pf_and_channels_agree() {
        let cfg = hrv_config();
        let mut eq = Ventilation::new(cfg.clone());
        let e = env(5.0, 20.0);
        eq.init(&cfg, &e).expect("init");
        assert!(
            eq.descriptor()
                .core_capabilities
                .contains(CoreCapabilities::REACTIVE)
        );
        let pf = 0.87_f64;
        assert_eq!(eq.zip.pf, pf);

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step");

        let p_w = ports.electrical.net_active_w();
        let q = ports.electrical.reactive_power_var;
        let expected = p_w * pf.acos().tan();
        assert!(
            (q - expected).abs() < 1e-6,
            "Q/P must equal tan(acos({pf})): {q} vs {expected}"
        );

        let co_q = eq.core_output().flows.reactive_power_var.expect("Some");
        assert_eq!(
            co_q.to_bits(),
            q.to_bits(),
            "CoreOutput Q must match port Q"
        );
        assert_eq!(
            eq.telemetry()
                .get(tk::REACTIVE_POWER_KVAR)
                .unwrap()
                .to_bits(),
            q.to_bits(),
            "telemetry Q must match port Q"
        );
        hares_types::validate_core_contract(eq.descriptor(), eq.core_output(), &mut Vec::new())
            .expect("validate_core_contract");
    }

    #[test]
    fn reactive_power_zero_when_off() {
        let cfg = hrv_config();
        let mut eq = Ventilation::new(cfg.clone());
        let e = env(5.0, 20.0);
        eq.init(&cfg, &e).expect("init");
        eq.apply_control_unchecked(&ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        })
        .expect("mode override off");

        let mut ports = PortSlots::default();
        eq.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step");
        assert_eq!(ports.electrical.reactive_power_var, 0.0);
        assert_eq!(
            eq.core_output().flows.reactive_power_var,
            Some(0.0),
            "off equipment must report Some(0.0)"
        );
    }

    /// A DR event's turn-off releases at the event's end: the mode release
    /// returns the fan to its own schedule-driven control (the Standby
    /// state init establishes when no external command holds it).
    #[test]
    fn mode_release_returns_the_fan_to_its_own_schedule_control() {
        let cfg = hrv_config();
        let mut v = Ventilation::new(cfg.clone());
        let e = env(5.0, 20.0);
        v.init(&cfg, &e).expect("init");

        v.apply_control_unchecked(&ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        })
        .expect("mode override off");
        let mut ports = PortSlots::default();
        v.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step");
        assert_eq!(
            ports.electrical.net_active_w(),
            0.0,
            "the forced-off fan must not run"
        );

        v.apply_control_unchecked(&ControlSignal::ModeOverrideRelease)
            .expect("mode release");
        v.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step after release");
        let electric_w = ports.electrical.net_active_w();
        assert!(
            (electric_w - 50.0).abs() < 1.0,
            "the released fan must run per its schedule again (50 W), got {electric_w} W"
        );
        assert_eq!(
            v.core_output().state.operating_mode,
            Some(OperatingMode::Standby),
            "the released fan must be in its own-control standby state"
        );
    }

    #[test]
    fn real_power_follows_the_fan_row_and_reactive_follows_pf() {
        let cfg_pf = hrv_config();
        let mut cfg_nopf = hrv_config();
        cfg_nopf.zip = Some(ZipLoad::constant_power());

        let e = env(5.0, 20.0);
        let mut eq_pf = Ventilation::new(cfg_pf.clone());
        let mut eq_nopf = Ventilation::new(cfg_nopf.clone());
        eq_pf.init(&cfg_pf, &e).expect("init pf");
        eq_nopf.init(&cfg_nopf, &e).expect("init no-pf");

        assert!(
            eq_pf
                .descriptor()
                .core_capabilities
                .contains(CoreCapabilities::REACTIVE)
        );

        let mut any_reactive = false;
        for (i, v) in [1.0, 0.95, 1.05, 1.0, 0.9, 1.1].iter().enumerate() {
            let mut env_v = env(5.0, 20.0);
            env_v.grid.voltage_pu = *v;
            let mut ports_pf = PortSlots::default();
            let mut ports_nopf = PortSlots::default();
            eq_pf
                .step(&env_v, Duration::from_secs(300), &mut ports_pf)
                .expect("step pf");
            eq_nopf
                .step(&env_v, Duration::from_secs(300), &mut ports_nopf)
                .expect("step no-pf");
            // The fan's draw evaluates its row's real polynomial at the
            // ACTUAL bus voltage (the recorded deep-sag decision): the
            // bitwise identity at the reference voltage, the row's
            // multiplier off it.
            if *v == 1.0 {
                assert_eq!(
                    ports_pf.electrical.load_power_w.to_bits(),
                    ports_nopf.electrical.load_power_w.to_bits(),
                    "step {i} (v={v}): at the reference voltage the twins must agree bitwise"
                );
            } else {
                let multiplier = hares_physics::zip::zip_defaults_for_class("Ventilation Fan")
                    .expect("row")
                    .deep_sag_real_multiplier(*v, true);
                let expected = ports_nopf.electrical.load_power_w * multiplier;
                assert_eq!(
                    ports_pf.electrical.load_power_w.to_bits(),
                    expected.to_bits(),
                    "step {i} (v={v}): the fan must draw {expected} W (the row's deep-sag form)"
                );
            }
            if ports_pf.electrical.reactive_power_var != 0.0 {
                any_reactive = true;
            }
            assert_eq!(
                ports_nopf.electrical.reactive_power_var, 0.0,
                "no-pf twin must produce zero Q"
            );
        }
        assert!(any_reactive, "the pf 0.87 twin must produce reactive power");
    }

    #[test]
    fn ventilation_and_scheduled_load_fan_same_reactive_power() {
        let e = EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: 20.0,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: 5.0,
                outdoor_humidity_ratio: 0.003,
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
                .expect("UTC")
                .with_ymd_and_hms(2026, 1, 15, 12, 0, 0)
                .single()
                .expect("valid time"),
            time_res: chrono::TimeDelta::minutes(5),
            price_signal: Default::default(),
            electrical: Default::default(),
        };

        let cfg = hrv_config();
        let mut vent = Ventilation::new(cfg.clone());
        vent.init(&cfg, &e).expect("init vent");

        let mut ports_vent = PortSlots::default();
        vent.step(&e, Duration::from_secs(300), &mut ports_vent)
            .expect("step vent");

        let p_vent = ports_vent.electrical.net_active_w();
        let q_vent = ports_vent.electrical.reactive_power_var;

        let pf = 0.87_f64;
        let expected_q = p_vent * pf.acos().tan();
        assert!(
            (q_vent - expected_q).abs() < 1e-6,
            "ventilation Q/P must equal tan(acos({pf}))"
        );
    }

    #[test]
    fn mode_on_with_grid_outage_reconciles_to_standby() {
        let cfg = hrv_config();
        let mut v = Ventilation::new(cfg.clone());
        let e = env(0.0, 20.0);
        v.init(&cfg, &e).expect("init");

        v.apply_control_unchecked(&ControlSignal::ModeOverride {
            mode: OperatingMode::On,
        })
        .unwrap();

        let mut e_outage = env(0.0, 20.0);
        e_outage.grid.voltage_pu = 0.0;

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        v.step(&e_outage, Duration::from_secs(300), &mut ports)
            .expect("step");

        let co = v.core_output();
        assert_eq!(
            co.state.operating_mode,
            Some(OperatingMode::Standby),
            "active On mode with zero flow (grid outage) must reconcile to Standby"
        );
        hares_types::validate_core_contract(v.descriptor(), v.core_output(), &mut Vec::new())
            .expect("validate_core_contract");
    }

    #[test]
    fn mode_on_with_zero_schedule_reconciles_to_standby() {
        let cfg = EquipmentConfig::from_typed(
            "HRV-zero-sched".to_string(),
            "HRV".to_string(),
            VentilationConfig {
                equipment_id: None,
                zone_id: Some(1),
                flow_rate_m3_s: 0.035,
                fan_power_w: Some(50.0),
                supply_fan_power_w: None,
                exhaust_fan_power_w: None,
                sensible_effectiveness: Some(0.70),
                latent_effectiveness: Some(0.0),
                bypass_temp_min_c: None,
                bypass_temp_max_c: None,
                bypass_indoor_min_temp_c: None,
                defrost_temp_c: None,
                defrost_initial_time_fraction: None,
                defrost_time_increase_rate_per_k: None,
                ventilation_type: Some("hrv".to_string()),
                balanced: None,
                hours_in_operation: Some(0.0),
            },
        )
        .unwrap();

        let mut v = Ventilation::new(cfg.clone());
        let e = env(0.0, 20.0);
        v.init(&cfg, &e).expect("init");

        v.apply_control_unchecked(&ControlSignal::ModeOverride {
            mode: OperatingMode::On,
        })
        .unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        v.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step");

        let co = v.core_output();
        assert_eq!(
            co.state.operating_mode,
            Some(OperatingMode::Standby),
            "active On mode with zero schedule fraction must reconcile to Standby"
        );
        hares_types::validate_core_contract(v.descriptor(), v.core_output(), &mut Vec::new())
            .expect("validate_core_contract");
    }

    // ── Continuous defrost fraction tests ───────────────────────────────────

    /// At the threshold temperature (−5°C default), defrost_fraction = 0.0,
    /// so effectiveness equals rated (0.70). Contrasts with the old binary
    /// model which would have applied 0.5× at any temperature below threshold.
    #[test]
    fn defrost_returns_rated_effectiveness_at_threshold() {
        let cfg = hrv_config();
        let mut hrv = Ventilation::new(cfg.clone());
        let e = env(-5.0, 20.0); // exactly at default threshold
        hrv.init(&cfg, &e).expect("init");

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        hrv.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step");

        let (eff_s, _) = hrv
            .effective_ventilation_effectiveness()
            .expect("HRV provides effectiveness");
        assert!(
            (eff_s - 0.70).abs() < 0.01,
            "at threshold temperature, effectiveness should be rated 0.70, got {eff_s}"
        );
        let defrost_frac = hrv
            .telemetry()
            .get(tk::VENT_DEFROST_FRACTION)
            .expect("defrost_fraction");
        assert!(
            defrost_frac.abs() < 0.01,
            "defrost_fraction should be 0.0 at threshold, got {defrost_frac}"
        );
    }

    /// At 20 K below threshold (−25°C), defrost_fraction = 0.0 + 0.05 × 20 = 1.0.
    /// Effectiveness should be zero (no recovery at all during continuous defrost).
    #[test]
    fn defrost_returns_zero_effectiveness_when_fraction_reaches_one() {
        let cfg = hrv_config();
        let mut hrv = Ventilation::new(cfg.clone());
        let e = env(-25.0, 20.0); // 20 K below -5°C default threshold
        hrv.init(&cfg, &e).expect("init");

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        hrv.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step");

        let (eff_s, _) = hrv
            .effective_ventilation_effectiveness()
            .expect("HRV provides effectiveness");
        assert!(
            eff_s.abs() < 0.01,
            "at -25°C, defrost_fraction should be 1.0, effectiveness should be 0.0, got {eff_s}"
        );
        let defrost_frac = hrv
            .telemetry()
            .get(tk::VENT_DEFROST_FRACTION)
            .expect("defrost_fraction");
        assert!(
            (defrost_frac - 1.0).abs() < 0.01,
            "defrost_fraction should be 1.0 at -25°C, got {defrost_frac}"
        );
    }

    /// Intermediate temperatures between threshold and full defrost produce
    /// intermediate effectiveness values in (0, rated).
    #[test]
    fn defrost_produces_intermediate_effectiveness() {
        let cfg = hrv_config();
        let mut hrv = Ventilation::new(cfg.clone());
        let e = env(-12.5, 20.0); // 7.5 K below threshold, frac = 0.05 × 7.5 = 0.375
        hrv.init(&cfg, &e).expect("init");

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        hrv.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step");

        let (eff_s, _) = hrv
            .effective_ventilation_effectiveness()
            .expect("HRV provides effectiveness");
        // defrost_fraction = 0.0 + 0.05 × 7.5 = 0.375
        // eff = 0.70 × (1 − 0.375) = 0.70 × 0.625 = 0.4375
        let expected = 0.70 * (1.0 - 0.375);
        assert!(
            (eff_s - expected).abs() < 0.01,
            "at -12.5°C, effectiveness should be ~{expected}, got {eff_s}"
        );
        assert!(
            eff_s > 0.0 && eff_s < 0.70,
            "effectiveness should be strictly between 0 and rated, got {eff_s}"
        );
    }

    /// Regression: at −6°C (1 K below −5°C threshold), the continuous model
    /// gives effectiveness = 0.70 × 0.95 = 0.665, not the old binary model's
    /// 0.70 × 0.50 = 0.35.
    #[test]
    fn defrost_not_binary_regression_minus_6c() {
        let cfg = hrv_config();
        let mut hrv = Ventilation::new(cfg.clone());
        let e = env(-6.0, 20.0);
        hrv.init(&cfg, &e).expect("init");

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        hrv.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step");

        let (eff_s, _) = hrv
            .effective_ventilation_effectiveness()
            .expect("HRV provides effectiveness");
        // defrost_fraction = 0.0 + 0.05 × 1 = 0.05
        // eff = 0.70 × 0.95 = 0.665
        let expected = 0.70 * 0.95;
        assert!(
            (eff_s - expected).abs() < 0.01,
            "at -6°C, effectiveness should be ~{expected}, got {eff_s} (not 0.35 — old binary)"
        );

        let defrost_frac = hrv
            .telemetry()
            .get(tk::VENT_DEFROST_FRACTION)
            .expect("defrost_fraction");
        assert!(
            (defrost_frac - 0.05).abs() < 0.01,
            "defrost_fraction should be 0.05 at -6°C, got {defrost_frac}"
        );
    }

    /// After calling step() with mode = Off, effective_ventilation_effectiveness()
    /// returns (0.0, 0.0) — the solver must compute the full unconditioned load.
    #[test]
    fn effectiveness_is_zero_when_mode_is_off() {
        let cfg = hrv_config();
        let mut hrv = Ventilation::new(cfg.clone());
        let e = env(0.0, 20.0);
        hrv.init(&cfg, &e).expect("init");

        hrv.apply_control_unchecked(&ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        })
        .unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        hrv.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step");

        let (eff_s, eff_l) = hrv
            .effective_ventilation_effectiveness()
            .expect("Ventilation provides effectiveness");
        assert!(
            eff_s.abs() < 1e-12,
            "sensible effectiveness should be 0.0 when mode is Off, got {eff_s}"
        );
        assert!(
            eff_l.abs() < 1e-12,
            "latent effectiveness should be 0.0 when mode is Off, got {eff_l}"
        );
    }

    /// After running with mode = On (producing non-zero effectiveness), then
    /// switching to mode = Off, the second step returns (0.0, 0.0) — stale
    /// recovery efficiency from the previous running timestep must not persist.
    #[test]
    fn effectiveness_is_zero_after_running_then_turning_off() {
        let cfg = hrv_config();
        let mut hrv = Ventilation::new(cfg.clone());
        let e = env(5.0, 20.0);
        hrv.init(&cfg, &e).expect("init");

        hrv.apply_control_unchecked(&ControlSignal::ModeOverride {
            mode: OperatingMode::On,
        })
        .unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        hrv.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step running");

        // Verify running step produced non-zero effectiveness
        let (eff_s_before, _) = hrv
            .effective_ventilation_effectiveness()
            .expect("effectiveness after running");
        assert!(
            eff_s_before > 0.0,
            "effectiveness should be non-zero while running, got {eff_s_before}"
        );

        // Now turn off and step again
        hrv.apply_control_unchecked(&ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        })
        .unwrap();
        hrv.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step off");

        let (eff_s, eff_l) = hrv
            .effective_ventilation_effectiveness()
            .expect("effectiveness after off");
        assert!(
            eff_s.abs() < 1e-12,
            "sensible effectiveness should be 0.0 after turning off, got {eff_s}"
        );
        assert!(
            eff_l.abs() < 1e-12,
            "latent effectiveness should be 0.0 after turning off, got {eff_l}"
        );
    }

    /// The unavailable-period gating follows the instance's name across a
    /// rename: every ventilation class answers the `house_fan` row, so the
    /// flag that gates the HRV must also gate a multi-instance rename of
    /// it, and stop gating when the name moves to a class answering no row.
    #[test]
    fn rename_updates_the_unavailable_period_gating() {
        let cfg = hrv_config();
        let mut hrv = Ventilation::new(cfg.clone());
        let mut e = env(0.0, 20.0);
        e.unavailable_periods.power_outage = true;
        hrv.init(&cfg, &e).expect("init");
        hrv.apply_control_unchecked(&ControlSignal::ModeOverride {
            mode: OperatingMode::On,
        })
        .unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        hrv.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step");
        assert_eq!(
            hrv.effective_flow_rate_m3_s, 0.0,
            "the Power Outage period zeroes the house_fan row"
        );

        // Renamed to a class that answers no row: the same flagged step runs.
        hrv.rename("Microwave".to_string());
        hrv.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step");
        assert!(
            hrv.effective_flow_rate_m3_s > 0.0,
            "a name answering no row keeps the fan running, got {}",
            hrv.effective_flow_rate_m3_s
        );

        // Renamed into the "Class #2" spelling of a ventilation class:
        // gated again.
        hrv.rename("HRV #2".to_string());
        hrv.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step");
        assert_eq!(
            hrv.effective_flow_rate_m3_s, 0.0,
            "the multi-instance spelling resolves to the gated house_fan row"
        );
    }

    // A defrosting run publishes the defrost fraction; the off branch
    // zeroes every other telemetry key and this one beside them: a unit
    // that ran cold and then stopped reports no defrost, it does not
    // keep publishing the last running step's value.
    #[test]
    fn defrost_telemetry_clears_when_the_unit_stops() {
        // -25 °C is 20 K below the -5 °C defrost threshold at the 0.05/K
        // rate: the defrost fraction is 1.0 while the unit runs.
        let cfg = hrv_config();
        let mut hrv = Ventilation::new(cfg.clone());
        let e_cold = env(-25.0, 20.0);
        hrv.init(&cfg, &e_cold).expect("init");

        hrv.apply_control_unchecked(&ControlSignal::ModeOverride {
            mode: OperatingMode::On,
        })
        .unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        hrv.step(&e_cold, Duration::from_secs(300), &mut ports)
            .expect("step running");
        let running = hrv
            .telemetry()
            .get(tk::VENT_DEFROST_FRACTION)
            .expect("defrost fraction while running");
        assert!(
            (running - 1.0).abs() < 1e-9,
            "a -25 °C step defrosts at the full fraction, got {running}"
        );

        // Off: the stale defrost fraction must go with the other keys.
        hrv.apply_control_unchecked(&ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        })
        .unwrap();
        hrv.step(&e_cold, Duration::from_secs(300), &mut ports)
            .expect("step off");
        let off = hrv
            .telemetry()
            .get(tk::VENT_DEFROST_FRACTION)
            .expect("defrost fraction while off");
        assert!(
            off.abs() < 1e-12,
            "the off step must zero the defrost fraction, got {off}"
        );
    }

    /// After setting dr_level to GridEmergency, effectiveness is (0.0, 0.0).
    #[test]
    fn effectiveness_is_zero_during_grid_emergency() {
        let cfg = hrv_config();
        let mut hrv = Ventilation::new(cfg.clone());
        let e = env(5.0, 20.0);
        hrv.init(&cfg, &e).expect("init");

        hrv.apply_control_unchecked(&ControlSignal::DemandResponse {
            level: DRLevel::GridEmergency,
            duration_s: Some(3600.0),
        })
        .unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        hrv.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step");

        let (eff_s, eff_l) = hrv
            .effective_ventilation_effectiveness()
            .expect("Ventilation provides effectiveness");
        assert!(
            eff_s.abs() < 1e-12,
            "sensible effectiveness should be 0.0 during GridEmergency, got {eff_s}"
        );
        assert!(
            eff_l.abs() < 1e-12,
            "latent effectiveness should be 0.0 during GridEmergency, got {eff_l}"
        );
    }

    /// The DR duration is a timestep's clock, not a control pass's: the
    /// thermal pipeline runs `update_control` twice per step, so a
    /// countdown that lives there burns two timesteps of the event per
    /// step. A 4-step (1200 s at 300 s) GridEmergency must stop the fans
    /// for the four steps its duration names, and the step after must run.
    #[test]
    fn dr_duration_advances_once_per_timestep_not_per_control_pass() {
        let cfg = hrv_config();
        let mut hrv = Ventilation::new(cfg.clone());
        let e = env(5.0, 20.0);
        hrv.init(&cfg, &e).expect("init");
        hrv.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::On,
        })
        .unwrap();
        hrv.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::GridEmergency,
            duration_s: Some(1200.0),
        })
        .unwrap();

        for step in 0..4 {
            hrv.update_control(&e);
            hrv.update_control(&e);
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            hrv.step(&e, Duration::from_secs(300), &mut ports)
                .expect("step");
            let kw = hrv
                .telemetry()
                .get(hares_types::telemetry_keys::ELECTRIC_KW)
                .unwrap_or(f64::NAN);
            assert_eq!(
                kw, 0.0,
                "step {step}: the event's four named steps must all stop the \
                 fans, got {kw} kW"
            );
        }

        hrv.update_control(&e);
        hrv.update_control(&e);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        hrv.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step");
        let kw = hrv
            .telemetry()
            .get(hares_types::telemetry_keys::ELECTRIC_KW)
            .unwrap_or(0.0);
        assert!(
            kw > 0.0,
            "the event is over: the commanded unit must run again, got {kw} kW"
        );
    }

    /// Regression: ventilation toggled Off after running for several timesteps
    /// must not propagate stale recovery efficiency to ports or telemetry.
    /// The stale-state bug caused the thermal solver to deduct recovery when
    /// no recovery was occurring, under-estimating the ventilation load.
    #[test]
    fn off_after_running_does_not_propagate_stale_effectiveness() {
        let cfg = hrv_config();
        let mut hrv = Ventilation::new(cfg.clone());
        let e = env(5.0, 20.0);
        hrv.init(&cfg, &e).expect("init");

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };

        // Run several timesteps to establish non-zero effectiveness
        for _ in 0..3 {
            hrv.step(&e, Duration::from_secs(300), &mut ports)
                .expect("step running");
            assert!(
                hrv.effective_ventilation_effectiveness().unwrap().0 > 0.0,
                "running step should produce non-zero effectiveness"
            );
            assert!(
                hrv.telemetry().get(tk::SENSIBLE_RECOVERY_W).unwrap() > 0.0,
                "running step should report non-zero recovery in telemetry"
            );
        }

        // Toggle off
        hrv.apply_control_unchecked(&ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        })
        .unwrap();
        ports.zero();
        hrv.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step off");

        // Effectiveness must be zero after turning off
        let (eff_s, eff_l) = hrv
            .effective_ventilation_effectiveness()
            .expect("effectiveness after off");
        assert_eq!(
            eff_s, 0.0,
            "sensible effectiveness should be 0.0 after turning off, got {eff_s}"
        );
        assert_eq!(
            eff_l, 0.0,
            "latent effectiveness should be 0.0 after turning off, got {eff_l}"
        );

        // Telemetry must not report stale recovery values
        assert_eq!(
            hrv.telemetry().get(tk::SENSIBLE_RECOVERY_W),
            Some(0.0),
            "sensible recovery telemetry should be 0.0 when off"
        );
        assert_eq!(
            hrv.telemetry().get(tk::LATENT_RECOVERY_W),
            Some(0.0),
            "latent recovery telemetry should be 0.0 when off"
        );

        // Electrical port must draw zero power
        assert_eq!(
            ports.electrical.net_active_w(),
            0.0,
            "electrical port should draw 0 W when off"
        );

        // Core output must report off
        let co = hrv.core_output();
        assert_eq!(
            co.flows.electric_w,
            Some(ElectricPower::Consumption(0.0)),
            "core output must report zero consumption when off"
        );
    }

    /// Mode On with a zero-valued schedule (e.g. `hours_in_operation = 0`)
    /// must clear effective effectiveness, matching the same reset that the
    /// `Off`/`GridEmergency` early-return path applies.  Without this fix the
    /// `effective_flow_rate_m3_s <= 0.0` branch leaves stale non-zero
    /// effectiveness from a prior running step while zeroing telemetry,
    /// producing a silent mismatch between reported recovery and the values
    /// driving the thermal solver.
    #[test]
    fn on_with_zero_schedule_clears_effectiveness() {
        let cfg = hrv_config();
        let mut hrv = Ventilation::new(cfg.clone());
        let e = env(5.0, 20.0);
        hrv.init(&cfg, &e).expect("init");

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };

        // Run several steps to establish non-zero effectiveness
        for _ in 0..3 {
            hrv.step(&e, Duration::from_secs(300), &mut ports)
                .expect("step running");
            assert!(
                hrv.effective_ventilation_effectiveness().unwrap().0 > 0.0,
                "running step should produce non-zero effectiveness"
            );
        }

        // Force the schedule to zero while mode stays On — this reaches the
        // `effective_flow_rate_m3_s <= 0.0` early-return path that the fix
        // targets.  schedule_source is `Constant` in the current Ventilation
        // implementation; the test uses direct mutation because the public
        // API provides no per-timestep schedule variation.
        hrv.schedule_source = ScheduleSource::Constant(0.0);
        hrv.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step with zero schedule");

        let (eff_s, eff_l) = hrv
            .effective_ventilation_effectiveness()
            .expect("effectiveness after zero-schedule step");
        assert_eq!(
            eff_s, 0.0,
            "sensible effectiveness should be 0.0 with zero schedule, got {eff_s}"
        );
        assert_eq!(
            eff_l, 0.0,
            "latent effectiveness should be 0.0 with zero schedule, got {eff_l}"
        );
    }

    /// The checkpoint-restore contract on the fourth mode-checkpointing
    /// equipment: `VentilationCheckpoint` persists `mode`, and
    /// `load_state` restores it while zeroing every flow
    /// (`Consumption(0.0)`, reactive `Some(0.0)` — the per-step fan power
    /// depends on live conditions the checkpoint does not store). A
    /// checkpoint taken while the fan reports `On` (reachable through the
    /// public control surface: `ModeOverride::On`, `LoadFraction > 0`, or
    /// an `Off` → running transition) therefore restores to `On` with
    /// all-zero flows — the pair `check_mode_flow_consistency` Rule 1
    /// rejects as a hard error (`On` is active; `Standby`/`Off` are the
    /// only inactive modes). A checkpoint must restore a state the
    /// workspace's own guard accepts (the contract the EV var-support and
    /// Battery mid-charge restore fixes established); the fix is free to
    /// choose either face — publish a truthful inactive mode when the
    /// rebuilt flows are zero, or keep the checkpointed mode and recompute
    /// a nonzero flow.
    #[test]
    fn running_ventilation_checkpoint_restores_an_output_the_guard_accepts() {
        let cfg = hrv_config();
        let mut hrv = Ventilation::new(cfg.clone());
        let e = env(0.0, 20.0);
        hrv.init(&cfg, &e).expect("init");

        hrv.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::On,
        })
        .unwrap();
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        hrv.step(&e, Duration::from_secs(300), &mut ports)
            .expect("step running");
        assert_eq!(
            hrv.core_output().state.operating_mode,
            Some(OperatingMode::On),
            "precondition: the saved state is the running On mode"
        );
        assert!(
            hrv.core_output()
                .flows
                .electric_w
                .is_some_and(|p| !p.is_zero()),
            "precondition: the saved state carries nonzero fan flow"
        );

        let checkpoint = hrv.save_state().expect("save ventilation checkpoint");
        let mut restored = Ventilation::new(hrv_config());
        restored.init(&hrv_config(), &env(0.0, 20.0)).expect("init");
        restored
            .load_state(&checkpoint)
            .expect("restore checkpoint");

        hares_types::equipment::validate_core_contract(
            restored.descriptor(),
            restored.core_output(),
            &mut Vec::new(),
        )
        .expect(
            "a running fan's checkpoint must restore to a state the mode/flow guard \
             accepts (the EV/Battery restore contract)",
        );
    }
}
