//! Generator equipment models: gas generators and fuel cells.
//!
//! Gas generators share identical combustion physics (efficiency model, ramp-rate, self-consumption,
//! combined heat and power). Fuel cells diverge: DC stack power passes through an inverter
//! (DC→AC conversion with configurable efficiency), and stack cooling heat is tracked separately
//! via the EnergyPlus stack cooler polynomial. A single `Generator` struct handles all logic with
//! conditional branching on `GeneratorKind`.
//! `GasGenerator` and `FuelCell` are newtypes that forward via `delegate_equipment!`.
//!
//! Physics overview:
//!   eta = EfficiencyModel::evaluate(capacity_ratio)  -- constant, curve, or quadratic
//!   P_fuel = P_electric / eta
//!   Q_thermal = P_fuel * eta_thermal  (CHP only)
//!   Q_flue = P_fuel - P_electric - Q_thermal  (residual loss)
//!   Constraint: eta_electric_rated + eta_thermal <= 1.0
//!
//! OCHRE reference: `ochre/Equipment/Generator.py`
//! Improvements over OCHRE:
//!   - CHP thermal and fluid ports are fully implemented (OCHRE has them stubbed)
//!   - Self-consumption reads accumulated Stage 1 PortSlots (OCHRE uses schedule injection)
//!   - Ramp-rate limiting only constrains power increases (matches OCHRE; decreases are instant)

use std::borrow::Cow;
use std::time::Duration;

use hares_types::{
    BusAvailability, ControlCapabilities, ControlSignal, CoreCapabilities, CoreFlows, CoreOutput,
    CorePerformance, CoreState, ElectricPower, EndUse, EnvironmentState, EquipmentDescriptor,
    EquipmentId, ExecutionStage, FluidNodeId, FluidType, FuelPower, FuelType, HaresError,
    HeatTransferDirection, LoopId, OperatingMode, PortContribution, PortDeclaration, PortSlots,
    Telemetry, TelemetryField, TelemetrySlotCache, ThermalCategory, ZoneId, telemetry_keys as tk,
};
use serde::{Deserialize, Serialize};

use hares_physics::constants::CP_LIQUID_WATER_J_KG_K;

use crate::config::EquipmentTypedConfig;
use crate::{
    Equipment, EquipmentConfig, EquipmentRegistry, EquipmentSiteExportAllowances, load_versioned,
    try_save_versioned,
};

// ---------------------------------------------------------------------------
// Typed config
// ---------------------------------------------------------------------------

/// Typed configuration for gas generator and fuel cell equipment.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeneratorConfig {
    pub equipment_id: Option<u32>,
    pub zone_id: Option<u16>,
    pub fuel_type: Option<FuelType>,
    pub rated_power_w: f64,
    pub eta_electric: Option<f64>,
    /// DEPRECATED: lumped thermal recovery efficiency. Replaced by per-stream
    /// eta_jacket_water / eta_lube_oil / eta_exhaust. When only eta_thermal
    /// is provided and the per-stream fields are absent, it is distributed
    /// using engineering-estimate split fractions: jacket ~30 %, lube ~10 %,
    /// exhaust ~60 %. EnergyPlus ERM 26.1 — Generators: Internal Combustion Engine:
    /// per-stream heat recovery fractions are manufacturer-supplied PLR-dependent
    /// curves, not fixed values.
    pub eta_thermal: Option<f64>,
    /// Recoverable jacket water heat fraction at ~90°C.
    /// EnergyPlus ERM 26.1 — Generators: Internal Combustion Engine:
    /// jacket water heat recovery fraction is a manufacturer-supplied quadratic
    /// PLR curve (b₁ + b₂·PLR + b₃·PLR²).
    pub eta_jacket_water: Option<f64>,
    /// Recoverable lube oil heat fraction at ~85°C.
    /// EnergyPlus ERM 26.1 — Generators: Internal Combustion Engine:
    /// lube oil heat recovery fraction is a manufacturer-supplied quadratic
    /// PLR curve (c₁ + c₂·PLR + c₃·PLR²).
    pub eta_lube_oil: Option<f64>,
    /// Recoverable exhaust heat fraction at ~400–500°C.
    /// EnergyPlus ERM 26.1 — Generators: Internal Combustion Engine:
    /// exhaust heat recovery fraction is a manufacturer-supplied quadratic
    /// PLR curve (d₁ + d₂·PLR + d₃·PLR²).
    pub eta_exhaust: Option<f64>,
    pub efficiency_type: Option<String>,
    pub efficiency_curve_points: Option<Vec<GeneratorEfficiencyCurvePoint>>,
    pub delta_w_per_s: Option<f64>,
    pub capacity_min_w: Option<f64>,
    pub grid_import_limit_w: Option<f64>,
    pub export_limit_w: Option<f64>,
    /// CHP fluid loop ID (non-zero when thermal recovery is enabled)
    pub loop_id: Option<u16>,
    pub flow_rate_kg_s: Option<f64>,
    pub supply_temp_c: Option<f64>,
    pub return_temp_c: Option<f64>,
    /// FuelCell DC-to-AC inverter efficiency [0, 1].
    /// Ignored for GasGenerator. Default: 0.95 for FuelCell (EnergyPlus typical).
    pub inverter_efficiency: Option<f64>,
    /// FuelCell stack operating temperature (°C).
    /// EnergyPlus FuelCellElectricGenerator.cc:1859 — TstackActual.
    pub stack_temp_c: Option<f64>,
    /// FuelCell stack cooler polynomial coefficient r0 (dimensionless offset).
    /// EnergyPlus FuelCellElectricGenerator.cc:1862 — qs_cool polynomial.
    pub stack_cooler_r0: Option<f64>,
    /// FuelCell stack cooler polynomial coefficient r1 (1/K or 1/°C).
    pub stack_cooler_r1: Option<f64>,
    /// FuelCell stack cooler polynomial coefficient r2 (1/W).
    pub stack_cooler_r2: Option<f64>,
    /// FuelCell stack cooler polynomial coefficient r3 (1/W^2).
    pub stack_cooler_r3: Option<f64>,
    /// FuelCell stack cooler nominal temperature (°C) for offset reference.
    /// EnergyPlus FuelCellElectricGenerator.cc:1862 — TstackNom.
    pub stack_nominal_temp_c: Option<f64>,
    /// Maximum heat recovery fluid temperature (°C).
    /// When set, thermal output is capped so the loop return temperature plus
    /// the temperature rise from heat recovery does not exceed this value.
    /// EnergyPlus ICEngineElectricGenerator.cc:768 — HeatRecMaxTemp.
    pub heat_rec_max_temp_c: Option<f64>,
    /// Fuel consumption at no-load idle, as a fraction of full-load fuel rate.
    /// Residential generators typically consume 0.30–0.50 of full-load fuel at idle.
    /// Generac Guardian 22 kW spec sheet: idle ~180,000 BTU/hr vs full-load ~320,000 BTU/hr (~56%).
    /// Kohler 20RESCL spec sheet: idle fuel ~40–45% of full load.
    /// Default 0.40 is a conservative midpoint for residential standby generators.
    pub no_load_fuel_fraction: Option<f64>,
    /// Whether the generator plus transfer switch can island the home bus during
    /// a utility outage. When false, the generator participates normally in all
    /// other dispatch but does not report `island_source_available()` — the
    /// dwelling will NOT form an island around it. Default true.
    pub grid_forming: Option<bool>,
    /// A standby generator runs ONLY during a utility outage (transfer-switch
    /// behaviour). When true and `!env.grid.grid_outage()`, the generator must
    /// not dispatch (self-consumption suppressed, output 0, no fuel beyond
    /// zero). When the utility is out it dispatches normally (self-consumption
    /// picks up the house load). `island_source_available()` remains true for an
    /// enabled standby generator during normal operation (it CAN island — that
    /// is exactly its purpose). Default false.
    pub standby_mode: Option<bool>,
    /// Parasitic electrical load as a fraction of gross output [0.0, 1.0].
    /// Covers auxiliary pumps, cooling fans, fuel compressors (fuel cells),
    /// and control electronics. Deducted from gross output before the
    /// electrical port write; the parasitic power becomes zone waste heat
    /// when a zone is configured. Default 0.0 (backward compatible).
    /// IEA Annex 42 FC+Micro-CHP Test Protocol: residential micro-CHP
    /// parasitic loads range 2–15 % of rated output.
    pub parasitic_fraction: Option<f64>,
}

impl EquipmentTypedConfig for GeneratorConfig {
    fn equipment_type_name() -> &'static str {
        "Generator"
    }
}

/// Piecewise-linear generator efficiency curve point.
///
/// `capacity_ratio` is normalized electric output in `[0, 1]`.
/// `efficiency_ratio` scales `eta_electric` at that operating point.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeneratorEfficiencyCurvePoint {
    pub capacity_ratio: f64,
    pub efficiency_ratio: f64,
}

impl GeneratorConfig {
    /// Validate fields for physical plausibility.
    pub fn validate(&self) -> crate::Result<()> {
        if !self.rated_power_w.is_finite() || self.rated_power_w <= 0.0 {
            return Err(HaresError::Equipment(
                "generator rated_power_w must be finite and > 0".to_string(),
            ));
        }
        for (name, val) in [
            ("eta_electric", self.eta_electric),
            ("eta_thermal", self.eta_thermal),
            ("eta_jacket_water", self.eta_jacket_water),
            ("eta_lube_oil", self.eta_lube_oil),
            ("eta_exhaust", self.eta_exhaust),
        ] {
            if let Some(v) = val
                && (!v.is_finite() || !(0.0..=1.0).contains(&v))
            {
                return Err(HaresError::Equipment(format!(
                    "generator {name} must be finite and within [0, 1]"
                )));
            }
        }
        // Validate legacy combined eta_thermal + eta_electric sum constraint.
        if let (Some(eta_e), Some(eta_t)) = (self.eta_electric, self.eta_thermal)
            && eta_e + eta_t > 1.0 + f64::EPSILON
        {
            return Err(HaresError::Equipment(
                "generator eta_electric + eta_thermal must not exceed 1.0".to_string(),
            ));
        }
        // Validate per-stream eta sum against eta_electric when per-stream fields are used.
        let per_stream_sum = self.eta_jacket_water.unwrap_or(0.0)
            + self.eta_lube_oil.unwrap_or(0.0)
            + self.eta_exhaust.unwrap_or(0.0);
        if per_stream_sum > 0.0
            && let Some(eta_e) = self.eta_electric
            && eta_e + per_stream_sum > 1.0 + f64::EPSILON
        {
            return Err(HaresError::Equipment(
                "generator eta_electric + per-stream heat recovery sum must not exceed 1.0"
                    .to_string(),
            ));
        }
        // Cross-check CHP thermal output against fluid port capacity.
        // When eta_thermal > 0 and a fluid loop is configured, the port must
        // be able to transport the peak thermal output at rated electric load.
        let eta_t = self.eta_thermal.unwrap_or(0.0);
        if eta_t > 0.0
            && let Some(loop_id) = self.loop_id
            && loop_id > 0
        {
            let flow = self.flow_rate_kg_s.unwrap_or(DEFAULT_FLOW_RATE_KG_S);
            if !flow.is_finite() || flow <= 0.0 {
                return Err(HaresError::Equipment(
                    "CHP flow_rate_kg_s must be finite and > 0 when CHP is enabled".to_string(),
                ));
            }
            let supply = self.supply_temp_c.unwrap_or(DEFAULT_SUPPLY_TEMP_C);
            let return_t = self.return_temp_c.unwrap_or(DEFAULT_RETURN_TEMP_C);
            let delta_t = supply - return_t;
            if delta_t <= 0.0 {
                return Err(HaresError::Equipment(
                    "CHP supply_temp_c must be greater than return_temp_c".to_string(),
                ));
            }
            let fluid_capacity_w = flow * CP_LIQUID_WATER_J_KG_K * delta_t;
            let rated_eta_e = self.eta_electric.unwrap_or(0.0);
            if rated_eta_e > 0.0 {
                let fuel_power_w = self.rated_power_w / rated_eta_e;
                let peak_thermal_w = fuel_power_w * eta_t;
                if fluid_capacity_w < peak_thermal_w * CHP_FLUID_CAPACITY_MARGIN {
                    return Err(HaresError::Equipment(format!(
                        "CHP fluid port cannot transport peak thermal output: \
                                 fluid capacity {:.0} W < peak thermal {:.0} W; \
                                 increase flow rate, widen ΔT, or both",
                        fluid_capacity_w, peak_thermal_w
                    )));
                }
            }
        }
        if let Some(ramp) = self.delta_w_per_s
            && (!ramp.is_finite() || ramp <= 0.0)
        {
            return Err(HaresError::Equipment(
                "generator delta_w_per_s must be finite and > 0".to_string(),
            ));
        }
        if let Some(efficiency_type) = self.efficiency_type.as_deref() {
            match efficiency_type {
                "constant" | "curve" | "quadratic" => {}
                _ => {
                    return Err(HaresError::Equipment(format!(
                        "unrecognised generator efficiency_type '{efficiency_type}'; \
                         expected one of: constant, curve, quadratic"
                    )));
                }
            }
        }
        if let Some(points) = self.efficiency_curve_points.as_deref() {
            EfficiencyModel::validate_curve_points(points)?;
        }
        if let Some(min_w) = self.capacity_min_w
            && (!min_w.is_finite() || min_w < 0.0 || min_w > self.rated_power_w)
        {
            return Err(HaresError::Equipment(
                "generator capacity_min_w must be finite, >= 0, and <= rated_power_w".to_string(),
            ));
        }
        if let Some(zone) = self.zone_id
            && zone == 0
        {
            return Err(HaresError::Equipment(
                "generator zone_id must be non-zero when provided".to_string(),
            ));
        }
        if let Some(inv_eff) = self.inverter_efficiency
            && (!inv_eff.is_finite() || inv_eff <= 0.0 || inv_eff > 1.0)
        {
            return Err(HaresError::Equipment(
                "generator inverter_efficiency must be finite and in (0, 1]".to_string(),
            ));
        }
        if let Some(st) = self.stack_temp_c
            && (!st.is_finite() || st < 0.0)
        {
            return Err(HaresError::Equipment(
                "generator stack_temp_c must be finite and >= 0".to_string(),
            ));
        }
        for (name, val) in [
            ("stack_cooler_r0", self.stack_cooler_r0),
            ("stack_cooler_r1", self.stack_cooler_r1),
            ("stack_cooler_r2", self.stack_cooler_r2),
            ("stack_cooler_r3", self.stack_cooler_r3),
        ] {
            if let Some(v) = val
                && !v.is_finite()
            {
                return Err(HaresError::Equipment(format!(
                    "generator {name} must be finite"
                )));
            }
        }
        if let Some(snt) = self.stack_nominal_temp_c
            && (!snt.is_finite() || snt < 0.0)
        {
            return Err(HaresError::Equipment(
                "generator stack_nominal_temp_c must be finite and >= 0".to_string(),
            ));
        }
        if let Some(hrmt) = self.heat_rec_max_temp_c
            && (!hrmt.is_finite() || hrmt <= 0.0)
        {
            return Err(HaresError::Equipment(
                "generator heat_rec_max_temp_c must be finite and > 0".to_string(),
            ));
        }
        if let Some(fraction) = self.no_load_fuel_fraction
            && (!fraction.is_finite() || !(0.0..=1.0).contains(&fraction))
        {
            return Err(HaresError::Equipment(
                "generator no_load_fuel_fraction must be finite and within [0, 1]".to_string(),
            ));
        }
        if let Some(fraction) = self.parasitic_fraction
            && (!fraction.is_finite() || !(0.0..1.0).contains(&fraction))
        {
            return Err(HaresError::Equipment(
                "generator parasitic_fraction must be finite and within [0, 1)".to_string(),
            ));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Config keys
// ---------------------------------------------------------------------------

#[cfg(test)]
use crate::config::{KEY_EQUIPMENT_ID, KEY_ZONE_ID};

#[cfg(test)]
const KEY_RATED_POWER_W: &str = "rated_power_w";
#[cfg(test)]
const KEY_CAPACITY_MIN_W: &str = "capacity_min_w";
#[cfg(test)]
const KEY_ETA_ELECTRIC: &str = "eta_electric";
#[cfg(test)]
const KEY_ETA_THERMAL: &str = "eta_thermal";
#[cfg(test)]
const KEY_ETA_JACKET_WATER: &str = "eta_jacket_water";
#[cfg(test)]
const KEY_ETA_LUBE_OIL: &str = "eta_lube_oil";
#[cfg(test)]
const KEY_ETA_EXHAUST: &str = "eta_exhaust";
#[cfg(test)]
const KEY_EFFICIENCY_TYPE: &str = "efficiency_type";
#[cfg(test)]
const KEY_DELTA_W_PER_S: &str = "delta_w_per_s";
#[cfg(test)]
const KEY_GRID_IMPORT_LIMIT_W: &str = "grid_import_limit_w";
#[cfg(test)]
const KEY_EXPORT_LIMIT_W: &str = "export_limit_w";
#[cfg(test)]
const KEY_LOOP_ID: &str = "loop_id";
#[cfg(test)]
const KEY_FLOW_RATE_KG_S: &str = "flow_rate_kg_s";
#[cfg(test)]
const KEY_SUPPLY_TEMP_C: &str = "supply_temp_c";
#[cfg(test)]
const KEY_RETURN_TEMP_C: &str = "return_temp_c";
#[cfg(test)]
const KEY_INVERTER_EFFICIENCY: &str = "inverter_efficiency";
#[cfg(test)]
const KEY_STACK_TEMP_C: &str = "stack_temp_c";
#[cfg(test)]
const KEY_STACK_COOLER_R0: &str = "stack_cooler_r0";
#[cfg(test)]
const KEY_STACK_COOLER_R1: &str = "stack_cooler_r1";
#[cfg(test)]
const KEY_STACK_COOLER_R2: &str = "stack_cooler_r2";
#[cfg(test)]
const KEY_STACK_COOLER_R3: &str = "stack_cooler_r3";
#[cfg(test)]
const KEY_STACK_NOMINAL_TEMP_C: &str = "stack_nominal_temp_c";
#[cfg(test)]
const KEY_HEAT_REC_MAX_TEMP_C: &str = "heat_rec_max_temp_c";
#[cfg(test)]
const KEY_NO_LOAD_FUEL_FRACTION: &str = "no_load_fuel_fraction";
#[cfg(test)]
const KEY_GRID_FORMING: &str = "grid_forming";
#[cfg(test)]
const KEY_STANDBY_MODE: &str = "standby_mode";
#[cfg(test)]
const KEY_PARASITIC_FRACTION: &str = "parasitic_fraction";

// ---------------------------------------------------------------------------
// Physical defaults
// ---------------------------------------------------------------------------

/// Typical spark-ignited natural gas generator electrical efficiency at rated load.
/// Generac/Briggs residential generators: 28–33% LHV; 30% is the midpoint.
const DEFAULT_ETA_ELECTRIC: f64 = 0.30;

/// Thermal recovery is disabled by default; set > 0.0 to activate CHP.
const DEFAULT_ETA_THERMAL: f64 = 0.0;

/// Engineering estimate: jacket water heat fraction at rated PLR.
/// EnergyPlus ERM 26.1 — Generators: Internal Combustion Engine: jacket fraction
/// is a manufacturer-supplied quadratic curve of PLR with no standard fixed value.
/// 0.30 is an engineering estimate consistent with typical IC engine heat rejection
/// at rated load; no primary-source measurement available for this field split.
const JACKET_FRACTION_OF_THERMAL: f64 = 0.30;

/// Engineering estimate: lube oil heat fraction at rated PLR.
/// EnergyPlus ERM 26.1 — Generators: Internal Combustion Engine: lube oil fraction
/// is a manufacturer-supplied quadratic curve of PLR with no standard fixed value.
/// 0.10 is an engineering estimate consistent with typical IC engine heat rejection
/// at rated load; no primary-source measurement available for this field split.
const LUBE_FRACTION_OF_THERMAL: f64 = 0.10;

/// Engineering estimate: exhaust heat fraction at rated PLR.
/// EnergyPlus ERM 26.1 — Generators: Internal Combustion Engine: exhaust fraction
/// is a manufacturer-supplied quadratic curve of PLR with no standard fixed value.
/// 0.60 is an engineering estimate consistent with typical IC engine heat rejection
/// at rated load; no primary-source measurement available for this field split.
const EXHAUST_FRACTION_OF_THERMAL: f64 = 0.60;

/// Conservative ramp rate for a residential-class reciprocating generator.
/// A 10 kW unit ramps to full load in ~10 s → 1 kW/s (1000 W/s).
/// OCHRE uses 0.1 kW/min (~0.0017 kW/s) which is unrealistically slow for
/// residential reciprocating units; we use W/s for finer-grained control.
const DEFAULT_DELTA_W_PER_S: f64 = 1000.0;

/// Default rated output power. 10 kW covers most North American whole-home loads.
const DEFAULT_RATED_POWER_W: f64 = 10_000.0;

/// Default grid import limit for self-consumption control.
/// 0.0 means the generator covers 100 % of load; set to a positive value to
/// allow some baseline import and reduce generator cycling.
const DEFAULT_GRID_IMPORT_LIMIT_W: f64 = 0.0;

/// Default export limit: no grid export is allowed.
/// Set > 0.0 to permit controlled islanding export.
const DEFAULT_EXPORT_LIMIT_W: f64 = 0.0;

/// Default CHP fluid loop flow rate (kg/s).
/// 0.1 kg/s ≈ 6 L/min, typical for a small jacket-water heat recovery loop.
const DEFAULT_FLOW_RATE_KG_S: f64 = 0.1;

/// Default CHP supply temperature (°C) at rated generator output.
const DEFAULT_SUPPLY_TEMP_C: f64 = 70.0;

/// Default CHP return temperature (°C) entering the heat exchanger.
const DEFAULT_RETURN_TEMP_C: f64 = 60.0;

/// Fluid port capacity margin: 5 % above theoretical peak thermal output.
/// Why: accounts for flow-rate/ΔT configuration granularity and floating-point
/// margin so that rounding at ~0.1 kg/s or ~1 °C resolution does not produce a
/// false-negative validation failure. Not a physical constant — an engineering
/// selection to keep config-time validation robust against real-world input
/// precision without over-provisioning the fluid loop unnecessarily.
const CHP_FLUID_CAPACITY_MARGIN: f64 = 0.95;

/// Engineering estimate: typical IC engine jacket water supply temperature (°C).
/// EnergyPlus ERM 26.1 — Generators: Internal Combustion Engine: jacket water
/// temperature emerges from PLR-dependent curves and the heat recovery loop model;
/// no standard fixed value exists. 90°C is a typical residential IC engine value.
const DEFAULT_SUPPLY_TEMP_JACKET_C: f64 = 90.0;

/// Engineering estimate: typical IC engine exhaust temperature at HX inlet (°C).
/// EnergyPlus ERM 26.1 — Generators: Internal Combustion Engine: exhaust temperature
/// is modelled via PLR-dependent exhaust gas temperature curves and NTU-effectiveness
/// HX; no standard fixed value exists. 450°C is a midpoint in the typical 400–500°C
/// range for IC engines.
const DEFAULT_SUPPLY_TEMP_EXHAUST_C: f64 = 450.0;

/// Default inverter efficiency for fuel cells: 95 % DC-to-AC.
/// Residential fuel cell inverters typically range 93–97 %.
/// EnergyPlus FuelCellElectricGenerator.cc:2112-2113 — constant inverter model.
const DEFAULT_INVERTER_EFFICIENCY: f64 = 0.95;

/// Default stack operating temperature for a residential PEMFC (°C).
/// PEM fuel cells operate at 60–80 °C; SOFCs run much hotter (600–1000 °C)
/// but residential units are typically PEM-based.
const DEFAULT_STACK_TEMP_C: f64 = 70.0;

/// Default stack cooler polynomial coefficient r0.
/// At nominal temperature, ~20 % of DC power is rejected as stack heat.
const DEFAULT_STACK_COOLER_R0: f64 = 0.20;

/// Default stack cooler polynomial coefficient r1 (1/°C).
/// At default 0.0, there is no temperature offset sensitivity.
const DEFAULT_STACK_COOLER_R1: f64 = 0.0;

/// Default stack cooler polynomial coefficient r2 (1/W).
const DEFAULT_STACK_COOLER_R2: f64 = 0.0;

/// Default stack cooler polynomial coefficient r3 (1/W²).
const DEFAULT_STACK_COOLER_R3: f64 = 0.0;

/// Default stack cooler nominal temperature (°C).
/// Matches the default operating temperature.
const DEFAULT_STACK_NOMINAL_TEMP_C: f64 = 70.0;

const IDLE_W_THRESHOLD: f64 = 1e-3;

/// Fuel consumption at no-load idle as a fraction of full-load fuel rate.
/// Generac Guardian 22 kW: ~56% (180k BTU/hr idle / 320k BTU/hr full).
/// Kohler 20RESCL: ~40–45%. 0.40 is a conservative midpoint.
/// Default per vendor spec sheets for residential standby generators.
const DEFAULT_NO_LOAD_FUEL_FRACTION: f64 = 0.40;

/// Compute stack cooler heat removal using the EnergyPlus polynomial.
///
/// EnergyPlus FuelCellElectricGenerator.cc:1859-1865:
///   qs_cool = (r0 + r1*(Tstack - Tnom)) * (1 + r2*Pel + r3*Pel²) * Pel
///
/// All inputs must be in SI: Pel (W), temperatures (°C). r0 dimensionless,
/// r1 (1/°C), r2 (1/W), r3 (1/W²) — matching EnergyPlus source convention.
/// Returns stack cooler heat in W.
fn compute_stack_cooler_heat(
    pel_w: f64,
    tstack_c: f64,
    tnom_c: f64,
    r0: f64,
    r1: f64,
    r2: f64,
    r3: f64,
) -> f64 {
    let dt = tstack_c - tnom_c;
    let temp_factor = r0 + r1 * dt;
    // `fuel_curve_power_factor` is the stack-cooler polynomial's power-scaling
    // term, NOT the electrical power factor. Renamed to avoid confusion with
    // reactive-power / PF work elsewhere in the codebase.
    let fuel_curve_power_factor = 1.0 + r2 * pel_w + r3 * pel_w * pel_w;
    (temp_factor * fuel_curve_power_factor * pel_w).max(0.0)
}

/// Resolve the per-stream heat recovery efficiencies from config.
///
/// When per-stream fields (`eta_jacket_water` / `eta_lube_oil` / `eta_exhaust`) are
/// present, use them directly. When only legacy `eta_thermal` is provided, distribute it
/// using engineering-estimate split fractions: jacket ~30 %, lube ~10 %, exhaust ~60 %.
///
/// EnergyPlus uses PLR-dependent curves for per-stream heat recovery, not fixed
/// fractions (ICEngineElectricGenerator.cc:596–649).
///
/// Returns `(eta_jacket_water, eta_lube_oil, eta_exhaust)`.
fn resolve_heat_recovery_etas(config: &Option<&GeneratorConfig>) -> (f64, f64, f64) {
    let cfg = match config {
        Some(c) => c,
        None => return (0.0, 0.0, 0.0),
    };

    // When any per-stream field is explicitly set, use per-stream values.
    let any_per_stream =
        cfg.eta_jacket_water.is_some() || cfg.eta_lube_oil.is_some() || cfg.eta_exhaust.is_some();
    if any_per_stream {
        return (
            cfg.eta_jacket_water.unwrap_or(0.0),
            cfg.eta_lube_oil.unwrap_or(0.0),
            cfg.eta_exhaust.unwrap_or(0.0),
        );
    }

    // Legacy path: distribute eta_thermal using engineering-estimate split fractions.
    let eta_thermal = cfg.eta_thermal.unwrap_or(DEFAULT_ETA_THERMAL);
    if eta_thermal > 0.0 {
        (
            eta_thermal * JACKET_FRACTION_OF_THERMAL,
            eta_thermal * LUBE_FRACTION_OF_THERMAL,
            eta_thermal * EXHAUST_FRACTION_OF_THERMAL,
        )
    } else {
        (0.0, 0.0, 0.0)
    }
}

// ---------------------------------------------------------------------------
// EfficiencyModel -- separated concern for computing load-dependent efficiency
// ---------------------------------------------------------------------------

/// Load-dependent electrical efficiency model.
///
/// Matches OCHRE's three efficiency types:
///   - `Constant`: fixed efficiency at all loads (default for gas generators)
///   - `Curve`: piecewise-linear interpolation from (capacity_ratio, efficiency_ratio) pairs
///   - `Quadratic`: analytical curve from Vishwanathan et al. (2018), default for fuel cells
///
/// OCHRE reference: `Generator.calculate_efficiency()`, lines 148-171.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum EfficiencyModel {
    /// Fixed efficiency at all output levels.
    Constant { rated: f64 },
    /// Piecewise-linear curve: efficiency = rated * interp(capacity_ratio → efficiency_ratio).
    /// Points must be sorted by capacity_ratio ascending, first point at 0.0.
    Curve { rated: f64, points: Vec<(f64, f64)> },
    /// Quadratic curve from Vishwanathan et al. (2018):
    ///   eff = rated * (-0.5 * cr² + 1.5 * cr)
    /// where cr = |P_electric| / capacity.
    /// Reference: Appl Energy, <https://doi.org/10.1016/j.apenergy.2018.06.013>
    ///
    /// Note: OCHRE has a bug at line 169: `return min(eff, 0.001)` should be
    /// `max(eff, 0.001)`. We use `max` here for correct clamping.
    Quadratic { rated: f64 },
}

impl EfficiencyModel {
    /// Evaluate efficiency at a given capacity ratio (0.0 to 1.0).
    /// Returns 0.0 when capacity_ratio is zero (equipment off).
    pub fn evaluate(&self, capacity_ratio: f64) -> f64 {
        if capacity_ratio.abs() < f64::EPSILON {
            return 0.0;
        }
        let cr = capacity_ratio.clamp(0.0, 1.0);
        match self {
            Self::Constant { rated } => *rated,
            Self::Curve { rated, points } => {
                let eff_ratio = Self::interpolate_curve(points, cr);
                rated * eff_ratio
            }
            Self::Quadratic { rated } => {
                // Vishwanathan (2018): eff = rated * (-0.5 * cr^2 + 1.5 * cr)
                let eff = rated * (-0.5 * cr * cr + 1.5 * cr);
                // Floor matches OCHRE Generator.py line 169 (fixing the min/max typo there).
                eff.max(0.001) // must be positive
            }
        }
    }

    /// Piecewise-linear interpolation on sorted (x, y) points.
    fn interpolate_curve(points: &[(f64, f64)], x: f64) -> f64 {
        if points.is_empty() {
            return 1.0;
        }
        if points.len() == 1 {
            return points[0].1;
        }
        if x <= points[0].0 {
            return points[0].1;
        }
        let last = points.len() - 1;
        if x >= points[last].0 {
            return points[last].1;
        }
        for i in 0..last {
            let (x0, y0) = points[i];
            let (x1, y1) = points[i + 1];
            if x <= x1 {
                let span = x1 - x0;
                if span.abs() < f64::EPSILON {
                    return y0;
                }
                let t = (x - x0) / span;
                return y0 + t * (y1 - y0);
            }
        }
        points[last].1
    }

    fn rated(&self) -> f64 {
        match self {
            Self::Constant { rated } | Self::Curve { rated, .. } | Self::Quadratic { rated } => {
                *rated
            }
        }
    }

    /// Validate the model parameters.
    fn validate(&self) -> Result<(), HaresError> {
        let rated = self.rated();
        if !rated.is_finite() || rated <= 0.0 || rated > 1.0 {
            return Err(HaresError::Equipment(
                "generator eta_electric must be in (0, 1]".to_string(),
            ));
        }
        if let Self::Curve { points, .. } = self {
            Self::validate_curve_pairs(points)?;
        }
        Ok(())
    }

    fn validate_curve_points(points: &[GeneratorEfficiencyCurvePoint]) -> Result<(), HaresError> {
        if points.len() < 2 {
            return Err(HaresError::Equipment(
                "generator efficiency curve requires at least 2 points".to_string(),
            ));
        }
        for point in points {
            if !point.capacity_ratio.is_finite() || !(0.0..=1.0).contains(&point.capacity_ratio) {
                return Err(HaresError::Equipment(
                    "generator efficiency curve capacity_ratio must be finite and within [0, 1]"
                        .to_string(),
                ));
            }
            if !point.efficiency_ratio.is_finite() || point.efficiency_ratio < 0.0 {
                return Err(HaresError::Equipment(
                    "generator efficiency curve efficiency_ratio must be finite and >= 0"
                        .to_string(),
                ));
            }
        }
        for window in points.windows(2) {
            if window[1].capacity_ratio <= window[0].capacity_ratio {
                return Err(HaresError::Equipment(
                    "generator efficiency curve points must be strictly increasing by capacity_ratio"
                        .to_string(),
                ));
            }
        }
        Ok(())
    }

    fn validate_curve_pairs(points: &[(f64, f64)]) -> Result<(), HaresError> {
        let typed_points = points
            .iter()
            .map(
                |(capacity_ratio, efficiency_ratio)| GeneratorEfficiencyCurvePoint {
                    capacity_ratio: *capacity_ratio,
                    efficiency_ratio: *efficiency_ratio,
                },
            )
            .collect::<Vec<_>>();
        Self::validate_curve_points(&typed_points)
    }

    fn curve_pairs(points: &[GeneratorEfficiencyCurvePoint]) -> Vec<(f64, f64)> {
        points
            .iter()
            .map(|point| (point.capacity_ratio, point.efficiency_ratio))
            .collect()
    }

    /// Build from the typed generator config.
    fn from_typed_config(
        config: &GeneratorConfig,
        kind: GeneratorKind,
    ) -> Result<Self, HaresError> {
        let rated = config.eta_electric.unwrap_or(DEFAULT_ETA_ELECTRIC);
        let eff_type = config
            .efficiency_type
            .as_deref()
            .unwrap_or(kind.default_efficiency_type());
        match eff_type {
            "curve" => {
                let points = config
                    .efficiency_curve_points
                    .as_deref()
                    .map(Self::curve_pairs);
                let Some(points) = points else {
                    return Err(HaresError::Equipment(
                        "generator declares curve efficiency without points; \
                         the shipped defaults curve is injected at parse and a \
                         curve configuration must carry explicit points"
                            .into(),
                    ));
                };
                Ok(Self::Curve { rated, points })
            }
            "quadratic" => Ok(Self::Quadratic { rated }),
            "constant" => Ok(Self::Constant { rated }),
            _ => Err(HaresError::Equipment(format!(
                "unrecognised generator efficiency_type '{eff_type}'; \
                 expected one of: constant, curve, quadratic"
            ))),
        }
    }
}

// ---------------------------------------------------------------------------
// GeneratorKind
// ---------------------------------------------------------------------------

/// Variant tag — used for labelling, default efficiency type, and fuel-cell-specific physics branching.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GeneratorKind {
    GasGenerator,
    FuelCell,
}

impl GeneratorKind {
    fn equipment_type(self) -> &'static str {
        match self {
            Self::GasGenerator => "Gas Generator",
            Self::FuelCell => "Gas Fuel Cell",
        }
    }

    /// Default efficiency type.
    /// Gas generators use the 6-point piecewise-linear curve;
    /// fuel cells use curve (quadratic is an alternative for fuel cells).
    fn default_efficiency_type(self) -> &'static str {
        match self {
            Self::GasGenerator => "curve",
            Self::FuelCell => "curve",
        }
    }
}

// ---------------------------------------------------------------------------
// Checkpoint
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
struct GeneratorCheckpoint {
    current_power_w: f64,
    mode: OperatingMode,
    power_setpoint_w: Option<f64>,
    self_consumption_enabled: bool,
}

// ---------------------------------------------------------------------------
// Generator struct
// ---------------------------------------------------------------------------

pub struct Generator {
    descriptor: EquipmentDescriptor,
    ports: Vec<PortDeclaration>,
    telemetry: Telemetry,
    core_output: CoreOutput,
    kind: GeneratorKind,

    // Static config
    rated_power_w: f64,
    /// Minimum operating power for self-consumption mode (kW).
    /// Generator will not run below this level; it shuts off instead.
    /// OCHRE: `capacity_min` parameter.
    capacity_min_w: Option<f64>,
    efficiency: EfficiencyModel,
    /// Whether the efficiency curve points were loaded from a data file
    /// (`true`) or the hardcoded default (`false`). Used for diagnotic
    /// observability — no behavioural effect.
    curve_from_file: bool,
    /// Thermal recovery efficiency; 0.0 means no CHP.
    eta_thermal: f64,
    /// Per-stream heat recovery fractions.
    /// EnergyPlus ICEngineElectricGenerator.cc:596–649.
    eta_jacket_water: f64,
    eta_lube_oil: f64,
    eta_exhaust: f64,
    /// Maximum output-power change per second (kW/s).
    delta_w_per_s: f64,
    grid_import_limit_w: f64,
    export_limit_w: f64,
    /// The site coordinator's ephemeral total-output cap for this step (W,
    /// positive; `+inf` when uncapped): the remaining generation the site can
    /// accept before its net export reaches the declared limit, including the
    /// load the generator may serve. Composed with the generator's own
    /// control by `min` without mutating it. Ephemeral runtime scratch, never
    /// checkpointed.
    site_export_allowance_w: f64,
    /// The site coordinator's ZIP-adjusted local net for this step (W), or
    /// `None` to read the live port net. See
    /// [`EquipmentSiteExportAllowances::local_net_w`]. Ephemeral runtime
    /// scratch, never checkpointed.
    local_net_w: Option<f64>,

    // CHP fluid port (active when eta_thermal > 0.0 and loop_id is configured)
    chp_loop_id: Option<LoopId>,
    flow_rate_kg_s: f64,
    supply_temp_c: f64,
    return_temp_c: f64,
    /// Jacket water supply temperature (°C) for telemetry. ~90°C typical.
    supply_temp_jacket_c: f64,
    /// Exhaust heat exchanger supply temperature (°C) for telemetry. ~400–500°C typical.
    supply_temp_exhaust_c: f64,

    // Fuel-cell-specific physics (ignored for combustion generators)
    /// DC-to-AC inverter efficiency [0, 1]. 1.0 for combustion generators
    /// (no inverter). Default 0.95 for fuel cells.
    inverter_efficiency: f64,
    /// Stack operating temperature (°C).
    stack_temp_c: f64,
    /// Stack cooler polynomial coefficients r0..r3.
    /// EnergyPlus FuelCellElectricGenerator.cc:1862:
    ///   qs_cool = (r0 + r1*(Tstack - Tnom)) * (1 + r2*Pel + r3*Pel²) * Pel
    stack_cooler_r0: f64,
    stack_cooler_r1: f64,
    stack_cooler_r2: f64,
    stack_cooler_r3: f64,
    stack_nominal_temp_c: f64,

    /// Maximum heat recovery fluid temperature (°C). None = no capping.
    heat_rec_max_temp_c: Option<f64>,

    /// Fuel consumption at no-load idle, as a fraction of full-load fuel rate.
    /// Residential standby generators: 0.30–0.50 per vendor spec sheets.
    no_load_fuel_fraction: f64,
    grid_forming: bool,
    standby_mode: bool,
    /// Parasitic electrical load as a fraction of gross output [0.0, 1.0].
    /// Deducted from gross output before the electrical port write. See
    /// `GeneratorConfig::parasitic_fraction`.
    parasitic_fraction: f64,

    // Dynamic state
    current_power_w: f64,
    mode: OperatingMode,
    power_setpoint_w: Option<f64>,
    /// When false, generator is locked off regardless of net load.
    /// Set via `SelfConsumption { enabled: false }`.
    self_consumption_enabled: bool,
    telemetry_caches: GeneratorTelemetryCaches,
}

/// Slot caches for the generator's per-step telemetry writes, so a
/// steady-state step resolves each dense slot without hashing its key. A
/// schema change (re-init or restore) refreshes a cache in place. Combustion
/// generators and fuel cells share the struct; each instance owns its own
/// caches.
#[derive(Debug, Default)]
struct GeneratorTelemetryCaches {
    electric_output_kw: TelemetrySlotCache,
    parasitic_kw: TelemetrySlotCache,
    fuel_input_w: TelemetrySlotCache,
    fuel_idle_w: TelemetrySlotCache,
    fuel_load_w: TelemetrySlotCache,
    eta_electric: TelemetrySlotCache,
    ramp_limited: TelemetrySlotCache,
    thermal_power_delivered_w: TelemetrySlotCache,
    thermal_available_w: TelemetrySlotCache,
    thermal_output_w: TelemetrySlotCache,
    heat_rec_ratio: TelemetrySlotCache,
    flue_loss_w: TelemetrySlotCache,
    jacket_water_w: TelemetrySlotCache,
    lube_oil_w: TelemetrySlotCache,
    exhaust_water_w: TelemetrySlotCache,
    loop_return_temp_c: TelemetrySlotCache,
    supply_temp_jacket_c: TelemetrySlotCache,
    supply_temp_exhaust_c: TelemetrySlotCache,
    fuel_cell_dc_kw: TelemetrySlotCache,
    fuel_cell_inverter_loss_w: TelemetrySlotCache,
    fuel_cell_stack_heat_w: TelemetrySlotCache,
}

impl Generator {
    #[must_use]
    pub fn new(config: EquipmentConfig, kind: GeneratorKind) -> Self {
        let typed = config.typed::<GeneratorConfig>().ok();
        let equipment_id = crate::config::constructor_equipment_id(&config);
        let zone = typed.as_ref().and_then(|c| c.zone_id).map(ZoneId);
        let fuel = typed
            .as_ref()
            .and_then(|c| c.fuel_type)
            .unwrap_or(FuelType::Gas);
        let eta_thermal = typed
            .as_ref()
            .and_then(|c| c.eta_thermal)
            .unwrap_or(DEFAULT_ETA_THERMAL);
        let (eta_jacket_water, eta_lube_oil, eta_exhaust) =
            resolve_heat_recovery_etas(&typed.as_ref());
        let has_thermal = eta_jacket_water > 0.0 || eta_lube_oil > 0.0 || eta_exhaust > 0.0;
        let loop_raw = typed.as_ref().and_then(|c| c.loop_id).map(LoopId);
        let chp_loop_id = if has_thermal {
            loop_raw.filter(|lid| lid.0 != 0)
        } else {
            None
        };

        let mut ports = vec![PortDeclaration::electrical(), PortDeclaration::fuel()];
        if let Some(z) = zone {
            ports.push(PortDeclaration::thermal(z));
        }
        if let Some(lid) = chp_loop_id {
            ports.push(PortDeclaration::fluid(lid, FluidType::Water));
        }

        let has_chp = has_thermal;
        let descriptor = EquipmentDescriptor {
            id: EquipmentId(equipment_id),
            name: config.name.clone(),
            end_use: EndUse::GENERATOR,
            equipment_type: Cow::Borrowed(kind.equipment_type()),
            zone,
            fuel,
            stage: ExecutionStage::Electrical,
            control_capabilities: ControlCapabilities::POWER_SETPOINT
                | ControlCapabilities::MODE_OVERRIDE
                | ControlCapabilities::SELF_CONSUMPTION,
            core_capabilities: CoreCapabilities::ELECTRIC
                | CoreCapabilities::FUEL
                | CoreCapabilities::HAS_MODE,
            telemetry_fields: generator_telemetry_fields(has_chp, kind == GeneratorKind::FuelCell),
            zone_type: None,
        };

        let efficiency = typed.as_ref().map_or_else(
            || EfficiencyModel::Constant {
                rated: DEFAULT_ETA_ELECTRIC,
            },
            |c| match EfficiencyModel::from_typed_config(c, kind) {
                Ok(model) => model,
                Err(e) => {
                    tracing::warn!("{e}: falling back to constant efficiency");
                    EfficiencyModel::Constant {
                        rated: DEFAULT_ETA_ELECTRIC,
                    }
                }
            },
        );

        let curve_from_file = typed
            .as_ref()
            .and_then(|c| c.efficiency_curve_points.as_ref())
            .is_some();

        Self {
            descriptor,
            ports,
            telemetry: default_telemetry(has_chp, kind == GeneratorKind::FuelCell),
            core_output: CoreOutput::default(),
            kind,
            // The config enters in W (SI); the generator works in SI too.
            rated_power_w: typed
                .as_ref()
                .map(|c| c.rated_power_w)
                .unwrap_or(DEFAULT_RATED_POWER_W),
            capacity_min_w: typed.as_ref().and_then(|c| c.capacity_min_w),
            efficiency,
            curve_from_file,
            eta_thermal,
            eta_jacket_water,
            eta_lube_oil,
            eta_exhaust,
            delta_w_per_s: typed
                .as_ref()
                .and_then(|c| c.delta_w_per_s)
                .unwrap_or(DEFAULT_DELTA_W_PER_S),
            grid_import_limit_w: typed
                .as_ref()
                .and_then(|c| c.grid_import_limit_w)
                .unwrap_or(DEFAULT_GRID_IMPORT_LIMIT_W),
            export_limit_w: typed
                .as_ref()
                .and_then(|c| c.export_limit_w)
                .unwrap_or(DEFAULT_EXPORT_LIMIT_W),
            site_export_allowance_w: f64::INFINITY,
            local_net_w: None,
            chp_loop_id,
            flow_rate_kg_s: typed
                .as_ref()
                .and_then(|c| c.flow_rate_kg_s)
                .unwrap_or(DEFAULT_FLOW_RATE_KG_S),
            supply_temp_c: typed
                .as_ref()
                .and_then(|c| c.supply_temp_c)
                .unwrap_or(DEFAULT_SUPPLY_TEMP_C),
            return_temp_c: typed
                .as_ref()
                .and_then(|c| c.return_temp_c)
                .unwrap_or(DEFAULT_RETURN_TEMP_C),
            supply_temp_jacket_c: DEFAULT_SUPPLY_TEMP_JACKET_C,
            supply_temp_exhaust_c: DEFAULT_SUPPLY_TEMP_EXHAUST_C,
            inverter_efficiency: typed
                .as_ref()
                .and_then(|c| c.inverter_efficiency)
                .unwrap_or(if kind == GeneratorKind::FuelCell {
                    DEFAULT_INVERTER_EFFICIENCY
                } else {
                    1.0
                }),
            stack_temp_c: typed
                .as_ref()
                .and_then(|c| c.stack_temp_c)
                .unwrap_or(DEFAULT_STACK_TEMP_C),
            stack_cooler_r0: typed
                .as_ref()
                .and_then(|c| c.stack_cooler_r0)
                .unwrap_or(DEFAULT_STACK_COOLER_R0),
            stack_cooler_r1: typed
                .as_ref()
                .and_then(|c| c.stack_cooler_r1)
                .unwrap_or(DEFAULT_STACK_COOLER_R1),
            stack_cooler_r2: typed
                .as_ref()
                .and_then(|c| c.stack_cooler_r2)
                .unwrap_or(DEFAULT_STACK_COOLER_R2),
            stack_cooler_r3: typed
                .as_ref()
                .and_then(|c| c.stack_cooler_r3)
                .unwrap_or(DEFAULT_STACK_COOLER_R3),
            stack_nominal_temp_c: typed
                .as_ref()
                .and_then(|c| c.stack_nominal_temp_c)
                .unwrap_or(DEFAULT_STACK_NOMINAL_TEMP_C),
            heat_rec_max_temp_c: typed.as_ref().and_then(|c| c.heat_rec_max_temp_c),
            no_load_fuel_fraction: typed
                .as_ref()
                .and_then(|c| c.no_load_fuel_fraction)
                .unwrap_or(DEFAULT_NO_LOAD_FUEL_FRACTION),
            grid_forming: typed.as_ref().and_then(|c| c.grid_forming).unwrap_or(true),
            standby_mode: typed.as_ref().and_then(|c| c.standby_mode).unwrap_or(false),
            parasitic_fraction: typed
                .as_ref()
                .and_then(|c| c.parasitic_fraction)
                .unwrap_or(0.0),
            current_power_w: 0.0,
            mode: OperatingMode::Off,
            power_setpoint_w: None,
            self_consumption_enabled: true,
            telemetry_caches: GeneratorTelemetryCaches::default(),
        }
    }

    /// Clamp `target_w` to enforce the ramp-rate limit on power increases.
    ///
    /// OCHRE Generator.py:129 -- ramp rate only constrains increasing generation.
    /// Shutdown and power reduction are instantaneous.
    fn apply_ramp_limit(&self, target_w: f64, dt_s: f64) -> f64 {
        let delta = target_w - self.current_power_w;
        let clamped_delta = if delta > 0.0 {
            delta.min(self.delta_w_per_s * dt_s)
        } else {
            delta // no ramp limit on decrease
        };
        (self.current_power_w + clamped_delta).clamp(0.0, self.max_ac_w())
    }

    /// Maximum grid-visible AC output (kW), accounting for inverter losses for fuel cells.
    fn max_ac_w(&self) -> f64 {
        if self.kind == GeneratorKind::FuelCell {
            self.rated_power_w * self.inverter_efficiency
        } else {
            self.rated_power_w
        }
    }

    /// Convert a grid-visible net output target into the gross generator
    /// output required after its parasitic electrical load.
    fn gross_output_for_net_w(&self, net_w: f64) -> f64 {
        if self.parasitic_fraction > 0.0 {
            net_w / (1.0 - self.parasitic_fraction)
        } else {
            net_w
        }
    }

    /// Determine the unconstrained target power before ramp-rate limiting.
    ///
    /// Priority 1: standby suppression (standby_mode && no outage → 0).
    /// Priority 2: explicit power setpoint.
    /// Priority 3: self-consumption controller (OCHRE `update_internal_control` equivalent).
    ///
    /// Self-consumption formula (matches OCHRE lines 108-116):
    ///   desired_import = clamp(net_load, -export_limit, import_limit)
    ///   target_generation = net_load - desired_import
    ///
    /// When `capacity_min_w` is set, generator will not operate below that level;
    /// it shuts off instead (OCHRE `get_power_limits` min operating power).
    /// This check is applied after resolving the target regardless of source.
    fn determine_target_w(&self, net_load_w: f64, grid_outage: bool) -> f64 {
        // Standby mode: suppress dispatch when utility is alive.
        if self.standby_mode && !grid_outage {
            return 0.0;
        }
        let max_ac = self.max_ac_w();
        let raw = if let Some(sp) = self.power_setpoint_w {
            sp.clamp(0.0, max_ac)
        } else if !self.self_consumption_enabled {
            // SelfConsumption disabled: generator is locked off unless an
            // explicit PowerSetpoint is active.
            0.0
        } else {
            // Self-consumption: match OCHRE formula exactly.
            // desired_import = clamp(net_load, -export_limit, import_limit)
            // target = net_load - desired_import
            let desired_import = net_load_w
                .min(self.grid_import_limit_w)
                .max(-self.export_limit_w);
            self.gross_output_for_net_w((net_load_w - desired_import).clamp(0.0, max_ac))
                .clamp(0.0, max_ac)
        };

        // Enforce minimum operating power regardless of control source.
        // OCHRE Generator.py get_power_limits line 136-138: max_power = -capacity_min,
        // which in OCHRE's negative-generation convention means the generator must
        // produce at least capacity_min when it is on. Values between 0 and capacity_min
        // are clamped UP to capacity_min; a request of exactly 0 keeps the generator off.
        if let Some(min_w) = self.capacity_min_w
            && raw > 0.0
            && raw < min_w
        {
            return min_w;
        }
        raw
    }

    fn init_typed(&mut self, config: &EquipmentConfig) -> crate::Result<()> {
        let c = config.require_typed::<GeneratorConfig>("Generator")?;
        c.validate()?;

        // The fuel is the input's stated fuel: no generator runs as Gas
        // because its config named none (the constructor's pre-init
        // placeholder never survives init).
        let fuel = c.fuel_type.ok_or_else(|| {
            HaresError::Equipment(format!(
                "Generator '{}': its config names no fuel_type; a generator's fuel \
                 must come from its input (HPXML FuelType or the config), never a \
                 Gas fallback",
                self.descriptor.name
            ))
        })?;
        self.descriptor.fuel = fuel;
        // Preserve-when-absent: an absent `equipment_id` key keeps the
        // descriptor's existing (assembly-injected) identity instead of
        // clobbering it — `None` from the tri-state reader means "not
        // configured here", not "unassigned".
        if let Some(id) = crate::config::equipment_id_from_config(config)? {
            self.descriptor.id = EquipmentId(id);
        }
        self.descriptor.zone = c.zone_id.map(ZoneId);
        self.rated_power_w = c.rated_power_w;
        self.capacity_min_w = c.capacity_min_w;
        self.eta_thermal = c.eta_thermal.unwrap_or(self.eta_thermal);
        let (eta_jacket_water, eta_lube_oil, eta_exhaust) = resolve_heat_recovery_etas(&Some(&c));
        self.eta_jacket_water = eta_jacket_water;
        self.eta_lube_oil = eta_lube_oil;
        self.eta_exhaust = eta_exhaust;
        self.delta_w_per_s = c.delta_w_per_s.unwrap_or(self.delta_w_per_s);
        self.grid_import_limit_w = c.grid_import_limit_w.unwrap_or(self.grid_import_limit_w);
        self.export_limit_w = c.export_limit_w.unwrap_or(self.export_limit_w);
        // Re-initialization drops any coordinated-site scratch from a prior
        // step; it is per-step runtime state, never config.
        self.site_export_allowance_w = f64::INFINITY;
        self.local_net_w = None;
        self.flow_rate_kg_s = c.flow_rate_kg_s.unwrap_or(self.flow_rate_kg_s);
        self.supply_temp_c = c.supply_temp_c.unwrap_or(self.supply_temp_c);
        self.return_temp_c = c.return_temp_c.unwrap_or(self.return_temp_c);
        self.inverter_efficiency =
            c.inverter_efficiency
                .unwrap_or(if self.kind == GeneratorKind::FuelCell {
                    DEFAULT_INVERTER_EFFICIENCY
                } else {
                    1.0
                });
        self.stack_temp_c = c.stack_temp_c.unwrap_or(self.stack_temp_c);
        self.stack_cooler_r0 = c.stack_cooler_r0.unwrap_or(self.stack_cooler_r0);
        self.stack_cooler_r1 = c.stack_cooler_r1.unwrap_or(self.stack_cooler_r1);
        self.stack_cooler_r2 = c.stack_cooler_r2.unwrap_or(self.stack_cooler_r2);
        self.stack_cooler_r3 = c.stack_cooler_r3.unwrap_or(self.stack_cooler_r3);
        self.stack_nominal_temp_c = c.stack_nominal_temp_c.unwrap_or(self.stack_nominal_temp_c);
        self.heat_rec_max_temp_c = c.heat_rec_max_temp_c;
        self.no_load_fuel_fraction = c
            .no_load_fuel_fraction
            .unwrap_or(DEFAULT_NO_LOAD_FUEL_FRACTION);
        self.grid_forming = c.grid_forming.unwrap_or(true);
        self.standby_mode = c.standby_mode.unwrap_or(false);
        self.parasitic_fraction = c.parasitic_fraction.unwrap_or(0.0);

        self.efficiency = EfficiencyModel::from_typed_config(&c, self.kind)?;
        self.efficiency.validate()?;
        self.curve_from_file = c.efficiency_curve_points.is_some();

        // Re-init replaces the CHP wiring, including removing a formerly
        // configured loop when the new config has no CHP fluid connection.
        self.chp_loop_id = None;
        if (self.eta_jacket_water > 0.0 || self.eta_lube_oil > 0.0 || self.eta_exhaust > 0.0)
            && let Some(lid) = c.loop_id
        {
            if lid == 0 {
                return Err(HaresError::Equipment(
                    "generator CHP fluid loop_id must be non-zero".to_string(),
                ));
            }
            self.chp_loop_id = Some(LoopId(lid));
        }
        let mut ports = vec![PortDeclaration::electrical(), PortDeclaration::fuel()];
        if let Some(zone) = self.descriptor.zone {
            ports.push(PortDeclaration::thermal(zone));
        }
        if let Some(loop_id) = self.chp_loop_id {
            ports.push(PortDeclaration::fluid(loop_id, FluidType::Water));
        }
        self.ports = ports;

        self.current_power_w = 0.0;
        self.mode = OperatingMode::Off;
        self.power_setpoint_w = None;
        self.self_consumption_enabled = true;

        let has_chp =
            self.eta_jacket_water > 0.0 || self.eta_lube_oil > 0.0 || self.eta_exhaust > 0.0;
        self.descriptor.telemetry_fields =
            generator_telemetry_fields(has_chp, self.kind == GeneratorKind::FuelCell);
        self.telemetry = default_telemetry(has_chp, self.kind == GeneratorKind::FuelCell);
        self.telemetry
            .set(tk::ETA_ELECTRIC, self.efficiency.rated());
        self.core_output = CoreOutput::default();

        Ok(())
    }
}

impl Equipment for Generator {
    fn writes_only_declared_ports(&self) -> bool {
        true
    }

    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        vec![hares_types::ResolvedParameter::new(
            "rated_power_w",
            self.rated_power_w,
            hares_types::Unit::Watt,
        )]
    }

    fn descriptor(&self) -> &EquipmentDescriptor {
        &self.descriptor
    }

    fn ports(&self) -> &[PortDeclaration] {
        &self.ports
    }

    fn init(&mut self, config: &EquipmentConfig, _env: &EnvironmentState) -> crate::Result<()> {
        self.init_typed(config)?;
        crate::config::stamp_electrical_bus(&mut self.ports, config)?;
        Ok(())
    }

    fn set_site_export_allowances(
        &mut self,
        allowances: EquipmentSiteExportAllowances,
    ) -> crate::Result<()> {
        let budget_w = allowances.max_ac_export_w;
        if budget_w.is_nan() || budget_w < 0.0 {
            return Err(HaresError::Control(format!(
                "generator site export allowance must be non-negative or +inf, got {budget_w}"
            )));
        }
        if let Some(local_net_w) = allowances.local_net_w
            && !local_net_w.is_finite()
        {
            return Err(HaresError::Control(format!(
                "generator site local net must be finite, got {local_net_w}"
            )));
        }
        self.site_export_allowance_w = budget_w;
        self.local_net_w = allowances.local_net_w;
        Ok(())
    }

    fn is_island_source_capable(&self) -> bool {
        self.rated_power_w > 0.0 && self.grid_forming
    }

    fn available_island_discharge_w(
        &self,
        _env: &EnvironmentState,
        dt: std::time::Duration,
    ) -> Option<f64> {
        // A self-consumption generator follows the island net, but this
        // step's ramp and parasitic load narrow the AC power it can deliver.
        // A generator has no bypass mode, so the environment does not
        // change its capability.
        if !self.island_source_available()
            || !self.self_consumption_enabled
            || self.power_setpoint_w.is_some()
        {
            return None;
        }
        let gross_w =
            (self.current_power_w + self.delta_w_per_s * dt.as_secs_f64()).min(self.max_ac_w());
        Some(gross_w * (1.0 - self.parasitic_fraction))
    }

    fn island_source_available(&self) -> bool {
        // A generator islands the home whenever it is grid-forming AND
        // enabled: either self-consumption control is active (it will pick
        // up the house load — a utility outage is precisely when it runs)
        // or an explicit positive setpoint commands output. Fuel supply is
        // modeled as unlimited (no on-site tank model), so availability does
        // not deplete. A standby-mode generator reports available during
        // normal operation because islanding is its entire purpose.
        self.rated_power_w > 0.0
            && self.grid_forming
            && (self.self_consumption_enabled
                || self.power_setpoint_w.unwrap_or(0.0) > IDLE_W_THRESHOLD)
    }

    fn update_control(&mut self, _env: &EnvironmentState) -> OperatingMode {
        // Derive a provisional mode from the pending setpoint or current output
        // so callers see an up-to-date value before the next step() runs.
        // OperatingMode has no dedicated "On" variant; Standby is used for active
        // generation (matches OCHRE's generator state machine conventions).
        let target = self.power_setpoint_w.unwrap_or(self.current_power_w);
        if target > IDLE_W_THRESHOLD {
            self.mode = OperatingMode::Standby;
        } else {
            self.mode = OperatingMode::Off;
        }
        self.mode
    }

    fn step(
        &mut self,
        env: &EnvironmentState,
        dt: Duration,
        ports: &mut PortSlots,
    ) -> std::result::Result<(), HaresError> {
        let dt_s = dt.as_secs_f64();
        if dt_s <= 0.0 {
            return Err(HaresError::Equipment(
                "timestep must be positive".to_string(),
            ));
        }

        // Read Stage 1 accumulated net load (load + any earlier generation).
        // The coordinator's ZIP-adjusted net is preferred when present so
        // the self-consumption target tracks the premise's metered load.
        let net_load_w = self
            .local_net_w
            .take()
            .unwrap_or_else(|| ports.electrical.net_active_w());
        let site_export_allowance_w =
            std::mem::replace(&mut self.site_export_allowance_w, f64::INFINITY);

        let unconstrained_w = self.determine_target_w(net_load_w, env.grid.grid_outage());
        // The coordinated site budget is the total generation the site may
        // still accept before its net export reaches the allowance, so the
        // generator's output is capped directly by it (the cap already
        // accounts for the load the generator may serve). The default `+inf`
        // allowance leaves the equipment's own control untouched. Taking the
        // fields above consumes the allowance after this one step.
        let unconstrained_w = if site_export_allowance_w.is_finite() {
            unconstrained_w.min(
                self.gross_output_for_net_w(site_export_allowance_w.max(0.0))
                    .min(self.max_ac_w()),
            )
        } else {
            unconstrained_w
        };
        // Ramp rate only constrains power increases (OCHRE Generator.py:129).
        // Flag is true only when ramping up and the increase exceeds the limit.
        let ramp_delta = unconstrained_w - self.current_power_w;
        let ramp_limited =
            ramp_delta > 0.0 && ramp_delta > self.delta_w_per_s * dt_s + IDLE_W_THRESHOLD;
        let output_w = self.apply_ramp_limit(unconstrained_w, dt_s);

        // Parasitic electrical load: auxiliary pumps, cooling fans, fuel compressors
        // (fuel cells), and control electronics consume a fraction of gross output.
        // IEA Annex 42 FC+Micro-CHP Test Protocol: residential micro-CHP parasitic
        // loads range 2–15 % of rated output. Deducted before the electrical port
        // write so downstream consumers see the net value automatically.
        let parasitic_w = if self.parasitic_fraction > 0.0 && output_w > IDLE_W_THRESHOLD {
            output_w * self.parasitic_fraction
        } else {
            0.0
        };

        let net_output_w = output_w - parasitic_w;

        self.current_power_w = output_w;

        // Fuel cells use a DC intermediate with inverter conversion.
        // Combustion generators send output_w directly to the grid.
        // For fuel cells, output_w is the AC target; the stack must produce
        // more DC to compensate for inverter losses.
        let is_fuel_cell = self.kind == GeneratorKind::FuelCell;
        let dc_w = if is_fuel_cell && output_w > IDLE_W_THRESHOLD {
            output_w / self.inverter_efficiency
        } else {
            output_w
        };
        let dc_power_w = dc_w;

        // Capacity ratio uses DC power for fuel cells (stack rating),
        // AC power for combustion generators.
        // EnergyPlus FuelCellElectricGenerator.cc:1697 — curve vs Pel/NomPel.
        let capacity_ratio = dc_w / self.rated_power_w;
        let eta = self.efficiency.evaluate(capacity_ratio);

        // Observer capture: record efficiency curve source and points in use.
        // Allows downstream diagnostics to confirm whether the data-file curve
        // or the hardcoded fallback is active.
        #[cfg(feature = "observe")]
        {
            let source = if self.curve_from_file {
                "file"
            } else {
                "hardcoded"
            };
            if let EfficiencyModel::Curve { points, .. } = &self.efficiency {
                tracing::debug!(
                    curve_source = source,
                    curve_points = ?points,
                    capacity_ratio,
                    eta,
                    "Generator efficiency curve evaluation",
                );
            }
        }

        // Derive fuel and heat flows.
        // Fuel is computed from DC stack power, not AC output.
        let is_running = output_w > IDLE_W_THRESHOLD;
        let load_fuel_w = if is_running && eta > 0.0 {
            dc_power_w / eta
        } else {
            0.0
        };
        // Idle fuel consumption: real residential generators consume 30-50% of
        // full-load fuel even at zero electrical output. Generac Guardian 22 kW
        // spec sheet: ~56% at idle. Kohler 20RESCL: ~40-45%.
        // Full-load reference fuel rate uses rated stack power: P_rated / eta_rated.
        // For fuel cells, rated_power_w is the DC stack rating (max_ac_w =
        // rated_power_w * inverter_efficiency).
        let rated_eta = self.efficiency.rated();
        let idle_fuel_w = if is_running && rated_eta > 0.0 {
            ((self.rated_power_w) / rated_eta) * self.no_load_fuel_fraction
        } else {
            0.0
        };
        let fuel_w = idle_fuel_w.max(load_fuel_w);

        // Observer capture: record idle vs load fuel contributions.
        #[cfg(feature = "observe")]
        {
            tracing::debug!(
                fuel_idle_w = idle_fuel_w,
                fuel_load_w = load_fuel_w,
                fuel_total_w = fuel_w,
                no_load_fuel_fraction = self.no_load_fuel_fraction,
                is_running,
                "Generator fuel breakdown — idle vs load-dependent",
            );
        }

        let electrical_w = output_w;
        // EnergyPlus FuelCellElectricGenerator.cc:2112-2116 — inverter model.
        let inverter_loss_w = if is_fuel_cell {
            dc_power_w - electrical_w
        } else {
            0.0
        };
        // EnergyPlus FuelCellElectricGenerator.cc:1859-1865 — stack cooler polynomial.
        let stack_cooling_w = if is_fuel_cell && output_w > IDLE_W_THRESHOLD {
            compute_stack_cooler_heat(
                dc_power_w,
                self.stack_temp_c,
                self.stack_nominal_temp_c,
                self.stack_cooler_r0,
                self.stack_cooler_r1,
                self.stack_cooler_r2,
                self.stack_cooler_r3,
            )
        } else {
            0.0
        };
        // Per-stream heat recovery: jacket water, lube oil, exhaust.
        // EnergyPlus ICEngineElectricGenerator.cc:596–649 — multi-stream heat recovery.
        // Each stream has a different recoverable fraction and temperature quality.
        let q_jacket_w = fuel_w * self.eta_jacket_water;
        let q_lube_w = fuel_w * self.eta_lube_oil;
        let q_exhaust_w = fuel_w * self.eta_exhaust;
        let q_thermal_available_w = q_jacket_w + q_lube_w + q_exhaust_w;
        // Total waste heat = fuel - AC electrical; includes inverter loss and stack heat.
        let total_waste_w = fuel_w - electrical_w;
        let q_flue_w = total_waste_w - q_thermal_available_w;

        let has_thermal =
            self.eta_jacket_water > 0.0 || self.eta_lube_oil > 0.0 || self.eta_exhaust > 0.0;

        // Heat recovery temperature capping (EnergyPlus HRecRatio).
        // EnergyPlus ICEngineElectricGenerator.cc:729-793 — CalcICEngineGenHeatRecovery.
        // When the fluid loop cannot absorb all available heat without exceeding the
        // maximum temperature setpoint, thermal output is scaled down by HRecRatio.
        // Rejected heat is routed to q_flue (waste heat to zone / ambient).
        let (
            heat_rec_ratio,
            q_thermal_effective_w,
            q_jacket_eff_w,
            q_lube_eff_w,
            q_exhaust_eff_w,
            q_flue_eff_w,
        ) = if has_thermal && q_thermal_available_w > IDLE_W_THRESHOLD {
            if let Some(max_temp) = self.heat_rec_max_temp_c {
                let cp = CP_LIQUID_WATER_J_KG_K;
                let loop_return_c = self.return_temp_c;
                let temp_rise = q_thermal_available_w / (self.flow_rate_kg_s * cp);
                if (loop_return_c + temp_rise) > max_temp {
                    // Max heat the loop can absorb without exceeding HeatRecMaxTemp.
                    // EnergyPlus ICEngineElectricGenerator.cc:771:
                    //   MinHeatRecMdot = EnergyRecovered / (Cp * (HeatRecMaxTemp - HeatRecInTemp))
                    // HRecRatio = HeatRecMdot / MinHeatRecMdot
                    //   = (flow_rate * Cp * (Tmax - Treturn)) / q_thermal_available
                    let q_max_absorbable = self.flow_rate_kg_s * cp * (max_temp - loop_return_c);
                    let ratio = (q_max_absorbable / q_thermal_available_w).clamp(0.0, 1.0);
                    let q_rejected = q_thermal_available_w - q_thermal_available_w * ratio;
                    (
                        ratio,
                        q_thermal_available_w * ratio,
                        q_jacket_w * ratio,
                        q_lube_w * ratio,
                        q_exhaust_w * ratio,
                        q_flue_w + q_rejected,
                    )
                } else {
                    (
                        1.0,
                        q_thermal_available_w,
                        q_jacket_w,
                        q_lube_w,
                        q_exhaust_w,
                        q_flue_w,
                    )
                }
            } else {
                (
                    1.0,
                    q_thermal_available_w,
                    q_jacket_w,
                    q_lube_w,
                    q_exhaust_w,
                    q_flue_w,
                )
            }
        } else {
            (0.0, 0.0, 0.0, 0.0, 0.0, q_flue_w)
        };

        // Fluid port self-consistency: flow is computed dynamically from
        // q_thermal_effective_w, supply_temp_c, and return_temp_c so that
        // flow · Cp · ΔT = q_thermal_effective_w by construction.
        // ASHRAE HoF 2021 Ch.1 Eq.2: Q = m_dot · cp · ΔT.
        // This replaces the prior approach of adjusting supply_temp_c while
        // keeping flow fixed — the configured supply/return temperatures are
        // now preserved as the design ΔT, and flow scales with thermal output.

        // Invariant: energy conservation within the generator.
        // q_jacket + q_lube + q_exhaust must not exceed fuel_w - electrical_w.
        // The heat recovery efficiencies are configuration, so a config that
        // recovers more than the waste heat is a typed error, not a debug
        // assertion.
        {
            let margin = 10.0 * f64::EPSILON * fuel_w.abs().max(1.0);
            if q_thermal_available_w > total_waste_w + margin {
                return Err(HaresError::InvariantViolation {
                    check_name: "generator_heat_recovery_exceeds_waste".to_string(),
                    value: q_thermal_available_w,
                    tolerance: total_waste_w,
                });
            }
        }

        // Observer capture: record heat recovery capping diagnostics.
        #[cfg(feature = "observe")]
        {
            if has_thermal && q_thermal_available_w > IDLE_W_THRESHOLD {
                let loop_return_c = self.return_temp_c;
                tracing::debug!(
                    q_thermal_available_w,
                    q_thermal_effective_w,
                    heat_rec_ratio,
                    loop_return_temp_c = loop_return_c,
                    q_jacket_water_w = q_jacket_eff_w,
                    q_lube_oil_w = q_lube_eff_w,
                    q_exhaust_water_w = q_exhaust_eff_w,
                    "Generator heat recovery capping",
                );
            }
        }

        // Energy routing to zone and fluid ports:
        //   - CHP with fluid port: q_thermal_effective → fluid, q_flue_effective → zone (no double-count)
        //   - CHP without fluid port: all non-electrical loss → zone
        //   - No CHP: all non-electrical loss → zone (q_flue only, since q_thermal=0)
        //
        // When routing to zone without a fluid port, thermal categories are
        // differentiated by temperature grade:
        //   - Jacket water + lube oil (~85–90°C): JacketLoss (low-grade, for DHW preheat)
        //   - Exhaust (~400–500°C): InternalGain (high-grade, usable for absorption chilling)
        //   - Flue loss (residual): InternalGain
        //   EnergyPlus ICEngineElectricGenerator.cc:596–649 — multi-stream heat recovery.
        let (zone_jacket_loss_w, zone_internal_gain_w) =
            if has_thermal && self.chp_loop_id.is_some() {
                // Fluid port takes all q_thermal_effective; zone only gets flue loss.
                (0.0, q_flue_eff_w)
            } else {
                // No fluid port: zone receives all waste heat, split by category.
                // Jacket + lube → JacketLoss; exhaust + flue → InternalGain.
                if has_thermal {
                    (
                        q_jacket_eff_w + q_lube_eff_w,
                        q_exhaust_eff_w + q_flue_eff_w,
                    )
                } else {
                    // No heat recovery at all: all waste heat → InternalGain.
                    (0.0, total_waste_w)
                }
            };

        // An immediate island transfer energizes the bus for only part of
        // the outage's first step: the genset runs, generates, and burns
        // fuel for the energized fraction only. A StepLag source keeps its
        // legacy ungated generation on a fully dead bus.
        let availability = BusAvailability::of(&env.grid, self.electrical_bus_id());
        let served = |full| {
            if availability.fraction() == 0.0 {
                full
            } else {
                availability.served(full)
            }
        };
        let output_w = served(output_w);
        let parasitic_w = served(parasitic_w);
        let net_output_w = served(net_output_w);
        let fuel_w = served(fuel_w);
        let idle_fuel_w = served(idle_fuel_w);
        let load_fuel_w = served(load_fuel_w);
        let dc_w = served(dc_w);
        let inverter_loss_w = served(inverter_loss_w);
        let stack_cooling_w = served(stack_cooling_w);
        let q_thermal_available_w = served(q_thermal_available_w);
        let q_thermal_effective_w = served(q_thermal_effective_w);
        let q_flue_eff_w = served(q_flue_eff_w);
        let q_jacket_eff_w = served(q_jacket_eff_w);
        let q_lube_eff_w = served(q_lube_eff_w);
        let q_exhaust_eff_w = served(q_exhaust_eff_w);
        let zone_jacket_loss_w = served(zone_jacket_loss_w);
        let zone_internal_gain_w = served(zone_internal_gain_w);

        // Write electrical port (negative = generation).
        // Net output after deducting parasitic auxiliary loads. Generator reactive
        // power is held at zero. Detailed synchronous genset excitation / power-factor
        // control is out of scope for this model; Q=0 keeps parity with OCHRE and
        // avoids inventing unvalidated PF behavior.
        ports.accumulate(&PortContribution::Electrical {
            active_power_w: (-net_output_w),
            reactive_power_var: 0.0,
            bus_id: self.electrical_bus_id(),
            switchover_unserved_w: 0.0,
        })?;

        // Write fuel port.
        if fuel_w > 0.0 {
            ports.accumulate(&PortContribution::Fuel {
                fuel_type: FuelType::Gas,
                consumption_w: fuel_w,
            })?;
        }

        // Write zone thermal ports, differentiated by category.
        if zone_jacket_loss_w > IDLE_W_THRESHOLD
            && let Some(zone) = self.descriptor.zone
        {
            ports.accumulate(&PortContribution::Thermal {
                zone,
                sensible_gain_w: zone_jacket_loss_w,
                radiant_gain_w: 0.0,
                latent_gain_w: 0.0,
                category: ThermalCategory::JacketLoss,
            })?;
        }
        if zone_internal_gain_w > IDLE_W_THRESHOLD
            && let Some(zone) = self.descriptor.zone
        {
            ports.accumulate(&PortContribution::Thermal {
                zone,
                sensible_gain_w: zone_internal_gain_w,
                radiant_gain_w: 0.0,
                latent_gain_w: 0.0,
                category: ThermalCategory::InternalGain,
            })?;
        }

        // Parasitic auxiliary power becomes sensible heat in the building zone.
        // Pump and fan motors reject heat locally; this is separate from
        // combustion-derived waste heat (flue, jacket, etc.).
        if parasitic_w > IDLE_W_THRESHOLD
            && let Some(zone) = self.descriptor.zone
        {
            ports.accumulate(&PortContribution::Thermal {
                zone,
                sensible_gain_w: parasitic_w,
                radiant_gain_w: 0.0,
                latent_gain_w: 0.0,
                category: ThermalCategory::InternalGain,
            })?;
        }

        // Write CHP fluid port when producing heat.
        // Compute flow dynamically from thermal output and configured ΔT so the
        // fluid port carries the correct energy: m_dot = Q / (cp × ΔT).
        // ASHRAE HoF 2021 Ch.1 Eq.2.
        if q_thermal_effective_w > IDLE_W_THRESHOLD
            && let Some(loop_id) = self.chp_loop_id
        {
            let delta_t_c = self.supply_temp_c - self.return_temp_c;
            let computed_flow = if delta_t_c > 0.0 {
                q_thermal_effective_w / (CP_LIQUID_WATER_J_KG_K * delta_t_c)
            } else {
                0.0
            };
            ports.accumulate(&PortContribution::Fluid {
                loop_id,
                flow_rate_kg_s: computed_flow,
                supply_temp_c: self.supply_temp_c,
                return_temp_c: self.return_temp_c,
                fluid_type: FluidType::Water,
                thermal_power_w: if computed_flow > 0.0 {
                    Some(q_thermal_effective_w)
                } else {
                    None
                },
                node_id: FluidNodeId(0),
                direction: HeatTransferDirection::Source,
            })?;

            // Invariant: when flow is positive, the fluid port's flow-implied
            // energy must equal the generator's computed effective thermal output.
            // Any gap means energy was computed but never delivered to the fluid loop.
            // Skipped when computed_flow == 0 (e.g. supply_temp_c <= return_temp_c),
            // which is a physically impossible configuration. In this case
            // thermal_power_w is None, so the port is self-consistent.
            // Debug-build check: the flow is computed FROM that equation, so
            // divergence cannot occur; the gate keeps release builds free of
            // the recompute.
            #[cfg(debug_assertions)]
            if computed_flow > 0.0 {
                let delta_t = self.supply_temp_c - self.return_temp_c;
                let fluid_energy = computed_flow * CP_LIQUID_WATER_J_KG_K * delta_t;
                if (fluid_energy - q_thermal_effective_w).abs() >= 1.0 {
                    return Err(HaresError::InvariantViolation {
                        check_name: "generator_chp_fluid_port_energy_divergence".to_string(),
                        value: (fluid_energy - q_thermal_effective_w).abs(),
                        tolerance: 1.0,
                    });
                }
            }

            // Observer capture: record computed flow for diagnostics.
            #[cfg(feature = "observe")]
            {
                tracing::debug!(
                    computed_flow_kg_s = computed_flow,
                    q_thermal_effective_w,
                    supply_temp_c = self.supply_temp_c,
                    return_temp_c = self.return_temp_c,
                    delta_t_c = self.supply_temp_c - self.return_temp_c,
                    "Generator CHP computed flow rate",
                );
            }
        }

        let mode = if is_running {
            OperatingMode::Standby
        } else {
            OperatingMode::Off
        };
        self.mode = mode;

        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.electric_output_kw,
            tk::ELECTRIC_OUTPUT_KW,
            output_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.parasitic_kw,
            tk::PARASITIC_KW,
            parasitic_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.fuel_input_w,
            tk::FUEL_INPUT_W,
            fuel_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.fuel_idle_w,
            tk::FUEL_IDLE_W,
            idle_fuel_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.fuel_load_w,
            tk::FUEL_LOAD_W,
            load_fuel_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.eta_electric,
            tk::ETA_ELECTRIC,
            eta,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.ramp_limited,
            tk::RAMP_LIMITED,
            if ramp_limited { 1.0 } else { 0.0 },
        );

        if has_thermal {
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.thermal_available_w,
                tk::THERMAL_AVAILABLE_W,
                q_thermal_available_w,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.thermal_output_w,
                tk::THERMAL_OUTPUT_W,
                q_thermal_effective_w,
            );
            // thermal_power_delivered_w tracks what was actually written to fluid port
            // contributions. When a fluid port exists, it equals q_thermal_effective_w
            // (set at the PortContribution::Fluid construction site). When CHP is active
            // without a fluid port, thermal power goes to zone ports instead, so
            // delivered_w stays 0.0 to reflect no fluid-port delivery.
            let delivered_w = if self.chp_loop_id.is_some() {
                q_thermal_effective_w
            } else {
                0.0
            };
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.thermal_power_delivered_w,
                tk::THERMAL_POWER_DELIVERED_W,
                delivered_w,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.heat_rec_ratio,
                tk::HEAT_REC_RATIO,
                heat_rec_ratio,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.loop_return_temp_c,
                tk::LOOP_RETURN_TEMP_C,
                self.return_temp_c,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.flue_loss_w,
                tk::FLUE_LOSS_W,
                q_flue_eff_w,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.jacket_water_w,
                tk::JACKET_WATER_W,
                q_jacket_eff_w,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.lube_oil_w,
                tk::LUBE_OIL_W,
                q_lube_eff_w,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.exhaust_water_w,
                tk::EXHAUST_WATER_W,
                q_exhaust_eff_w,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.supply_temp_jacket_c,
                tk::SUPPLY_TEMP_JACKET_C,
                self.supply_temp_jacket_c,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.supply_temp_exhaust_c,
                tk::SUPPLY_TEMP_EXHAUST_C,
                self.supply_temp_exhaust_c,
            );

            // Observer capture: record per-stream heat recovery for diagnostics.
            #[cfg(feature = "observe")]
            {
                tracing::debug!(
                    q_jacket_water_w = q_jacket_eff_w,
                    q_lube_oil_w = q_lube_eff_w,
                    q_exhaust_water_w = q_exhaust_eff_w,
                    supply_temp_jacket_c = self.supply_temp_jacket_c,
                    supply_temp_exhaust_c = self.supply_temp_exhaust_c,
                    eta_jacket_water = self.eta_jacket_water,
                    eta_lube_oil = self.eta_lube_oil,
                    eta_exhaust = self.eta_exhaust,
                    "Generator step complete — per-stream heat recovery",
                );
            }
        }
        if is_fuel_cell {
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.fuel_cell_dc_kw,
                tk::FUEL_CELL_DC_KW,
                dc_w,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.fuel_cell_inverter_loss_w,
                tk::FUEL_CELL_INVERTER_LOSS_W,
                inverter_loss_w,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.fuel_cell_stack_heat_w,
                tk::FUEL_CELL_STACK_HEAT_W,
                stack_cooling_w,
            );
            // Observer capture: record fuel cell internal physics for diagnostics.
            #[cfg(feature = "observe")]
            {
                tracing::debug!(
                    fuel_cell_dc_w = dc_w,
                    fuel_cell_inverter_loss_w = inverter_loss_w,
                    fuel_cell_stack_heat_w = stack_cooling_w,
                    inverter_efficiency = self.inverter_efficiency,
                    stack_temp_c = self.stack_temp_c,
                    "FuelCell step complete",
                );
            }
        }
        self.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Generation(net_output_w.max(0.0))),
                reactive_power_var: None,
                fuel_w: Some(FuelPower {
                    fuel_type: FuelType::Gas,
                    consumption_w: fuel_w.max(0.0),
                }),
                thermal_output_w: if has_thermal && q_thermal_effective_w > 0.0 {
                    Some(q_thermal_effective_w)
                } else {
                    None
                },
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

    // `resolved_zip()` keeps the default `None`: generator reactive power is
    // Q ≡ 0 by design (genset excitation control is out of scope), so there
    // is no ZIP model to expose.

    fn save_state(&self) -> crate::Result<Vec<u8>> {
        try_save_versioned(
            &GeneratorCheckpoint {
                current_power_w: self.current_power_w,
                mode: self.mode,
                power_setpoint_w: self.power_setpoint_w,
                self_consumption_enabled: self.self_consumption_enabled,
            },
            Self::checkpoint_version(),
            "Generator",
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
        crate::serial::rollback_core_snapshot(state, "Generator", self.descriptor().id, |snap| {
            let mode = snap.extra_mode("Generator", self.descriptor().id)?;
            self.load_state(&snap.checkpoint)?;
            self.mode = mode;
            self.telemetry.clone_from(&snap.telemetry);
            self.core_output.clone_from(&snap.core_output);
            Ok(())
        })
    }

    fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
        let cp: GeneratorCheckpoint = load_versioned(
            state,
            Self::checkpoint_version(),
            "Generator",
            self.descriptor().id,
        )?;
        self.current_power_w = cp.current_power_w;
        // The restored mode is re-derived from the restored output power
        // (the same derivation `update_control` applies), not restored
        // verbatim: the checkpointed mode can be a *provisional* value
        // `update_control` derived from a pending setpoint while the
        // output was still flowing (a zeroing `PowerSetpoint(0)` latches,
        // `update_control` flips the mode to `Off` before the ramp-down
        // step runs) — restoring that pair publishes `Off` alongside
        // `Generation(power)` + fuel, which the mode/flow guard rejects
        // (Rule 2: Off with non-zero flows). The mode consistent with
        // the restored flows is a pure function of the restored power.
        self.mode = if cp.current_power_w > IDLE_W_THRESHOLD {
            OperatingMode::Standby
        } else {
            OperatingMode::Off
        };
        self.power_setpoint_w = cp.power_setpoint_w;
        self.self_consumption_enabled = cp.self_consumption_enabled;

        // Recompute derived telemetry from restored power so consumers see
        // consistent values without needing to run a step first.
        let is_fuel_cell = self.kind == GeneratorKind::FuelCell;
        let dc_w = if is_fuel_cell && self.current_power_w > IDLE_W_THRESHOLD {
            self.current_power_w / self.inverter_efficiency
        } else {
            self.current_power_w
        };
        let capacity_ratio = dc_w / self.rated_power_w;
        let eta = self.efficiency.evaluate(capacity_ratio);
        let is_running = self.current_power_w > IDLE_W_THRESHOLD;
        let rated_eta = self.efficiency.rated();
        let idle_fuel_w = if is_running && rated_eta > 0.0 {
            ((self.rated_power_w) / rated_eta) * self.no_load_fuel_fraction
        } else {
            0.0
        };
        let load_fuel_w = if is_running && eta > 0.0 {
            (dc_w) / eta
        } else {
            0.0
        };
        let fuel_w = idle_fuel_w.max(load_fuel_w);

        // Recompute parasitic deduction from restored gross output and config fraction.
        let parasitic_w =
            if self.parasitic_fraction > 0.0 && self.current_power_w > IDLE_W_THRESHOLD {
                self.current_power_w * self.parasitic_fraction
            } else {
                0.0
            };

        self.telemetry
            .set(tk::ELECTRIC_OUTPUT_KW, self.current_power_w);
        self.telemetry.set(tk::PARASITIC_KW, parasitic_w);
        self.telemetry.set(tk::FUEL_INPUT_W, fuel_w);
        self.telemetry.set(tk::FUEL_IDLE_W, idle_fuel_w);
        self.telemetry.set(tk::FUEL_LOAD_W, load_fuel_w);
        self.telemetry.set(tk::ETA_ELECTRIC, eta);

        let has_thermal =
            self.eta_jacket_water > 0.0 || self.eta_lube_oil > 0.0 || self.eta_exhaust > 0.0;
        if has_thermal {
            let q_jacket_w = fuel_w * self.eta_jacket_water;
            let q_lube_w = fuel_w * self.eta_lube_oil;
            let q_exhaust_w = fuel_w * self.eta_exhaust;
            let q_thermal_w = q_jacket_w + q_lube_w + q_exhaust_w;
            let q_flue_w = fuel_w - (self.current_power_w) - q_thermal_w;
            self.telemetry.set(tk::THERMAL_AVAILABLE_W, q_thermal_w);
            self.telemetry.set(tk::THERMAL_OUTPUT_W, q_thermal_w);
            // On load_state, the checkpoint does not know whether capping was
            // active. Assume full delivery to fluid port when CHP is configured.
            self.telemetry.set(
                tk::THERMAL_POWER_DELIVERED_W,
                if self.chp_loop_id.is_some() {
                    q_thermal_w
                } else {
                    0.0
                },
            );
            self.telemetry.set(tk::HEAT_REC_RATIO, 1.0);
            self.telemetry
                .set(tk::LOOP_RETURN_TEMP_C, self.return_temp_c);
            self.telemetry.set(tk::FLUE_LOSS_W, q_flue_w);
            self.telemetry.set(tk::JACKET_WATER_W, q_jacket_w);
            self.telemetry.set(tk::LUBE_OIL_W, q_lube_w);
            self.telemetry.set(tk::EXHAUST_WATER_W, q_exhaust_w);
            self.telemetry
                .set(tk::SUPPLY_TEMP_JACKET_C, self.supply_temp_jacket_c);
            self.telemetry
                .set(tk::SUPPLY_TEMP_EXHAUST_C, self.supply_temp_exhaust_c);
        }
        if is_fuel_cell {
            let dc_power_w = dc_w;
            let inverter_loss_w = dc_w - self.current_power_w;
            let stack_cooling_w = compute_stack_cooler_heat(
                dc_power_w,
                self.stack_temp_c,
                self.stack_nominal_temp_c,
                self.stack_cooler_r0,
                self.stack_cooler_r1,
                self.stack_cooler_r2,
                self.stack_cooler_r3,
            );
            self.telemetry.set(tk::FUEL_CELL_DC_KW, dc_w);
            self.telemetry
                .set(tk::FUEL_CELL_INVERTER_LOSS_W, inverter_loss_w);
            self.telemetry
                .set(tk::FUEL_CELL_STACK_HEAT_W, stack_cooling_w);
        }
        let q_thermal_w = fuel_w * self.eta_thermal;
        let net_output_w = self.current_power_w - parasitic_w;
        self.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Generation(net_output_w.max(0.0))),
                reactive_power_var: None,
                fuel_w: Some(FuelPower {
                    fuel_type: FuelType::Gas,
                    consumption_w: fuel_w.max(0.0),
                }),
                thermal_output_w: if has_thermal && q_thermal_w > 0.0 && self.chp_loop_id.is_some()
                {
                    Some(q_thermal_w)
                } else {
                    None
                },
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
        // A restore lands on a fresh step boundary; any coordinated-site
        // scratch is per-step runtime state and must not survive it.
        self.site_export_allowance_w = f64::INFINITY;
        self.local_net_w = None;

        Ok(())
    }

    fn apply_signal(&mut self, signal: &ControlSignal) -> crate::Result<()> {
        match signal {
            ControlSignal::PowerSetpoint { active_power_w, .. } => {
                if !active_power_w.is_finite() {
                    return Err(HaresError::Control(
                        "generator PowerSetpoint active_power_w must be finite".to_string(),
                    ));
                }
                let setpoint_w = *active_power_w;
                // Setpoint persists until explicitly cleared (via ModeOverride::Standby
                // or a new PowerSetpoint). This matches OCHRE's behaviour where the
                // controller retains the last commanded value across timesteps, avoiding
                // oscillation when the caller does not re-send a setpoint every step.
                self.power_setpoint_w = Some(setpoint_w.max(0.0));
            }
            ControlSignal::ModeOverride { mode } => match mode {
                OperatingMode::Off => {
                    self.power_setpoint_w = Some(0.0);
                }
                OperatingMode::Standby => {
                    // Return to self-consumption control.
                    self.power_setpoint_w = None;
                }
                other => {
                    return Err(HaresError::Control(format!(
                        "generator ModeOverride only supports Off and Standby, got {other:?}"
                    )));
                }
            },
            ControlSignal::ModeOverrideRelease => {
                // Return to self-consumption control, the same semantics the
                // Standby mode command carries.
                self.power_setpoint_w = None;
            }
            ControlSignal::SelfConsumption { enabled, .. } => {
                // Toggle self-consumption mode on or off.
                // When disabled, generator is locked off unless a PowerSetpoint is
                // active. Any existing setpoint is preserved so that re-enabling
                // does not leave a stale setpoint.
                self.self_consumption_enabled = *enabled;
            }
            _ => {
                return Err(HaresError::Control(format!(
                    "generator does not handle control signal: {signal:?}"
                )));
            }
        }
        Ok(())
    }

    fn rename(&mut self, name: String) {
        self.descriptor.name = name;
    }

    fn set_equipment_id(&mut self, id: EquipmentId) -> crate::Result<()> {
        crate::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
    }
}

// ---------------------------------------------------------------------------
// Wrapper types with delegation
// ---------------------------------------------------------------------------

pub struct GasGenerator {
    core: Generator,
}

pub struct FuelCell {
    core: Generator,
}

delegate_equipment!(GasGenerator, core, Generator);
delegate_equipment!(FuelCell, core, Generator);

// ---------------------------------------------------------------------------
// Registry registration
// ---------------------------------------------------------------------------

pub fn register_with_registry(registry: &mut EquipmentRegistry) {
    registry.register(
        "Gas Generator",
        Box::new(|config| {
            Box::new(GasGenerator {
                core: Generator::new(config, GeneratorKind::GasGenerator),
            })
        }),
    );
    registry.register(
        "Gas Fuel Cell",
        Box::new(|config| {
            Box::new(FuelCell {
                core: Generator::new(config, GeneratorKind::FuelCell),
            })
        }),
    );
}

// ---------------------------------------------------------------------------
// Telemetry helpers
// ---------------------------------------------------------------------------

fn default_telemetry(has_chp: bool, is_fuel_cell: bool) -> Telemetry {
    // Base: 7 fields (electric, parasitic, fuel, idle, load, eta, ramp).
    // CHP: 11 extra (thermal, available, delivered, ratio, loop_return,
    // flue, jacket, lube, exhaust, +2 supply temps).
    let capacity = if has_chp { 16 } else { 7 } + if is_fuel_cell { 3 } else { 0 };
    let mut t = Telemetry::with_capacity(capacity);
    t.insert(tk::ELECTRIC_OUTPUT_KW, 0.0);
    t.insert(tk::PARASITIC_KW, 0.0);
    t.insert(tk::FUEL_INPUT_W, 0.0);
    t.insert(tk::FUEL_IDLE_W, 0.0);
    t.insert(tk::FUEL_LOAD_W, 0.0);
    t.insert(tk::ETA_ELECTRIC, 0.0);
    t.insert(tk::RAMP_LIMITED, 0.0);
    if has_chp {
        t.insert(tk::THERMAL_AVAILABLE_W, 0.0);
        t.insert(tk::THERMAL_OUTPUT_W, 0.0);
        t.insert(tk::THERMAL_POWER_DELIVERED_W, 0.0);
        t.insert(tk::HEAT_REC_RATIO, 0.0);
        t.insert(tk::LOOP_RETURN_TEMP_C, 0.0);
        t.insert(tk::FLUE_LOSS_W, 0.0);
        t.insert(tk::JACKET_WATER_W, 0.0);
        t.insert(tk::LUBE_OIL_W, 0.0);
        t.insert(tk::EXHAUST_WATER_W, 0.0);
        t.insert(tk::SUPPLY_TEMP_JACKET_C, 0.0);
        t.insert(tk::SUPPLY_TEMP_EXHAUST_C, 0.0);
    }
    if is_fuel_cell {
        t.insert(tk::FUEL_CELL_DC_KW, 0.0);
        t.insert(tk::FUEL_CELL_INVERTER_LOSS_W, 0.0);
        t.insert(tk::FUEL_CELL_STACK_HEAT_W, 0.0);
    }
    t
}

fn generator_telemetry_fields(has_chp: bool, is_fuel_cell: bool) -> Vec<TelemetryField> {
    let mut fields = vec![
        TelemetryField::power_kw(
            tk::ELECTRIC_OUTPUT_KW,
            "Electrical generation output (gross, before parasitic deduction)",
        ),
        TelemetryField::power_kw(
            tk::PARASITIC_KW,
            "Parasitic electrical load deduction (auxiliary pumps, fans, controls)",
        ),
        TelemetryField::power_w(tk::FUEL_INPUT_W, "Fuel input power (P_electric / eta)"),
        TelemetryField::power_w(
            tk::FUEL_IDLE_W,
            "Idle fuel consumption floor (no-load fuel rate)",
        ),
        TelemetryField::power_w(
            tk::FUEL_LOAD_W,
            "Load-dependent fuel consumption before idle floor",
        ),
        TelemetryField::ratio(
            tk::ETA_ELECTRIC,
            "Effective electrical efficiency at current load [0..1]",
        ),
        TelemetryField::state_flag(
            tk::RAMP_LIMITED,
            "1.0 when this step's power change was clamped by ramp-rate limit",
        ),
    ];
    if has_chp {
        fields.push(TelemetryField::power_w(
            tk::THERMAL_AVAILABLE_W,
            "Uncapped CHP thermal recovery available before heat_rec_ratio scaling",
        ));
        fields.push(TelemetryField::power_w(
            tk::THERMAL_OUTPUT_W,
            "Total CHP thermal recovery output delivered to loop (after heat_rec_ratio)",
        ));
        fields.push(TelemetryField::power_w(tk::THERMAL_POWER_DELIVERED_W, "Sum of thermal_power_w written to fluid port contributions (cross-validates against THERMAL_OUTPUT_W)"));
        fields.push(TelemetryField::ratio(
            tk::HEAT_REC_RATIO,
            "Heat recovery ratio: fraction of available thermal delivered to loop [0..1]",
        ));
        fields.push(TelemetryField::temp_c(
            tk::LOOP_RETURN_TEMP_C,
            "Fluid loop return temperature at time of heat recovery computation",
        ));
        fields.push(TelemetryField::power_w(
            tk::FLUE_LOSS_W,
            "Residual flue loss (P_fuel - P_electric - Q_thermal)",
        ));
        fields.push(TelemetryField::power_w(
            tk::JACKET_WATER_W,
            "Jacket water heat recovery (P_fuel * eta_jacket_water)",
        ));
        fields.push(TelemetryField::power_w(
            tk::LUBE_OIL_W,
            "Lube oil heat recovery (P_fuel * eta_lube_oil)",
        ));
        fields.push(TelemetryField::power_w(
            tk::EXHAUST_WATER_W,
            "Exhaust heat recovery (P_fuel * eta_exhaust)",
        ));
        fields.push(TelemetryField::temp_c(
            tk::SUPPLY_TEMP_JACKET_C,
            "Jacket water supply temperature for recovery",
        ));
        fields.push(TelemetryField::temp_c(
            tk::SUPPLY_TEMP_EXHAUST_C,
            "Exhaust HX supply temperature for recovery",
        ));
    }
    if is_fuel_cell {
        fields.push(TelemetryField::power_kw(
            tk::FUEL_CELL_DC_KW,
            "DC stack electrical output before inverter",
        ));
        fields.push(TelemetryField::power_w(
            tk::FUEL_CELL_INVERTER_LOSS_W,
            "Power lost in DC-to-AC inverter conversion",
        ));
        fields.push(TelemetryField::power_w(
            tk::FUEL_CELL_STACK_HEAT_W,
            "Stack cooling heat removed by stack cooler",
        ));
    }
    fields
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// The the generator's config's fields as the input schema publishes them.
impl hares_types::DescribeFields for GeneratorConfig {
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
                "fuel_type",
                hares_types::FieldMeta {
                    description: Some("the equipment's fuel"),
                    ..Default::default()
                },
            ),
            (
                "rated_power_w",
                hares_types::FieldMeta {
                    description: Some("the generator's rated power"),
                    unit: Some("W"),
                    ..Default::default()
                },
            ),
            (
                "eta_electric",
                hares_types::FieldMeta {
                    description: Some("the electric efficiency"),
                    ..Default::default()
                },
            ),
            (
                "eta_thermal",
                hares_types::FieldMeta {
                    description: Some("the thermal recovery efficiency"),
                    ..Default::default()
                },
            ),
            (
                "eta_jacket_water",
                hares_types::FieldMeta {
                    description: Some("the jacket water's recovery efficiency"),
                    ..Default::default()
                },
            ),
            (
                "eta_lube_oil",
                hares_types::FieldMeta {
                    description: Some("the lube oil's recovery efficiency"),
                    ..Default::default()
                },
            ),
            (
                "eta_exhaust",
                hares_types::FieldMeta {
                    description: Some("the exhaust's recovery efficiency"),
                    ..Default::default()
                },
            ),
            (
                "efficiency_type",
                hares_types::FieldMeta {
                    description: Some("the efficiency curve's kind"),
                    ..Default::default()
                },
            ),
            (
                "efficiency_curve_points",
                hares_types::FieldMeta {
                    description: Some("the efficiency curve's points"),
                    ..Default::default()
                },
            ),
            (
                "delta_w_per_s",
                hares_types::FieldMeta {
                    description: Some("the ramp rate"),
                    unit: Some("W/s"),
                    ..Default::default()
                },
            ),
            (
                "capacity_min_w",
                hares_types::FieldMeta {
                    description: Some("the minimum capacity"),
                    unit: Some("W"),
                    ..Default::default()
                },
            ),
            (
                "grid_import_limit_w",
                hares_types::FieldMeta {
                    description: Some("the grid import limit"),
                    unit: Some("W"),
                    ..Default::default()
                },
            ),
            (
                "export_limit_w",
                hares_types::FieldMeta {
                    description: Some("the export limit"),
                    unit: Some("W"),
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
                "flow_rate_kg_s",
                hares_types::FieldMeta {
                    description: Some("the hydronic loop's design flow rate, kg/s"),
                    ..Default::default()
                },
            ),
            (
                "supply_temp_c",
                hares_types::FieldMeta {
                    description: Some("the loop's supply temperature, Celsius"),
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
                "inverter_efficiency",
                hares_types::FieldMeta {
                    description: Some("the inverter's efficiency"),
                    ..Default::default()
                },
            ),
            (
                "stack_temp_c",
                hares_types::FieldMeta {
                    description: Some("the exhaust stack's temperature, Celsius"),
                    ..Default::default()
                },
            ),
            (
                "stack_cooler_r0",
                hares_types::FieldMeta {
                    description: Some("the stack cooler's R0"),
                    ..Default::default()
                },
            ),
            (
                "stack_cooler_r1",
                hares_types::FieldMeta {
                    description: Some("the stack cooler's R1"),
                    ..Default::default()
                },
            ),
            (
                "stack_cooler_r2",
                hares_types::FieldMeta {
                    description: Some("the stack cooler's R2"),
                    ..Default::default()
                },
            ),
            (
                "stack_cooler_r3",
                hares_types::FieldMeta {
                    description: Some("the stack cooler's R3"),
                    ..Default::default()
                },
            ),
            (
                "stack_nominal_temp_c",
                hares_types::FieldMeta {
                    description: Some("the stack's nominal temperature, Celsius"),
                    ..Default::default()
                },
            ),
            (
                "heat_rec_max_temp_c",
                hares_types::FieldMeta {
                    description: Some("the heat recovery's maximum temperature, Celsius"),
                    ..Default::default()
                },
            ),
            (
                "no_load_fuel_fraction",
                hares_types::FieldMeta {
                    description: Some("the no-load fuel fraction"),
                    ..Default::default()
                },
            ),
            (
                "grid_forming",
                hares_types::FieldMeta {
                    description: Some("whether the unit is grid-forming"),
                    ..Default::default()
                },
            ),
            (
                "standby_mode",
                hares_types::FieldMeta {
                    description: Some("the standby mode"),
                    ..Default::default()
                },
            ),
            (
                "parasitic_fraction",
                hares_types::FieldMeta {
                    description: Some("the parasitic load's fraction"),
                    ..Default::default()
                },
            ),
        ])
    }
}
#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
    use hares_types::{
        ControlSignal, EnvironmentState, FluidAccumulator, FluidType, FuelType, GridState,
        OperatingMode, PortSlots, PortType, ThermalAccumulator, WeatherState, ZoneId, ZoneState,
        telemetry_keys as tk,
    };

    use crate::config::ConfigValue;

    use super::*;
    use crate::{Equipment, EquipmentConfig};

    fn base_env() -> EnvironmentState {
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
                outdoor_wet_bulb_c: 7.0,
                outdoor_enthalpy_j_kg: 22_800.0,
                wind_speed_m_s: 2.0,
                wind_dir_deg: 0.0,
                ground_temp_c: 12.0,
                sky_temp_c: 7.0,
                pressure_kpa: 101.325,
                ghi_w_m2: 400.0,
                dni_w_m2: 300.0,
                dhi_w_m2: 100.0,
                solar_altitude_deg: 0.0,
                solar_azimuth_deg: 180.0,
                mains_temp_c: 15.0,
                solar_irradiance: vec![],
                rainfall_m: 0.0,
                ground_albedo: 0.2,
                ground_t_mean_c: 10.0,
                ground_t_amplitude_c: 0.0,
                ground_phase_day: 35.0,
                day_of_year: 1.0,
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

    fn gen_config(overrides: &[(&str, ConfigValue)]) -> EquipmentConfig {
        let mut cfg = GeneratorConfig {
            equipment_id: None,
            zone_id: None,
            // The fuel is stated input, never a Gas fallback.
            fuel_type: Some(FuelType::Gas),
            rated_power_w: 10000.0,
            eta_electric: Some(0.30),
            eta_thermal: None,
            eta_jacket_water: None,
            eta_lube_oil: None,
            eta_exhaust: None,
            efficiency_type: None,
            // The hardcoded fallback curve is gone: a curve config without
            // points is a typed error, so the test config carries the shipped
            // defaults curve's points.
            efficiency_curve_points: Some(vec![
                GeneratorEfficiencyCurvePoint {
                    capacity_ratio: 0.0,
                    efficiency_ratio: 0.0,
                },
                GeneratorEfficiencyCurvePoint {
                    capacity_ratio: 0.1,
                    efficiency_ratio: 0.47,
                },
                GeneratorEfficiencyCurvePoint {
                    capacity_ratio: 0.167,
                    efficiency_ratio: 0.62,
                },
                GeneratorEfficiencyCurvePoint {
                    capacity_ratio: 0.333,
                    efficiency_ratio: 0.78,
                },
                GeneratorEfficiencyCurvePoint {
                    capacity_ratio: 0.666,
                    efficiency_ratio: 0.94,
                },
                GeneratorEfficiencyCurvePoint {
                    capacity_ratio: 1.0,
                    efficiency_ratio: 1.0,
                },
            ]),
            delta_w_per_s: Some(1000.0),
            capacity_min_w: None,
            grid_import_limit_w: None,
            export_limit_w: None,
            loop_id: None,
            flow_rate_kg_s: None,
            supply_temp_c: None,
            return_temp_c: None,
            inverter_efficiency: None,
            stack_temp_c: None,
            stack_cooler_r0: None,
            stack_cooler_r1: None,
            stack_cooler_r2: None,
            stack_cooler_r3: None,
            stack_nominal_temp_c: None,
            heat_rec_max_temp_c: None,
            no_load_fuel_fraction: None,
            grid_forming: None,
            standby_mode: None,
            parasitic_fraction: None,
        };
        for (k, v) in overrides {
            match (*k, v) {
                (KEY_RATED_POWER_W, ConfigValue::Float(value)) => cfg.rated_power_w = *value,
                (KEY_ETA_ELECTRIC, ConfigValue::Float(value)) => cfg.eta_electric = Some(*value),
                (KEY_ETA_THERMAL, ConfigValue::Float(value)) => cfg.eta_thermal = Some(*value),
                (KEY_ETA_JACKET_WATER, ConfigValue::Float(value)) => {
                    cfg.eta_jacket_water = Some(*value)
                }
                (KEY_ETA_LUBE_OIL, ConfigValue::Float(value)) => cfg.eta_lube_oil = Some(*value),
                (KEY_ETA_EXHAUST, ConfigValue::Float(value)) => cfg.eta_exhaust = Some(*value),
                (KEY_EFFICIENCY_TYPE, ConfigValue::Text(value)) => {
                    cfg.efficiency_type = Some(value.clone())
                }
                (KEY_DELTA_W_PER_S, ConfigValue::Float(value)) => cfg.delta_w_per_s = Some(*value),
                (KEY_CAPACITY_MIN_W, ConfigValue::Float(value)) => {
                    cfg.capacity_min_w = Some(*value)
                }
                (KEY_GRID_IMPORT_LIMIT_W, ConfigValue::Float(value)) => {
                    cfg.grid_import_limit_w = Some(*value)
                }
                (KEY_EXPORT_LIMIT_W, ConfigValue::Float(value)) => {
                    cfg.export_limit_w = Some(*value)
                }
                (KEY_LOOP_ID, ConfigValue::Float(value)) => cfg.loop_id = Some(*value as u16),
                (KEY_FLOW_RATE_KG_S, ConfigValue::Float(value)) => {
                    cfg.flow_rate_kg_s = Some(*value)
                }
                (KEY_SUPPLY_TEMP_C, ConfigValue::Float(value)) => cfg.supply_temp_c = Some(*value),
                (KEY_RETURN_TEMP_C, ConfigValue::Float(value)) => cfg.return_temp_c = Some(*value),
                (KEY_INVERTER_EFFICIENCY, ConfigValue::Float(value)) => {
                    cfg.inverter_efficiency = Some(*value)
                }
                (KEY_STACK_TEMP_C, ConfigValue::Float(value)) => cfg.stack_temp_c = Some(*value),
                (KEY_STACK_COOLER_R0, ConfigValue::Float(value)) => {
                    cfg.stack_cooler_r0 = Some(*value)
                }
                (KEY_STACK_COOLER_R1, ConfigValue::Float(value)) => {
                    cfg.stack_cooler_r1 = Some(*value)
                }
                (KEY_STACK_COOLER_R2, ConfigValue::Float(value)) => {
                    cfg.stack_cooler_r2 = Some(*value)
                }
                (KEY_STACK_COOLER_R3, ConfigValue::Float(value)) => {
                    cfg.stack_cooler_r3 = Some(*value)
                }
                (KEY_STACK_NOMINAL_TEMP_C, ConfigValue::Float(value)) => {
                    cfg.stack_nominal_temp_c = Some(*value)
                }
                (KEY_HEAT_REC_MAX_TEMP_C, ConfigValue::Float(value)) => {
                    cfg.heat_rec_max_temp_c = Some(*value)
                }
                (KEY_NO_LOAD_FUEL_FRACTION, ConfigValue::Float(value)) => {
                    cfg.no_load_fuel_fraction = Some(*value)
                }
                (KEY_GRID_FORMING, ConfigValue::Bool(value)) => cfg.grid_forming = Some(*value),
                (KEY_STANDBY_MODE, ConfigValue::Bool(value)) => cfg.standby_mode = Some(*value),
                (KEY_PARASITIC_FRACTION, ConfigValue::Float(value)) => {
                    cfg.parasitic_fraction = Some(*value)
                }
                (KEY_ZONE_ID, ConfigValue::Float(value)) => cfg.zone_id = Some(*value as u16),
                (KEY_EQUIPMENT_ID, ConfigValue::Float(value)) => {
                    cfg.equipment_id = Some(*value as u32)
                }
                _ => panic!("unsupported generator test override key/value: {k}"),
            }
        }
        EquipmentConfig::from_typed(
            "Test Generator".to_string(),
            "Gas Generator".to_string(),
            cfg,
        )
        .unwrap()
    }

    fn ports_for(generator: &Generator) -> PortSlots {
        let mut slots = PortSlots::default();
        for pd in generator.ports() {
            match pd.port_type {
                PortType::Thermal => {
                    if let Some(z) = pd.zone {
                        slots.thermal.push(ThermalAccumulator::new(z));
                    }
                }
                PortType::Fluid => {
                    if let Some(lid) = pd.loop_id {
                        slots
                            .fluid
                            .push(FluidAccumulator::new(lid, FluidType::Water));
                    }
                }
                _ => {}
            }
        }
        slots
    }

    /// Helper: ramp to steady-state with a setpoint and fast ramp.
    fn ramp_to_steady_state(generator: &mut Generator, setpoint_w: f64, env: &EnvironmentState) {
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: setpoint_w,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
        let mut slots = ports_for(generator);
        // With 1 kW/s and 1s steps, need rated_power_w steps + 1 margin.
        let steps = (generator.rated_power_w as usize) + 1;
        for _ in 0..steps {
            slots.zero();
            generator
                .step(env, Duration::from_secs(1), &mut slots)
                .unwrap();
        }
    }

    // =======================================================================
    // EfficiencyModel unit tests
    // =======================================================================

    /// A generator whose config names no fuel fails init naming the input:
    /// the constructor's pre-init placeholder (Gas until init binds the
    /// stated fuel) never survives init, so no generator runs as Gas
    /// because its config named none.
    #[test]
    fn init_without_a_stated_fuel_fails_naming_the_input() {
        let mut cfg = gen_config(&[]);
        let typed = cfg
            .typed::<GeneratorConfig>()
            .expect("the test config reads as its type");
        cfg = EquipmentConfig::from_typed(
            cfg.name.clone(),
            cfg.ochre_class.clone(),
            GeneratorConfig {
                fuel_type: None,
                ..typed
            },
        )
        .expect("the fuel-less config builds");
        let mut generator = Generator::new(cfg.clone(), GeneratorKind::GasGenerator);
        let err = generator
            .init(&cfg, &base_env())
            .expect_err("a config naming no fuel must fail init");
        let shown = err.to_string();
        assert!(
            shown.contains("fuel_type") && shown.contains("Generator"),
            "the error names the input and the equipment: {shown}"
        );
        assert!(
            shown.contains("never a Gas fallback"),
            "the error states the no-Gas-fallback rule: {shown}"
        );
        assert!(
            !shown.contains("its config carries no"),
            "the error is the fuel error, not another: {shown}"
        );
    }

    #[test]
    fn constant_efficiency_returns_rated_at_all_loads() {
        let model = EfficiencyModel::Constant { rated: 0.30 };
        assert!((model.evaluate(0.0) - 0.0).abs() < f64::EPSILON);
        assert!((model.evaluate(0.5) - 0.30).abs() < f64::EPSILON);
        assert!((model.evaluate(1.0) - 0.30).abs() < f64::EPSILON);
    }

    #[test]
    fn curve_efficiency_interpolates_ochre_default() {
        // OCHRE default curve: (0,0), (0.5,1), (1,1)
        let model = EfficiencyModel::Curve {
            rated: 0.95,
            points: vec![(0.0, 0.0), (0.5, 1.0), (1.0, 1.0)],
        };
        assert!((model.evaluate(0.0) - 0.0).abs() < f64::EPSILON);
        // cr=0.25 → interp between (0,0) and (0.5,1) → er=0.5 → eff=0.95*0.5=0.475
        assert!((model.evaluate(0.25) - 0.475).abs() < 1e-9);
        // cr=0.5 → er=1.0 → eff=0.95
        assert!((model.evaluate(0.5) - 0.95).abs() < 1e-9);
        // cr=0.75 → interp between (0.5,1) and (1,1) → er=1.0 → eff=0.95
        assert!((model.evaluate(0.75) - 0.95).abs() < 1e-9);
        // cr=1.0 → er=1.0 → eff=0.95
        assert!((model.evaluate(1.0) - 0.95).abs() < 1e-9);
    }

    #[test]
    fn curve_efficiency_matches_ochre_fuel_cell_test() {
        // OCHRE test_generator.py line 139-148:
        //   eff at cr=1.0 (6 kW / 6 kW) → rated
        //   eff at cr=0.5 (3 kW / 6 kW) → rated (since curve is 1.0 from 0.5 onward)
        //   eff at cr=1/3 (2 kW / 6 kW) → rated * 2/3
        //   eff at cr=0.0 → 0.0
        let model = EfficiencyModel::Curve {
            rated: 0.95,
            points: vec![(0.0, 0.0), (0.5, 1.0), (1.0, 1.0)],
        };
        assert!((model.evaluate(1.0) - 0.95).abs() < 1e-9, "cr=1.0");
        assert!((model.evaluate(0.5) - 0.95).abs() < 1e-9, "cr=0.5");
        let expected = 0.95 * (2.0 / 3.0);
        assert!(
            (model.evaluate(1.0 / 3.0) - expected).abs() < 1e-9,
            "cr=1/3: got {}, expected {expected}",
            model.evaluate(1.0 / 3.0)
        );
        assert!((model.evaluate(0.0) - 0.0).abs() < f64::EPSILON, "cr=0");
    }

    #[test]
    fn quadratic_efficiency_matches_vishwanathan_formula() {
        // eff = rated * (-0.5 * cr^2 + 1.5 * cr)
        let model = EfficiencyModel::Quadratic { rated: 0.40 };
        // cr=1.0: eff = 0.40 * (-0.5 + 1.5) = 0.40 * 1.0 = 0.40
        assert!((model.evaluate(1.0) - 0.40).abs() < 1e-9);
        // cr=0.5: eff = 0.40 * (-0.125 + 0.75) = 0.40 * 0.625 = 0.25
        assert!((model.evaluate(0.5) - 0.25).abs() < 1e-9);
        // cr=0.0: returns 0 (off)
        assert!((model.evaluate(0.0) - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn efficiency_model_validate_rejects_invalid() {
        let m = EfficiencyModel::Constant { rated: 0.0 };
        assert!(m.validate().is_err());

        let m = EfficiencyModel::Curve {
            rated: 0.5,
            points: vec![(0.5, 1.0)], // only 1 point
        };
        assert!(m.validate().is_err());

        let m = EfficiencyModel::Curve {
            rated: 0.5,
            points: vec![(0.5, 1.0), (0.3, 0.8)], // unsorted
        };
        assert!(m.validate().is_err());
    }

    // =======================================================================
    // Descriptor / contract
    // =======================================================================

    #[test]
    fn descriptor_matches_ticket_contract() {
        let config = gen_config(&[]);
        let generator = Generator::new(config, GeneratorKind::GasGenerator);
        assert_eq!(generator.descriptor().end_use, EndUse::GENERATOR);
        assert_eq!(generator.descriptor().stage, ExecutionStage::Electrical);
        assert_eq!(generator.descriptor().fuel, FuelType::Gas);
        let caps = generator.descriptor().control_capabilities;
        assert!(caps.contains(ControlCapabilities::POWER_SETPOINT));
        assert!(caps.contains(ControlCapabilities::MODE_OVERRIDE));
        let names: Vec<&str> = generator
            .descriptor()
            .telemetry_fields
            .iter()
            .map(|f| f.name.as_ref())
            .collect();
        for expected in &[
            tk::ELECTRIC_OUTPUT_KW,
            tk::PARASITIC_KW,
            tk::FUEL_INPUT_W,
            tk::FUEL_IDLE_W,
            tk::FUEL_LOAD_W,
            tk::ETA_ELECTRIC,
            tk::RAMP_LIMITED,
        ] {
            assert!(
                names.contains(expected),
                "missing telemetry field: {expected}"
            );
        }
    }

    #[test]
    fn fuel_cell_descriptor_has_distinct_equipment_type() {
        let fc = Generator::new(gen_config(&[]), GeneratorKind::FuelCell);
        assert_eq!(fc.descriptor().equipment_type, "Gas Fuel Cell");
    }

    // =======================================================================
    // Idle fuel consumption (T-0288)
    // =======================================================================

    #[test]
    fn idle_fuel_floor_applies_when_running_at_low_output() {
        // A generator running at very low output must consume at least the idle
        // fuel rate. At 0.001 kW with eta=0.30, load fuel ≈ 3.3 W, idle fuel =
        // 10 kW / 0.30 * 0.40 ≈ 13333 W. The total fuel_w should be the max.
        let config = gen_config(&[
            (KEY_DELTA_W_PER_S, 100000.0.into()),
            (KEY_NO_LOAD_FUEL_FRACTION, 0.40.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();

        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 1000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let fuel_w = generator.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        let idle_fuel_w = generator.telemetry().get(tk::FUEL_IDLE_W).unwrap();
        let load_fuel_w = generator.telemetry().get(tk::FUEL_LOAD_W).unwrap();

        assert!(
            idle_fuel_w > 0.0,
            "idle fuel should be positive when running"
        );
        assert!(
            load_fuel_w < idle_fuel_w,
            "load fuel ({load_fuel_w} W) should be less than idle fuel ({idle_fuel_w} W) at low output"
        );
        assert!(
            (fuel_w - idle_fuel_w).abs() < 1.0,
            "total fuel_w should equal idle fuel at very low output, got fuel_w={fuel_w}, idle={idle_fuel_w}"
        );
        assert!(
            fuel_w > 0.0,
            "running generator must consume fuel even at near-zero output"
        );
    }

    #[test]
    fn idle_fuel_zero_when_generator_off() {
        // When the generator is off (output_w == 0), idle fuel must be zero.
        let config = gen_config(&[(KEY_NO_LOAD_FUEL_FRACTION, 0.40.into())]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();

        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let fuel_w = generator.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        let idle_fuel_w = generator.telemetry().get(tk::FUEL_IDLE_W).unwrap();
        let electric_w = generator.telemetry().get(tk::ELECTRIC_OUTPUT_KW).unwrap();

        assert!(electric_w < IDLE_W_THRESHOLD, "generator should be off");
        assert!(
            fuel_w < IDLE_W_THRESHOLD,
            "off generator must have zero fuel consumption"
        );
        assert!(
            idle_fuel_w < IDLE_W_THRESHOLD,
            "off generator must have zero idle fuel"
        );
    }

    #[test]
    fn full_load_fuel_exceeds_idle_floor() {
        // At full load, the load-dependent fuel dominates the idle floor.
        let config = gen_config(&[(KEY_NO_LOAD_FUEL_FRACTION, 0.40.into())]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        ramp_to_steady_state(&mut generator, 10_000.0, &base_env());

        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let fuel_w = generator.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        let idle_fuel_w = generator.telemetry().get(tk::FUEL_IDLE_W).unwrap();
        let load_fuel_w = generator.telemetry().get(tk::FUEL_LOAD_W).unwrap();

        assert!(
            load_fuel_w > idle_fuel_w,
            "at full load, load fuel ({load_fuel_w} W) must exceed idle fuel ({idle_fuel_w} W)"
        );
        assert!(
            (fuel_w - load_fuel_w).abs() < 1.0,
            "at full load, total fuel_w should equal load fuel, got fuel_w={fuel_w}, load={load_fuel_w}"
        );
        assert!(
            fuel_w >= idle_fuel_w,
            "fuel_w ({fuel_w}) must never drop below idle floor ({idle_fuel_w})"
        );
    }

    #[test]
    fn idle_fuel_scales_with_no_load_fuel_fraction() {
        // Higher no_load_fuel_fraction produces proportionally higher idle fuel.
        let run_with_fraction = |fraction: f64| -> f64 {
            let config = gen_config(&[
                (KEY_DELTA_W_PER_S, 100000.0.into()),
                (KEY_NO_LOAD_FUEL_FRACTION, fraction.into()),
            ]);
            let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
            generator.init(&config, &base_env()).unwrap();
            generator
                .apply_control(&ControlSignal::PowerSetpoint {
                    active_power_w: 1000.0,
                    reactive_power_var: None,
                    min_soc: None,
                    max_soc: None,
                })
                .unwrap();
            let mut slots = ports_for(&generator);
            generator
                .step(&base_env(), Duration::from_secs(1), &mut slots)
                .unwrap();
            generator.telemetry().get(tk::FUEL_IDLE_W).unwrap()
        };

        let idle_30 = run_with_fraction(0.30);
        let idle_40 = run_with_fraction(0.40);
        let idle_50 = run_with_fraction(0.50);

        assert!(
            idle_40 > idle_30,
            "idle fuel should increase with fraction: 0.30→{idle_30}, 0.40→{idle_40}"
        );
        assert!(
            idle_50 > idle_40,
            "idle fuel should increase with fraction: 0.40→{idle_40}, 0.50→{idle_50}"
        );
        // Linear scaling: idle_50 / idle_30 ≈ 0.50 / 0.30 = 1.667
        let ratio = idle_50 / idle_30;
        assert!(
            (ratio - 5.0 / 3.0).abs() < 0.01,
            "idle fuel should scale linearly: idle(0.50)/idle(0.30)={ratio:.4}, expected ~1.667"
        );
    }

    #[test]
    fn load_state_applies_idle_fuel_floor_at_low_output() {
        // After an init→step→save→load round-trip at very low output,
        // fuel_w must match idle_fuel_w (the floor), not load_fuel_w.
        let config = gen_config(&[
            (KEY_NO_LOAD_FUEL_FRACTION, 0.40.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 1000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let bytes = generator.save_state().unwrap();

        let mut generator2 = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator2.init(&config, &base_env()).unwrap();
        generator2.load_state(&bytes).unwrap();

        let fuel_w = generator2.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        let idle_fuel_w = generator2.telemetry().get(tk::FUEL_IDLE_W).unwrap();
        let load_fuel_w = generator2.telemetry().get(tk::FUEL_LOAD_W).unwrap();

        assert!(
            idle_fuel_w > 0.0,
            "idle fuel should be positive at low output after load_state"
        );
        assert!(
            load_fuel_w < idle_fuel_w,
            "load fuel ({load_fuel_w} W) should be below idle fuel ({idle_fuel_w} W) at low output"
        );
        assert!(
            (fuel_w - idle_fuel_w).abs() < 1.0,
            "after load_state, total fuel_w ({fuel_w} W) must equal idle fuel ({idle_fuel_w} W) at low output"
        );
    }

    // =======================================================================
    // Fuel consumption
    // =======================================================================

    #[test]
    fn fuel_consumption_at_rated_output_matches_formula() {
        let config = gen_config(&[]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        ramp_to_steady_state(&mut generator, 10_000.0, &base_env());

        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let output_w = generator.telemetry().get(tk::ELECTRIC_OUTPUT_KW).unwrap();
        let fuel_w = generator.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        let expected_fuel_w = output_w / 0.30;
        assert!(
            (fuel_w - expected_fuel_w).abs() < 1.0,
            "fuel_input_w={fuel_w}, expected={expected_fuel_w}"
        );
        // fuel accumulator is in W; should match directly
        assert!(
            (slots.fuel.get(FuelType::Gas) - fuel_w).abs() < 1.0,
            "fuel accumulator mismatch"
        );
    }

    #[test]
    fn curve_efficiency_changes_fuel_consumption_at_partial_load() {
        // With curve efficiency, partial load uses more fuel per kW than rated.
        let config = EquipmentConfig::from_typed(
            "Test Generator".to_string(),
            "Gas Generator".to_string(),
            GeneratorConfig {
                eta_electric: Some(0.95),
                efficiency_type: Some("curve".to_string()),
                efficiency_curve_points: Some(vec![
                    GeneratorEfficiencyCurvePoint {
                        capacity_ratio: 0.0,
                        efficiency_ratio: 0.0,
                    },
                    GeneratorEfficiencyCurvePoint {
                        capacity_ratio: 0.5,
                        efficiency_ratio: 1.0,
                    },
                    GeneratorEfficiencyCurvePoint {
                        capacity_ratio: 1.0,
                        efficiency_ratio: 1.0,
                    },
                ]),
                delta_w_per_s: Some(100000.0),
                ..minimal_generator_config()
            },
        )
        .unwrap();
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();

        // At rated (10 kW, cr=1.0): eta = 0.95*1.0 = 0.95
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 10000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();
        let eta_full = generator.telemetry().get(tk::ETA_ELECTRIC).unwrap();
        assert!(
            (eta_full - 0.95).abs() < 1e-6,
            "full load eta should be 0.95, got {eta_full}"
        );

        // At 25% load (2.5 kW, cr=0.25): eta = 0.95*0.5 = 0.475
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 2500.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
        slots.zero();
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();
        let eta_partial = generator.telemetry().get(tk::ETA_ELECTRIC).unwrap();
        assert!(
            (eta_partial - 0.475).abs() < 1e-6,
            "partial load eta should be 0.475, got {eta_partial}"
        );
        assert!(
            eta_partial < eta_full,
            "partial load should be less efficient"
        );
    }

    #[test]
    fn quadratic_efficiency_varies_with_load() {
        let config = gen_config(&[
            (KEY_ETA_ELECTRIC, 0.40.into()),
            (
                KEY_EFFICIENCY_TYPE,
                ConfigValue::Text("quadratic".to_string()),
            ),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();

        // cr=1.0: eff = 0.40 * 1.0 = 0.40
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 10000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();
        assert!(
            (generator.telemetry().get(tk::ETA_ELECTRIC).unwrap() - 0.40).abs() < 1e-6,
            "full load"
        );

        // cr=0.5: eff = 0.40 * 0.625 = 0.25
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 5000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
        slots.zero();
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();
        assert!(
            (generator.telemetry().get(tk::ETA_ELECTRIC).unwrap() - 0.25).abs() < 1e-6,
            "half load"
        );
    }

    // =======================================================================
    // Electrical port
    // =======================================================================

    #[test]
    fn electrical_port_is_negative_generation() {
        let config = gen_config(&[(KEY_DELTA_W_PER_S, 100000.0.into())]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 5000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();
        assert!(slots.electrical.generation_power_w < 0.0);
        assert!((slots.electrical.generation_power_w + generator.current_power_w).abs() < 1.0);
    }

    // =======================================================================
    // Ramp rate
    // =======================================================================

    #[test]
    fn ramp_rate_limits_power_increase_per_step() {
        let config = gen_config(&[
            (KEY_DELTA_W_PER_S, 2000.0.into()),
            (KEY_RATED_POWER_W, 10000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 10000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();

        let dt = Duration::from_secs(1);
        let mut slots = ports_for(&generator);
        slots.zero();
        generator.step(&base_env(), dt, &mut slots).unwrap();
        assert!(
            (generator.current_power_w - 2000.0).abs() < 1e-6,
            "step 1: got {}",
            generator.current_power_w
        );
        assert_eq!(generator.telemetry().get(tk::RAMP_LIMITED).unwrap(), 1.0);

        for _ in 0..4 {
            slots.zero();
            generator.step(&base_env(), dt, &mut slots).unwrap();
        }
        assert!(
            (generator.current_power_w - 10_000.0).abs() < 1e-6,
            "step 5: got {}",
            generator.current_power_w
        );
    }

    #[test]
    fn ramp_rate_does_not_limit_power_decrease() {
        // OCHRE Generator.py:129: ramp rate only constrains increasing generation.
        // Shutdown from 10 kW should happen in a single step, not be ramp-limited.
        let config = gen_config(&[(KEY_DELTA_W_PER_S, 1000.0.into())]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        ramp_to_steady_state(&mut generator, 10_000.0, &base_env());

        assert!(
            (generator.current_power_w - 10_000.0).abs() < 1e-6,
            "precondition: at 10 kW"
        );

        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 0.0000,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();
        assert!(
            generator.current_power_w < IDLE_W_THRESHOLD,
            "shutdown from 10 kW should be instant (no ramp limit on decrease), got {}",
            generator.current_power_w
        );
        assert_eq!(generator.mode, OperatingMode::Off);
    }

    // =======================================================================
    // Self-consumption controller
    // =======================================================================

    #[test]
    fn self_consumption_covers_net_load() {
        let config = gen_config(&[(KEY_DELTA_W_PER_S, 100000.0.into())]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();

        let mut slots = ports_for(&generator);
        slots.electrical.load_power_w = 4000.0;
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();
        assert!(
            (generator.current_power_w - 4000.0).abs() < 1e-6,
            "got {}",
            generator.current_power_w
        );
    }

    #[test]
    fn self_consumption_respects_import_limit() {
        let config = gen_config(&[
            (KEY_GRID_IMPORT_LIMIT_W, 2000.0.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();

        let mut slots = ports_for(&generator);
        slots.electrical.load_power_w = 5000.0;
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();
        assert!(
            (generator.current_power_w - 3000.0).abs() < 1e-6,
            "got {}",
            generator.current_power_w
        );
    }

    #[test]
    fn self_consumption_does_not_export_beyond_limit() {
        let config = gen_config(&[(KEY_DELTA_W_PER_S, 100000.0.into())]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();

        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();
        assert!(generator.current_power_w < IDLE_W_THRESHOLD);
        assert_eq!(generator.mode, OperatingMode::Off);
    }

    #[test]
    fn site_export_allowance_caps_generator_output() {
        // The allowance is the site's remaining total generation: a 2 kW load
        // with a 3 kW allowance may serve the load and export 1 kW, so the
        // 6 kW setpoint is clamped to 3 kW.
        let config = gen_config(&[(KEY_DELTA_W_PER_S, 100000.0.into())]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 6000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .expect("power setpoint");
        generator
            .set_site_export_allowances(crate::EquipmentSiteExportAllowances {
                max_ac_export_w: 3000.0,
                ..Default::default()
            })
            .expect("site allowance");

        let mut slots = ports_for(&generator);
        slots.electrical.load_power_w = 2000.0;
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();
        assert!(
            (generator.current_power_w - 3000.0).abs() < 1e-6,
            "got {}",
            generator.current_power_w
        );
        assert!(
            (slots.electrical.net_active_w() + 1000.0).abs() < 1e-6,
            "the export is the allowance minus the served load: {}",
            slots.electrical.net_active_w()
        );

        // A zero allowance blocks generation entirely.
        generator
            .set_site_export_allowances(crate::EquipmentSiteExportAllowances {
                max_ac_export_w: 0.0,
                ..Default::default()
            })
            .expect("zero site allowance");
        let mut blocked = ports_for(&generator);
        blocked.electrical.load_power_w = 2000.0;
        generator
            .step(&base_env(), Duration::from_secs(1), &mut blocked)
            .unwrap();
        assert!(
            generator.current_power_w < IDLE_W_THRESHOLD,
            "a zero allowance must block generation: {}",
            generator.current_power_w
        );

        // Both allowances were consumed by their steps. With no further
        // coordinator write, the persistent 6 kW setpoint is available again.
        let mut following = ports_for(&generator);
        following.electrical.load_power_w = 2000.0;
        generator
            .step(&base_env(), Duration::from_secs(1), &mut following)
            .unwrap();
        assert!(
            (generator.current_power_w - 6000.0).abs() < 1e-6,
            "the one-step allowance must not suppress later output: {}",
            generator.current_power_w
        );
    }

    #[test]
    fn local_net_bounds_generator_self_consumption_to_the_metred_load() {
        // Self-consumption serves the load above the import limit. The
        // coordinator's ZIP-adjusted local net (1.8 kW) sets that target, not
        // the raw 2 kW port load: with a 500 W import limit the generator
        // outputs 1.3 kW, leaving the 200 W ZIP gap as import.
        let config = gen_config(&[
            (KEY_GRID_IMPORT_LIMIT_W, 500.0.into()),
            (KEY_EXPORT_LIMIT_W, 0.0.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        generator
            .set_site_export_allowances(crate::EquipmentSiteExportAllowances {
                local_net_w: Some(1800.0),
                ..Default::default()
            })
            .expect("site allowance");

        let mut slots = ports_for(&generator);
        slots.electrical.load_power_w = 2000.0;
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();
        assert!(
            (generator.current_power_w - 1300.0).abs() < 1e-6,
            "the target is the metered net minus the import limit, got {}",
            generator.current_power_w
        );
    }

    #[test]
    fn capacity_min_clamps_up_below_threshold() {
        // OCHRE Generator.py get_power_limits: capacity_min sets a floor on
        // operating power. Requests below capacity_min are clamped UP, not shut off.
        let config = gen_config(&[
            (KEY_CAPACITY_MIN_W, 3000.0.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();

        // Load of 2 kW is below capacity_min of 3 kW → clamp up to 3 kW.
        let mut slots = ports_for(&generator);
        slots.electrical.load_power_w = 2000.0;
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();
        assert!(
            (generator.current_power_w - 3000.0).abs() < 1e-6,
            "should clamp up to capacity_min: {}",
            generator.current_power_w
        );

        // Load of 5 kW is above capacity_min → generator should run at requested load.
        slots.zero();
        slots.electrical.load_power_w = 5000.0;
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();
        assert!(
            (generator.current_power_w - 5000.0).abs() < 1e-6,
            "should run at 5 kW: {}",
            generator.current_power_w
        );
    }

    #[test]
    fn capacity_min_clamps_setpoint_up() {
        // OCHRE Generator.py get_power_limits: setpoint below capacity_min
        // is clamped UP to capacity_min (not shut off).
        let config = gen_config(&[
            (KEY_CAPACITY_MIN_W, 3000.0.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();

        // Setpoint of 1 kW is below capacity_min of 3 kW → clamp up to 3 kW.
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 1.0000,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();
        assert!(
            (generator.current_power_w - 3000.0).abs() < 1e-6,
            "setpoint below capacity_min should clamp up to 3 kW, got {}",
            generator.current_power_w
        );

        // Setpoint of 5 kW is above capacity_min → generator runs at 5 kW.
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 5000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
        slots.zero();
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();
        assert!(
            (generator.current_power_w - 5000.0).abs() < 1e-6,
            "setpoint above capacity_min should run at 5 kW, got {}",
            generator.current_power_w
        );
    }

    #[test]
    fn setpoint_zero_turns_off_despite_capacity_min() {
        // A setpoint of exactly 0 must shut the generator off, not clamp up
        // to capacity_min_w. Only positive-but-below-min values clamp up.
        let config = gen_config(&[
            (KEY_CAPACITY_MIN_W, 3000.0.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();

        // First bring generator online.
        ramp_to_steady_state(&mut generator, 5_000.0, &base_env());
        assert!(generator.current_power_w > 0.0, "precondition: running");

        // Set power to 0 -- should shut off, not clamp to 3 kW.
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 0.0000,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();
        assert!(
            generator.current_power_w < IDLE_W_THRESHOLD,
            "setpoint=0 should shut off generator, got {}",
            generator.current_power_w
        );
        assert_eq!(generator.mode, OperatingMode::Off);
    }

    // =======================================================================
    // Parasitic load
    // =======================================================================

    #[test]
    fn partial_bus_availability_scales_generator_flows_and_component_telemetry() {
        let cfg = gen_config(&[
            (KEY_ETA_THERMAL, ConfigValue::Float(0.4)),
            (KEY_LOOP_ID, ConfigValue::Float(1.0)),
            (KEY_FLOW_RATE_KG_S, ConfigValue::Float(1.0)),
            (KEY_SUPPLY_TEMP_C, ConfigValue::Float(80.0)),
            (KEY_RETURN_TEMP_C, ConfigValue::Float(20.0)),
            (KEY_PARASITIC_FRACTION, ConfigValue::Float(0.05)),
            (KEY_ZONE_ID, ConfigValue::Float(1.0)),
        ]);
        let run = |state: &EnvironmentState| {
            let mut generator = Generator::new(cfg.clone(), GeneratorKind::GasGenerator);
            generator.init(&cfg, state).unwrap();
            generator
                .apply_control(&ControlSignal::PowerSetpoint {
                    active_power_w: 5000.0,
                    reactive_power_var: None,
                    min_soc: None,
                    max_soc: None,
                })
                .unwrap();
            let mut ports = ports_for(&generator);
            generator
                .step(state, Duration::from_secs(1), &mut ports)
                .unwrap();
            (generator, ports)
        };

        let full = run(&base_env());
        let mut transfer_env = base_env();
        transfer_env.grid.voltage_pu = 0.0;
        transfer_env.grid.island_bus_voltage_pu = Some(1.0);
        transfer_env.grid.main_energized_fraction = 0.5;
        let partial = run(&transfer_env);

        for key in [
            tk::ELECTRIC_OUTPUT_KW,
            tk::PARASITIC_KW,
            tk::FUEL_INPUT_W,
            tk::FUEL_IDLE_W,
            tk::FUEL_LOAD_W,
            tk::THERMAL_AVAILABLE_W,
            tk::THERMAL_OUTPUT_W,
            tk::FLUE_LOSS_W,
            tk::JACKET_WATER_W,
            tk::LUBE_OIL_W,
            tk::EXHAUST_WATER_W,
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
            (partial.1.fluid[0].total_thermal_power_w
                - full.1.fluid[0].total_thermal_power_w * 0.5)
                .abs()
                < 1e-9
        );
        assert!(
            (partial.1.electrical.generation_power_w - full.1.electrical.generation_power_w * 0.5)
                .abs()
                < 1e-9
        );
    }

    #[test]
    fn parasitic_fraction_deducts_from_net_output() {
        // At 5% parasitic_fraction and 10 kW gross output, net electrical
        // should be 9.5 kW (electrical port receives -9.5 kW).
        let config = gen_config(&[
            (KEY_PARASITIC_FRACTION, 0.05.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();

        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 10000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let gross_w = generator.telemetry().get(tk::ELECTRIC_OUTPUT_KW).unwrap();
        let parasitic_w = generator.telemetry().get(tk::PARASITIC_KW).unwrap();
        let net_generation_w = slots.electrical.generation_power_w;

        assert!(
            (gross_w - 10_000.0).abs() < 1e-6,
            "gross output should be 10 kW, got {gross_w}"
        );
        assert!(
            (parasitic_w - 500.0).abs() < 1e-6,
            "parasitic should be 500 W (5 % of 10 kW), got {parasitic_w}"
        );
        assert!(
            (net_generation_w.abs() - 9500.0).abs() < 1.0,
            "net electrical should be 9.5 kW (9500 W), got {} W",
            net_generation_w.abs()
        );
    }

    #[test]
    fn parasitic_fraction_zero_produces_identical_behavior() {
        // Default parasitic_fraction = 0.0 must produce exactly the same
        // results as before the feature was added (backward compatibility).
        let config = gen_config(&[(KEY_DELTA_W_PER_S, 100000.0.into())]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();

        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 5000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let gross_w = generator.telemetry().get(tk::ELECTRIC_OUTPUT_KW).unwrap();
        let parasitic_w = generator.telemetry().get(tk::PARASITIC_KW).unwrap();
        let net_generation_w = slots.electrical.generation_power_w;

        assert!(
            (gross_w - 5000.0).abs() < 1e-6,
            "gross output should match setpoint"
        );
        assert!(
            parasitic_w < IDLE_W_THRESHOLD,
            "parasitic should be zero by default"
        );
        assert!(
            (net_generation_w.abs() - 5000.0).abs() < 1.0,
            "net should equal gross when parasitic_fraction = 0"
        );
    }

    #[test]
    fn parasitic_heat_goes_to_zone_when_zone_configured() {
        // Parasitic auxiliary power should be added as zone sensible heat gain.
        let config = gen_config(&[
            (KEY_PARASITIC_FRACTION, 0.05.into()),
            (KEY_ZONE_ID, 1.0.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();

        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 10000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let parasitic_w = generator.telemetry().get(tk::PARASITIC_KW).unwrap();
        assert!(parasitic_w > 0.0, "parasitic should be positive");

        let expected_parasitic_heat_w = parasitic_w;
        let zone_internal_gain =
            slots.thermal[0].sensible_for_category(ThermalCategory::InternalGain);
        // Zone receives parasitic heat as InternalGain *plus* combustion waste heat,
        // so the zone internal gain must be at least the parasitic contribution.
        assert!(
            zone_internal_gain >= expected_parasitic_heat_w - 1.0,
            "zone thermal gain ({zone_internal_gain} W) must include parasitic heat \
             ({expected_parasitic_heat_w} W), category InternalGain"
        );
    }

    #[test]
    fn parasitic_heat_not_written_without_zone() {
        // Without a zone configured, parasitic heat is silently discarded
        // (no thermal accumulator to receive it).
        let config = gen_config(&[
            (KEY_PARASITIC_FRACTION, 0.05.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();

        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 10000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        // No thermal accumulators were created because no zone is configured.
        assert!(
            slots.thermal.is_empty(),
            "no thermal port should be registered without a zone"
        );
        // Parasitic telemetry is still recorded even without a zone.
        let parasitic_w = generator.telemetry().get(tk::PARASITIC_KW).unwrap();
        assert!(
            (parasitic_w - 500.0).abs() < 1e-6,
            "parasitic telemetry still recorded"
        );
    }

    #[test]
    fn parasitic_fraction_accepted_in_valid_range() {
        let mut cfg = minimal_generator_config();
        cfg.parasitic_fraction = Some(0.0);
        assert!(cfg.validate().is_ok(), "0.0 should be valid");

        cfg.parasitic_fraction = Some(0.05);
        assert!(cfg.validate().is_ok(), "0.05 should be valid");

        cfg.parasitic_fraction = Some(0.5);
        assert!(cfg.validate().is_ok(), "0.5 should be valid");

        // 1.0 is rejected: a parasitic load equal to the gross output zeroes
        // the net output; the validated range is [0, 1).
        cfg.parasitic_fraction = Some(1.0);
        assert!(
            cfg.validate().is_err(),
            "1.0 must be rejected (parasitic_fraction range is [0, 1))"
        );
    }

    #[test]
    fn parasitic_fraction_rejects_out_of_range() {
        let mut cfg = minimal_generator_config();

        cfg.parasitic_fraction = Some(-0.1);
        assert!(
            cfg.validate().is_err(),
            "negative parasitic_fraction should be rejected"
        );

        cfg.parasitic_fraction = Some(1.5);
        assert!(
            cfg.validate().is_err(),
            "parasitic_fraction > 1.0 should be rejected"
        );
    }

    #[test]
    fn parasitic_fraction_rejects_nonfinite() {
        let mut cfg = minimal_generator_config();

        cfg.parasitic_fraction = Some(f64::NAN);
        assert!(
            cfg.validate().is_err(),
            "NaN parasitic_fraction should be rejected"
        );

        cfg.parasitic_fraction = Some(f64::INFINITY);
        assert!(
            cfg.validate().is_err(),
            "infinite parasitic_fraction should be rejected"
        );
    }

    #[test]
    fn two_timestep_parasitic_zone_heat_accumulates() {
        // Two timesteps with parasitic_fraction = 0.05: verify parasitic heat
        // accumulates in the zone thermal accumulator across steps.
        let config = gen_config(&[
            (KEY_PARASITIC_FRACTION, 0.05.into()),
            (KEY_ZONE_ID, 1.0.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();

        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 10000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();

        let mut slots = ports_for(&generator);

        // Step 1
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();
        let parasitic_kw_1 = generator.telemetry().get(tk::PARASITIC_KW).unwrap();
        assert!(
            (parasitic_kw_1 - 500.0).abs() < 1e-6,
            "step 1 parasitic should be 500 W"
        );

        // Step 2 (note: ports should NOT be zeroed between steps for accumulation test)
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();
        let parasitic_w_2 = generator.telemetry().get(tk::PARASITIC_KW).unwrap();
        assert!(
            (parasitic_w_2 - 500.0).abs() < 1e-6,
            "step 2 parasitic should be 500 W"
        );

        // The zone thermal accumulator internal gain should have ~2 * 0.5 kW = 1000 W
        let zone_internal_gain =
            slots.thermal[0].sensible_for_category(ThermalCategory::InternalGain);
        // Zone also gets combustion waste heat (fuel_w - electric), so this is a lower bound.
        // Parasitic contribution per step = 0.5 kW → 500 W; 2 steps = 1000 W.
        let min_expected_parasitic_w = 1000.0;
        assert!(
            zone_internal_gain >= min_expected_parasitic_w - 1.0,
            "zone {zone_internal_gain} W must be >= parasitic contribution {min_expected_parasitic_w} W"
        );
    }

    #[test]
    fn parasitic_fraction_near_one_mode_stays_standby_with_gross_output() {
        // At parasitic_fraction ≈ 1.0 with low output, gross output crosses
        // IDLE_W_THRESHOLD while net output falls below it. Mode must track
        // gross output (the engine is physically running and burning fuel) to
        // prevent validate_core_contract from rejecting Off with non-zero flows.
        let config = gen_config(&[
            (KEY_PARASITIC_FRACTION, 0.999999.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();

        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 1000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        assert!(
            generator.current_power_w > IDLE_W_THRESHOLD,
            "gross output {:.9} should exceed idle threshold",
            generator.current_power_w
        );
        assert_eq!(
            generator.mode,
            OperatingMode::Standby,
            "mode must be Standby when engine is running, got {:?}",
            generator.mode
        );
        assert_eq!(
            generator.core_output().state.operating_mode,
            Some(OperatingMode::Standby),
            "core_output mode must be Standby when engine is running, got {:?}",
            generator.core_output().state.operating_mode
        );
    }

    // =======================================================================
    // CHP thermal output
    // =======================================================================

    #[test]
    fn chp_thermal_output_matches_formula() {
        // CHP without fluid port: all non-electrical waste heat goes to zone.
        let config = gen_config(&[
            (KEY_ETA_THERMAL, 0.40.into()),
            (KEY_ZONE_ID, 1.0.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 6.0000,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();

        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let fuel_w = generator.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        let thermal_w = generator.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();
        let electric_w = generator.telemetry().get(tk::ELECTRIC_OUTPUT_KW).unwrap();
        assert!(
            (thermal_w - fuel_w * 0.40).abs() < 1.0,
            "Q_thermal = P_fuel * eta_thermal"
        );
        // Without a fluid port, zone receives ALL waste heat (q_thermal + q_flue).
        let total_waste_w = fuel_w - electric_w;
        assert!(
            (slots.thermal[0].sensible_gain_w - total_waste_w).abs() < 1.0,
            "zone should get all waste heat ({total_waste_w} W), got {} W",
            slots.thermal[0].sensible_gain_w
        );
    }

    #[test]
    fn chp_flue_loss_satisfies_energy_balance() {
        let config = gen_config(&[
            (KEY_ETA_THERMAL, 0.40.into()),
            (KEY_ZONE_ID, 1.0.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 5000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();

        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        // fuel_input_w, thermal_output_w, flue_loss_w are in W; electric_output_w is in kW
        let fuel_w = generator.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        let electric_w = generator.telemetry().get(tk::ELECTRIC_OUTPUT_KW).unwrap();
        let thermal_w = generator.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();
        let flue_w = generator.telemetry().get(tk::FLUE_LOSS_W).unwrap();
        assert!(
            (fuel_w - electric_w - thermal_w - flue_w).abs() < 1.0,
            "energy balance violated"
        );
    }

    // =======================================================================
    // Non-CHP waste heat
    // =======================================================================

    #[test]
    fn waste_heat_goes_to_zone_when_no_chp() {
        // Without CHP, all non-electrical energy becomes zone heat gains.
        // OCHRE: sensible_gain = (electric_w - power_input) * 1000
        let config = gen_config(&[
            (KEY_ZONE_ID, 1.0.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 6.0000,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();

        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let fuel_w = generator.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        let electric_w = generator.telemetry().get(tk::ELECTRIC_OUTPUT_KW).unwrap();
        let expected_heat_w = fuel_w - electric_w;

        assert!(expected_heat_w > 0.0, "waste heat must be positive");
        assert!(
            (slots.thermal[0].sensible_gain_w - expected_heat_w).abs() < 1.0,
            "zone heat should equal waste: got {}, expected {expected_heat_w}",
            slots.thermal[0].sensible_gain_w,
        );
    }

    // =======================================================================
    // CHP fluid port
    // =======================================================================

    #[test]
    fn chp_fluid_port_writes_when_loop_id_configured() {
        let config = gen_config(&[
            (KEY_ETA_THERMAL, 0.35.into()),
            (KEY_LOOP_ID, 7.0.into()),
            (KEY_FLOW_RATE_KG_S, 0.4.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 8000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();

        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();
        assert_eq!(slots.fluid.len(), 1);
        assert!(slots.fluid[0].total_flow_kg_s > 0.0);
    }

    #[test]
    fn chp_fluid_loop_id_required_for_fluid_port() {
        let config = gen_config(&[(KEY_ETA_THERMAL, 0.35.into())]);
        let generator = Generator::new(config, GeneratorKind::GasGenerator);
        assert!(
            !generator
                .ports()
                .iter()
                .any(|p| p.port_type == PortType::Fluid),
            "no fluid port without loop_id"
        );
    }

    #[test]
    fn init_rejects_zero_loop_id_for_chp() {
        let config = gen_config(&[(KEY_ETA_THERMAL, 0.35.into()), (KEY_LOOP_ID, 0.0.into())]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        assert!(
            generator
                .init(&config, &base_env())
                .unwrap_err()
                .to_string()
                .contains("loop_id")
        );
    }

    #[test]
    fn chp_with_fluid_port_zone_gets_flue_loss_not_q_thermal() {
        // When a CHP fluid port is configured, q_thermal goes to the fluid loop,
        // and the zone thermal port should receive only the flue loss (q_flue),
        // not q_thermal. Without this fix, q_thermal would be double-counted.
        let config = gen_config(&[
            (KEY_ETA_THERMAL, 0.40.into()),
            (KEY_ZONE_ID, 1.0.into()),
            (KEY_LOOP_ID, 7.0.into()),
            (KEY_FLOW_RATE_KG_S, 0.4.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 6.0000,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();

        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let fuel_w = generator.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        let electric_w = generator.telemetry().get(tk::ELECTRIC_OUTPUT_KW).unwrap();
        let thermal_w = generator.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();
        let flue_w = generator.telemetry().get(tk::FLUE_LOSS_W).unwrap();

        // Verify energy balance
        assert!(
            (fuel_w - electric_w - thermal_w - flue_w).abs() < 1.0,
            "energy balance violated"
        );

        // Zone should receive flue loss only (in W), not q_thermal
        assert!(
            (slots.thermal[0].sensible_gain_w - flue_w).abs() < 1.0,
            "zone should get q_flue ({flue_w} W), got {} W",
            slots.thermal[0].sensible_gain_w
        );

        // Fluid port should carry q_thermal as declared thermal_power_w and
        // the port data must be self-consistent (flow × Cp × ΔT ≈ thermal_power_w).
        assert_eq!(slots.fluid.len(), 1, "fluid port should be populated");
        assert!(
            thermal_w > 0.0,
            "q_thermal should be positive when CHP is active"
        );
        assert!(
            slots.fluid[0].total_flow_kg_s > 0.0,
            "fluid port should carry flow"
        );
        assert!(
            slots.fluid[0].total_thermal_power_w > 0.0,
            "fluid port should carry declared thermal_power_w"
        );
        let flow_implied_w = slots.fluid[0].total_flow_kg_s
            * CP_LIQUID_WATER_J_KG_K
            * (slots.fluid[0].mean_supply_temp_c - slots.fluid[0].mean_return_temp_c);
        let mismatch = (flow_implied_w - slots.fluid[0].total_thermal_power_w).abs();
        assert!(
            mismatch < 1.0,
            "fluid port data is self-inconsistent: flow-implied energy ({flow_implied_w} W) \
             != declared thermal_power_w ({declared} W); diff = {mismatch} W",
            declared = slots.fluid[0].total_thermal_power_w
        );
    }

    // =======================================================================
    // Per-stream heat recovery
    // =======================================================================

    #[test]
    fn per_stream_heat_recovery_sums_to_thermal_output() {
        // When per-stream eta fields are set directly, q_thermal_w must equal
        // the sum of the three individual streams.
        let config = gen_config(&[
            (KEY_ETA_JACKET_WATER, 0.12.into()),
            (KEY_ETA_LUBE_OIL, 0.04.into()),
            (KEY_ETA_EXHAUST, 0.24.into()),
            (KEY_ZONE_ID, 1.0.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 6.0000,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();

        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let fuel_w = generator.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        let q_jacket_w = generator.telemetry().get(tk::JACKET_WATER_W).unwrap();
        let q_lube_w = generator.telemetry().get(tk::LUBE_OIL_W).unwrap();
        let q_exhaust_w = generator.telemetry().get(tk::EXHAUST_WATER_W).unwrap();
        let q_thermal_w = generator.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();

        assert!(
            (q_jacket_w - fuel_w * 0.12).abs() < 1.0,
            "jacket water recovery should match eta_jacket_water"
        );
        assert!(
            (q_lube_w - fuel_w * 0.04).abs() < 1.0,
            "lube oil recovery should match eta_lube_oil"
        );
        assert!(
            (q_exhaust_w - fuel_w * 0.24).abs() < 1.0,
            "exhaust recovery should match eta_exhaust"
        );
        assert!(
            ((q_jacket_w + q_lube_w + q_exhaust_w) - q_thermal_w).abs() < 1.0,
            "per-stream sum must equal total thermal output"
        );
    }

    #[test]
    fn per_stream_fractions_applied_independently_at_partial_load() {
        // Each stream's eta is applied independently. At different PLRs,
        // each stream should scale proportionally with fuel_w.
        let config = gen_config(&[
            (KEY_ETA_JACKET_WATER, 0.10.into()),
            (KEY_ETA_LUBE_OIL, 0.05.into()),
            (KEY_ETA_EXHAUST, 0.25.into()),
            (KEY_ZONE_ID, 1.0.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();

        // Half load (5 kW): verify each stream scales independently.
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 5000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let fuel_w_half = generator.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        let jacket_half = generator.telemetry().get(tk::JACKET_WATER_W).unwrap();
        let lube_half = generator.telemetry().get(tk::LUBE_OIL_W).unwrap();
        let exhaust_half = generator.telemetry().get(tk::EXHAUST_WATER_W).unwrap();

        assert!(
            (jacket_half - fuel_w_half * 0.10).abs() < 1.0,
            "jacket at half load"
        );
        assert!(
            (lube_half - fuel_w_half * 0.05).abs() < 1.0,
            "lube at half load"
        );
        assert!(
            (exhaust_half - fuel_w_half * 0.25).abs() < 1.0,
            "exhaust at half load"
        );

        // Full load (10 kW): total is higher but fractions remain the same.
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 10000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
        slots.zero();
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let fuel_w_full = generator.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        let jacket_full = generator.telemetry().get(tk::JACKET_WATER_W).unwrap();
        let lube_full = generator.telemetry().get(tk::LUBE_OIL_W).unwrap();
        let exhaust_full = generator.telemetry().get(tk::EXHAUST_WATER_W).unwrap();

        assert!(
            (jacket_full - fuel_w_full * 0.10).abs() < 1.0,
            "jacket at full load"
        );
        assert!(
            (lube_full - fuel_w_full * 0.05).abs() < 1.0,
            "lube at full load"
        );
        assert!(
            (exhaust_full - fuel_w_full * 0.25).abs() < 1.0,
            "exhaust at full load"
        );

        // At full load, each stream is larger than at half load.
        assert!(
            jacket_full > jacket_half,
            "jacket should increase with load"
        );
        assert!(lube_full > lube_half, "lube should increase with load");
        assert!(
            exhaust_full > exhaust_half,
            "exhaust should increase with load"
        );
    }

    #[test]
    fn legacy_eta_thermal_backward_compat_sums_to_thermal_output() {
        // When only eta_thermal is provided (no per-stream fields), the
        // backward-compat distribution (jacket 30%, lube 10%, exhaust 60%)
        // should sum to the original q_thermal_w = fuel_w * eta_thermal.
        let config = gen_config(&[
            (KEY_ETA_THERMAL, 0.40.into()),
            (KEY_ZONE_ID, 1.0.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 6.0000,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();

        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let fuel_w = generator.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        let q_jacket_w = generator.telemetry().get(tk::JACKET_WATER_W).unwrap();
        let q_lube_w = generator.telemetry().get(tk::LUBE_OIL_W).unwrap();
        let q_exhaust_w = generator.telemetry().get(tk::EXHAUST_WATER_W).unwrap();
        let q_thermal_w = generator.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();

        // Legacy expectation: q_thermal_w = fuel_w * 0.40
        assert!(
            (q_thermal_w - fuel_w * 0.40).abs() < 1.0,
            "q_thermal should still match legacy formula"
        );
        // Per-stream sum should equal q_thermal_w
        let stream_sum = q_jacket_w + q_lube_w + q_exhaust_w;
        assert!(
            (stream_sum - q_thermal_w).abs() < 1.0,
            "per-stream sum should match total: sum={stream_sum}, q_thermal={q_thermal_w}"
        );
        // Engineering-estimate split fractions: jacket ~30%, lube ~10%, exhaust ~60%
        assert!(
            (q_jacket_w - q_thermal_w * 0.30).abs() < 1.0,
            "jacket should be ~30% of thermal: got {q_jacket_w}, expected ~{}",
            q_thermal_w * 0.30
        );
        assert!(
            (q_lube_w - q_thermal_w * 0.10).abs() < 1.0,
            "lube should be ~10% of thermal: got {q_lube_w}, expected ~{}",
            q_thermal_w * 0.10
        );
        assert!(
            (q_exhaust_w - q_thermal_w * 0.60).abs() < 1.0,
            "exhaust should be ~60% of thermal: got {q_exhaust_w}, expected ~{}",
            q_thermal_w * 0.60
        );
    }

    #[test]
    fn per_stream_energy_balance_closure() {
        // fuel_w == electrical_w + q_jacket_w + q_lube_w + q_exhaust_w + q_flue_w
        let config = gen_config(&[
            (KEY_ETA_JACKET_WATER, 0.12.into()),
            (KEY_ETA_LUBE_OIL, 0.04.into()),
            (KEY_ETA_EXHAUST, 0.24.into()),
            (KEY_ZONE_ID, 1.0.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 7.5000,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();

        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let fuel_w = generator.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        let electric_w = generator.telemetry().get(tk::ELECTRIC_OUTPUT_KW).unwrap();
        let q_jacket_w = generator.telemetry().get(tk::JACKET_WATER_W).unwrap();
        let q_lube_w = generator.telemetry().get(tk::LUBE_OIL_W).unwrap();
        let q_exhaust_w = generator.telemetry().get(tk::EXHAUST_WATER_W).unwrap();
        let q_flue_w = generator.telemetry().get(tk::FLUE_LOSS_W).unwrap();

        let balance = fuel_w - electric_w - q_jacket_w - q_lube_w - q_exhaust_w - q_flue_w;
        assert!(
            balance.abs() < 1.0,
            "energy balance violation: fuel={fuel_w}, elec={electric_w}, jacket={q_jacket_w}, \
             lube={q_lube_w}, exhaust={q_exhaust_w}, flue={q_flue_w}, residual={balance}"
        );
    }

    #[test]
    fn per_stream_supply_temps_registered_as_telemetry() {
        let config = gen_config(&[
            (KEY_ETA_JACKET_WATER, 0.12.into()),
            (KEY_ETA_EXHAUST, 0.24.into()),
        ]);
        let generator = Generator::new(config, GeneratorKind::GasGenerator);
        let names: Vec<&str> = generator
            .descriptor()
            .telemetry_fields
            .iter()
            .map(|f| f.name.as_ref())
            .collect();
        assert!(
            names.contains(&tk::SUPPLY_TEMP_JACKET_C),
            "missing supply_temp_jacket_c"
        );
        assert!(
            names.contains(&tk::SUPPLY_TEMP_EXHAUST_C),
            "missing supply_temp_exhaust_c"
        );
    }

    #[test]
    fn per_stream_telemetry_values_are_set_when_chp_active() {
        // All per-stream telemetry keys must be non-zero when CHP is active.
        let config = gen_config(&[
            (KEY_ETA_JACKET_WATER, 0.12.into()),
            (KEY_ETA_LUBE_OIL, 0.04.into()),
            (KEY_ETA_EXHAUST, 0.24.into()),
            (KEY_ZONE_ID, 1.0.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 6.0000,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();

        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let jacket_w = generator.telemetry().get(tk::JACKET_WATER_W).unwrap();
        let lube_w = generator.telemetry().get(tk::LUBE_OIL_W).unwrap();
        let exhaust_w = generator.telemetry().get(tk::EXHAUST_WATER_W).unwrap();
        let jacket_temp = generator.telemetry().get(tk::SUPPLY_TEMP_JACKET_C).unwrap();
        let exhaust_temp = generator
            .telemetry()
            .get(tk::SUPPLY_TEMP_EXHAUST_C)
            .unwrap();

        assert!(jacket_w > 0.0, "jacket water recovery should be positive");
        assert!(lube_w > 0.0, "lube oil recovery should be positive");
        assert!(exhaust_w > 0.0, "exhaust recovery should be positive");
        assert!(
            (jacket_temp - DEFAULT_SUPPLY_TEMP_JACKET_C).abs() < 1e-9,
            "supply_temp_jacket should be default"
        );
        assert!(
            (exhaust_temp - DEFAULT_SUPPLY_TEMP_EXHAUST_C).abs() < 1e-9,
            "supply_temp_exhaust should be default"
        );
    }

    #[test]
    fn per_stream_thermal_category_jacket_loss_when_no_fluid_port() {
        // Without a CHP fluid port, jacket+lube heat should be routed to
        // ThermalCategory::JacketLoss and exhaust+flue to InternalGain.
        // This tests the category-level splitting.
        let config = gen_config(&[
            (KEY_ETA_JACKET_WATER, 0.10.into()),
            (KEY_ETA_LUBE_OIL, 0.05.into()),
            (KEY_ETA_EXHAUST, 0.25.into()),
            (KEY_ZONE_ID, 1.0.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 5000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();

        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        // Total sensible gain = jacket + lube + exhaust + flue
        let fuel_w = generator.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        let electric_w = generator.telemetry().get(tk::ELECTRIC_OUTPUT_KW).unwrap();
        let total_waste_w = fuel_w - electric_w;

        assert!(
            !slots.thermal.is_empty(),
            "should have a thermal accumulator"
        );
        let acc = &slots.thermal[0];
        assert!(
            (acc.sensible_gain_w - total_waste_w).abs() < 1.0,
            "total zone sensible gain should equal waste heat: got {} W, expected {total_waste_w} W",
            acc.sensible_gain_w
        );

        // Jacket + lube should be in JacketLoss category
        let q_jacket_w = generator.telemetry().get(tk::JACKET_WATER_W).unwrap();
        let q_lube_w = generator.telemetry().get(tk::LUBE_OIL_W).unwrap();
        let jacket_loss_w = acc.sensible_for_category(ThermalCategory::JacketLoss);
        assert!(
            (jacket_loss_w - (q_jacket_w + q_lube_w)).abs() < 1.0,
            "JacketLoss category should contain jacket ({q_jacket_w}) + lube ({q_lube_w}), got {jacket_loss_w} W"
        );

        // Exhaust + flue should be in InternalGain category
        let q_exhaust_w = generator.telemetry().get(tk::EXHAUST_WATER_W).unwrap();
        let q_flue_w = generator.telemetry().get(tk::FLUE_LOSS_W).unwrap();
        let internal_gain_w = acc.sensible_for_category(ThermalCategory::InternalGain);
        assert!(
            (internal_gain_w - (q_exhaust_w + q_flue_w)).abs() < 1.0,
            "InternalGain category should contain exhaust ({q_exhaust_w}) + flue ({q_flue_w}), got {internal_gain_w} W"
        );
    }

    #[test]
    fn per_stream_load_state_restores_stream_telemetry() {
        // After save/load, the per-stream telemetry keys must be populated.
        let config = gen_config(&[
            (KEY_ETA_JACKET_WATER, 0.15.into()),
            (KEY_ETA_LUBE_OIL, 0.05.into()),
            (KEY_ETA_EXHAUST, 0.20.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        ramp_to_steady_state(&mut generator, 8_000.0, &base_env());

        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let bytes = generator.save_state().unwrap();
        let mut generator2 = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator2.init(&config, &base_env()).unwrap();
        generator2.load_state(&bytes).unwrap();

        assert!(
            generator2.telemetry().get(tk::JACKET_WATER_W).unwrap() > 0.0,
            "jacket water should be restored"
        );
        assert!(
            generator2.telemetry().get(tk::LUBE_OIL_W).unwrap() > 0.0,
            "lube oil should be restored"
        );
        assert!(
            generator2.telemetry().get(tk::EXHAUST_WATER_W).unwrap() > 0.0,
            "exhaust water should be restored"
        );
        assert!(
            generator2
                .telemetry()
                .get(tk::SUPPLY_TEMP_JACKET_C)
                .unwrap()
                > 0.0,
            "supply_temp_jacket should be restored"
        );
        assert!(
            generator2
                .telemetry()
                .get(tk::SUPPLY_TEMP_EXHAUST_C)
                .unwrap()
                > 0.0,
            "supply_temp_exhaust should be restored"
        );
    }

    #[test]
    fn per_stream_core_output_thermal_output_populated() {
        // When per-stream CHP is active, CoreOutput.flows.thermal_output_w
        // should be Some(q_thermal_w) rather than None.
        let config = gen_config(&[
            (KEY_ETA_JACKET_WATER, 0.12.into()),
            (KEY_ETA_EXHAUST, 0.24.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 5000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();

        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let co = generator.core_output();
        assert!(
            co.flows.thermal_output_w.is_some(),
            "thermal_output_w should be populated when CHP is active"
        );
        assert!(
            co.flows.thermal_output_w.unwrap() > 0.0,
            "thermal_output_w should be positive"
        );
    }

    // =======================================================================
    // Save/load state
    // =======================================================================

    #[test]
    fn save_load_state_round_trip() {
        let config = gen_config(&[]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        ramp_to_steady_state(&mut generator, 10_000.0, &base_env());

        let saved = generator.current_power_w;
        let bytes = generator.save_state().unwrap();

        let mut generator2 = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator2.init(&config, &base_env()).unwrap();
        generator2.load_state(&bytes).unwrap();

        assert!((generator2.current_power_w - saved).abs() < f64::EPSILON);
        assert_eq!(generator2.power_setpoint_w, Some(10_000.0));
        assert!(
            (generator2.telemetry().get(tk::ELECTRIC_OUTPUT_KW).unwrap() - saved).abs()
                < f64::EPSILON
        );
    }

    #[test]
    fn reinitialization_refreshes_telemetry_after_chp_schema_changes() {
        let plain = gen_config(&[(KEY_DELTA_W_PER_S, 100000.0.into())]);
        let chp = gen_config(&[
            (KEY_ETA_JACKET_WATER, 0.15.into()),
            (KEY_ETA_LUBE_OIL, 0.05.into()),
            (KEY_ETA_EXHAUST, 0.20.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
            (KEY_LOOP_ID, 7.0.into()),
        ]);
        let env = base_env();

        fn init_and_step(
            generator: &mut Generator,
            config: &EquipmentConfig,
            env: &EnvironmentState,
        ) {
            generator.init(config, env).unwrap();
            generator
                .apply_control(&ControlSignal::PowerSetpoint {
                    active_power_w: 5000.0,
                    reactive_power_var: None,
                    min_soc: None,
                    max_soc: None,
                })
                .unwrap();
            let mut ports = ports_for(generator);
            generator
                .step(env, Duration::from_secs(1), &mut ports)
                .unwrap();
        }

        fn stepped(config: &EquipmentConfig, env: &EnvironmentState) -> Generator {
            let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
            init_and_step(&mut generator, config, env);
            generator
        }

        fn telemetry_bits(generator: &Generator) -> std::collections::BTreeMap<&str, u64> {
            generator
                .telemetry()
                .iter()
                .map(|(key, value)| (key, value.to_bits()))
                .collect()
        }

        // Warm every base-channel cache before re-init adds the CHP keys.
        let mut reused = stepped(&plain, &env);
        init_and_step(&mut reused, &chp, &env);
        let fresh_chp = stepped(&chp, &env);
        assert!(
            reused
                .ports()
                .iter()
                .any(|port| port.port_type == PortType::Fluid),
            "fixture: the CHP config must declare its fluid loop"
        );
        assert!(
            fresh_chp.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap() > 0.0,
            "fixture: the CHP step must publish recovered heat"
        );
        assert_eq!(
            telemetry_bits(&reused),
            telemetry_bits(&fresh_chp),
            "adding the CHP schema must refresh every warm base-channel cache"
        );

        // Re-init back to the smaller schema and verify the base channels again.
        init_and_step(&mut reused, &plain, &env);
        let fresh_plain = stepped(&plain, &env);
        assert!(
            !fresh_plain.telemetry().contains_key(tk::THERMAL_OUTPUT_W),
            "fixture: the plain config has no CHP channels"
        );
        assert!(
            fresh_plain.telemetry().get(tk::ELECTRIC_OUTPUT_KW).unwrap() > 0.0,
            "fixture: the plain step must publish generation"
        );
        assert!(
            reused
                .ports()
                .iter()
                .all(|port| port.port_type != PortType::Fluid),
            "removing CHP must also remove its fluid loop from the reused generator"
        );
        assert_eq!(
            telemetry_bits(&reused),
            telemetry_bits(&fresh_plain),
            "replacing the CHP schema with the base schema must not leave stale writes"
        );
    }

    // =======================================================================
    // Efficiency validation
    // =======================================================================

    #[test]
    fn init_rejects_eta_sum_exceeding_one() {
        let config = gen_config(&[
            (KEY_ETA_ELECTRIC, 0.60.into()),
            (KEY_ETA_THERMAL, 0.50.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        let err = generator.init(&config, &base_env()).unwrap_err();
        assert!(
            err.to_string()
                .contains("generator eta_electric + eta_thermal must not exceed 1.0"),
            "unexpected validation error: {err}"
        );
    }

    #[test]
    fn init_rejects_zero_eta_electric() {
        let config = gen_config(&[(KEY_ETA_ELECTRIC, 0.0.into())]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        assert!(
            generator
                .init(&config, &base_env())
                .unwrap_err()
                .to_string()
                .contains("eta_electric")
        );
    }

    #[test]
    fn init_rejects_nonpositive_rated_power() {
        let config = gen_config(&[(KEY_RATED_POWER_W, 0.0.into())]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        assert!(
            generator
                .init(&config, &base_env())
                .unwrap_err()
                .to_string()
                .contains("rated_power_w")
        );
    }

    #[test]
    fn init_sets_eta_electric_telemetry_to_configured_value() {
        let config = gen_config(&[(KEY_ETA_ELECTRIC, 0.45.into())]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        assert!((generator.telemetry().get(tk::ETA_ELECTRIC).unwrap() - 0.45).abs() < f64::EPSILON);
    }

    #[test]
    fn init_rejects_invalid_capacity_min() {
        let config = gen_config(&[(KEY_CAPACITY_MIN_W, 20000.0.into())]); // > rated 10000
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        assert!(generator.init(&config, &base_env()).is_err());
    }

    #[test]
    fn init_rejects_unrecognised_efficiency_type_with_named_value() {
        let config = gen_config(&[(
            KEY_EFFICIENCY_TYPE,
            "quadractic".into(), // typo: should be "quadratic"
        )]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        let err = generator
            .init(&config, &base_env())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("quadractic"),
            "error message must name the unrecognised value; got: {err}"
        );
        assert!(
            err.contains("efficiency_type"),
            "error message must mention the field name; got: {err}"
        );
    }

    // =======================================================================
    // Registry
    // =======================================================================

    #[test]
    fn both_registry_entries_exist() {
        let registry = EquipmentRegistry::new();
        assert!(registry.get("Gas Generator").is_some());
        assert!(registry.get("Gas Fuel Cell").is_some());
    }

    #[test]
    fn registry_instantiates_both_types() {
        let registry = EquipmentRegistry::new();
        let gg = registry.create("Gas Generator", gen_config(&[])).unwrap();
        assert_eq!(gg.descriptor().equipment_type, "Gas Generator");
        let fc = registry.create("Gas Fuel Cell", gen_config(&[])).unwrap();
        assert_eq!(fc.descriptor().equipment_type, "Gas Fuel Cell");
    }

    // =======================================================================
    // CHP telemetry presence
    // =======================================================================

    #[test]
    fn chp_telemetry_fields_present_when_eta_thermal_positive() {
        let generator = Generator::new(
            gen_config(&[(KEY_ETA_THERMAL, 0.30.into()), (KEY_ZONE_ID, 1.0.into())]),
            GeneratorKind::GasGenerator,
        );
        let names: Vec<&str> = generator
            .descriptor()
            .telemetry_fields
            .iter()
            .map(|f| f.name.as_ref())
            .collect();
        assert!(names.contains(&tk::THERMAL_OUTPUT_W));
        assert!(names.contains(&tk::FLUE_LOSS_W));
    }

    #[test]
    fn no_chp_telemetry_fields_without_eta_thermal() {
        let generator = Generator::new(gen_config(&[]), GeneratorKind::GasGenerator);
        let names: Vec<&str> = generator
            .descriptor()
            .telemetry_fields
            .iter()
            .map(|f| f.name.as_ref())
            .collect();
        assert!(!names.contains(&tk::THERMAL_OUTPUT_W));
        assert!(!names.contains(&tk::FLUE_LOSS_W));
    }

    // =======================================================================
    // Control signals
    // =======================================================================

    #[test]
    fn mode_override_off_stops_generation() {
        let config = gen_config(&[(KEY_DELTA_W_PER_S, 100000.0.into())]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 5000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();
        assert!(generator.current_power_w > 0.0);

        generator
            .apply_control(&ControlSignal::ModeOverride {
                mode: OperatingMode::Off,
            })
            .unwrap();
        slots.zero();
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();
        assert!(generator.current_power_w < IDLE_W_THRESHOLD);
    }

    #[test]
    fn mode_override_standby_restores_self_consumption() {
        let config = gen_config(&[(KEY_DELTA_W_PER_S, 100000.0.into())]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 5000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
        assert!(generator.power_setpoint_w.is_some());

        generator
            .apply_control(&ControlSignal::ModeOverride {
                mode: OperatingMode::Standby,
            })
            .unwrap();
        assert!(generator.power_setpoint_w.is_none());

        // The mode release carries the same semantics as the Standby mode
        // command: return to self-consumption control.
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 5000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
        assert!(generator.power_setpoint_w.is_some());
        generator
            .apply_control(&ControlSignal::ModeOverrideRelease)
            .unwrap();
        assert!(
            generator.power_setpoint_w.is_none(),
            "the release must return the generator to its self-consumption control"
        );
    }

    #[test]
    fn self_consumption_capability_declared() {
        let generator = Generator::new(gen_config(&[]), GeneratorKind::GasGenerator);
        assert!(
            generator
                .descriptor()
                .control_capabilities
                .contains(ControlCapabilities::SELF_CONSUMPTION)
        );
    }

    /// A generator is an island source whenever it is enabled: it keeps the
    /// home bus energized during a utility outage (an outage is precisely
    /// when it runs) and is never gated off by a dead bus. Disabling
    /// self-consumption (with no setpoint) removes availability.
    #[test]
    fn generator_is_island_source_and_runs_during_outage() {
        let config = gen_config(&[(KEY_DELTA_W_PER_S, 100000.0.into())]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        assert!(
            generator.island_source_available(),
            "enabled generator can island the home"
        );

        // Utility outage: the generator picks up the house load — no gating.
        let mut env_outage = base_env();
        env_outage.grid.voltage_pu = 0.0;
        env_outage.grid.island_bus_voltage_pu = Some(1.0);
        let mut slots = ports_for(&generator);
        slots.electrical.load_power_w = 8.0;
        generator
            .step(&env_outage, Duration::from_secs(1), &mut slots)
            .unwrap();
        assert!(
            generator.current_power_w > IDLE_W_THRESHOLD,
            "generator serves the load during the outage, got {}",
            generator.current_power_w
        );

        // Disabled (no self-consumption, no setpoint): not an island source.
        generator
            .apply_control(&ControlSignal::SelfConsumption {
                enabled: false,
                solar_only_charging: false,
            })
            .unwrap();
        assert!(
            !generator.island_source_available(),
            "disabled generator cannot island the home"
        );
    }

    #[test]
    fn step_lag_dead_bus_keeps_the_legacy_generator_run() {
        let config = gen_config(&[(KEY_DELTA_W_PER_S, 100000.0.into())]);
        let run = |state: &EnvironmentState| {
            let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
            generator.init(&config, state).unwrap();
            generator
                .apply_control(&ControlSignal::PowerSetpoint {
                    active_power_w: 5000.0,
                    reactive_power_var: None,
                    min_soc: None,
                    max_soc: None,
                })
                .unwrap();
            let mut ports = ports_for(&generator);
            generator
                .step(state, Duration::from_secs(1), &mut ports)
                .unwrap();
            (generator, ports)
        };

        let full = run(&base_env());
        let mut dead_env = base_env();
        dead_env.grid.voltage_pu = 0.0;
        dead_env.grid.island_bus_voltage_pu = None;
        dead_env.grid.main_energized_fraction = 0.0;
        let dead = run(&dead_env);

        assert!(full.1.electrical.generation_power_w < 0.0);
        assert_eq!(
            dead.1.electrical.generation_power_w, full.1.electrical.generation_power_w,
            "a source's StepLag dead-bus step must retain its legacy generation"
        );
        assert_eq!(
            dead.0.telemetry().get(tk::FUEL_INPUT_W),
            full.0.telemetry().get(tk::FUEL_INPUT_W),
            "the legacy dead-bus generator run burns the same fuel"
        );
    }

    /// Only load-following control can offer additional same-step discharge
    /// to a downstream device; an explicit setpoint remains a fixed command.
    #[test]
    fn island_discharge_capability_requires_load_following_control() {
        let config = gen_config(&[(KEY_DELTA_W_PER_S, 100000.0.into())]);
        let env = base_env();
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &env).unwrap();
        assert_eq!(
            generator.available_island_discharge_w(&env, Duration::from_secs(60)),
            Some(10000.0)
        );

        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 1000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .expect("explicit generator setpoint");
        assert_eq!(
            generator.available_island_discharge_w(&env, Duration::from_secs(60)),
            None,
            "a fixed setpoint cannot follow a downstream recharge"
        );

        generator
            .apply_control(&ControlSignal::ModeOverrideRelease)
            .expect("release the fixed setpoint");
        assert_eq!(
            generator.available_island_discharge_w(&env, Duration::from_secs(60)),
            Some(10000.0),
            "releasing the command restores load-following capability"
        );
    }

    #[test]
    fn self_consumption_signal_disables_generation() {
        let config = gen_config(&[(KEY_DELTA_W_PER_S, 100000.0.into())]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();

        // Disable self-consumption mode.
        generator
            .apply_control(&ControlSignal::SelfConsumption {
                enabled: false,
                solar_only_charging: false,
            })
            .unwrap();

        // With net load present, generator should stay off because SC is disabled.
        let mut slots = ports_for(&generator);
        slots.electrical.load_power_w = 8.0;
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();
        assert!(
            generator.current_power_w < IDLE_W_THRESHOLD,
            "generator should be off when self_consumption disabled, got {}",
            generator.current_power_w
        );

        // Re-enable self-consumption -- should start generating again.
        generator
            .apply_control(&ControlSignal::SelfConsumption {
                enabled: true,
                solar_only_charging: false,
            })
            .unwrap();
        slots.zero();
        slots.electrical.load_power_w = 8.0;
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();
        assert!(
            generator.current_power_w > IDLE_W_THRESHOLD,
            "generator should run after re-enabling self_consumption, got {}",
            generator.current_power_w
        );
    }

    // =======================================================================
    // Standby mode (outage-only dispatch)
    // =======================================================================

    #[test]
    fn standby_mode_no_output_at_nominal_voltage() {
        // A standby generator must not dispatch during normal utility operation,
        // even with net load present.
        let config = gen_config(&[
            (KEY_STANDBY_MODE, ConfigValue::Bool(true)),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();

        let mut slots = ports_for(&generator);
        slots.electrical.load_power_w = 8.0;
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        assert!(
            generator.current_power_w < IDLE_W_THRESHOLD,
            "standby generator must not produce output at nominal voltage, got {}",
            generator.current_power_w
        );
        assert_eq!(generator.mode, OperatingMode::Off);
    }

    #[test]
    fn standby_mode_serves_load_during_outage() {
        // During a utility outage, a standby generator dispatches via
        // self-consumption to pick up the house load.
        let config = gen_config(&[
            (KEY_STANDBY_MODE, ConfigValue::Bool(true)),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();

        // Utility outage: voltage 0, islanded at 1.0 pu.
        let mut env_outage = base_env();
        env_outage.grid.voltage_pu = 0.0;
        env_outage.grid.island_bus_voltage_pu = Some(1.0);

        let mut slots = ports_for(&generator);
        slots.electrical.load_power_w = 8.0;
        generator
            .step(&env_outage, Duration::from_secs(1), &mut slots)
            .unwrap();

        assert!(
            generator.current_power_w > IDLE_W_THRESHOLD,
            "standby generator must serve load during outage, got {}",
            generator.current_power_w
        );
    }

    #[test]
    fn standby_mode_stops_on_restoration() {
        // After serving load during an outage, a standby generator must go
        // back off when the utility is restored.
        let config = gen_config(&[
            (KEY_STANDBY_MODE, ConfigValue::Bool(true)),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();

        // Outage: generator runs.
        let mut env_outage = base_env();
        env_outage.grid.voltage_pu = 0.0;
        env_outage.grid.island_bus_voltage_pu = Some(1.0);

        let mut slots = ports_for(&generator);
        slots.electrical.load_power_w = 8.0;
        generator
            .step(&env_outage, Duration::from_secs(1), &mut slots)
            .unwrap();
        assert!(generator.current_power_w > IDLE_W_THRESHOLD);

        // Restoration: generator stops (ramp down is instant on decrease).
        slots.zero();
        slots.electrical.load_power_w = 8.0;
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();
        assert!(
            generator.current_power_w < IDLE_W_THRESHOLD,
            "standby generator must stop on restoration, got {}",
            generator.current_power_w
        );
        assert_eq!(generator.mode, OperatingMode::Off);

        // Fuel must be zero after stopping.
        let fuel_w = generator.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        assert!(
            fuel_w < IDLE_W_THRESHOLD,
            "fuel must be zero after standby generator stops"
        );
    }

    // =======================================================================
    // grid_forming flag
    // =======================================================================

    #[test]
    fn grid_forming_false_disables_island_source() {
        let config = gen_config(&[(KEY_GRID_FORMING, ConfigValue::Bool(false))]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();

        assert!(
            !generator.island_source_available(),
            "grid_forming=false generator must not be an island source"
        );
    }

    #[test]
    fn standby_generator_is_island_source_while_idle() {
        // A standby generator at nominal voltage (idle) must still report
        // island_source_available() — it CAN island, that is its purpose.
        let config = gen_config(&[(KEY_STANDBY_MODE, ConfigValue::Bool(true))]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();

        // At nominal voltage, self-consumption is active but standby suppresses
        // dispatch — the generator is idle.
        let mut slots = ports_for(&generator);
        slots.electrical.load_power_w = 8.0;
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();
        assert!(
            generator.current_power_w < IDLE_W_THRESHOLD,
            "standby generator must be idle at nominal voltage"
        );

        assert!(
            generator.island_source_available(),
            "standby generator must report island_source_available while idle at nominal voltage"
        );
    }

    #[test]
    fn apply_control_rejects_unsupported_signal() {
        let mut generator = Generator::new(gen_config(&[]), GeneratorKind::GasGenerator);
        generator.init(&gen_config(&[]), &base_env()).unwrap();
        assert!(
            generator
                .apply_control(&ControlSignal::ThermalSetpoint {
                    heating_setpoint_c: Some(20.0),
                    cooling_setpoint_c: None,
                    deadband_c: None,
                })
                .is_err()
        );
    }

    // =======================================================================
    // Off state
    // =======================================================================

    #[test]
    fn off_state_produces_no_output() {
        let config = gen_config(&[]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();

        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        assert!(generator.telemetry().get(tk::FUEL_INPUT_W).unwrap() < IDLE_W_THRESHOLD);
        assert!(generator.telemetry().get(tk::FUEL_IDLE_W).unwrap() < IDLE_W_THRESHOLD);
        assert!(generator.telemetry().get(tk::ELECTRIC_OUTPUT_KW).unwrap() < IDLE_W_THRESHOLD);
        assert!(slots.electrical.generation_power_w.abs() < IDLE_W_THRESHOLD);
        assert!(slots.fuel.get(FuelType::Gas) < IDLE_W_THRESHOLD);
    }

    // =======================================================================
    // Regression: telemetry units (all must be kW, never W)
    // =======================================================================

    #[test]
    fn telemetry_fuel_input_is_in_watts() {
        // A 10 kW generator at rated output with eta=0.30 should report:
        //   electric_output_w = 10
        //   fuel_input_w       = (10/0.30)*1000 ≈ 33333 W
        let config = gen_config(&[]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        ramp_to_steady_state(&mut generator, 10_000.0, &base_env());

        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let fuel_w = generator.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        // At 10 kW electric / 0.30 eta → fuel ≈ 33333 W.
        let expected_fuel_w = 10_000.0 / 0.30;
        assert!(
            (fuel_w - expected_fuel_w).abs() < 1.0,
            "fuel_input_w={fuel_w}, expected≈{expected_fuel_w}"
        );
    }

    // =======================================================================
    // Regression: load_state telemetry completeness
    // =======================================================================

    #[test]
    fn load_state_restores_derived_telemetry() {
        let config = gen_config(&[]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        ramp_to_steady_state(&mut generator, 10_000.0, &base_env());

        // Run one step to populate all telemetry fields.
        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let bytes = generator.save_state().unwrap();

        let mut generator2 = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator2.init(&config, &base_env()).unwrap();
        generator2.load_state(&bytes).unwrap();

        let fuel_w = generator2.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        let eta = generator2.telemetry().get(tk::ETA_ELECTRIC).unwrap();

        assert!(
            fuel_w > 0.0,
            "fuel_input_w should be non-zero after load_state; got {fuel_w}"
        );
        assert!(
            eta > 0.0,
            "eta_electric should be non-zero after load_state; got {eta}"
        );

        // Consistency: fuel_w ≈ (electric_w * 1000) / eta
        let electric_w = generator2.telemetry().get(tk::ELECTRIC_OUTPUT_KW).unwrap();
        let expected_fuel_w = electric_w / eta;
        assert!(
            (fuel_w - expected_fuel_w).abs() < 1.0,
            "fuel_input_w ({fuel_w}) inconsistent with electric_output_w ({electric_w}) * 1000 / eta ({eta})"
        );
    }

    // =======================================================================
    // Telemetry field names are in watts (regression tests)
    // =======================================================================

    #[test]
    fn telemetry_field_names_are_fuel_input_w_thermal_output_w_flue_loss_w() {
        // Verify the exact field names -- old kW names must NOT appear.
        let generator_no_chp = Generator::new(gen_config(&[]), GeneratorKind::GasGenerator);
        let names_no_chp: Vec<&str> = generator_no_chp
            .descriptor()
            .telemetry_fields
            .iter()
            .map(|f| f.name.as_ref())
            .collect();
        assert!(
            names_no_chp.contains(&tk::FUEL_INPUT_W),
            "must use fuel_input_w"
        );
        assert!(
            !names_no_chp.contains(&"fuel_input_kw"),
            "old kW name must not appear"
        );
        assert!(
            !names_no_chp.contains(&"thermal_output_kw"),
            "old kW name must not appear"
        );
        assert!(
            !names_no_chp.contains(&"flue_loss_kw"),
            "old kW name must not appear"
        );

        let generator_chp = Generator::new(
            gen_config(&[(KEY_ETA_THERMAL, 0.30.into()), (KEY_ZONE_ID, 1.0.into())]),
            GeneratorKind::GasGenerator,
        );
        let names_chp: Vec<&str> = generator_chp
            .descriptor()
            .telemetry_fields
            .iter()
            .map(|f| f.name.as_ref())
            .collect();
        assert!(names_chp.contains(&tk::FUEL_INPUT_W));
        assert!(
            names_chp.contains(&tk::THERMAL_OUTPUT_W),
            "must use thermal_output_w"
        );
        assert!(names_chp.contains(&tk::FLUE_LOSS_W), "must use flue_loss_w");
    }

    #[test]
    fn telemetry_values_are_in_watts_not_kilowatts() {
        // A 5 kW generator at 50 % load: 6-point curve er ≈ 0.8602,
        // eta = 0.25 * 0.8602 ≈ 0.2151, fuel = 5000 / 0.2151 ≈ 23250 W.
        let config = gen_config(&[
            (KEY_ETA_ELECTRIC, 0.25.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
            (KEY_ETA_THERMAL, 0.30.into()),
            (KEY_ZONE_ID, 1.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 5000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let fuel_w = generator.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        let thermal_w = generator.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();
        let flue_w = generator.telemetry().get(tk::FLUE_LOSS_W).unwrap();

        // fuel_input_w should be ~23249 W at 50 % load with curve efficiency
        let expected_fuel_w = 5000.0 / (0.25 * 0.86024);
        assert!(
            (fuel_w - expected_fuel_w).abs() < 1.0,
            "fuel_input_w={fuel_w}, expected={expected_fuel_w} (watts)"
        );
        // thermal_output_w should be fuel_w * eta_thermal = expected_fuel * 0.30 ≈ 6975 W
        let expected_thermal_w = fuel_w * 0.30;
        assert!(
            (thermal_w - expected_thermal_w).abs() < 1.0,
            "thermal_output_w={thermal_w}, expected={expected_thermal_w} (watts)"
        );
        // flue_loss_w = fuel_w - electric_w - thermal_w
        let expected_flue_w = fuel_w - 5000.0 - thermal_w;
        assert!(
            (flue_w - expected_flue_w).abs() < 1.0,
            "flue_loss_w={flue_w}, expected={expected_flue_w} (watts)"
        );
    }

    // =======================================================================
    // FuelCell defaults to curve efficiency
    // =======================================================================

    #[test]
    fn fuel_cell_defaults_to_curve_efficiency() {
        // Create a FuelCell without specifying efficiency_type -- it must default to Curve,
        // not Constant. For FuelCell, the DC stack power is higher than AC because of
        // inverter losses (default inverter_efficiency = 0.95), so the capacity_ratio
        // at 2.5 kW AC is 2.5/0.95/10 = 0.263, giving eta ≈ 0.5.
        let config = gen_config(&[
            (KEY_ETA_ELECTRIC, 0.95.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut fc = Generator::new(config.clone(), GeneratorKind::FuelCell);
        fc.init(&config, &base_env()).unwrap();

        // At cr=1.0 DC (≈9.5 kW AC for fuel cell), curve and constant both return rated.
        // At cr≈0.263 (2.5 kW AC), the 6-point default curve interpolates:
        //   cr=0.263 between (0.167,0.62) and (0.333,0.78) → er≈0.7125,
        //   eta = 0.95 * 0.7125 ≈ 0.677.
        // Constant at any cr: eta = 0.95
        fc.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 2500.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        let mut slots = ports_for(&fc);
        fc.step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let eta = fc.telemetry().get(tk::ETA_ELECTRIC).unwrap();
        assert!(
            (eta - 0.677).abs() < 1e-2,
            "FuelCell at 2.5 kW AC (cr≈0.263) should use curve efficiency (eta≈0.677), got {eta}. \
             This indicates the default is Constant rather than Curve."
        );
    }

    // GeneratorConfig typed round-trip and validation tests

    fn minimal_generator_config() -> GeneratorConfig {
        GeneratorConfig {
            equipment_id: None,
            zone_id: None,
            fuel_type: Some(FuelType::Gas),
            rated_power_w: 10000.0,
            eta_electric: None,
            eta_thermal: None,
            eta_jacket_water: None,
            eta_lube_oil: None,
            eta_exhaust: None,
            efficiency_type: None,
            // The hardcoded fallback curve is gone: a curve config without
            // points is a typed error, so the minimal test config carries
            // the shipped defaults curve's points.
            efficiency_curve_points: Some(vec![
                GeneratorEfficiencyCurvePoint {
                    capacity_ratio: 0.0,
                    efficiency_ratio: 0.0,
                },
                GeneratorEfficiencyCurvePoint {
                    capacity_ratio: 0.1,
                    efficiency_ratio: 0.47,
                },
                GeneratorEfficiencyCurvePoint {
                    capacity_ratio: 0.167,
                    efficiency_ratio: 0.62,
                },
                GeneratorEfficiencyCurvePoint {
                    capacity_ratio: 0.333,
                    efficiency_ratio: 0.78,
                },
                GeneratorEfficiencyCurvePoint {
                    capacity_ratio: 0.666,
                    efficiency_ratio: 0.94,
                },
                GeneratorEfficiencyCurvePoint {
                    capacity_ratio: 1.0,
                    efficiency_ratio: 1.0,
                },
            ]),
            delta_w_per_s: None,
            capacity_min_w: None,
            grid_import_limit_w: None,
            export_limit_w: None,
            loop_id: None,
            flow_rate_kg_s: None,
            supply_temp_c: None,
            return_temp_c: None,
            inverter_efficiency: None,
            stack_temp_c: None,
            stack_cooler_r0: None,
            stack_cooler_r1: None,
            stack_cooler_r2: None,
            stack_cooler_r3: None,
            stack_nominal_temp_c: None,
            heat_rec_max_temp_c: None,
            no_load_fuel_fraction: None,
            grid_forming: None,
            standby_mode: None,
            parasitic_fraction: None,
        }
    }

    #[test]
    fn generator_config_round_trips_via_equipment_config() {
        let cfg = minimal_generator_config();
        let ec = EquipmentConfig::from_typed(
            "test_gen".to_string(),
            "Gas Generator".to_string(),
            cfg.clone(),
        )
        .unwrap();
        assert!(ec.is_typed());
        let recovered: GeneratorConfig = ec.typed().unwrap();
        assert_eq!(recovered.rated_power_w, cfg.rated_power_w);
    }

    #[test]
    fn generator_config_round_trips_efficiency_curve_points() {
        let mut cfg = minimal_generator_config();
        cfg.efficiency_type = Some("curve".to_string());
        cfg.efficiency_curve_points = Some(vec![
            GeneratorEfficiencyCurvePoint {
                capacity_ratio: 0.0,
                efficiency_ratio: 0.0,
            },
            GeneratorEfficiencyCurvePoint {
                capacity_ratio: 0.5,
                efficiency_ratio: 0.9,
            },
            GeneratorEfficiencyCurvePoint {
                capacity_ratio: 1.0,
                efficiency_ratio: 1.0,
            },
        ]);
        let ec = EquipmentConfig::from_typed(
            "test_gen".to_string(),
            "Gas Generator".to_string(),
            cfg.clone(),
        )
        .unwrap();
        let recovered: GeneratorConfig = ec.typed().unwrap();
        assert_eq!(
            recovered.efficiency_curve_points,
            cfg.efficiency_curve_points
        );
    }

    #[test]
    fn generator_config_rejects_unknown_fields() {
        use crate::config::ConfigPayload;
        let json = serde_json::json!({
            "rated_power_w": 10000.0,
            "mystery_field": "oops"
        });
        let ec = EquipmentConfig::with_payload(
            "gen".to_string(),
            "Gas Generator".to_string(),
            ConfigPayload::Typed {
                type_name: "Generator".to_string(),
                version: 1,
                data: json,
            },
        );
        let result: crate::Result<GeneratorConfig> = ec.typed();
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("unknown field"));
    }

    #[test]
    fn generator_config_validate_rejects_zero_rated_power() {
        let mut cfg = minimal_generator_config();
        cfg.rated_power_w = 0.0;
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn generator_config_validate_rejects_efficiency_sum_exceeding_1() {
        let mut cfg = minimal_generator_config();
        cfg.eta_electric = Some(0.7);
        cfg.eta_thermal = Some(0.5);
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn generator_config_validate_rejects_curve_with_too_few_points() {
        let mut cfg = minimal_generator_config();
        cfg.efficiency_type = Some("curve".to_string());
        cfg.efficiency_curve_points = Some(vec![GeneratorEfficiencyCurvePoint {
            capacity_ratio: 0.0,
            efficiency_ratio: 0.0,
        }]);
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn generator_config_validate_rejects_curve_with_non_monotonic_capacity_ratio() {
        let mut cfg = minimal_generator_config();
        cfg.efficiency_type = Some("curve".to_string());
        cfg.efficiency_curve_points = Some(vec![
            GeneratorEfficiencyCurvePoint {
                capacity_ratio: 0.0,
                efficiency_ratio: 0.0,
            },
            GeneratorEfficiencyCurvePoint {
                capacity_ratio: 0.6,
                efficiency_ratio: 0.8,
            },
            GeneratorEfficiencyCurvePoint {
                capacity_ratio: 0.5,
                efficiency_ratio: 1.0,
            },
        ]);
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn generator_config_validate_rejects_curve_capacity_ratio_out_of_range() {
        let mut cfg = minimal_generator_config();
        cfg.efficiency_type = Some("curve".to_string());
        cfg.efficiency_curve_points = Some(vec![
            GeneratorEfficiencyCurvePoint {
                capacity_ratio: 0.0,
                efficiency_ratio: 0.0,
            },
            GeneratorEfficiencyCurvePoint {
                capacity_ratio: 1.1,
                efficiency_ratio: 1.0,
            },
        ]);
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn generator_config_validate_passes_for_valid_chp() {
        let mut cfg = minimal_generator_config();
        cfg.eta_electric = Some(0.35);
        cfg.eta_thermal = Some(0.45);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn chp_fluid_port_capacity_check_passes_when_flow_adequate() {
        let mut cfg = minimal_generator_config();
        cfg.eta_electric = Some(0.35);
        cfg.eta_thermal = Some(0.40);
        cfg.loop_id = Some(1);
        cfg.flow_rate_kg_s = Some(0.3); // peak ~11.4 kW needs ≥0.26 kg/s at ΔT=10°C
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn chp_fluid_port_capacity_check_rejects_undersized_flow() {
        let mut cfg = minimal_generator_config();
        cfg.eta_electric = Some(0.35);
        cfg.eta_thermal = Some(0.40);
        cfg.loop_id = Some(1);
        cfg.flow_rate_kg_s = Some(0.01);
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn chp_fluid_port_rejects_supply_not_greater_than_return() {
        let mut cfg = minimal_generator_config();
        cfg.eta_electric = Some(0.35);
        cfg.eta_thermal = Some(0.40);
        cfg.loop_id = Some(1);
        cfg.flow_rate_kg_s = Some(0.3);
        cfg.supply_temp_c = Some(50.0);
        cfg.return_temp_c = Some(60.0);
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn chp_fluid_port_skips_validation_when_no_chp() {
        let mut cfg = minimal_generator_config();
        cfg.eta_electric = Some(0.35);
        cfg.eta_thermal = Some(0.0);
        cfg.loop_id = Some(1);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn core_output_operating_mode_reflects_generator_state() {
        let config = gen_config(&[(KEY_DELTA_W_PER_S, 100000.0.into())]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();

        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();
        assert_eq!(
            generator.core_output().state.operating_mode,
            Some(OperatingMode::Off),
            "idle generator must report Off"
        );

        ramp_to_steady_state(&mut generator, 5_000.0, &base_env());
        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();
        assert_eq!(
            generator.core_output().state.operating_mode,
            Some(OperatingMode::Standby),
            "running generator must report Standby"
        );
    }

    #[test]
    fn typed_init_uses_fuel_type_enum_directly() {
        let cfg = GeneratorConfig {
            fuel_type: Some(FuelType::Propane),
            ..minimal_generator_config()
        };
        let ec =
            EquipmentConfig::from_typed("typed_gen".to_string(), "Gas Generator".to_string(), cfg)
                .unwrap();
        let env = base_env();
        let mut r#gen = Generator::new(ec.clone(), GeneratorKind::GasGenerator);
        r#gen.init(&ec, &env).expect("typed init");

        assert_eq!(r#gen.descriptor().fuel, FuelType::Propane);
    }

    // =======================================================================
    // Fuel-cell-specific physics tests
    // =======================================================================

    #[test]
    fn fuel_cell_dc_power_exceeds_ac_power_by_inverter_loss() {
        // A FuelCell with inverter_efficiency < 1.0 must produce more DC
        // than AC to compensate for inverter conversion losses.
        let config = gen_config(&[
            (KEY_ETA_ELECTRIC, 0.50.into()),
            (KEY_INVERTER_EFFICIENCY, 0.90.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut fc = Generator::new(config.clone(), GeneratorKind::FuelCell);
        fc.init(&config, &base_env()).unwrap();

        fc.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        let mut slots = ports_for(&fc);
        fc.step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let ac_w = fc.telemetry().get(tk::ELECTRIC_OUTPUT_KW).unwrap();
        let dc_w = fc.telemetry().get(tk::FUEL_CELL_DC_KW).unwrap();
        let inv_loss_w = fc.telemetry().get(tk::FUEL_CELL_INVERTER_LOSS_W).unwrap();

        // AC output matches the setpoint.
        assert!((ac_w - 5000.0).abs() < 1e-6, "AC output should be 5 kW");
        // DC must be higher than AC because inverter has losses.
        assert!(dc_w > ac_w, "DC ({dc_w} W) must exceed AC ({ac_w} W)");
        // P_ac = P_dc * inverter_efficiency
        assert!(
            (ac_w - dc_w * 0.90).abs() < 1e-6,
            "P_ac = P_dc * inverter_eta: {ac_w} != {dc_w} * 0.90"
        );
        // Inverter loss = DC - AC
        let expected_loss = dc_w - ac_w;
        assert!(
            (inv_loss_w - expected_loss).abs() < 1.0,
            "inverter_loss_w={inv_loss_w}, expected={expected_loss}"
        );
    }

    #[test]
    fn fuel_cell_stack_heat_polynomial_matches_energyplus() {
        // EnergyPlus FuelCellElectricGenerator.cc:1862:
        //   qs_cool = (r0 + r1*(Tstack - Tnom)) * (1 + r2*Pel + r3*Pel^2) * Pel
        // With r0=0.2, r1=0.0, r2=0.0, r3=0.0:
        //   qs_cool = 0.2 * Pel (20 % of DC power as stack heat)
        let config = gen_config(&[
            (KEY_ETA_ELECTRIC, 0.50.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
            (KEY_STACK_COOLER_R0, 0.20.into()),
            (KEY_STACK_COOLER_R1, 0.0.into()),
            (KEY_STACK_COOLER_R2, 0.0.into()),
            (KEY_STACK_COOLER_R3, 0.0.into()),
            (KEY_STACK_NOMINAL_TEMP_C, 70.0.into()),
            (KEY_STACK_TEMP_C, 70.0.into()),
        ]);
        let mut fc = Generator::new(config.clone(), GeneratorKind::FuelCell);
        fc.init(&config, &base_env()).unwrap();

        fc.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        let mut slots = ports_for(&fc);
        fc.step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let dc_w = fc.telemetry().get(tk::FUEL_CELL_DC_KW).unwrap();
        let stack_heat_w = fc.telemetry().get(tk::FUEL_CELL_STACK_HEAT_W).unwrap();
        // With r0=0.2 and all other coeffs zero: qs_cool = 0.2 * P_dc_W
        let expected_heat_w = 0.20 * dc_w;
        assert!(
            (stack_heat_w - expected_heat_w).abs() < 1.0,
            "stack cooling: {stack_heat_w} W, expected {expected_heat_w} W"
        );
    }

    #[test]
    fn fuel_cell_stack_heat_scales_with_temperature_offset() {
        // When Tstack > Tnom and r1 > 0, stack heat increases with temperature.
        // qs_cool = (r0 + r1*(Tstack - Tnom)) * Pel (with r2=r3=0)
        let config = gen_config(&[
            (KEY_ETA_ELECTRIC, 0.50.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
            (KEY_STACK_COOLER_R0, 0.10.into()),
            (KEY_STACK_COOLER_R1, 0.005.into()), // 0.5%/°C
            (KEY_STACK_COOLER_R2, 0.0.into()),
            (KEY_STACK_COOLER_R3, 0.0.into()),
            (KEY_STACK_NOMINAL_TEMP_C, 70.0.into()),
            (KEY_STACK_TEMP_C, 80.0.into()), // 10°C above nominal
        ]);
        let mut fc = Generator::new(config.clone(), GeneratorKind::FuelCell);
        fc.init(&config, &base_env()).unwrap();

        fc.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        let mut slots = ports_for(&fc);
        fc.step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let dc_w = fc.telemetry().get(tk::FUEL_CELL_DC_KW).unwrap();
        let stack_heat_w = fc.telemetry().get(tk::FUEL_CELL_STACK_HEAT_W).unwrap();
        // (r0 + r1*10) * Pel = (0.10 + 0.005*10) * Pel = 0.15 * Pel
        let expected_heat_w = (0.10 + 0.005 * 10.0) * dc_w;
        assert!(
            (stack_heat_w - expected_heat_w).abs() < 1.0,
            "stack cooling with temp offset: {stack_heat_w} W, expected {expected_heat_w} W"
        );
    }

    #[test]
    fn fuel_cell_stack_heat_r2_coefficient_uses_watt_units() {
        // Regression: verify that r2 and r3 use 1/W and 1/W² (EnergyPlus convention).
        // Before the fix, the function accepted kW causing r2/r3 to be off by 1e3/1e6.
        // r2=2e-5 (1/W), Pel=~5263 W → r2*Pel = 0.1053 → fuel_curve_power_factor = 1.1053
        let config = gen_config(&[
            (KEY_ETA_ELECTRIC, 0.50.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
            (KEY_STACK_COOLER_R0, 0.20.into()),
            (KEY_STACK_COOLER_R1, 0.0.into()),
            (KEY_STACK_COOLER_R2, 2e-5.into()),
            (KEY_STACK_COOLER_R3, 0.0.into()),
            (KEY_STACK_NOMINAL_TEMP_C, 70.0.into()),
            (KEY_STACK_TEMP_C, 70.0.into()),
            (KEY_INVERTER_EFFICIENCY, 0.95.into()),
        ]);
        let mut fc = Generator::new(config.clone(), GeneratorKind::FuelCell);
        fc.init(&config, &base_env()).unwrap();

        fc.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        let mut slots = ports_for(&fc);
        fc.step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let dc_w = fc.telemetry().get(tk::FUEL_CELL_DC_KW).unwrap();
        let stack_heat_w = fc.telemetry().get(tk::FUEL_CELL_STACK_HEAT_W).unwrap();
        // Pel = dc_w * 1000, fuel_curve_power_factor = 1 + r2*Pel = 1 + 2e-5 * Pel
        let pel_w = dc_w;
        let fuel_curve_power_factor = 1.0 + 2e-5 * pel_w;
        let expected_heat_w = 0.20 * fuel_curve_power_factor * pel_w;
        assert!(
            (stack_heat_w - expected_heat_w).abs() < 1.0,
            "r2=2e-5: stack_heat={stack_heat_w} W, expected={expected_heat_w} W (dc={dc_w} kW, pel={pel_w} W, fuel_curve_pf={fuel_curve_power_factor})"
        );
    }

    #[test]
    fn fuel_cell_telemetry_fields_registered() {
        // A FuelCell must register three fuel-cell-specific telemetry fields.
        let fc = Generator::new(gen_config(&[]), GeneratorKind::FuelCell);
        let names: Vec<&str> = fc
            .descriptor()
            .telemetry_fields
            .iter()
            .map(|f| f.name.as_ref())
            .collect();
        for expected in &[
            tk::FUEL_CELL_DC_KW,
            tk::FUEL_CELL_INVERTER_LOSS_W,
            tk::FUEL_CELL_STACK_HEAT_W,
        ] {
            assert!(
                names.contains(expected),
                "FuelCell missing telemetry field: {expected}"
            );
        }
    }

    #[test]
    fn fuel_cell_fuel_consumption_includes_inverter_loss() {
        // With inverter_efficiency < 1.0, a FuelCell requires more fuel per kW
        // of AC output than a GasGenerator with the same eta_electric.
        // Both generators use constant efficiency so the only difference is
        // the inverter loss.
        let config_gg = gen_config(&[
            (KEY_ETA_ELECTRIC, 0.50.into()),
            (
                KEY_EFFICIENCY_TYPE,
                ConfigValue::Text("constant".to_string()),
            ),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let config_fc = gen_config(&[
            (KEY_ETA_ELECTRIC, 0.50.into()),
            (
                KEY_EFFICIENCY_TYPE,
                ConfigValue::Text("constant".to_string()),
            ),
            (KEY_INVERTER_EFFICIENCY, 0.90.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);

        let mut gg = Generator::new(config_gg.clone(), GeneratorKind::GasGenerator);
        gg.init(&config_gg, &base_env()).unwrap();
        let mut fc = Generator::new(config_fc.clone(), GeneratorKind::FuelCell);
        fc.init(&config_fc, &base_env()).unwrap();

        // Run GasGenerator at 5 kW AC with eta=0.50.
        gg.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        gg.step(&base_env(), Duration::from_secs(1), &mut ports_for(&gg))
            .unwrap();

        // Run FuelCell at 5 kW AC with eta=0.50, inverter=0.90.
        fc.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        fc.step(&base_env(), Duration::from_secs(1), &mut ports_for(&fc))
            .unwrap();

        let fuel_gg_w = gg.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        let fuel_fc_w = fc.telemetry().get(tk::FUEL_INPUT_W).unwrap();

        // GasGenerator fuel = 5 kW AC / 0.50 = 10000 W
        assert!((fuel_gg_w - 10_000.0).abs() < 1.0);
        // FuelCell fuel = (5 kW / 0.90) DC / 0.50 = 5.5556 kW / 0.50 = 11111 W
        assert!(
            fuel_fc_w > fuel_gg_w,
            "FuelCell should use more fuel due to inverter loss"
        );
        assert!(
            (fuel_fc_w - 11_111.111_1).abs() < 20.0,
            "FuelCell fuel should be ~11111 W, got {fuel_fc_w}"
        );
    }

    #[test]
    fn gas_generator_unchanged_by_fuel_cell_changes() {
        // Regression: A GasGenerator with default config (curve efficiency)
        // must use the 6-point part-load efficiency curve.
        let config = gen_config(&[
            (KEY_ETA_ELECTRIC, 0.30.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();

        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 5000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        // 5 kW AC at 50 % load: curve er ≈ 0.86024, eta = 0.30 * 0.86024 ≈ 0.2581,
        // fuel = 5000 / 0.2581 ≈ 19374 W
        let fuel_w = generator.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        let expected = 5_000.0 / (0.30 * 0.86024);
        assert!(
            (fuel_w - expected).abs() < 1.0,
            "GasGenerator fuel: {fuel_w} vs {expected}"
        );
        // No fuel cell telemetry on gas generator — fields not registered.
        assert!(
            generator.telemetry().get(tk::FUEL_CELL_DC_KW).is_none(),
            "GasGenerator should not register fuel_cell_dc_w"
        );
        assert!(
            generator
                .telemetry()
                .get(tk::FUEL_CELL_INVERTER_LOSS_W)
                .is_none(),
            "GasGenerator should not register fuel_cell_inverter_loss_w"
        );
    }

    #[test]
    fn fuel_cell_save_load_state_preserves_telemetry() {
        let config = gen_config(&[
            (KEY_ETA_ELECTRIC, 0.50.into()),
            (KEY_INVERTER_EFFICIENCY, 0.90.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut fc = Generator::new(config.clone(), GeneratorKind::FuelCell);
        fc.init(&config, &base_env()).unwrap();
        ramp_to_steady_state(&mut fc, 5_000.0, &base_env());

        let mut slots = ports_for(&fc);
        fc.step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();
        let bytes = fc.save_state().unwrap();

        let mut fc2 = Generator::new(config.clone(), GeneratorKind::FuelCell);
        fc2.init(&config, &base_env()).unwrap();
        fc2.load_state(&bytes).unwrap();

        assert!((fc2.telemetry().get(tk::FUEL_CELL_DC_KW).unwrap() - 5000.0 / 0.90).abs() < 1e-3);
        assert!(fc2.telemetry().get(tk::FUEL_CELL_INVERTER_LOSS_W).unwrap() > 0.0);
        assert!(fc2.telemetry().get(tk::FUEL_CELL_STACK_HEAT_W).unwrap() > 0.0);
    }

    // =======================================================================
    // Heat recovery temperature capping
    // =======================================================================

    #[test]
    fn heat_rec_capping_limits_outlet_to_max_temp() {
        // EnergyPlus HRecRatio: when loop return temp + temp_rise > max_temp,
        // thermal output is scaled down so the loop outlet stays at or below max.
        // With return_temp_c = 75°C, max_temp = 80°C, flow = 0.1 kg/s, Cp = 4180 J/(kg·K):
        // max absorbable = 0.1 * 4180 * (80 - 75) = 2090 W.
        let config = gen_config(&[
            (KEY_ETA_JACKET_WATER, 0.20.into()),
            (KEY_ETA_EXHAUST, 0.30.into()),
            (KEY_ZONE_ID, 1.0.into()),
            (KEY_LOOP_ID, 7.0.into()),
            (KEY_FLOW_RATE_KG_S, 0.1.into()),
            (KEY_RETURN_TEMP_C, 75.0.into()),
            (KEY_HEAT_REC_MAX_TEMP_C, 80.0.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 10000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();

        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let q_available = generator.telemetry().get(tk::THERMAL_AVAILABLE_W).unwrap();
        let q_effective = generator.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();
        let ratio = generator.telemetry().get(tk::HEAT_REC_RATIO).unwrap();
        let loop_return = generator.telemetry().get(tk::LOOP_RETURN_TEMP_C).unwrap();

        assert!(
            q_available > 0.0,
            "thermal_available should be positive: {q_available}"
        );
        assert!(
            q_effective > 0.0,
            "thermal_effective should be positive: {q_effective}"
        );
        assert!(
            q_effective < q_available,
            "thermal_effective ({q_effective}) should be less than thermal_available ({q_available}) when capping is active"
        );
        assert!(
            ratio < 1.0,
            "heat_rec_ratio should be less than 1.0 with capping, got {ratio}"
        );
        assert!(
            ratio > 0.0,
            "heat_rec_ratio should be greater than 0.0, got {ratio}"
        );
        assert!(
            (loop_return - 75.0).abs() < 1e-9,
            "loop_return_temp_c should be 75°C, got {loop_return}"
        );

        // Verify loop outlet temperature does not exceed max_temp.
        // outlet = return + q_effective / (flow * Cp)
        let cp = CP_LIQUID_WATER_J_KG_K;
        let outlet_temp_c = loop_return + q_effective / (0.1 * cp);
        assert!(
            outlet_temp_c <= 80.0 + 1e-9,
            "loop outlet temperature ({outlet_temp_c}) must not exceed max_temp (80°C)"
        );

        // Verify invariant: 0.0 <= ratio <= 1.0 (checked by debug_assert in step)
        assert!((0.0..=1.0).contains(&ratio));
        assert!(q_effective <= q_available);
    }

    #[test]
    fn heat_rec_ratio_is_one_when_no_temperature_constraint() {
        // Without heat_rec_max_temp_c, there is no capping.
        let config = gen_config(&[
            (KEY_ETA_JACKET_WATER, 0.20.into()),
            (KEY_ETA_EXHAUST, 0.30.into()),
            (KEY_ZONE_ID, 1.0.into()),
            (KEY_LOOP_ID, 7.0.into()),
            (KEY_FLOW_RATE_KG_S, 0.1.into()),
            (KEY_RETURN_TEMP_C, 60.0.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 10000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();

        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let q_available = generator.telemetry().get(tk::THERMAL_AVAILABLE_W).unwrap();
        let q_effective = generator.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();
        let ratio = generator.telemetry().get(tk::HEAT_REC_RATIO).unwrap();

        assert!(
            (ratio - 1.0).abs() < f64::EPSILON,
            "heat_rec_ratio should be 1.0 without max_temp, got {ratio}"
        );
        assert!(
            (q_effective - q_available).abs() < 1.0,
            "effective thermal should equal available thermal without capping"
        );
    }

    #[test]
    fn heat_rec_ratio_is_one_when_max_temp_is_none() {
        // Explicitly set heat_rec_max_temp_c = None via config.
        // This is the default; test verifies no-capping behaviour.
        let config = gen_config(&[
            (KEY_ETA_JACKET_WATER, 0.20.into()),
            (KEY_ETA_EXHAUST, 0.30.into()),
            (KEY_ZONE_ID, 1.0.into()),
            (KEY_LOOP_ID, 7.0.into()),
            (KEY_FLOW_RATE_KG_S, 0.1.into()),
            (KEY_RETURN_TEMP_C, 75.0.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 10000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();

        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let ratio = generator.telemetry().get(tk::HEAT_REC_RATIO).unwrap();
        assert!(
            (ratio - 1.0).abs() < f64::EPSILON,
            "heat_rec_ratio should be 1.0 when max_temp is None, got {ratio}"
        );
    }

    #[test]
    fn existing_chp_tests_produce_identical_results_without_max_temp() {
        // Regression: without heat_rec_max_temp_c, thermal_output should match the
        // uncapped formula (q_thermal = fuel_w * eta_thermal) exactly as before.
        let config = gen_config(&[
            (KEY_ETA_THERMAL, 0.40.into()),
            (KEY_ZONE_ID, 1.0.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 6.0000,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();

        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let fuel_w = generator.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        let thermal_w = generator.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();
        let thermal_avail = generator.telemetry().get(tk::THERMAL_AVAILABLE_W).unwrap();

        // Q_thermal = P_fuel * eta_thermal (uncapped formula)
        assert!(
            (thermal_w - fuel_w * 0.40).abs() < 1.0,
            "thermal_output should match legacy formula: got {thermal_w}, expected {}",
            fuel_w * 0.40
        );
        // Available must equal effective when not capped.
        assert!(
            (thermal_w - thermal_avail).abs() < 1.0,
            "thermal_available ({thermal_avail}) must equal thermal_output ({thermal_w}) when no capping"
        );
    }

    #[test]
    fn heat_rec_telemetry_fields_registered_when_chp_active() {
        // New telemetry fields must be registered when CHP is active.
        let config = gen_config(&[
            (KEY_ETA_JACKET_WATER, 0.15.into()),
            (KEY_ETA_EXHAUST, 0.25.into()),
            (KEY_ZONE_ID, 1.0.into()),
            (KEY_LOOP_ID, 7.0.into()),
            (KEY_HEAT_REC_MAX_TEMP_C, 85.0.into()),
        ]);
        let generator = Generator::new(config, GeneratorKind::GasGenerator);
        let names: Vec<&str> = generator
            .descriptor()
            .telemetry_fields
            .iter()
            .map(|f| f.name.as_ref())
            .collect();
        for expected in &[
            tk::THERMAL_AVAILABLE_W,
            tk::HEAT_REC_RATIO,
            tk::LOOP_RETURN_TEMP_C,
        ] {
            assert!(
                names.contains(expected),
                "missing telemetry field: {expected}"
            );
        }
    }

    #[test]
    fn heat_rec_ratio_is_zero_when_loop_already_saturated() {
        // When the loop return temperature already equals or exceeds the max temp,
        // the loop cannot absorb any heat without immediately exceeding the cap.
        // EnergyPlus ICEngineElectricGenerator.cc:785: HRecRatio = 0.0 when
        // HeatRecInTemp == HeatRecMaxTemp (MinHeatRecMdot = 0.0).
        let cases = [
            (80.0, "return_temp exactly at max_temp"),
            (82.0, "return_temp above max_temp"),
        ];
        for &(return_temp, label) in &cases {
            let config = gen_config(&[
                (KEY_ETA_JACKET_WATER, 0.20.into()),
                (KEY_ETA_EXHAUST, 0.30.into()),
                (KEY_ZONE_ID, 1.0.into()),
                (KEY_LOOP_ID, 7.0.into()),
                (KEY_FLOW_RATE_KG_S, 0.1.into()),
                (KEY_RETURN_TEMP_C, return_temp.into()),
                (KEY_HEAT_REC_MAX_TEMP_C, 80.0.into()),
                (KEY_DELTA_W_PER_S, 100000.0.into()),
            ]);
            let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
            generator.init(&config, &base_env()).unwrap();
            generator
                .apply_control(&ControlSignal::PowerSetpoint {
                    active_power_w: 10000.0,
                    reactive_power_var: None,
                    min_soc: None,
                    max_soc: None,
                })
                .unwrap();
            let mut slots = ports_for(&generator);
            generator
                .step(&base_env(), Duration::from_secs(1), &mut slots)
                .unwrap();

            let q_available = generator.telemetry().get(tk::THERMAL_AVAILABLE_W).unwrap();
            let q_effective = generator.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();
            let ratio = generator.telemetry().get(tk::HEAT_REC_RATIO).unwrap();

            assert!(
                q_available > 0.0,
                "[{label}] thermal_available should be positive: {q_available}"
            );
            // Loop return is at or above max temp — all heat must be rejected.
            assert!(
                (ratio - 0.0).abs() < f64::EPSILON,
                "[{label}] heat_rec_ratio should be 0.0 when loop is saturated, got {ratio}"
            );
            assert!(
                q_effective < 1.0,
                "[{label}] thermal_effective should be near zero ({q_effective}) when loop is saturated"
            );
        }
    }

    #[test]
    fn rejected_heat_routed_to_flue_loss() {
        // When thermal output is capped, the rejected heat must be added to q_flue.
        // This verifies that energy balance holds: q_available = q_effective + q_rejected,
        // and q_rejected appears in q_flue.
        let config = gen_config(&[
            (KEY_ETA_JACKET_WATER, 0.20.into()),
            (KEY_ETA_EXHAUST, 0.30.into()),
            (KEY_ZONE_ID, 1.0.into()),
            (KEY_LOOP_ID, 7.0.into()),
            (KEY_FLOW_RATE_KG_S, 0.1.into()),
            (KEY_RETURN_TEMP_C, 75.0.into()),
            (KEY_HEAT_REC_MAX_TEMP_C, 80.0.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 10000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();

        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let fuel_w = generator.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        let electric_w = generator.telemetry().get(tk::ELECTRIC_OUTPUT_KW).unwrap();
        let q_available = generator.telemetry().get(tk::THERMAL_AVAILABLE_W).unwrap();
        let q_effective = generator.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();
        let q_flue = generator.telemetry().get(tk::FLUE_LOSS_W).unwrap();
        let q_jacket = generator.telemetry().get(tk::JACKET_WATER_W).unwrap();
        let q_exhaust = generator.telemetry().get(tk::EXHAUST_WATER_W).unwrap();

        // Energy balance: fuel = electric + q_jacket + q_exhaust + q_flue
        // (q_lube defaults to 0 here)
        let balance = fuel_w - electric_w - q_jacket - q_exhaust - q_flue;
        assert!(
            balance.abs() < 1.0,
            "energy balance violated: residual={balance:.3} W"
        );

        // Rejected heat appears in q_flue.
        let q_rejected = q_available - q_effective;
        assert!(
            q_rejected > 0.0,
            "rejected heat should be positive when capping is active"
        );

        // flue_loss with capping should be larger than without (contains rejected heat).
        // The non-capped flue would be: fuel_w - electric_w - q_available
        let uncapped_flue = fuel_w - electric_w - q_available;
        assert!(
            q_flue > uncapped_flue,
            "flue loss with capping ({q_flue:.1} W) should exceed uncapped flue ({uncapped_flue:.1} W)"
        );
    }

    // =======================================================================
    // T-0084: Fluid port thermal_power_w routing
    // =======================================================================

    #[test]
    fn chp_fluid_port_carries_thermal_power_w() {
        // Unit test: generator with CHP active and a fluid port. After step(),
        // the fluid accumulator must reflect the declared thermal power.
        let config = gen_config(&[
            (KEY_ETA_THERMAL, 0.35.into()),
            (KEY_LOOP_ID, 7.0.into()),
            (KEY_FLOW_RATE_KG_S, 0.4.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 8000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();

        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let q_thermal_w = generator.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();
        assert!(q_thermal_w > 0.0, "CHP must produce thermal power");
        assert_eq!(slots.fluid.len(), 1);

        // The fluid accumulator's total_thermal_power_w should equal the generator's
        // computed thermal output since it was declared in the PortContribution.
        let delta = (slots.fluid[0].total_thermal_power_w - q_thermal_w).abs();
        assert!(
            delta < 1.0,
            "fluid accumulator total_thermal_power_w ({}) should match generator q_thermal_w ({})",
            slots.fluid[0].total_thermal_power_w,
            q_thermal_w
        );

        // Regression: the fluid port must be self-consistent — flow × Cp × ΔT
        // must equal the declared thermal_power_w. Before the fix for T-0084, the
        // generator wrote a dynamically computed thermal_power_w alongside static
        // config temperature values, causing the fluid solver invariant to fire.
        let flow_implied_w = slots.fluid[0].total_flow_kg_s
            * CP_LIQUID_WATER_J_KG_K
            * (slots.fluid[0].mean_supply_temp_c - slots.fluid[0].mean_return_temp_c);
        let mismatch = (flow_implied_w - slots.fluid[0].total_thermal_power_w).abs();
        assert!(
            mismatch < 1.0,
            "fluid port data is self-inconsistent: flow-implied energy ({flow_implied_w} W) \
             != declared thermal_power_w ({declared} W); diff = {mismatch} W",
            declared = slots.fluid[0].total_thermal_power_w
        );
    }

    #[test]
    fn chp_zero_flow_declares_no_thermal_power() {
        // Regression test: when the generator is producing thermal output and
        // has a fluid port, flow and declared thermal power must be self-consistent.
        // The invalid-config case (supply_temp_c <= return_temp_c) that previously
        // triggered zero flow is now rejected by GeneratorConfig::validate() at
        // config time, so this test exercises the normal positive-flow path.
        let config = gen_config(&[
            (KEY_ETA_THERMAL, 0.35.into()),
            (KEY_LOOP_ID, 7.0.into()),
            (KEY_FLOW_RATE_KG_S, 0.4.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 8000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();

        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        assert_eq!(slots.fluid.len(), 1, "CHP generator must have a fluid port");
        assert!(
            slots.fluid[0].total_flow_kg_s > 0.0,
            "computed flow must be positive when CHP is active and delta_t > 0"
        );
        assert!(
            slots.fluid[0].total_thermal_power_w > 0.0,
            "declared thermal power must be positive when flow is positive"
        );
    }

    #[test]
    fn chp_without_fluid_port_thermal_power_w_is_zero() {
        // Regression test: when CHP is active WITHOUT a fluid port, the accumulator
        // should show zero thermal_power_w (energy goes to zone, not fluid).
        let config = gen_config(&[
            (KEY_ETA_THERMAL, 0.40.into()),
            (KEY_ZONE_ID, 1.0.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 6.0000,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();

        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        // No fluid port registered → no fluid accumulator.
        assert!(
            slots.fluid.is_empty(),
            "no fluid accumulator expected without loop_id config"
        );
    }

    #[test]
    fn chp_no_thermal_recovery_fluid_port_thermal_power_w_none() {
        // Regression test: when no thermal recovery is active (eta_thermal = 0
        // and no per-stream etas), the generator does not create a fluid port
        // at all, so thermal_power_w is never populated.
        let config = gen_config(&[
            (KEY_ZONE_ID, 1.0.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 5000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();

        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        // Thermal recovery disabled → no CHP telemetry keys registered.
        assert!(
            generator.telemetry().get(tk::THERMAL_OUTPUT_W).is_none(),
            "THERMAL_OUTPUT_W should not be registered when no thermal recovery"
        );
        assert!(
            generator
                .telemetry()
                .get(tk::THERMAL_POWER_DELIVERED_W)
                .is_none(),
            "THERMAL_POWER_DELIVERED_W should not be registered when no thermal recovery"
        );
    }

    #[test]
    fn thermal_power_delivered_w_telemetry_registered_and_set() {
        // Verify that THERMAL_POWER_DELIVERED_W is registered as a telemetry field
        // and populated with the correct value when CHP is active with a fluid port.
        let config = gen_config(&[
            (KEY_ETA_JACKET_WATER, 0.15.into()),
            (KEY_LOOP_ID, 7.0.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();

        // Check telemetry field is registered at init.
        let names: Vec<&str> = generator
            .descriptor()
            .telemetry_fields
            .iter()
            .map(|f| f.name.as_ref())
            .collect();
        assert!(
            names.contains(&tk::THERMAL_POWER_DELIVERED_W),
            "THERMAL_POWER_DELIVERED_W telemetry field should be registered"
        );

        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 6.0000,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let delivered = generator
            .telemetry()
            .get(tk::THERMAL_POWER_DELIVERED_W)
            .unwrap();
        let thermal_out = generator.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();
        assert!(
            delivered > 0.0,
            "delivered thermal power should be positive"
        );
        assert!(
            (delivered - thermal_out).abs() < 1.0,
            "thermal_power_delivered_w ({delivered}) should match thermal_output_w ({thermal_out})"
        );
    }

    // =======================================================================
    // T-0084: load_state restores thermal_power_delivered_w
    // =======================================================================

    #[test]
    fn load_state_restores_thermal_power_delivered_w() {
        let config = gen_config(&[
            (KEY_ETA_JACKET_WATER, 0.15.into()),
            (KEY_LOOP_ID, 7.0.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        ramp_to_steady_state(&mut generator, 6_000.0, &base_env());

        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let bytes = generator.save_state().unwrap();
        let mut restored = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        restored.init(&config, &base_env()).unwrap();
        restored.load_state(&bytes).unwrap();

        let delivered = restored
            .telemetry()
            .get(tk::THERMAL_POWER_DELIVERED_W)
            .unwrap();
        assert!(
            delivered > 0.0,
            "thermal_power_delivered_w should be restored after load_state"
        );
    }

    // =======================================================================
    // T-0425: dynamic flow computes flow from q_thermal_effective_w
    // =======================================================================

    #[test]
    fn chp_flow_rate_scales_with_thermal_output() {
        // Verify flow_rate_kg_s = q_thermal / (cp * delta_T) at multiple
        // load points: 25%, 50%, 75%, 100%. The fluid port's declared
        // thermal_power_w and flow-implied energy must agree.
        let config = gen_config(&[
            (KEY_ETA_THERMAL, 0.40.into()),
            (KEY_LOOP_ID, 7.0.into()),
            (KEY_FLOW_RATE_KG_S, 0.4.into()),
            (KEY_SUPPLY_TEMP_C, 70.0.into()),
            (KEY_RETURN_TEMP_C, 60.0.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let cp = CP_LIQUID_WATER_J_KG_K;
        let delta_t = 70.0 - 60.0; // 10 K

        let load_kw_values = [2.5, 5.0, 7.5, 10.0]; // 25%, 50%, 75%, 100%

        for &setpoint_w in &load_kw_values {
            let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
            generator.init(&config, &base_env()).unwrap();
            generator
                .apply_control(&ControlSignal::PowerSetpoint {
                    active_power_w: setpoint_w,
                    reactive_power_var: None,
                    min_soc: None,
                    max_soc: None,
                })
                .unwrap();

            let mut slots = ports_for(&generator);
            generator
                .step(&base_env(), Duration::from_secs(1), &mut slots)
                .unwrap();

            let q_thermal_w = generator.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();
            assert!(q_thermal_w > 0.0);

            // The fluid accumulator total_flow should match the expected flow.
            assert_eq!(slots.fluid.len(), 1);
            let expected_flow = q_thermal_w / (cp * delta_t);
            let actual_flow = slots.fluid[0].total_flow_kg_s;
            let flow_err = (actual_flow - expected_flow).abs();
            assert!(
                flow_err < 1e-6,
                "at {setpoint_w} kW: expected flow {expected_flow:.6} kg/s, \
                 got {actual_flow:.6} kg/s (diff {flow_err:.3e})"
            );

            // Self-consistency: flow × cp × ΔT must equal declared thermal_power_w.
            let flow_implied_w = actual_flow * cp * delta_t;
            let declared_w = slots.fluid[0].total_thermal_power_w;
            assert!(
                (flow_implied_w - declared_w).abs() < 1.0,
                "at {setpoint_w} kW: flow-implied energy {flow_implied_w} W != \
                 declared thermal_power {declared_w} W"
            );
        }
    }

    #[test]
    fn chp_flow_rate_lower_at_part_load() {
        // Regression: at 5 kW electric (part load) with eta_thermal=0.4,
        // the fluid port flow rate must be lower than at 10 kW (rated),
        // confirming it scales with output rather than being fixed.
        let config = gen_config(&[
            (KEY_ETA_THERMAL, 0.40.into()),
            (KEY_LOOP_ID, 7.0.into()),
            (KEY_FLOW_RATE_KG_S, 0.4.into()),
            (KEY_SUPPLY_TEMP_C, 70.0.into()),
            (KEY_RETURN_TEMP_C, 60.0.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);

        let flow_at_5kw = {
            let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
            generator.init(&config, &base_env()).unwrap();
            generator
                .apply_control(&ControlSignal::PowerSetpoint {
                    active_power_w: 5000.0,
                    reactive_power_var: None,
                    min_soc: None,
                    max_soc: None,
                })
                .unwrap();
            let mut slots = ports_for(&generator);
            generator
                .step(&base_env(), Duration::from_secs(1), &mut slots)
                .unwrap();
            slots.fluid[0].total_flow_kg_s
        };

        let flow_at_10kw = {
            let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
            generator.init(&config, &base_env()).unwrap();
            generator
                .apply_control(&ControlSignal::PowerSetpoint {
                    active_power_w: 10000.0,
                    reactive_power_var: None,
                    min_soc: None,
                    max_soc: None,
                })
                .unwrap();
            let mut slots = ports_for(&generator);
            generator
                .step(&base_env(), Duration::from_secs(1), &mut slots)
                .unwrap();
            slots.fluid[0].total_flow_kg_s
        };

        assert!(flow_at_5kw > 0.0, "flow should be positive at 5 kW");
        assert!(
            flow_at_10kw > flow_at_5kw,
            "flow at 10 kW ({flow_at_10kw:.6}) must exceed flow at 5 kW ({flow_at_5kw:.6})"
        );

        // Flow should be approximately proportional to thermal output.
        let q5 = flow_at_5kw * CP_LIQUID_WATER_J_KG_K * 10.0; // ΔT = 10 K
        let q10 = flow_at_10kw * CP_LIQUID_WATER_J_KG_K * 10.0;
        assert!(
            q10 > q5,
            "fluid port energy at 10 kW ({q10} W) must exceed energy at 5 kW ({q5} W)"
        );
    }

    #[test]
    fn chp_energy_balance_across_timesteps() {
        // Two-timestep simulation: verify the fluid accumulator's total
        // thermal energy equals the sum of q_thermal_w across timesteps.
        let config = gen_config(&[
            (KEY_ETA_THERMAL, 0.40.into()),
            (KEY_LOOP_ID, 7.0.into()),
            (KEY_FLOW_RATE_KG_S, 0.4.into()),
            (KEY_SUPPLY_TEMP_C, 70.0.into()),
            (KEY_RETURN_TEMP_C, 60.0.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);

        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();

        let mut total_q_thermal_w = 0.0;
        let mut total_fluid_energy_w = 0.0;

        // Step 1: rated output
        {
            generator
                .apply_control(&ControlSignal::PowerSetpoint {
                    active_power_w: 10000.0,
                    reactive_power_var: None,
                    min_soc: None,
                    max_soc: None,
                })
                .unwrap();
            let mut slots = ports_for(&generator);
            generator
                .step(&base_env(), Duration::from_secs(1), &mut slots)
                .unwrap();

            let q = generator.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();
            total_q_thermal_w += q;
            total_fluid_energy_w += slots.fluid[0].total_thermal_power_w;
        }

        // Step 2: part-load output (50%)
        {
            generator
                .apply_control(&ControlSignal::PowerSetpoint {
                    active_power_w: 5000.0,
                    reactive_power_var: None,
                    min_soc: None,
                    max_soc: None,
                })
                .unwrap();
            let mut slots = ports_for(&generator);
            generator
                .step(&base_env(), Duration::from_secs(1), &mut slots)
                .unwrap();

            let q = generator.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();
            total_q_thermal_w += q;
            total_fluid_energy_w += slots.fluid[0].total_thermal_power_w;
        }

        let balance_err = (total_fluid_energy_w - total_q_thermal_w).abs();
        assert!(
            balance_err < 1.0,
            "two-timestep energy balance: fluid accumulator total ({total_fluid_energy_w} W) != \
             sum(q_thermal_w) ({total_q_thermal_w} W), diff = {balance_err} W"
        );

        // The total fluid energy must be positive (CHP produces net thermal output).
        assert!(
            total_fluid_energy_w > 0.0,
            "total fluid energy across timesteps must be positive"
        );
        assert!(
            total_q_thermal_w > 0.0,
            "total q_thermal_w across timesteps must be positive"
        );
    }

    // =======================================================================
    // Efficiency curve: file-loaded vs hardcoded fallback
    // =======================================================================

    #[test]
    fn hardcoded_fallback_curve_produces_correct_efficiency() {
        // When no efficiency_curve_points are provided in config and no
        // TOML file is loaded, the generator must fall back to the
        // hardcoded 6-point default curve and produce physically-plausible
        // part-load efficiency.
        let config = gen_config(&[
            (KEY_ETA_ELECTRIC, 0.30.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();

        // Run at 30 % load: cr=0.3, curve interpolates between
        // (0.167,0.62) and (0.333,0.78) → er≈0.71, eta≈0.213.
        ramp_to_steady_state(&mut generator, 3_000.0, &base_env());
        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        let eta = generator.telemetry().get(tk::ETA_ELECTRIC).unwrap();
        // Part-load efficiency must be less than rated (0.30) —
        // the curve imposes a real part-load penalty.
        assert!(
            eta < 0.27,
            "hardcoded curve must reduce efficiency at 30 % load, got eta={eta:.4}"
        );
        assert!(
            eta > 0.15,
            "hardcoded curve efficiency must be physically plausible, got eta={eta:.4}"
        );

        let fuel_w = generator.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        assert!(
            fuel_w > 0.0,
            "generator with hardcoded fallback must produce fuel consumption"
        );
    }

    #[test]
    fn explicit_curve_points_match_hardcoded_fallback() {
        // Verify that providing the hardcoded curve points explicitly yields
        // the same efficiency result as relying on the hardcoded fallback.
        let hardcoded_points = vec![
            GeneratorEfficiencyCurvePoint {
                capacity_ratio: 0.0,
                efficiency_ratio: 0.0,
            },
            GeneratorEfficiencyCurvePoint {
                capacity_ratio: 0.1,
                efficiency_ratio: 0.47,
            },
            GeneratorEfficiencyCurvePoint {
                capacity_ratio: 0.167,
                efficiency_ratio: 0.62,
            },
            GeneratorEfficiencyCurvePoint {
                capacity_ratio: 0.333,
                efficiency_ratio: 0.78,
            },
            GeneratorEfficiencyCurvePoint {
                capacity_ratio: 0.666,
                efficiency_ratio: 0.94,
            },
            GeneratorEfficiencyCurvePoint {
                capacity_ratio: 1.0,
                efficiency_ratio: 1.0,
            },
        ];

        // Generator A: explicit curve points.
        let config_a = gen_config(&[
            (KEY_ETA_ELECTRIC, 0.30.into()),
            (KEY_EFFICIENCY_TYPE, ConfigValue::Text("curve".to_string())),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);
        let mut cfg_a: GeneratorConfig = config_a.typed().unwrap();
        cfg_a.efficiency_curve_points = Some(hardcoded_points);
        let config_a =
            EquipmentConfig::from_typed("GenA".to_string(), "Gas Generator".to_string(), cfg_a)
                .unwrap();

        // Generator B: no explicit curve (uses hardcoded fallback).
        let config_b = gen_config(&[
            (KEY_ETA_ELECTRIC, 0.30.into()),
            (KEY_DELTA_W_PER_S, 100000.0.into()),
        ]);

        let mut gen_a = Generator::new(config_a.clone(), GeneratorKind::GasGenerator);
        gen_a.init(&config_a, &base_env()).unwrap();
        let mut gen_b = Generator::new(config_b.clone(), GeneratorKind::GasGenerator);
        gen_b.init(&config_b, &base_env()).unwrap();

        ramp_to_steady_state(&mut gen_a, 3.0, &base_env());
        ramp_to_steady_state(&mut gen_b, 3.0, &base_env());

        let mut slots_a = ports_for(&gen_a);
        let mut slots_b = ports_for(&gen_b);
        gen_a
            .step(&base_env(), Duration::from_secs(1), &mut slots_a)
            .unwrap();
        gen_b
            .step(&base_env(), Duration::from_secs(1), &mut slots_b)
            .unwrap();

        let eta_a = gen_a.telemetry().get(tk::ETA_ELECTRIC).unwrap();
        let eta_b = gen_b.telemetry().get(tk::ETA_ELECTRIC).unwrap();
        let fuel_a = gen_a.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        let fuel_b = gen_b.telemetry().get(tk::FUEL_INPUT_W).unwrap();

        // Same curve → same results.
        assert!(
            (eta_a - eta_b).abs() < 1e-6,
            "explicit and hardcoded curves must produce same eta: {eta_a:.6} vs {eta_b:.6}"
        );
        assert!(
            (fuel_a - fuel_b).abs() < 1e-6,
            "explicit and hardcoded curves must produce same fuel: {fuel_a:.1} vs {fuel_b:.1}"
        );
    }

    #[test]
    fn default_curve_at_50_percent_load_has_realistic_efficiency() {
        // Generac/Kohler manufacturer data shows ~80-90% of rated efficiency at 50% load.
        // Use the explicit default points to avoid depending on private internals.
        let model = EfficiencyModel::Curve {
            rated: 1.0,
            points: vec![
                (0.0, 0.0),
                (0.1, 0.47),
                (0.167, 0.62),
                (0.333, 0.78),
                (0.666, 0.94),
                (1.0, 1.0),
            ],
        };
        let eff = model.evaluate(0.5);
        assert!(
            (0.80..=0.90).contains(&eff),
            "efficiency at 50% load must be 0.80-0.90 (realistic for residential spark-ignited \
             generators per Generac/Kohler data), got {eff}"
        );
    }

    #[test]
    fn default_curve_at_full_load_is_unity() {
        let model = EfficiencyModel::Curve {
            rated: 1.0,
            points: vec![
                (0.0, 0.0),
                (0.1, 0.47),
                (0.167, 0.62),
                (0.333, 0.78),
                (0.666, 0.94),
                (1.0, 1.0),
            ],
        };
        assert!((model.evaluate(1.0) - 1.0).abs() < 1e-12);
    }

    /// A checkpoint taken mid-generation, restored, must publish a
    /// mode/flow pair the workspace's own guard accepts — the restore
    /// contract the EV (var support) and Battery (mid-charge) restore
    /// fixes established for their siblings. The Generator is the third
    /// equipment that checkpoints an operating mode
    /// (`GeneratorCheckpoint.mode`); its restore rebuilds flows from the
    /// restored `current_power_w`, so the mid-generation face pairs
    /// `Standby` (guard-inactive) with nonzero generation — consistent.
    /// Pinned here so a future restore change (e.g. restoring a mode the
    /// rebuilt flows contradict) fails loudly instead of silently
    /// tripping `check_mode_flow_consistency` in a dwelling run.
    #[test]
    fn generating_checkpoint_restores_an_output_the_mode_flow_guard_accepts() {
        let config = gen_config(&[(KEY_DELTA_W_PER_S, 100000.0.into())]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        ramp_to_steady_state(&mut generator, 5_000.0, &base_env());
        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();
        assert_eq!(
            generator.core_output().state.operating_mode,
            Some(OperatingMode::Standby),
            "precondition: the saved state is the generating mode"
        );
        assert!(
            generator
                .core_output()
                .flows
                .electric_w
                .is_some_and(|p| !p.is_zero()),
            "precondition: the saved state carries nonzero generation flow"
        );

        let checkpoint = generator.save_state().expect("save generator checkpoint");
        let mut restored = Generator::new(config, GeneratorKind::GasGenerator);
        restored
            .init(
                &gen_config(&[(KEY_DELTA_W_PER_S, 100000.0.into())]),
                &base_env(),
            )
            .unwrap();
        restored
            .load_state(&checkpoint)
            .expect("restore checkpoint");

        assert_eq!(
            restored.core_output().state.operating_mode,
            Some(OperatingMode::Standby),
            "the restored mode must be the checkpointed generating mode"
        );
        assert!(
            restored
                .core_output()
                .flows
                .electric_w
                .is_some_and(|p| !p.is_zero()),
            "the restore rebuilds the generation flow from the restored power"
        );
        hares_types::equipment::validate_core_contract(
            restored.descriptor(),
            restored.core_output(),
            &mut Vec::new(),
        )
        .expect(
            "a restored generating checkpoint must satisfy the core contract \
             (mode/flow guard)",
        );
    }

    /// The restore contract's second face: a checkpoint saved in the
    /// window between a zeroing setpoint's arrival and the ramp-down
    /// step. The dwelling loop's between-steps order latches the setpoint
    /// (`apply_control` → `power_setpoint_w = Some(0.0)`) and then runs
    /// `update_control`, which derives the provisional mode from the
    /// *pending* setpoint — `Off` — while `current_power_w` is still at
    /// full output. A checkpoint saved in that window carries
    /// `{current_power_w: 5, mode: Off}`, and the restore rebuilds
    /// `Generation(5.0)` + fuel from the restored power while publishing
    /// the checkpointed `Off` — the pair `check_mode_flow_consistency`
    /// Rule 2 rejects as a hard error. A checkpoint must restore a state
    /// the workspace's own guard accepts (the contract the EV var-support
    /// and Battery mid-charge restore fixes established); the fix is free
    /// to choose either face — recompute the mode from the restored power
    /// (`load_state` already computes `is_running`), or clamp the
    /// published flow when the restored mode is `Off`.
    #[test]
    fn zeroing_setpoint_window_checkpoint_restores_an_output_the_guard_accepts() {
        let config = gen_config(&[(KEY_DELTA_W_PER_S, 100000.0.into())]);
        let mut generator = Generator::new(config.clone(), GeneratorKind::GasGenerator);
        generator.init(&config, &base_env()).unwrap();
        ramp_to_steady_state(&mut generator, 5_000.0, &base_env());
        let mut slots = ports_for(&generator);
        generator
            .step(&base_env(), Duration::from_secs(1), &mut slots)
            .unwrap();

        // The between-steps order: the zeroing setpoint latches, then
        // update_control derives the provisional mode from it before the
        // ramp-down step runs.
        generator
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 0.0000,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
        let provisional = generator.update_control(&base_env());
        assert_eq!(
            provisional,
            OperatingMode::Off,
            "precondition: update_control derives Off from the pending zero setpoint"
        );
        assert!(
            generator.current_power_w > 1.0,
            "precondition: output is still at full power in the window, got {:.3} kW",
            generator.current_power_w
        );

        let checkpoint = generator.save_state().expect("save generator checkpoint");
        let mut restored = Generator::new(config, GeneratorKind::GasGenerator);
        restored
            .init(
                &gen_config(&[(KEY_DELTA_W_PER_S, 100000.0.into())]),
                &base_env(),
            )
            .unwrap();
        restored
            .load_state(&checkpoint)
            .expect("restore checkpoint");

        hares_types::equipment::validate_core_contract(
            restored.descriptor(),
            restored.core_output(),
            &mut Vec::new(),
        )
        .expect(
            "a checkpoint saved in the zeroing-setpoint window must restore to a state \
             the mode/flow guard accepts (the EV/Battery restore contract)",
        );
    }
}
