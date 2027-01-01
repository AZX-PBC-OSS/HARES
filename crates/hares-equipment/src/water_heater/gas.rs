//! Gas water heater model.

use std::borrow::Cow;
use std::time::Duration;

use chrono::Timelike;
use hares_physics::constants::{UEF_TO_EF_GAS_INTERCEPT, UEF_TO_EF_GAS_SLOPE};
use hares_physics::water_density_kg_m3;
use hares_types::{
    BusAvailability, ControlCapabilities, ControlSignal, CoreCapabilities, CoreFlows, CoreOutput,
    CorePerformance, CoreState, DRLevel, ElectricPower, EndUse, EnvironmentState,
    EquipmentDescriptor, EquipmentId, ExecutionStage, FluidNodeId, FluidType, FuelPower, FuelType,
    HaresError, HeatTransferDirection, LoopId, OperatingMode, PortContribution, PortDeclaration,
    PortSlots, ScheduleSource, ScheduleSourceState, Telemetry, TelemetryField, TelemetrySlotCache,
    ThermalCategory, UsageGroup, Warning, demand_response_command, telemetry_keys as tk,
    validate_usage_multiplier,
};
use serde::{Deserialize, Serialize};

use crate::schedule_helpers::{capture_schedule_source_state, restore_optional_source};
use crate::{Equipment, EquipmentConfig, EquipmentRegistry, load_versioned, try_save_versioned};

use super::siting::{self, Siting};

// The gas water heater's per-step heat-injection allocation accumulator,
// read by the site's witness test only: the step brackets the persistent
// `heat_injections` scratch's clear-and-refill, the census's former
// one-allocation-per-water-heater-step site. The counting allocator is
// installed by this crate's test build alone.
#[cfg(test)]
thread_local! {
    static GAS_WH_HEAT_INJECTIONS_SITE: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The accumulator's read-and-reset, for the witness test. Thread-local:
/// the coverage build runs the suite in one process on many threads, so a
/// process-global accumulator would count other threads' gas water
/// heaters' fills inside this thread's witness window.
#[cfg(test)]
pub(crate) fn gas_wh_heat_injections_site() -> u64 {
    GAS_WH_HEAT_INJECTIONS_SITE.take()
}
use super::tank::{StratifiedTank, StratifiedTankConfig, TemperedDrawConfig, TemperedDrawInputs};
use super::{
    hysteresis_call, parse_usize, resolve_storage_step_inputs, restored_tank_deadband_c,
    step_setpoint_c, tank_thermostat_update, weighted_average_tank_temp,
};
use crate::config::{constructor_equipment_id, equipment_id_from_config};
use crate::hvac::helpers::loop_id_from_config;

use super::wh_config::GasWaterHeaterConfig;

/// Ports a gas tank declares ahead of its zone and loop ports: the burner's
/// fuel and the controls' and vent fan's electricity.
const GAS_LEADING_PORTS: [PortDeclaration; 2] =
    [PortDeclaration::fuel(), PortDeclaration::electrical()];
use super::{
    DEFAULT_CONDUCTIVITY_W_M_K, DEFAULT_MAX_TANK_TEMP_C, DEFAULT_SETPOINT_C,
    DEFAULT_TANK_DIAMETER_M, DEFAULT_TANK_HEIGHT_M, DEFAULT_TANK_VOLUME_M3, DEFAULT_UA_W_PER_K,
};

const DEFAULT_DEADBAND_C: f64 = 5.555_555_556; // 10°F (OCHRE storage WH default)
const DEFAULT_BURNER_INPUT_W: f64 = 11_000.0;
const DEFAULT_BURNER_EFFICIENCY: f64 = 0.78;
const DEFAULT_FLUE_LOSS_FRACTION: f64 = 0.10;
const GAS_WH_CHECKPOINT_VERSION: u32 = 4;
/// Standing-pilot default thermal power [W]: 450 Btu/h, the typical
/// residential gas storage pilot in Maguire & Burch (2013) p. 4 (citing the
/// US DOE 2001 Water Heater Final Rule TSD). Expressed through the shared
/// units helper so this crate carries no raw imperial conversion constant.
fn default_standing_pilot_power_w() -> f64 {
    hares_physics::units::power_btu_h_to_w(450.0)
}

/// Split active standing-pilot thermal power [W] into `(to_tank_water_w, to_flue_w)`.
fn pilot_heat_split(active_pilot_power_w: f64, fraction_to_tank: f64) -> (f64, f64) {
    (
        active_pilot_power_w * fraction_to_tank,
        active_pilot_power_w * (1.0 - fraction_to_tank),
    )
}

/// Resolve the standing-pilot thermal power [W] from an `ignition_type`
/// override.
///
/// The standing pilot is opt-in: the standard HPXML `<WaterHeatingSystem>`
/// declares neither a pilot power nor an ignition type, and the reference
/// models leave the pilot at zero unless one is declared (10 CFR Part 430
/// Subpart B Appendix E credits the standby/pilot energy inside EF/UEF;
/// EnergyPlus `WaterHeater:Mixed` defaults Off Cycle Parasitic Fuel to 0 W;
/// OpenStudio-HPXML `waterheater.rb` and OCHRE `WaterHeater.py` default it
/// off). A non-gas storage water heater routed to this class therefore burns
/// no phantom pilot.
///
/// Electronic-ignition spellings mean no pilot light; standing-pilot
/// spellings select [`default_standing_pilot_power_w`]. Any other value is a
/// configuration error: a typo of "electronic" silently running a standing
/// pilot would burn fuel for the whole simulation with no signal. Matched via
/// [`normalize_config_name`](crate::config::normalize_config_name)
/// (case/whitespace/underscore-insensitive).
fn default_pilot_power_w(ignition_type: Option<&str>) -> Result<f64, HaresError> {
    let Some(s) = ignition_type else {
        return Ok(0.0);
    };
    match crate::config::normalize_config_name(s).as_str() {
        "electronic"
        | "electronicignition"
        | "iid"
        | "intermittent"
        | "intermittentignition"
        | "spark"
        | "none" => Ok(0.0),
        "standingpilot" | "pilot" => Ok(default_standing_pilot_power_w()),
        _ => Err(HaresError::Equipment(format!(
            "invalid ignition_type '{s}': expected an electronic-ignition spelling \
             (electronic, electronic ignition, iid, intermittent, spark, none) or a \
             standing-pilot spelling (standing pilot, pilot); \
             case/whitespace/underscore-insensitive"
        ))),
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct GasWhState {
    setpoint_c: f64,
    deadband_c: f64,
    burner_on: bool,
    duty_cycle: f64,
    mode_override: Option<OperatingMode>,
    tank_state: Vec<u8>,
    tank_avg_temp_c: f64,
    burner_power_w: f64,
    pilot_power_w: f64,
    fuel_input_w: f64,
    flue_loss_w: f64,
    fan_electric_w: f64,
    reactive_power_var: f64,
    draw_flow_rate_kg_s: f64,
    pilot_fraction_to_tank: f64,
    // --- Demand response state ---
    dr_level: DRLevel,
    dr_setpoint_offset_c: f64,
    dr_load_fraction: f64,
    dr_duration_remaining_s: Option<f64>,
    // --- Schedule-source positions (the draws and cursors a restore
    // continues from) ---
    draw_source_state: Option<ScheduleSourceState>,
    mains_source_state: Option<ScheduleSourceState>,
    appliance_draw_source_state: Option<ScheduleSourceState>,
    runtime_usage_multiplier: f64,
}

pub struct GasWH {
    descriptor: EquipmentDescriptor,
    ports: Vec<PortDeclaration>,
    telemetry: Telemetry,
    core_output: CoreOutput,
    tank: StratifiedTank,
    burner_node: usize,
    burner_input_w: f64,
    pilot_power_w: f64,
    fan_power_w: f64,
    setpoint_c: f64,
    deadband_c: f64,
    /// The step's heat injections (the burner's and the pilot's tank
    /// nodes), built in the persistent scratch: cleared and refilled
    /// per step, so the step's steady state allocates nothing. Read
    /// only by the same step's `tank.step_tempered` call.
    heat_injections_scratch: Vec<(usize, f64)>,
    /// The configured setpoint and deadband, which the release form restores.
    configured_setpoint_c: f64,
    configured_deadband_c: f64,
    /// The configured base tank UA and add-on jacket R-value, retained for
    /// resolved-parameter read-back.
    configured_ua_w_per_k: f64,
    configured_jacket_r_value_m2_k_w: Option<f64>,
    duty_cycle: f64,
    mode_override: Option<OperatingMode>,
    burner_on: bool,
    loop_id: LoopId,
    fluid_type: FluidType,
    mains_temp_c: f64,
    draw_flow_rate_kg_s: f64,
    draw_l_per_min_source: Option<ScheduleSource>,
    mains_temp_c_source: Option<ScheduleSource>,
    /// The wet appliances' untempered draw [kg/s], from its schedule column.
    appliance_draw_source: Option<ScheduleSource>,
    flue_loss_fraction: f64,
    burner_efficiency_constant: f64,
    burner_efficiency_poly: Option<[f64; 3]>,
    fuel_type: FuelType,
    /// Fraction of standby tank losses delivered to the zone as sensible heat.
    /// Accounts for insulation gaps and jacket losses that enter the conditioned space.
    ///
    /// OCHRE WaterHeater.py:712-723: skin_loss_frac depends on Energy Factor.
    /// EF < 0.7 → 0.64, EF < 0.8 → 0.91, else 0.96
    skin_loss_fraction: f64,
    /// Maximum operating tank temperature (°C); burner and standing pilot
    /// are cut out while any node is above this limit.
    max_tank_temp_c: f64,
    /// Fraction of standing pilot thermal power routed to the tank water;
    /// the remainder leaves through the central flue. Defaults to the main
    /// burner's net conversion efficiency to the tank
    /// (`burner_efficiency_constant * (1 - flue_loss_fraction)`): Maguire &
    /// Burch (2013) pp. 2-4 take the pilot's conversion efficiency equal to
    /// the burner's.
    pilot_fraction_to_tank: f64,
    // --- Demand response state ---
    dr_setpoint_offset_c: f64,
    dr_load_fraction: f64,
    dr_duration_remaining_s: Option<f64>,
    dr_level: DRLevel,
    // Transient load fraction from LoadFraction control signal; reset each step.
    ctrl_load_fraction: f64,
    /// Latched runtime DHW usage multiplier (default 1.0).
    runtime_usage_multiplier: f64,
    // --- ZIP voltage model ---
    /// The class ZIP row (resolved via `crate::config::resolve_reactive_zip`)
    /// for the draft-inducer fan motor: its real polynomial scales the
    /// fan's draw at the bus voltage through the recorded deep-sag form; Q
    /// comes from `ZipLoad::reactive_var`.
    zip: hares_physics::zip::ResolvedZip,
    /// Memo of `zip.pf`'s tangent, refreshed when `zip` is (re)assigned.
    zip_pf_cache: hares_physics::zip::PowerFactorCache,
    // --- TMV tempered draw ---
    fixture_delivery_temp_c: f64,
    hot_draw_temp_c: Option<f64>,
    /// The zone or no-zone location the tank sits in, resolved at init.
    siting: Siting,
    /// Tracks hourly/daily draw volumes for observer capture and invariant checks.
    draw_tracker: super::DrawVolumeTracker,
    /// Runtime warnings raised by continuity application, drained by the
    /// dwelling at replacement commit. Never checkpointed.
    warnings: Vec<Warning>,
    telemetry_caches: GasWhTelemetryCaches,
}

/// Slot caches for the gas water heater's per-step telemetry writes, so a
/// steady-state step resolves each dense slot without hashing its key. A
/// schema change (re-init or restore) refreshes a cache in place.
#[derive(Debug, Default)]
struct GasWhTelemetryCaches {
    tank_avg_temp_c: TelemetrySlotCache,
    burner_power_w: TelemetrySlotCache,
    pilot_power_w: TelemetrySlotCache,
    fuel_input_w: TelemetrySlotCache,
    pilot_heat_to_water_w: TelemetrySlotCache,
    pilot_heat_to_ambient_w: TelemetrySlotCache,
    pilot_heat_to_flue_w: TelemetrySlotCache,
    pilot_kw: TelemetrySlotCache,
    fuel_input_kw: TelemetrySlotCache,
    flue_loss_w: TelemetrySlotCache,
    fan_electric_w: TelemetrySlotCache,
    reactive_power_kvar: TelemetrySlotCache,
    draw_flow_rate_kg_s: TelemetrySlotCache,
    unmet_load_w: TelemetrySlotCache,
    outlet_temp_c: TelemetrySlotCache,
    operating_mode: TelemetrySlotCache,
}

impl GasWH {
    #[must_use]
    pub fn new(config: EquipmentConfig) -> Self {
        let siting = Siting::from_constructor_config(&config);
        // Pre-init placeholder: init requires the config's loop id (the
        // allocator's assignment) and re-declares the ports from it.
        let loop_id = loop_id_from_config(&config, &["loop_id", "dhw_loop_id"]).unwrap_or_default();
        let n_nodes = parse_usize(config.get_f64("tank_nodes"))
            .unwrap_or(6)
            .clamp(1, 12);
        let burner_node = parse_usize(config.get_f64("burner_node"))
            .unwrap_or(n_nodes - 1)
            .min(n_nodes - 1);

        let tank = StratifiedTank::new(StratifiedTankConfig {
            n_nodes,
            height_m: DEFAULT_TANK_HEIGHT_M,
            diameter_m: DEFAULT_TANK_DIAMETER_M,
            ua_w_per_k: DEFAULT_UA_W_PER_K,
            conductivity_w_m_k: DEFAULT_CONDUCTIVITY_W_M_K,
            initial_temp_c: DEFAULT_SETPOINT_C,
            element_nodes: [None, Some(burner_node)],
            node_volumes_m3: None,
            ua_end_cap_w_per_k: None,
        })
        .expect("default gas water-heater tank config must be valid");

        Self {
            descriptor: EquipmentDescriptor {
                id: EquipmentId(constructor_equipment_id(&config)),
                name: config.name,
                end_use: EndUse::WATER_HEATING,
                equipment_type: Cow::Borrowed("Gas Water Heater"),
                zone: siting.zone(),
                fuel: FuelType::Gas,
                stage: ExecutionStage::Thermal,
                control_capabilities: ControlCapabilities::THERMAL_SETPOINT
                    | ControlCapabilities::DUTY_CYCLE
                    | ControlCapabilities::MODE_OVERRIDE
                    | ControlCapabilities::LOAD_FRACTION
                    | ControlCapabilities::POWER_LIMIT
                    | ControlCapabilities::DEMAND_RESPONSE
                    | ControlCapabilities::USAGE_MULTIPLIER,
                core_capabilities: CoreCapabilities::ELECTRIC
                    | CoreCapabilities::REACTIVE
                    | CoreCapabilities::FUEL
                    | CoreCapabilities::HAS_MODE,
                telemetry_fields: telemetry_fields(n_nodes),
                zone_type: None,
            },
            ports: siting::storage_ports(&GAS_LEADING_PORTS, &siting, loop_id),
            telemetry: {
                let mut t = default_telemetry();
                tank.register_node_telemetry(&mut t);
                t
            },
            core_output: CoreOutput::default(),
            tank,
            burner_node,
            burner_input_w: DEFAULT_BURNER_INPUT_W,
            pilot_power_w: 0.0,
            fan_power_w: 0.0,
            setpoint_c: DEFAULT_SETPOINT_C,
            deadband_c: DEFAULT_DEADBAND_C,
            configured_setpoint_c: DEFAULT_SETPOINT_C,
            configured_deadband_c: DEFAULT_DEADBAND_C,
            configured_ua_w_per_k: DEFAULT_UA_W_PER_K,
            configured_jacket_r_value_m2_k_w: None,
            duty_cycle: 1.0,
            mode_override: None,
            burner_on: false,
            loop_id,
            fluid_type: FluidType::Water,
            mains_temp_c: 10.0,
            draw_flow_rate_kg_s: 0.0,
            draw_l_per_min_source: None,
            mains_temp_c_source: None,
            appliance_draw_source: None,
            flue_loss_fraction: DEFAULT_FLUE_LOSS_FRACTION,
            burner_efficiency_constant: DEFAULT_BURNER_EFFICIENCY,
            burner_efficiency_poly: None,
            fuel_type: FuelType::Gas,
            // Default EF ~0.78 → skin_loss_fraction = 0.91
            skin_loss_fraction: default_skin_loss_fraction(DEFAULT_BURNER_EFFICIENCY),
            max_tank_temp_c: DEFAULT_MAX_TANK_TEMP_C,
            pilot_fraction_to_tank: DEFAULT_BURNER_EFFICIENCY * (1.0 - DEFAULT_FLUE_LOSS_FRACTION),
            dr_setpoint_offset_c: 0.0,
            dr_load_fraction: 1.0,
            dr_duration_remaining_s: None,
            dr_level: DRLevel::Normal,
            ctrl_load_fraction: 1.0,
            runtime_usage_multiplier: 1.0,
            zip: hares_physics::zip::ResolvedZip::reactive_only(
                hares_physics::zip::ZipLoad::constant_power(),
            ),
            zip_pf_cache: hares_physics::zip::PowerFactorCache::new(0.0),
            fixture_delivery_temp_c: super::DEFAULT_FIXTURE_DELIVERY_TEMP_C,
            hot_draw_temp_c: None,
            siting,
            draw_tracker: super::DrawVolumeTracker::new(),
            warnings: Vec::new(),
            heat_injections_scratch: Vec::new(),
            telemetry_caches: GasWhTelemetryCaches::default(),
        }
    }

    fn effective_setpoint_c(&self, env: &EnvironmentState) -> f64 {
        // The freeze protection: a period zeroing the water_heater row
        // holds the tank at 2 C, not off, so standby losses continue.
        step_setpoint_c(env, self.setpoint_c + self.dr_setpoint_offset_c)
    }

    fn burner_efficiency(&self, part_load_ratio: f64) -> f64 {
        if let Some(coeffs) = self.burner_efficiency_poly {
            (coeffs[0]
                + coeffs[1] * part_load_ratio
                + coeffs[2] * part_load_ratio * part_load_ratio)
                .max(0.0)
        } else {
            self.burner_efficiency_constant.max(0.0)
        }
    }

    fn should_fire(&self, env: &EnvironmentState) -> bool {
        if self.dr_load_fraction <= 0.0
            || matches!(self.mode_override, Some(OperatingMode::Off))
            || self.duty_cycle <= 0.0
        {
            return false;
        }
        let lower_temp = self.tank.node_temps()[self.burner_node];
        hysteresis_call(
            lower_temp,
            self.effective_setpoint_c(env),
            self.deadband_c,
            self.burner_on,
        )
    }

    /// Whether the tank's high-limit cutout is tripped.
    ///
    /// The cutout is the auto-resetting operating high-limit (`max_tank_temp_c`,
    /// default 60 C, matching the sibling storage classes), not a single-use
    /// ECO fuse: it trips while any tank node is non-finite or above the
    /// limit and resets as soon as every node has cooled back to the limit.
    /// It is pure and idempotent, so the thermal pipeline's repeated
    /// `update_control` calls within one step neither latch nor double-count
    /// it. The non-finite test is per node: `f64::max` would discard a NaN
    /// against a numeric sibling and miss it.
    fn is_high_limit_tripped(&self) -> bool {
        self.tank
            .node_temps()
            .iter()
            .any(|&temp| !temp.is_finite() || temp > self.max_tank_temp_c)
    }
}

impl GasWH {
    fn init_typed(
        &mut self,
        config: &EquipmentConfig,
        env: &EnvironmentState,
    ) -> crate::Result<()> {
        self.warnings.clear();
        let c = config.require_typed::<GasWaterHeaterConfig>("Gas Water Heater")?;
        c.validate()?;

        // Preserve-when-absent: an absent `equipment_id` key keeps the
        // descriptor's existing (assembly-injected) identity instead of
        // clobbering it — `None` from the tri-state reader means "not
        // configured here", not "unassigned".
        if let Some(id) = equipment_id_from_config(config)? {
            self.descriptor.id = EquipmentId(id);
        }
        self.siting.resolve(config, c.zone_type.as_deref())?;
        self.descriptor.zone = self.siting.zone();
        self.descriptor.zone_type = c.zone_type.clone();
        // The loop id is stated input (its wiring's or the loop allocator's
        // assignment): an init without one cannot declare the supply loop,
        // and loop 0 is the unassigned sentinel, not a loop.
        self.loop_id =
            crate::hvac::helpers::require_loop_id(c.loop_id, "Gas Water Heater", &config.name)?;
        self.ports = siting::storage_ports(&GAS_LEADING_PORTS, &self.siting, self.loop_id);

        // Efficiency precedence for the burner:
        // 1. conversion_efficiency -- the physically meaningful parameter (direct use).
        // 2. energy_factor -- pre-2015 EF test procedure value (direct use).
        // 3. uniform_energy_factor -- post-2015 UEF test procedure value;
        //    converted to EF-equivalent using the RESNET EF Calculator 2017 /
        //    OCHRE HPXML parser (vendors/OCHRE/ochre/utils/hpxml.py:1115):
        //      EF = UEF_TO_EF_GAS_SLOPE * UEF + UEF_TO_EF_GAS_INTERCEPT
        //    UEF values are systematically higher than EF; raw UEF used as
        //    burner efficiency overestimates efficiency by 1-3% for typical
        //    gas storage water heaters.
        // A config with none of the three is a construction error: the
        // built-in 0.78 it used to fall back to would silently re-rate the
        // burner. The jacket's factory skin insulation and the skin-loss
        // classification both key off the raw EF/UEF, so this resolution runs
        // before the tank is built.
        let (efficiency, source) = if let Some(ce) = c.conversion_efficiency {
            (ce, 1.0)
        } else if let Some(ef) = c.energy_factor {
            (ef * c.performance_adjustment.unwrap_or(1.0), 2.0)
        } else if let Some(uef) = c.uniform_energy_factor {
            let ef = UEF_TO_EF_GAS_SLOPE * uef + UEF_TO_EF_GAS_INTERCEPT;
            if !ef.is_finite() || !(0.0..=1.0).contains(&ef) {
                return Err(HaresError::Equipment(format!(
                    "Gas Water Heater '{}': UEF-derived energy factor ({ef}) from \
                     uniform_energy_factor ({uef}) must be finite and within [0.0, 1.0]",
                    config.name
                )));
            }
            (ef * c.performance_adjustment.unwrap_or(1.0), 3.0)
        } else {
            return Err(hares_types::HaresError::Equipment(format!(
                "Gas Water Heater '{}': its config carries no efficiency field \
                 (conversion_efficiency, energy_factor, or uniform_energy_factor); \
                 the burner efficiency is a physical input and no default may \
                 stand in for it",
                config.name
            )));
        };

        if !efficiency.is_finite() || !(0.0..=1.0).contains(&efficiency) {
            return Err(HaresError::Equipment(format!(
                "Gas Water Heater '{}': resolved burner efficiency ({efficiency}) must be \
                 finite and within [0.0, 1.0]",
                config.name
            )));
        }

        // source: 0=Default, 1=ConversionEfficiency, 2=EnergyFactor, 3=UniformEnergyFactor
        self.burner_efficiency_constant = efficiency;
        self.burner_efficiency_poly = None;

        // The skin-loss classification keys off the water heater's raw EF/UEF
        // test-procedure value, not the burner's conversion efficiency: OCHRE
        // WaterHeater.py:712-718 classifies atmospheric gas tanks by Energy
        // Factor. A raw UEF converts through the same RESNET EF relation the
        // burner uses; the fallback is the burner efficiency when the config
        // carries neither EF nor UEF (a conversion-efficiency-only
        // calibration).
        let ef_for_skin_loss = c
            .energy_factor
            .or_else(|| {
                c.uniform_energy_factor
                    .map(|uef| UEF_TO_EF_GAS_SLOPE * uef + UEF_TO_EF_GAS_INTERCEPT)
            })
            .unwrap_or(efficiency);

        let tank_volume_m3 = c.tank_volume_m3.unwrap_or(DEFAULT_TANK_VOLUME_M3);
        let height_m = c.tank_height_m.unwrap_or(DEFAULT_TANK_HEIGHT_M).max(0.2);
        let diameter_m = (4.0 * tank_volume_m3 / (std::f64::consts::PI * height_m))
            .max(1e-6)
            .sqrt();
        let n_nodes = usize::from(c.tank_nodes.unwrap_or(6).max(1));
        self.burner_node = 5;
        if self.burner_node >= n_nodes {
            self.burner_node = n_nodes.saturating_sub(1);
        }

        let configured_ua_w_per_k = c.ua_w_per_k.unwrap_or(DEFAULT_UA_W_PER_K);
        self.configured_ua_w_per_k = configured_ua_w_per_k;
        self.configured_jacket_r_value_m2_k_w = c.jacket_r_value_m2_k_w;
        self.tank = StratifiedTank::new(StratifiedTankConfig {
            n_nodes,
            height_m,
            diameter_m,
            ua_w_per_k: super::apply_jacket_r_value(
                configured_ua_w_per_k,
                height_m,
                diameter_m,
                c.jacket_r_value_m2_k_w,
                super::FactorySkinInsulation::from_fuel_ef(ef_for_skin_loss),
            )?,
            conductivity_w_m_k: DEFAULT_CONDUCTIVITY_W_M_K,
            initial_temp_c: c
                .initial_tank_temp_c
                .unwrap_or(c.setpoint_c.unwrap_or(DEFAULT_SETPOINT_C)),
            element_nodes: [None, Some(self.burner_node)],
            node_volumes_m3: None,
            ua_end_cap_w_per_k: None,
        })?;

        self.burner_input_w = c
            .heating_capacity_w
            .unwrap_or(DEFAULT_BURNER_INPUT_W)
            .max(0.0);
        self.pilot_power_w = match c.pilot_power_w {
            Some(pilot_power_w) => pilot_power_w,
            None => default_pilot_power_w(c.ignition_type.as_deref())?,
        }
        .max(0.0);
        // Draft-inducer / power-vent blower draw while the burner fires.
        // Default 0 W (atmospheric-vent unit, no blower) preserves existing
        // simulations unchanged unless a value is configured explicitly.
        self.fan_power_w = c.fan_power_w.unwrap_or(0.0).max(0.0);

        self.setpoint_c = c.setpoint_c.unwrap_or(DEFAULT_SETPOINT_C);
        self.deadband_c = c.deadband_c.unwrap_or(DEFAULT_DEADBAND_C);
        self.configured_setpoint_c = self.setpoint_c;
        self.configured_deadband_c = self.deadband_c;
        self.duty_cycle = 1.0;
        self.mode_override = None;
        self.burner_on = false;

        self.mains_temp_c = super::require_mains_temp_c(env, "Gas Water Heater")?;
        self.draw_flow_rate_kg_s = c.draw_flow_rate_kg_s.unwrap_or(0.0);
        self.draw_l_per_min_source = c.draw_flow_rate_source.clone().map(|s| {
            s.into_runtime(
                &config.bldg_id.to_string(),
                &format!("{}:draw_flow_rate_source", config.name),
            )
        });
        self.mains_temp_c_source = c.mains_temp_c_source.clone().map(|s| {
            s.into_runtime(
                &config.bldg_id.to_string(),
                &format!("{}:mains_temp_c_source", config.name),
            )
        });
        self.appliance_draw_source = c.appliance_draw_flow_rate_source.clone().map(|s| {
            s.into_runtime(
                &config.bldg_id.to_string(),
                &format!("{}:appliance_draw_flow_rate_source", config.name),
            )
        });
        self.zip = crate::config::resolve_reactive_zip(config)?;
        self.zip_pf_cache = hares_physics::zip::PowerFactorCache::new(self.zip.pf);
        self.fixture_delivery_temp_c = c
            .fixture_delivery_temp_c
            .unwrap_or(super::DEFAULT_FIXTURE_DELIVERY_TEMP_C);
        self.hot_draw_temp_c = c.hot_draw_temp_c;

        self.flue_loss_fraction = c.flue_loss_fraction.unwrap_or(DEFAULT_FLUE_LOSS_FRACTION);

        self.fuel_type = c.fuel_type;
        self.descriptor.fuel = self.fuel_type;

        self.skin_loss_fraction = c
            .skin_loss_fraction
            .unwrap_or_else(|| default_skin_loss_fraction(ef_for_skin_loss));
        // Default the pilot's tank share to the main burner's net conversion
        // efficiency to the tank. With HPXML resolving flue_loss_fraction to
        // 0.0 this equals the UA fit's conversion efficiency, so an explicit
        // standing pilot carries the DOE EF/UEF energy balance exactly.
        let derived_pilot_fraction =
            self.burner_efficiency_constant * (1.0 - self.flue_loss_fraction);
        self.pilot_fraction_to_tank = c.pilot_fraction_to_tank.unwrap_or(derived_pilot_fraction);
        if !self.pilot_fraction_to_tank.is_finite()
            || !(0.0..=1.0).contains(&self.pilot_fraction_to_tank)
        {
            return Err(HaresError::Equipment(format!(
                "Gas Water Heater '{}': pilot_fraction_to_tank ({}) must be finite and \
                 within [0.0, 1.0]",
                config.name, self.pilot_fraction_to_tank
            )));
        }
        self.max_tank_temp_c = c.max_tank_temp_c.unwrap_or(DEFAULT_MAX_TANK_TEMP_C);

        self.dr_setpoint_offset_c = 0.0;
        self.dr_load_fraction = 1.0;
        self.dr_duration_remaining_s = None;
        self.dr_level = DRLevel::Normal;
        self.ctrl_load_fraction = 1.0;
        self.runtime_usage_multiplier = 1.0;
        self.descriptor.telemetry_fields = telemetry_fields(n_nodes);
        self.telemetry = default_telemetry();
        self.tank.register_node_telemetry(&mut self.telemetry);
        self.telemetry
            .set(tk::BURNER_EFFICIENCY, self.burner_efficiency_constant);
        self.telemetry.set(tk::BURNER_EFFICIENCY_SOURCE, source);
        self.core_output = CoreOutput::default();
        self.draw_tracker = super::DrawVolumeTracker::new();
        Ok(())
    }
}

impl Equipment for GasWH {
    fn writes_only_declared_ports(&self) -> bool {
        true
    }

    fn schedule_column_indices(&self) -> Vec<usize> {
        crate::schedule_helpers::schedule_source_column_indices(&[
            self.draw_l_per_min_source.as_ref(),
            self.mains_temp_c_source.as_ref(),
            self.appliance_draw_source.as_ref(),
        ])
    }

    fn remap_schedule_columns(
        &mut self,
        remaps: &[hares_types::ScheduleColumnRemap],
    ) -> crate::Result<bool> {
        let mut sources = [
            self.draw_l_per_min_source.as_mut(),
            self.mains_temp_c_source.as_mut(),
            self.appliance_draw_source.as_mut(),
        ];
        Ok(crate::schedule_helpers::remap_schedule_sources(
            &mut sources,
            remaps,
        ))
    }

    fn checkpoint_version() -> u32 {
        GAS_WH_CHECKPOINT_VERSION
    }

    fn usage_group(&self) -> Option<UsageGroup> {
        Some(UsageGroup::WaterHeaters)
    }

    fn reset_stochastic_state(&mut self) {
        // The draw, mains and appliance sources at their seeds and
        // cursors: the production phase reads them from the construction
        // position, whatever the warm-up drew.
        if let Some(source) = self.draw_l_per_min_source.as_mut() {
            source.reset();
        }
        if let Some(source) = self.mains_temp_c_source.as_mut() {
            source.reset();
        }
        if let Some(source) = self.appliance_draw_source.as_mut() {
            source.reset();
        }
    }

    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        let mut parameters = vec![
            hares_types::ResolvedParameter::new(
                "heating_capacity_w",
                self.burner_input_w,
                hares_types::Unit::Watt,
            ),
            hares_types::ResolvedParameter::new(
                "setpoint_c",
                self.setpoint_c,
                hares_types::Unit::Celsius,
            ),
            hares_types::ResolvedParameter::new(
                "tank_volume_m3",
                self.tank.total_volume_m3(),
                hares_types::Unit::CubicMeter,
            ),
            hares_types::ResolvedParameter::new(
                "ua_w_k",
                self.tank.ua_w_per_k(),
                hares_types::Unit::WattPerKelvin,
            ),
            hares_types::ResolvedParameter::new(
                "ua_w_per_k",
                self.configured_ua_w_per_k,
                hares_types::Unit::WattPerKelvin,
            ),
        ];
        if let Some(jacket) = self.configured_jacket_r_value_m2_k_w {
            parameters.push(hares_types::ResolvedParameter::new(
                "jacket_r_value_m2_k_w",
                jacket,
                hares_types::Unit::None,
            ));
        }
        parameters
    }

    fn water_heater_schedule_info(&self) -> Option<hares_types::WaterHeaterScheduleInfo> {
        Some(hares_types::WaterHeaterScheduleInfo {
            class: "Gas Water Heater".to_string(),
            instance_name: self.descriptor.name.clone(),
            hot_supply_temp_c: self.hot_draw_temp_c.unwrap_or(self.configured_setpoint_c),
            fraction_dhw_load_served: 1.0,
            system_id: None,
            appliance_draw_column_index: crate::schedule_helpers::schedule_source_column_index(
                self.appliance_draw_source.as_ref(),
            ),
        })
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

    fn ambient_location(&self) -> Option<hares_types::AmbientLocation> {
        self.siting.ambient_location()
    }

    fn ports(&self) -> &[PortDeclaration] {
        &self.ports
    }

    fn init(&mut self, config: &EquipmentConfig, env: &EnvironmentState) -> crate::Result<()> {
        self.init_typed(config, env)?;
        crate::config::stamp_electrical_bus(&mut self.ports, config)?;
        Ok(())
    }

    fn update_control(&mut self, env: &EnvironmentState) -> OperatingMode {
        // Safety cutout: force off if ANY node exceeds the high limit (or is
        // non-finite). A high-limit aquastat responds to the hottest point in
        // the tank.
        if self.is_high_limit_tripped() {
            self.burner_on = false;
            return OperatingMode::Off;
        }
        self.burner_on = self.should_fire(env);
        if self.burner_on {
            OperatingMode::Heating
        } else {
            OperatingMode::Off
        }
    }

    fn step(
        &mut self,
        env: &EnvironmentState,
        dt: Duration,
        ports: &mut PortSlots,
    ) -> std::result::Result<(), HaresError> {
        let ambient_c = self.siting.dry_bulb_c(env, &self.descriptor.name)?;
        let draw_l_per_min_source = self.draw_l_per_min_source.as_mut();
        let mains_temp_c_source = self.mains_temp_c_source.as_mut();
        let (mains_temp_c, draw_flow_rate_kg_s) = resolve_storage_step_inputs(
            env,
            &self.descriptor.name,
            self.mains_temp_c,
            self.draw_flow_rate_kg_s,
            draw_l_per_min_source,
            mains_temp_c_source,
        )?;
        // The wet appliances' untempered draw rides its own schedule column
        // beside the tempered fixture draw: the full hot withdrawal, at the
        // hot supply temperature, never mixed with cold mains.
        let appliance_draw_kg_s = self
            .appliance_draw_source
            .as_mut()
            .map(|source| {
                source
                    .value_at(env)
                    .map_err(|err| {
                        HaresError::Equipment(format!("{}: {err}", self.descriptor.name))
                    })
                    .map(|v| v.max(0.0))
            })
            .transpose()?
            .unwrap_or(0.0);
        let draws = super::scale_dhw_draws(
            &self.descriptor.name,
            draw_flow_rate_kg_s,
            appliance_draw_kg_s,
            self.runtime_usage_multiplier,
        )?;
        let total_draw_kg_s = draws.total_kg_s;
        let rho_top = water_density_kg_m3(self.tank.node_temps()[0]);
        let tempered_flow_m3_s =
            super::dhw_flow_m3_s(&self.descriptor.name, draws.fixture_kg_s, rho_top)?;
        let hot_flow_m3_s =
            super::dhw_flow_m3_s(&self.descriptor.name, draws.appliance_kg_s, rho_top)?;
        // Validate the draw-derived values before control or tank state mutates.
        super::validate_storage_draw_volumes_l(
            &self.descriptor.name,
            total_draw_kg_s,
            rho_top,
            dt,
            &self.draw_tracker,
            env.civil_time().hour(),
        )?;

        // The cutout state is read before the tank is stepped and is
        // independent of the burner dispatch, so the pilot and the ideal-
        // capacity make-up see the same tripped state `update_control` used.
        let high_limit_tripped = self.is_high_limit_tripped();
        let mode = self.update_control(env);
        let ctrl_duty =
            (self.duty_cycle * self.dr_load_fraction * self.ctrl_load_fraction).clamp(0.0, 1.0);

        // Standing pilot heat: the captured fraction heats the tank water at
        // the burner node, the remainder leaves through the central flue
        // (Burch & Erickson 2004 p. 394; EnergyPlus WaterThermalTanks.cc:7648,
        // 8643). Only the high-limit cutout extinguishes an untripped pilot;
        // ordinary Off, demand response, and a grid outage leave it lit.
        let active_pilot_power_w = if high_limit_tripped {
            0.0
        } else {
            self.pilot_power_w
        };
        let (pilot_heat_to_water_w, pilot_heat_to_flue_w) =
            pilot_heat_split(active_pilot_power_w, self.pilot_fraction_to_tank);

        // Ideal capacity mode (coarse timesteps >= 5 min): compute the duty
        // cycle fraction that delivers just enough heat to maintain the
        // thermostat node at setpoint. Mirrors OCHRE's solve_ideal_capacity.
        let use_ideal = env.time_res.num_seconds() >= 300;
        let duty = if use_ideal && self.burner_on && self.burner_input_w > 0.0 {
            let dt_s = dt.as_secs_f64();
            let efficiency = self.burner_efficiency(1.0);
            let net_efficiency = efficiency * (1.0 - self.flue_loss_fraction);
            let effective_capacity_w = self.burner_input_w * net_efficiency;
            if effective_capacity_w > 0.0 {
                let ideal_w = self.tank.ideal_capacity_for_node(
                    self.burner_node,
                    self.effective_setpoint_c(env),
                    ambient_c,
                    dt_s,
                );
                // The pilot already delivers `pilot_heat_to_water_w` to the
                // burner node this step; the burner only makes up the rest of
                // the ideal demand, so an explicit standing pilot does not
                // overshoot the setpoint.
                ((ideal_w - pilot_heat_to_water_w).max(0.0) / effective_capacity_w).clamp(0.0, 1.0)
                    * ctrl_duty
            } else {
                ctrl_duty
            }
        } else {
            ctrl_duty
        };

        let burner_input_w = if self.burner_on {
            self.burner_input_w * duty
        } else {
            0.0
        };
        let part_load_ratio = if self.burner_input_w > 0.0 {
            burner_input_w / self.burner_input_w
        } else {
            0.0
        };

        let efficiency = self.burner_efficiency(part_load_ratio);
        let gross_heat_w = burner_input_w * efficiency;
        let flue_loss_w = gross_heat_w * self.flue_loss_fraction;
        let tank_heat_w = (gross_heat_w - flue_loss_w).max(0.0);

        // The step's heat injections, built in the equipment's persistent
        // scratch (cleared, refilled): the burner's and the pilot's tank
        // injections are known up front, so the buffer allocates once and
        // the step's steady state pays nothing.
        #[cfg(test)]
        let site_before = hares_types::alloc_count::thread_allocations();
        self.heat_injections_scratch.clear();
        if tank_heat_w > 0.0 {
            self.heat_injections_scratch
                .push((self.burner_node, tank_heat_w));
        }
        if pilot_heat_to_water_w > 0.0 {
            self.heat_injections_scratch
                .push((self.burner_node, pilot_heat_to_water_w));
        }
        #[cfg(test)]
        if let (Some(before), Some(after)) =
            (site_before, hares_types::alloc_count::thread_allocations())
        {
            GAS_WH_HEAT_INJECTIONS_SITE
                .with(|site| site.set(site.get().saturating_add(after.saturating_sub(before))));
        }
        let heat_injections = &self.heat_injections_scratch;

        // Conservation invariant: the active pilot thermal power equals the
        // sum of its routed components. Debug-build check: the split is
        // `p f + p (1 - f)`.
        #[cfg(debug_assertions)]
        {
            let expected = pilot_heat_to_water_w + pilot_heat_to_flue_w;
            assert!(
                (expected - active_pilot_power_w).abs() < 1e-6,
                "pilot heat not conserved: {expected:.9} != {active_pilot_power_w:.9}"
            );
        }

        let hot_draw_temp_c = self.hot_draw_temp_c.unwrap_or(self.setpoint_c);
        let tmv = TemperedDrawConfig {
            tempered_draw_temp_c: self.fixture_delivery_temp_c,
            hot_draw_temp_c,
            setpoint_temp_c: self.setpoint_c,
        };
        let draw = self.tank.step_tempered(
            TemperedDrawInputs {
                ambient_temp_c: ambient_c,
                tempered_flow_m3_s,
                hot_flow_m3_s,
                mains_temp_c,
            },
            heat_injections,
            tmv,
            dt,
        )?;

        // Track the volume at the post-step top-node density, preserving the
        // established observer arithmetic at every runtime multiplier.
        let draw_volume_l = super::storage_observer_draw_volume_l(
            &self.descriptor.name,
            total_draw_kg_s,
            self.tank.node_temps()[0],
            dt,
        )?;
        self.draw_tracker.accumulate(
            &self.descriptor.name,
            draw_volume_l,
            env.civil_time().hour(),
        )?;

        let fuel_input_w = burner_input_w + active_pilot_power_w;
        if fuel_input_w > 0.0 {
            ports.accumulate(&PortContribution::Fuel {
                fuel_type: self.fuel_type,
                consumption_w: fuel_input_w,
            })?;
        }

        let rated_fan_electric_w = if burner_input_w > 0.0 {
            self.fan_power_w
        } else {
            0.0
        };
        // Grid outage (de-energized bus): the draft fan has no supply power. The gas
        // burner and standing pilot keep firing (fuel-side heat is
        // unaffected), but the electrical parasitic disappears. Modelling
        // simplification: a real power-vent unit would lock out its burner
        // without draft-fan proving; HARES keeps the burner firing so gas
        // water heating remains available in islanded scenarios (matches
        // OCHRE, which treats EF < 0.7 gas WHs as grid-independent).
        // The declared deep-sag response (docs/PHYSICS_DECISIONS.md, the
        // deep-sag entry): the draft-inducer fan motor's draw evaluates
        // the unit row (the fan-motor row) at the ACTUAL bus voltage. The
        // gas-side heat is voltage invariant.
        let bus_voltage_pu = env.grid.bus_voltage_pu(self.electrical_bus_id());
        let fan_electric_w = if !env.grid.bus_energized(self.electrical_bus_id()) {
            0.0
        } else {
            rated_fan_electric_w * self.zip.deep_sag_real_multiplier(bus_voltage_pu)
        };
        // Q from the already-computed (voltage-scaled) fan power; fan
        // motor pf 0.87 by class default.
        let fan_reactive_var =
            self.zip
                .reactive_var_cached(&self.zip_pf_cache, fan_electric_w, bus_voltage_pu);
        // An immediate island transfer energizes the bus for only part of
        // the outage's first step: the draft fan draws for the energized
        // fraction only. The gas-side heat is not electric-dependent and is
        // unaffected.
        let availability = BusAvailability::of(&env.grid, self.electrical_bus_id());
        let switchover_unserved_w = availability.unserved(fan_electric_w);
        let fan_electric_w = availability.served(fan_electric_w);
        let fan_reactive_var = availability.served(fan_reactive_var);
        if fan_electric_w > 0.0 {
            ports.accumulate(&PortContribution::Electrical {
                active_power_w: fan_electric_w,
                reactive_power_var: fan_reactive_var,
                bus_id: self.electrical_bus_id(),
                switchover_unserved_w,
            })?;
        }

        if total_draw_kg_s > 0.0 {
            ports.accumulate(&PortContribution::Fluid {
                loop_id: self.loop_id,
                flow_rate_kg_s: total_draw_kg_s,
                supply_temp_c: draw.outlet_temp_c,
                return_temp_c: mains_temp_c,
                fluid_type: self.fluid_type,
                thermal_power_w: None,
                node_id: FluidNodeId(0),
                direction: HeatTransferDirection::Source,
            })?;
        }

        // Jacket loss: the post-step tank skin heat delivered to the zone.
        // `tank.skin_loss_w()` is signed (positive out of the tank) and is
        // computed from the post-mixing profile; `skin_loss_fraction` is the
        // share reaching the conditioned space, with the remainder leaving
        // through the off-cycle central-flue draft. Signed, so a tank cooler
        // than its ambient draws heat from the zone. Flue losses exit the
        // building and are not reported here.
        let skin_loss_to_surroundings_w = self.tank.skin_loss_w() * self.skin_loss_fraction;
        if let Some(zone) = self.descriptor.zone
            && skin_loss_to_surroundings_w.abs() > 1e-3
        {
            ports.accumulate(&PortContribution::Thermal {
                zone,
                sensible_gain_w: skin_loss_to_surroundings_w,
                radiant_gain_w: 0.0,
                latent_gain_w: 0.0,
                category: ThermalCategory::JacketLoss,
            })?;
        }

        let avg_temp_c =
            weighted_average_tank_temp(self.tank.node_temps(), self.tank.node_volumes_m3());
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.tank_avg_temp_c,
            tk::TANK_AVG_TEMP_C,
            avg_temp_c,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.burner_power_w,
            tk::BURNER_POWER_W,
            burner_input_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.pilot_power_w,
            tk::PILOT_POWER_W,
            active_pilot_power_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.fuel_input_w,
            tk::FUEL_INPUT_W,
            fuel_input_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.pilot_heat_to_water_w,
            tk::PILOT_HEAT_TO_WATER_W,
            pilot_heat_to_water_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.pilot_heat_to_ambient_w,
            tk::PILOT_HEAT_TO_AMBIENT_W,
            0.0,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.pilot_heat_to_flue_w,
            tk::PILOT_HEAT_TO_FLUE_W,
            pilot_heat_to_flue_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.pilot_kw,
            tk::PILOT_KW,
            active_pilot_power_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.fuel_input_kw,
            tk::FUEL_INPUT_KW,
            fuel_input_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.flue_loss_w,
            tk::FLUE_LOSS_W,
            flue_loss_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.fan_electric_w,
            tk::FAN_ELECTRIC_W,
            fan_electric_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.reactive_power_kvar,
            tk::REACTIVE_POWER_KVAR,
            fan_reactive_var,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.draw_flow_rate_kg_s,
            tk::DRAW_FLOW_RATE_KG_S,
            total_draw_kg_s,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.unmet_load_w,
            tk::UNMET_LOAD_W,
            draw.unmet_load_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.outlet_temp_c,
            tk::OUTLET_TEMP_C,
            draw.outlet_temp_c,
        );
        let has_nonzero_flow = fan_electric_w > 0.0 || fuel_input_w > 0.0;
        let mode = mode.resolve_idle(has_nonzero_flow, None);
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.operating_mode,
            tk::OPERATING_MODE,
            if mode == OperatingMode::Heating {
                1.0
            } else {
                0.0
            },
        );
        self.tank
            .update_node_telemetry_with_skin_loss(&mut self.telemetry, skin_loss_to_surroundings_w);
        let core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption((fan_electric_w).max(0.0))),
                reactive_power_var: Some(fan_reactive_var),
                fuel_w: Some(FuelPower {
                    fuel_type: self.fuel_type,
                    consumption_w: fuel_input_w.max(0.0),
                }),
                thermal_output_w: None,
                sensible_cooling_w: None,
                latent_cooling_w: None,
            },
            state: CoreState {
                operating_mode: Some(mode),
                soc: None,
                speed_index: None,
                setpoint_c: None,
            },
            performance: CorePerformance::default(),
        };

        // Reset transient ctrl_load_fraction after this step so it does not
        // carry over to the next step unless reapplied by the controller.
        self.ctrl_load_fraction = 1.0;
        self.core_output = core_output;

        // Advance the DR duration once per step, at the step's end: the
        // thermal pipeline calls `update_control` before the control
        // dispatch and again after it, and this unit's `step` re-runs it a
        // third time, so a countdown that lived there burned several
        // timesteps of the event per step. The step whose interval the
        // event covers stays shed, and the release lands on the next
        // step's control pass.
        if let Some(remaining) = self.dr_duration_remaining_s {
            let next = remaining - dt.as_secs_f64();
            if next <= 0.0 {
                self.dr_duration_remaining_s = None;
                self.apply_dr_level(DRLevel::Normal);
            } else {
                self.dr_duration_remaining_s = Some(next);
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

    fn thermostat_band_class(&self) -> Option<hares_types::ThermostatBandClass> {
        Some(hares_types::ThermostatBandClass::Tank)
    }

    fn resolved_zip(&self) -> Option<hares_physics::zip::ResolvedZip> {
        Some(self.zip)
    }

    fn stored_energy_j(&self) -> Option<f64> {
        Some(self.tank.stored_energy_j())
    }

    fn drain_warnings(&mut self, out: &mut Vec<Warning>) {
        out.append(&mut self.warnings);
    }

    fn capture_continuity_state(&self) -> Option<crate::EquipmentContinuityState> {
        Some(super::continuity::capture_storage_continuity(
            &self.tank,
            self.draw_l_per_min_source.as_ref(),
            self.mains_temp_c_source.as_ref(),
            self.appliance_draw_source.as_ref(),
        ))
    }

    fn apply_continuity_state(
        &mut self,
        state: &crate::EquipmentContinuityState,
    ) -> crate::Result<()> {
        let name = self.descriptor.name.clone();
        let mean_tank_temp_c = super::continuity::apply_storage_continuity(
            &name,
            &mut self.tank,
            self.max_tank_temp_c,
            state,
            super::continuity::StorageScheduleSources {
                draw: &mut self.draw_l_per_min_source,
                mains: &mut self.mains_temp_c_source,
                appliance: &mut self.appliance_draw_source,
            },
            &mut self.warnings,
        )?;
        let burner_efficiency = self.telemetry.get(tk::BURNER_EFFICIENCY);
        let burner_efficiency_source = self.telemetry.get(tk::BURNER_EFFICIENCY_SOURCE);
        self.setpoint_c = self.configured_setpoint_c;
        self.deadband_c = self.configured_deadband_c;
        self.duty_cycle = 1.0;
        self.mode_override = None;
        self.burner_on = false;
        self.dr_setpoint_offset_c = 0.0;
        self.dr_load_fraction = 1.0;
        self.dr_duration_remaining_s = None;
        self.dr_level = DRLevel::Normal;
        self.ctrl_load_fraction = 1.0;
        self.runtime_usage_multiplier = 1.0;
        self.draw_tracker = super::DrawVolumeTracker::new();
        self.telemetry = default_telemetry();
        self.tank.register_node_telemetry(&mut self.telemetry);
        self.telemetry.insert(tk::TANK_AVG_TEMP_C, mean_tank_temp_c);
        if let Some(value) = burner_efficiency {
            self.telemetry.set(tk::BURNER_EFFICIENCY, value);
        }
        if let Some(value) = burner_efficiency_source {
            self.telemetry.set(tk::BURNER_EFFICIENCY_SOURCE, value);
        }
        self.telemetry_caches = GasWhTelemetryCaches::default();
        self.core_output = CoreOutput::default();
        Ok(())
    }

    fn save_state(&self) -> crate::Result<Vec<u8>> {
        try_save_versioned(
            &GasWhState {
                setpoint_c: self.setpoint_c,
                deadband_c: self.deadband_c,
                burner_on: self.burner_on,
                duty_cycle: self.duty_cycle,
                mode_override: self.mode_override,
                tank_state: self.tank.save_state()?,
                tank_avg_temp_c: self.telemetry.get(tk::TANK_AVG_TEMP_C).unwrap_or(0.0),
                burner_power_w: self.telemetry.get(tk::BURNER_POWER_W).unwrap_or(0.0),
                pilot_power_w: self.telemetry.get(tk::PILOT_POWER_W).unwrap_or(0.0),
                fuel_input_w: self.telemetry.get(tk::FUEL_INPUT_W).unwrap_or(0.0),
                flue_loss_w: self.telemetry.get(tk::FLUE_LOSS_W).unwrap_or(0.0),
                fan_electric_w: self.telemetry.get(tk::FAN_ELECTRIC_W).unwrap_or(0.0),
                reactive_power_var: self.telemetry.get(tk::REACTIVE_POWER_KVAR).unwrap_or(0.0),
                draw_flow_rate_kg_s: self.telemetry.get(tk::DRAW_FLOW_RATE_KG_S).unwrap_or(0.0),
                dr_level: self.dr_level,
                dr_setpoint_offset_c: self.dr_setpoint_offset_c,
                dr_load_fraction: self.dr_load_fraction,
                dr_duration_remaining_s: self.dr_duration_remaining_s,
                pilot_fraction_to_tank: self.pilot_fraction_to_tank,
                draw_source_state: self
                    .draw_l_per_min_source
                    .as_ref()
                    .map(capture_schedule_source_state),
                mains_source_state: self
                    .mains_temp_c_source
                    .as_ref()
                    .map(capture_schedule_source_state),
                appliance_draw_source_state: self
                    .appliance_draw_source
                    .as_ref()
                    .map(capture_schedule_source_state),
                runtime_usage_multiplier: self.runtime_usage_multiplier,
            },
            Self::checkpoint_version(),
            "GasWH",
        )
    }

    fn save_rollback_state(&self) -> crate::Result<crate::EquipmentRollback> {
        Ok(crate::serial::save_core_rollback(
            self.save_state()?,
            &self.core_output,
            &self.telemetry,
            crate::serial::RollbackExtra::None,
        ))
    }

    fn rollback_state(&mut self, state: &crate::EquipmentRollback) -> crate::ComponentRollback {
        crate::serial::rollback_core_snapshot(state, "GasWH", self.descriptor().id, |snap| {
            snap.extra_none("GasWH", self.descriptor().id)?;
            self.load_state(&snap.checkpoint)?;
            self.telemetry.clone_from(&snap.telemetry);
            self.core_output.clone_from(&snap.core_output);
            Ok(())
        })
    }

    fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
        let decoded: GasWhState = load_versioned(
            state,
            Self::checkpoint_version(),
            "GasWH",
            self.descriptor().id,
        )?;
        let runtime_usage_multiplier =
            super::restore_runtime_usage_multiplier("GasWH", decoded.runtime_usage_multiplier)?;
        self.setpoint_c = decoded.setpoint_c;
        self.deadband_c = restored_tank_deadband_c(decoded.deadband_c)?;
        self.burner_on = decoded.burner_on;
        self.duty_cycle = decoded.duty_cycle;
        self.mode_override = decoded.mode_override;
        self.dr_level = decoded.dr_level;
        self.dr_setpoint_offset_c = decoded.dr_setpoint_offset_c;
        self.dr_load_fraction = decoded.dr_load_fraction;
        self.dr_duration_remaining_s = decoded.dr_duration_remaining_s;
        self.tank.load_state(&decoded.tank_state)?;
        self.pilot_fraction_to_tank = decoded.pilot_fraction_to_tank;
        restore_optional_source(&mut self.draw_l_per_min_source, decoded.draw_source_state)?;
        restore_optional_source(&mut self.mains_temp_c_source, decoded.mains_source_state)?;
        restore_optional_source(
            &mut self.appliance_draw_source,
            decoded.appliance_draw_source_state,
        )?;
        self.runtime_usage_multiplier = runtime_usage_multiplier;
        self.ctrl_load_fraction = 1.0;

        self.telemetry
            .insert(tk::TANK_AVG_TEMP_C, decoded.tank_avg_temp_c);
        self.telemetry
            .insert(tk::BURNER_POWER_W, decoded.burner_power_w);
        self.telemetry
            .insert(tk::PILOT_POWER_W, decoded.pilot_power_w);
        self.telemetry
            .insert(tk::FUEL_INPUT_W, decoded.fuel_input_w);
        self.telemetry.insert(tk::PILOT_KW, decoded.pilot_power_w);
        self.telemetry
            .insert(tk::FUEL_INPUT_KW, decoded.fuel_input_w);
        self.telemetry.insert(tk::FLUE_LOSS_W, decoded.flue_loss_w);
        self.telemetry
            .insert(tk::FAN_ELECTRIC_W, decoded.fan_electric_w);
        self.telemetry
            .insert(tk::REACTIVE_POWER_KVAR, decoded.reactive_power_var);
        self.telemetry
            .insert(tk::DRAW_FLOW_RATE_KG_S, decoded.draw_flow_rate_kg_s);
        self.telemetry.insert(
            tk::OPERATING_MODE,
            if decoded.burner_on { 1.0 } else { 0.0 },
        );
        let (pilot_heat_to_water_w, pilot_heat_to_flue_w) =
            pilot_heat_split(decoded.pilot_power_w, decoded.pilot_fraction_to_tank);
        self.telemetry
            .insert(tk::PILOT_HEAT_TO_WATER_W, pilot_heat_to_water_w);
        self.telemetry
            .insert(tk::PILOT_HEAT_TO_FLUE_W, pilot_heat_to_flue_w);
        // The pilot's uncaptured heat leaves through the central flue; the
        // ambient channel stays registered at 0.0 for schema compatibility.
        self.telemetry.insert(tk::PILOT_HEAT_TO_AMBIENT_W, 0.0);
        // Rebuild the restore-instant output from the persisted step
        // values — mirroring the step's own literal: the flows from the
        // checkpointed `fan_electric_w`/`reactive_power_var`/
        // `fuel_input_w`, the mode re-derived by the step's own rule
        // (burner dispatch → `resolve_idle` on the restored nonzero
        // flow). `CoreOutput::default()` (all fields `None`) violates the
        // capability-presence rules for every declared capability
        // (ELECTRIC/REACTIVE/FUEL/HAS_MODE) — the restore contract is that
        // a checkpoint restores a state `validate_core_contract` accepts.
        let has_nonzero_flow = decoded.fan_electric_w > 0.0 || decoded.fuel_input_w > 0.0;
        let restored_mode = (if decoded.burner_on {
            OperatingMode::Heating
        } else {
            OperatingMode::Off
        })
        .resolve_idle(has_nonzero_flow, None);
        self.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(
                    (decoded.fan_electric_w).max(0.0),
                )),
                reactive_power_var: Some(decoded.reactive_power_var),
                fuel_w: Some(FuelPower {
                    fuel_type: self.fuel_type,
                    consumption_w: decoded.fuel_input_w.max(0.0),
                }),
                thermal_output_w: None,
                sensible_cooling_w: None,
                latent_cooling_w: None,
            },
            state: CoreState {
                operating_mode: Some(restored_mode),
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
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c,
                cooling_setpoint_c,
                deadband_c,
            } => {
                let update =
                    tank_thermostat_update(*heating_setpoint_c, *cooling_setpoint_c, *deadband_c)?;
                self.setpoint_c = update.setpoint_c(self.setpoint_c, self.configured_setpoint_c);
                self.deadband_c = update.deadband_c(self.deadband_c, self.configured_deadband_c);
            }
            ControlSignal::DutyCycle { on_fraction, .. } => {
                if !on_fraction.is_finite() || !(0.0..=1.0).contains(on_fraction) {
                    return Err(HaresError::Control(format!(
                        "invalid duty cycle for GasWH: {on_fraction}"
                    )));
                }
                self.duty_cycle = *on_fraction;
            }
            ControlSignal::ModeOverride { mode } => {
                self.mode_override = Some(*mode);
            }
            ControlSignal::ModeOverrideRelease => {
                self.mode_override = None;
            }
            ControlSignal::LoadFraction { fraction } => {
                self.ctrl_load_fraction = fraction.clamp(0.0, 1.0);
            }
            ControlSignal::UsageMultiplier { multiplier } => {
                self.runtime_usage_multiplier = validate_usage_multiplier(*multiplier)?;
            }
            ControlSignal::PowerLimit { max_power_w, .. } if self.burner_input_w > 0.0 => {
                let max_fraction = (max_power_w / self.burner_input_w).clamp(0.0, 1.0);
                self.ctrl_load_fraction = self.ctrl_load_fraction.min(max_fraction);
            }
            ControlSignal::DemandResponse { level, duration_s } => {
                let (level, duration_s) = demand_response_command(*level, *duration_s);
                self.apply_dr_level(level);
                self.dr_duration_remaining_s = duration_s;
            }
            _ => {}
        }
        Ok(())
    }
}

impl GasWH {
    fn apply_dr_level(&mut self, level: DRLevel) {
        self.dr_level = level;
        match level {
            DRLevel::Normal => {
                self.dr_setpoint_offset_c = 0.0;
                self.dr_load_fraction = 1.0;
            }
            DRLevel::Moderate => {
                self.dr_setpoint_offset_c = -3.0;
                self.dr_load_fraction = 1.0;
            }
            DRLevel::High => {
                self.dr_setpoint_offset_c = -6.0;
                self.dr_load_fraction = 0.8;
            }
            DRLevel::Critical => {
                self.dr_setpoint_offset_c = -10.0;
                self.dr_load_fraction = 0.5;
            }
            DRLevel::GridEmergency => {
                self.dr_setpoint_offset_c = 0.0;
                self.dr_load_fraction = 0.0;
            }
        }
    }
}

pub fn register_with_registry(registry: &mut EquipmentRegistry) {
    registry.register(
        "Gas Water Heater",
        Box::new(|config| Box::new(GasWH::new(config))),
    );
}

fn default_telemetry() -> Telemetry {
    let mut telemetry = Telemetry::with_capacity(18);
    telemetry.insert(tk::TANK_AVG_TEMP_C, 0.0);
    telemetry.insert(tk::BURNER_EFFICIENCY, 0.0);
    telemetry.insert(tk::BURNER_EFFICIENCY_SOURCE, 0.0);
    telemetry.insert(tk::BURNER_POWER_W, 0.0);
    telemetry.insert(tk::PILOT_POWER_W, 0.0);
    telemetry.insert(tk::FUEL_INPUT_W, 0.0);
    telemetry.insert(tk::PILOT_KW, 0.0);
    telemetry.insert(tk::FUEL_INPUT_KW, 0.0);
    telemetry.insert(tk::FLUE_LOSS_W, 0.0);
    telemetry.insert(tk::FAN_ELECTRIC_W, 0.0);
    telemetry.insert(tk::REACTIVE_POWER_KVAR, 0.0);
    telemetry.insert(tk::DRAW_FLOW_RATE_KG_S, 0.0);
    telemetry.insert(tk::UNMET_LOAD_W, 0.0);
    telemetry.insert(tk::OPERATING_MODE, 0.0);
    telemetry.insert(tk::OUTLET_TEMP_C, 0.0);
    telemetry.insert(tk::PILOT_HEAT_TO_WATER_W, 0.0);
    telemetry.insert(tk::PILOT_HEAT_TO_AMBIENT_W, 0.0);
    telemetry.insert(tk::PILOT_HEAT_TO_FLUE_W, 0.0);
    telemetry
}

fn telemetry_fields(n_nodes: usize) -> Vec<TelemetryField> {
    let mut fields = vec![
        TelemetryField::temp_c(
            tk::TANK_AVG_TEMP_C,
            "Volume-weighted average tank temperature",
        ),
        TelemetryField::ratio_fraction(
            tk::BURNER_EFFICIENCY,
            "Resolved burner efficiency (conversion_efficiency, EF, or UEF-derived)",
        ),
        TelemetryField::code_code(
            tk::BURNER_EFFICIENCY_SOURCE,
            &[
                "Default",
                "ConversionEfficiency",
                "EnergyFactor",
                "UniformEnergyFactor",
            ],
            "0=Default, 1=ConversionEfficiency, 2=EnergyFactor, 3=UniformEnergyFactor",
        ),
        TelemetryField::power_w(tk::BURNER_POWER_W, "Gas burner thermal input power"),
        TelemetryField::power_w(
            tk::PILOT_POWER_W,
            "Pilot light fuel input power (0 W unless a standing pilot is configured; \
             extinguished while the high-limit cutout is tripped)",
        ),
        TelemetryField::power_w(tk::FUEL_INPUT_W, "Total fuel consumption rate"),
        TelemetryField::power_kw(tk::PILOT_KW, "Pilot light fuel input power"),
        TelemetryField::power_kw(tk::FUEL_INPUT_KW, "Total fuel consumption rate"),
        TelemetryField::power_w(
            tk::FLUE_LOSS_W,
            "Heat loss to flue (excluded from zone thermal gains)",
        ),
        TelemetryField::power_w(tk::FAN_ELECTRIC_W, "Auxiliary electric fan draw"),
        TelemetryField::power_kvar(
            tk::REACTIVE_POWER_KVAR,
            "Reactive power (positive = inductive/lagging)",
        ),
        TelemetryField::flow_mean(
            tk::DRAW_FLOW_RATE_KG_S,
            hares_types::Unit::KilogramPerSecond,
            "Domestic hot water draw flow rate",
        ),
        TelemetryField::power_w(
            tk::UNMET_LOAD_W,
            "Unmet fixture load when tank below delivery temp",
        ),
        TelemetryField::code_code(
            tk::OPERATING_MODE,
            hares_types::MODE_LABELS,
            "0=Off, 1=Heating",
        ),
        TelemetryField::temp_c(
            tk::OUTLET_TEMP_C,
            "Hot water outlet temperature delivered to fixture",
        ),
    ];
    for i in 0..n_nodes {
        fields.push(TelemetryField::temp_c_owned(
            tk::tank_node_key(i),
            format!("Tank node {i} temperature"),
        ));
    }
    fields.push(TelemetryField::power_w(
        tk::SKIN_LOSS_W,
        "Tank jacket (skin) heat loss to the surrounding zone or ambient location",
    ));
    fields.push(TelemetryField::power_w(
        tk::PILOT_HEAT_TO_WATER_W,
        "Pilot thermal power routed to tank water",
    ));
    fields.push(TelemetryField::power_w(
        tk::PILOT_HEAT_TO_AMBIENT_W,
        "Pilot thermal power routed to the ambient zone (always 0; uncaptured \
         pilot heat exits through pilot_heat_to_flue_w)",
    ));
    fields.push(TelemetryField::power_w(
        tk::PILOT_HEAT_TO_FLUE_W,
        "Pilot thermal power exhausted through the central flue",
    ));
    fields
}

/// Compute skin loss fraction from the water heater's Energy Factor.
///
/// OCHRE WaterHeater.py:712-723: EF < 0.7 → 0.64, EF < 0.8 → 0.91, else 0.96.
fn default_skin_loss_fraction(energy_factor: f64) -> f64 {
    if energy_factor < 0.7 {
        0.64
    } else if energy_factor < 0.8 {
        0.91
    } else {
        0.96
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
    use hares_types::{
        EnvironmentState, GridState, PortSlots, ThermalAccumulator, WeatherState, ZoneId,
        ZoneState, telemetry_keys as tk,
    };

    use super::DEFAULT_BURNER_EFFICIENCY;
    use super::GasWH;
    use crate::{Equipment, EquipmentConfig};
    use hares_types::AmbientLocation;

    fn env(zone_temp_c: f64) -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: zone_temp_c,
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
                solar_irradiance: vec![],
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
                .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
                .single()
                .expect("valid"),
            time_res: ChronoDuration::seconds(60),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    fn config() -> EquipmentConfig {
        EquipmentConfig::from_typed(
            "GWH".to_string(),
            "Gas Water Heater".to_string(),
            crate::GasWaterHeaterConfig {
                equipment_id: None,
                zone_id: Some(1),
                loop_id: Some(1),
                fuel_type: hares_types::FuelType::Gas,
                tank_volume_m3: None,
                tank_height_m: None,
                energy_factor: None,
                uniform_energy_factor: None,
                heating_capacity_w: None,
                ua_w_per_k: None,
                setpoint_c: Some(52.0),
                deadband_c: Some(2.0),
                max_tank_temp_c: None,
                initial_tank_temp_c: Some(40.0),
                tank_nodes: None,
                avg_water_draw_l_per_day: None,
                draw_flow_rate_kg_s: Some(0.0),
                draw_flow_rate_source: None,
                mains_temp_c_source: None,
                appliance_draw_flow_rate_source: None,
                pilot_power_w: Some(50.0),
                flue_loss_fraction: Some(0.2),
                skin_loss_fraction: None,
                ignition_type: None,
                performance_adjustment: None,
                zone_type: None,
                first_hour_rating_m3: None,
                jacket_r_value_m2_k_w: None,
                conversion_efficiency: Some(DEFAULT_BURNER_EFFICIENCY),
                fixture_delivery_temp_c: None,
                hot_draw_temp_c: None,
                pilot_fraction_to_tank: None,
                fan_power_w: None,
            },
        )
        .unwrap()
    }

    fn config_with_extras(
        extras: &[(&str, Option<crate::config::ConfigValue>)],
    ) -> EquipmentConfig {
        let mut typed: crate::GasWaterHeaterConfig = config().typed().unwrap();
        for (k, v) in extras {
            match (*k, v) {
                ("setpoint_c", Some(crate::config::ConfigValue::Float(x))) => {
                    typed.setpoint_c = Some(*x)
                }
                ("setpoint_c", None) => typed.setpoint_c = None,
                ("deadband_c", Some(crate::config::ConfigValue::Float(x))) => {
                    typed.deadband_c = Some(*x)
                }
                ("deadband_c", None) => typed.deadband_c = None,
                ("initial_tank_temp_c", Some(crate::config::ConfigValue::Float(x))) => {
                    typed.initial_tank_temp_c = Some(*x)
                }
                ("initial_tank_temp_c", None) => typed.initial_tank_temp_c = None,
                ("pilot_power_w", Some(crate::config::ConfigValue::Float(x))) => {
                    typed.pilot_power_w = Some(*x)
                }
                ("pilot_power_w", None) => typed.pilot_power_w = None,
                ("fan_power_w", Some(crate::config::ConfigValue::Float(x))) => {
                    typed.fan_power_w = Some(*x)
                }
                ("fan_power_w", None) => typed.fan_power_w = None,
                ("flue_loss_fraction", Some(crate::config::ConfigValue::Float(x))) => {
                    typed.flue_loss_fraction = Some(*x)
                }
                ("flue_loss_fraction", None) => typed.flue_loss_fraction = None,
                ("skin_loss_fraction", Some(crate::config::ConfigValue::Float(x))) => {
                    typed.skin_loss_fraction = Some(*x)
                }
                ("skin_loss_fraction", None) => typed.skin_loss_fraction = None,
                ("pilot_fraction_to_tank", Some(crate::config::ConfigValue::Float(x))) => {
                    typed.pilot_fraction_to_tank = Some(*x)
                }
                ("pilot_fraction_to_tank", None) => typed.pilot_fraction_to_tank = None,
                ("max_tank_temp_c", Some(crate::config::ConfigValue::Float(x))) => {
                    typed.max_tank_temp_c = Some(*x)
                }
                ("max_tank_temp_c", None) => typed.max_tank_temp_c = None,
                ("draw_flow_rate_kg_s", Some(crate::config::ConfigValue::Float(x))) => {
                    typed.draw_flow_rate_kg_s = Some(*x)
                }
                ("draw_flow_rate_kg_s", None) => typed.draw_flow_rate_kg_s = None,
                ("ua_w_per_k", Some(crate::config::ConfigValue::Float(x))) => {
                    typed.ua_w_per_k = Some(*x)
                }
                ("ua_w_per_k", None) => typed.ua_w_per_k = None,
                ("ignition_type", Some(crate::config::ConfigValue::Text(x))) => {
                    typed.ignition_type = Some(x.clone())
                }
                ("ignition_type", None) => typed.ignition_type = None,
                ("energy_factor", Some(crate::config::ConfigValue::Float(x))) => {
                    typed.energy_factor = Some(*x)
                }
                ("energy_factor", None) => typed.energy_factor = None,
                ("uniform_energy_factor", Some(crate::config::ConfigValue::Float(x))) => {
                    typed.uniform_energy_factor = Some(*x)
                }
                ("uniform_energy_factor", None) => typed.uniform_energy_factor = None,
                ("conversion_efficiency", Some(crate::config::ConfigValue::Float(x))) => {
                    typed.conversion_efficiency = Some(*x)
                }
                ("conversion_efficiency", None) => typed.conversion_efficiency = None,
                ("performance_adjustment", Some(crate::config::ConfigValue::Float(x))) => {
                    typed.performance_adjustment = Some(*x)
                }
                ("performance_adjustment", None) => typed.performance_adjustment = None,
                _ => panic!("unsupported gas test override key/value: {k}"),
            }
        }
        EquipmentConfig::from_typed("GWH".to_string(), "Gas Water Heater".to_string(), typed)
            .unwrap()
    }

    #[test]
    fn thermal_setpoint_band_follows_the_shared_contract() {
        let mut eq = GasWH::new(config());
        eq.init(&config(), &env(21.0)).unwrap();
        super::super::assert_tank_thermostat_contract(
            &mut eq,
            |e| (e.setpoint_c, e.deadband_c),
            |e, db| e.deadband_c = db,
        );
    }

    /// A DR event's turn-off releases at the event's end: the mode release
    /// hands the gas WH back to its own thermostat.
    #[test]
    fn mode_release_returns_the_burner_to_its_own_thermostat() {
        use hares_types::{ControlSignal, OperatingMode};

        let mut eq = GasWH::new(config());
        eq.init(&config(), &env(21.0)).unwrap();

        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        })
        .unwrap();
        assert_eq!(eq.update_control(&env(21.0)), OperatingMode::Off);
        assert!(!eq.burner_on, "the forced-off burner must not fire");

        eq.apply_control(&ControlSignal::ModeOverrideRelease)
            .unwrap();
        let mode = eq.update_control(&env(21.0));
        assert_eq!(
            mode,
            OperatingMode::Heating,
            "tank at 40°C is below the 50°C call edge: the release must let the burner fire again"
        );
        assert!(eq.burner_on);
    }

    /// The gas water heater's heat-injection allocation, the witness for
    /// the census's per-water-heater-step site: the burner and pilot tank
    /// injections are known up front, so the persistent scratch is cleared
    /// and refilled without allocating after its first fill. The site
    /// accumulator brackets exactly that clear-and-refill path.
    #[test]
    fn gas_wh_heat_injections_are_allocation_free_after_the_first_step() {
        let config = config();
        let mut eq = GasWH::new(config.clone());
        let env = env(21.0);
        eq.init(&config, &env).unwrap();

        let mut ports = ports();
        // The first step pays the scratch's first fill.
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let _ = super::gas_wh_heat_injections_site();

        for _ in 0..4 {
            eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        }
        let total = super::gas_wh_heat_injections_site();
        assert_eq!(
            total, 0,
            "the gas water heater's heat-injection buffer allocated {total} \
             times over the 4 steps after the first"
        );
    }

    #[test]
    fn draw_volume_uses_the_post_step_tank_density() {
        let cfg = config_with_extras(&[
            ("setpoint_c", Some(crate::config::ConfigValue::Float(40.0))),
            (
                "initial_tank_temp_c",
                Some(crate::config::ConfigValue::Float(52.0)),
            ),
            (
                "draw_flow_rate_kg_s",
                Some(crate::config::ConfigValue::Float(0.1)),
            ),
            (
                "pilot_power_w",
                Some(crate::config::ConfigValue::Float(0.0)),
            ),
        ]);
        let mut eq = GasWH::new(cfg.clone());
        eq.init(&cfg, &env(21.0)).unwrap();

        eq.step(&env(21.0), Duration::from_secs(60), &mut ports())
            .unwrap();

        assert!(eq.tank.node_temps()[0] < 52.0);
        let draw_kg_s = eq.telemetry().get(tk::DRAW_FLOW_RATE_KG_S).unwrap();
        let expected_l =
            draw_kg_s * 60.0 / hares_physics::water_density_kg_m3(eq.tank.node_temps()[0]) * 1000.0;
        assert_eq!(
            eq.draw_tracker.current_hour_volume_l.to_bits(),
            expected_l.to_bits()
        );
    }

    /// The draw-volume observer bins by the civil hour: at 2026-01-31 23:30
    /// standard the bin is hour 23; with a +1 h DST offset the civil clock
    /// rolls to hour 0.
    #[test]
    fn civil_time_shifts_draw_volume_hour_bin() {
        let config = config();
        let mut eq = GasWH::new(config.clone());
        let mut env = env(21.0);
        env.current_time = FixedOffset::east_opt(0)
            .expect("UTC offset")
            .with_ymd_and_hms(2026, 1, 31, 23, 30, 0)
            .single()
            .expect("valid");
        eq.init(&config, &env).unwrap();

        let mut ports = ports();
        env.dst_offset_secs = 0;
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        assert_eq!(eq.draw_tracker.last_hour, Some(23));

        env.dst_offset_secs = 3600;
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        assert_eq!(
            eq.draw_tracker.last_hour,
            Some(0),
            "the draw-volume bin must follow the civil hour"
        );
    }

    /// Reactive-power contract for the gas WH draft-inducer fan: the class
    /// row resolves to the FAN coefficients (pf 0.87), the REACTIVE
    /// capability is declared, and port/CoreOutput/telemetry agree. This
    /// config carries no `fan_power_w`, so the electric draw — and therefore
    /// Q — is zero; the ZIP wiring itself is verified directly. See
    /// `fan_power_config_drives_real_and_reactive_draw` for the configured
    /// path.
    #[test]
    fn reactive_zip_resolves_draft_fan_row_and_channels_agree() {
        let config = config();
        let mut eq = GasWH::new(config.clone());
        let env = env(21.0);
        eq.init(&config, &env).unwrap();
        assert!(
            eq.descriptor()
                .core_capabilities
                .contains(hares_types::CoreCapabilities::REACTIVE),
            "gas WH must declare REACTIVE"
        );
        // Class "Gas Water Heater" → draft-inducer fan motor row.
        assert_eq!(eq.zip.pf, 0.87);
        assert!(eq.zip.real_power_zip_applies);
        // The published coefficients are the fan-motor row's own (the row's
        // real polynomial scales the fan's draw at the bus voltage through
        // the recorded deep-sag form).
        let fan_row = hares_physics::zip::zip_defaults_for_class("Gas Water Heater").expect("row");
        assert_eq!(
            (eq.zip.zp, eq.zip.ip, eq.zip.pp),
            (fan_row.zp, fan_row.ip, fan_row.pp)
        );
        // Q/P = tan(acos(0.87)) at nominal voltage (reactive base sums to 1).
        let p_w = 0.05;
        let q = eq.zip.reactive_var(p_w, 1.0);
        assert!(
            (q - p_w * 0.87_f64.acos().tan()).abs() < 1e-9,
            "draft fan Q/P must match tan(acos(0.87)), got {q}"
        );

        let mut ports = ports();
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let co_q = eq
            .core_output()
            .flows
            .reactive_power_var
            .expect("REACTIVE declared ⇒ CoreOutput Q must be Some");
        assert_eq!(
            co_q.to_bits(),
            ports.electrical.reactive_power_var.to_bits()
        );
        assert_eq!(eq.telemetry().get(tk::REACTIVE_POWER_KVAR), Some(co_q));
        hares_types::validate_core_contract(eq.descriptor(), eq.core_output(), &mut Vec::new())
            .expect("core contract must hold with REACTIVE declared");
    }

    /// A configured `fan_power_w` drives the draft-inducer real draw and its
    /// Rule R1 reactive power while the burner fires, without adding any heat
    /// to the tank (the blower parasitic is vented): a twin without fan power
    /// must produce bit-identical tank temperatures and fuel input.
    #[test]
    fn fan_power_config_drives_real_and_reactive_draw() {
        let fan_w = 65.0;
        let cfg_fan = config_with_extras(&[("fan_power_w", Some(fan_w.into()))]);
        let cfg_nofan = config();
        let env = env(21.0);
        let mut eq_fan = GasWH::new(cfg_fan.clone());
        let mut eq_nofan = GasWH::new(cfg_nofan.clone());
        eq_fan.init(&cfg_fan, &env).unwrap();
        eq_nofan.init(&cfg_nofan, &env).unwrap();

        let mut p_fan = ports();
        let mut p_nofan = ports();
        eq_fan
            .step(&env, Duration::from_secs(60), &mut p_fan)
            .unwrap();
        eq_nofan
            .step(&env, Duration::from_secs(60), &mut p_nofan)
            .unwrap();

        // Tank starts at 40 °C with a 52 °C setpoint: the burner fires.
        assert!(
            eq_fan.telemetry().get(tk::BURNER_POWER_W).unwrap() > 0.0,
            "burner must fire for this scenario"
        );
        assert_eq!(eq_fan.telemetry().get(tk::FAN_ELECTRIC_W), Some(fan_w));
        assert_eq!(p_fan.electrical.load_power_w, fan_w);
        // Q = P·tan(acos(0.87)) at nominal voltage (fan-motor class row).
        let expected_q = fan_w * 0.87_f64.acos().tan();
        assert!(
            (p_fan.electrical.reactive_power_var - expected_q).abs() < 1e-9,
            "fan reactive power must follow pf 0.87, got {}",
            p_fan.electrical.reactive_power_var
        );

        // The fan is a vented parasitic: no effect on tank heat or fuel.
        assert_eq!(p_nofan.electrical.load_power_w, 0.0);
        assert_eq!(
            eq_fan.telemetry().get(tk::FUEL_INPUT_W).unwrap().to_bits(),
            eq_nofan
                .telemetry()
                .get(tk::FUEL_INPUT_W)
                .unwrap()
                .to_bits(),
        );
        for (a, b) in eq_fan
            .tank
            .node_temps()
            .iter()
            .zip(eq_nofan.tank.node_temps())
        {
            assert_eq!(a.to_bits(), b.to_bits(), "fan power must not heat the tank");
        }
    }

    /// Grid outage: the gas burner keeps firing (fuel-side heat is
    /// unaffected) but the draft-inducer fan loses supply power — zero
    /// electric and reactive draw until the grid is restored.
    #[test]
    fn grid_outage_drops_fan_draw_but_burner_keeps_firing() {
        let cfg = config_with_extras(&[("fan_power_w", Some(65.0.into()))]);
        let mut eq = GasWH::new(cfg.clone());
        let mut env = env(21.0);
        eq.init(&cfg, &env).unwrap();

        env.grid.voltage_pu = 0.0;
        let mut p = ports();
        eq.step(&env, Duration::from_secs(60), &mut p).unwrap();
        assert!(
            eq.telemetry().get(tk::BURNER_POWER_W).unwrap() > 0.0,
            "gas burner must keep firing during an outage"
        );
        assert!(p.fuel.get(hares_types::FuelType::Gas) > 0.0);
        assert_eq!(eq.telemetry().get(tk::FAN_ELECTRIC_W), Some(0.0));
        assert_eq!(p.electrical.load_power_w, 0.0);
        assert_eq!(p.electrical.reactive_power_var, 0.0);

        // Restoration: the fan draw returns with the firing burner.
        env.grid.voltage_pu = 1.0;
        let mut p = ports();
        eq.step(&env, Duration::from_secs(60), &mut p).unwrap();
        assert_eq!(p.electrical.load_power_w, 65.0);
    }

    fn ports() -> PortSlots {
        PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            electrical: Default::default(),
            fuel: Default::default(),
            fluid: vec![hares_types::FluidAccumulator::new(
                hares_types::LoopId(1),
                hares_types::FluidType::Water,
            )],
            custom: vec![],
            humidity: vec![],
            electrical_sub_buses: Vec::new(),
        }
    }

    #[test]
    fn flue_loss_is_not_written_to_zone_thermal_port_but_skin_loss_is() {
        use hares_types::ThermalCategory;

        let mut eq = GasWH::new(config());
        eq.init(&config(), &env(21.0)).unwrap();

        let mut p = ports();
        eq.step(&env(21.0), Duration::from_secs(60), &mut p)
            .unwrap();

        // The main burner and standing pilot are both active. The main
        // burner's flue share exits outdoors and is not a zone gain; the
        // pilot's separate flue share must not be folded into this channel.
        let burner_power_w = eq.telemetry().get(tk::BURNER_POWER_W).unwrap();
        assert!(burner_power_w > 0.0);
        assert!(eq.telemetry().get(tk::PILOT_POWER_W).unwrap() > 0.0);
        let expected_flue_w = burner_power_w * DEFAULT_BURNER_EFFICIENCY * 0.2;
        let flue_loss_w = eq.telemetry().get(tk::FLUE_LOSS_W).unwrap();
        assert!(
            (flue_loss_w - expected_flue_w).abs() < 1e-9,
            "FLUE_LOSS_W must be main-burner-only: expected {expected_flue_w}, got {flue_loss_w}"
        );

        let expected_jacket_w = eq.tank.skin_loss_w() * eq.skin_loss_fraction;
        let jacket_w = p.thermal[0].sensible_for_category(ThermalCategory::JacketLoss);
        assert!(
            (jacket_w - expected_jacket_w).abs() < 1e-9,
            "zone gain must be jacket loss {expected_jacket_w}, not flue heat; got {jacket_w}"
        );
        assert!((p.thermal[0].sensible_gain_w - jacket_w).abs() < 1e-9);
        assert!(p.fuel.get(hares_types::FuelType::Gas) > 0.0);
    }

    #[test]
    fn skin_loss_is_positive_when_tank_is_hot() {
        let cfg = config_with_extras(&[
            ("initial_tank_temp_c", Some(60.0.into())),
            ("skin_loss_fraction", Some(0.5.into())),
        ]);
        let mut eq = GasWH::new(cfg.clone());
        eq.init(&cfg, &env(20.0)).unwrap();

        let mut p = ports();
        eq.step(&env(20.0), Duration::from_secs(60), &mut p)
            .unwrap();

        assert!(
            p.thermal[0].sensible_gain_w > 0.0,
            "Skin loss should be positive when tank is hotter than ambient"
        );
    }

    #[test]
    fn max_tank_temp_safety_forces_off_for_gas_wh() {
        let cfg = config_with_extras(&[
            ("initial_tank_temp_c", Some(30.0.into())),
            ("max_tank_temp_c", Some(60.0.into())),
        ]);
        let mut eq = GasWH::new(cfg.clone());
        eq.init(&cfg, &env(21.0)).unwrap();

        // Manually set the tank temperature above the max to trigger the safety cutout.
        eq.tank.node_temps_mut().fill(65.0);

        let mode = eq.update_control(&env(21.0));
        assert_eq!(
            mode,
            hares_types::OperatingMode::Off,
            "Expected Off when tank exceeds max_tank_temp_c"
        );
        assert!(!eq.burner_on);
    }

    /// Stratified tank where top node (0) is below max_tank_temp_c but the
    /// burner node (bottom) exceeds it. The safety cutout must still trigger
    /// because the aquastat responds to the hottest point in the tank.
    #[test]
    fn max_tank_temp_safety_triggers_on_stratified_hot_bottom() {
        let cfg = config_with_extras(&[
            ("initial_tank_temp_c", Some(30.0.into())),
            ("max_tank_temp_c", Some(55.0.into())),
        ]);
        let mut eq = GasWH::new(cfg.clone());
        eq.init(&cfg, &env(21.0)).unwrap();

        // Manually stratify: top node cool (30°C), burner node hot (60°C > 55°C limit).
        let n = eq.tank.node_temps().len();
        eq.tank.node_temps_mut()[0] = 30.0; // top -- below limit
        eq.tank.node_temps_mut()[n - 1] = 60.0; // burner node -- above limit

        let mode = eq.update_control(&env(21.0));
        assert_eq!(
            mode,
            hares_types::OperatingMode::Off,
            "Safety cutout must trigger when ANY node exceeds max_tank_temp_c, \
             even if the top node is cool"
        );
        assert!(!eq.burner_on);
    }

    /// Stratified tank where the hottest node is still below max_tank_temp_c.
    /// The safety cutout must NOT fire and the burner must be allowed to operate.
    #[test]
    fn safety_cutout_does_not_fire_when_all_nodes_below_limit() {
        let cfg = config_with_extras(&[
            ("initial_tank_temp_c", Some(30.0.into())),
            ("max_tank_temp_c", Some(55.0.into())),
        ]);
        let mut eq = GasWH::new(cfg.clone());
        eq.init(&cfg, &env(21.0)).unwrap();

        // Stratify: bottom node warm but below the 55°C limit.
        // Keep burner node cold (below setpoint) so thermostat calls for heat.
        let n = eq.tank.node_temps().len();
        eq.tank.node_temps_mut()[0] = 54.0; // hottest node, below 55°C limit
        eq.tank.node_temps_mut()[n - 1] = 30.0; // burner node, cold → calls for heat

        let mode = eq.update_control(&env(21.0));
        assert_eq!(
            mode,
            hares_types::OperatingMode::Heating,
            "Burner must fire when all nodes are below max_tank_temp_c"
        );
        assert!(eq.burner_on);
    }

    /// The high-limit cutout gates BOTH the main burner and the standing
    /// pilot: once any tank node is above `max_tank_temp_c`, the step reports
    /// zero burner, zero active pilot, and zero routed pilot heat.
    #[test]
    fn high_limit_cutout_extinguishes_burner_and_pilot() {
        let cfg = config_with_extras(&[
            ("pilot_power_w", Some(150.0.into())),
            ("initial_tank_temp_c", Some(40.0.into())),
            ("max_tank_temp_c", Some(60.0.into())),
            ("draw_flow_rate_kg_s", Some(0.0.into())),
        ]);
        let e = env(21.0);
        let mut eq = GasWH::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        // Keep the burner node cold enough to sustain an active heating call
        // while another node exceeds the limit. The any-node cutout, not the
        // thermostat's own satisfied setpoint, must end that call.
        eq.tank.node_temps_mut().fill(40.0);
        eq.tank.node_temps_mut()[0] = 61.0;
        eq.burner_on = true;
        let mut p = ports();
        eq.step(&e, Duration::from_secs(60), &mut p).unwrap();

        // Idempotent across repeated control passes within one step.
        assert_eq!(eq.update_control(&e), hares_types::OperatingMode::Off);
        assert_eq!(eq.update_control(&e), hares_types::OperatingMode::Off);
        assert!(!eq.burner_on, "the tripped cutout must hold the burner off");
        assert_eq!(eq.telemetry().get(tk::BURNER_POWER_W), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::PILOT_POWER_W), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::FUEL_INPUT_W), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::PILOT_HEAT_TO_WATER_W), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::PILOT_HEAT_TO_FLUE_W), Some(0.0));
        assert_eq!(p.fuel.get(hares_types::FuelType::Gas), 0.0);
        assert_eq!(
            eq.core_output()
                .flows
                .fuel_w
                .expect("gas fuel output")
                .consumption_w,
            0.0,
            "the tripped cutout must also extinguish fuel in CoreOutput"
        );
    }

    /// A non-finite tank node trips the high-limit cutout: the per-node check
    /// catches a NaN that a reduced `f64::max` would discard against numeric
    /// siblings. The tank itself fails closed on a non-finite node (its
    /// inversion check rejects the profile), so the cutout predicate is
    /// asserted directly; the >`max_tank_temp_c` case covers the step path's
    /// pilot shutoff.
    #[test]
    fn high_limit_cutout_trips_on_a_non_finite_node() {
        let cfg = config_with_extras(&[
            ("pilot_power_w", Some(150.0.into())),
            ("initial_tank_temp_c", Some(40.0.into())),
            ("max_tank_temp_c", Some(60.0.into())),
            ("draw_flow_rate_kg_s", Some(0.0.into())),
        ]);
        let e = env(21.0);
        let mut eq = GasWH::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        let n = eq.tank.node_temps().len();
        eq.tank.node_temps_mut()[n / 2] = f64::NAN;
        assert!(
            eq.is_high_limit_tripped(),
            "a NaN node must trip the high-limit cutout"
        );
        assert_eq!(eq.update_control(&e), hares_types::OperatingMode::Off);
        assert!(!eq.burner_on, "the tripped cutout must hold the burner off");

        // Cool the tank below the limit: the cutout resets even after the
        // non-finite excursion.
        eq.tank.node_temps_mut().fill(59.0);
        assert!(
            !eq.is_high_limit_tripped(),
            "the cutout must reset once every node is finite and at the limit"
        );
    }

    /// The high-limit cutout auto-resets rather than latching: once the tank
    /// cools back to the limit, the pilot relights. A latched cutout would
    /// permanently brick hot water after a brief overshoot.
    #[test]
    fn high_limit_cutout_auto_resets_when_the_tank_cools() {
        let cfg = config_with_extras(&[
            ("pilot_power_w", Some(150.0.into())),
            ("pilot_fraction_to_tank", Some(0.80.into())),
            ("initial_tank_temp_c", Some(40.0.into())),
            ("setpoint_c", Some(52.0.into())),
            ("max_tank_temp_c", Some(60.0.into())),
            ("draw_flow_rate_kg_s", Some(0.0.into())),
        ]);
        let e = env(21.0);
        let mut eq = GasWH::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        eq.tank.node_temps_mut().fill(61.0);
        let mut p = ports();
        eq.step(&e, Duration::from_secs(60), &mut p).unwrap();
        assert_eq!(eq.telemetry().get(tk::PILOT_POWER_W), Some(0.0));

        eq.tank.node_temps_mut().fill(60.0);
        let mut p = ports();
        eq.step(&e, Duration::from_secs(60), &mut p).unwrap();
        assert!(
            eq.telemetry().get(tk::PILOT_POWER_W).unwrap_or(0.0) > 0.0,
            "the pilot must relight once every node reaches the limit"
        );
        assert!(
            eq.telemetry().get(tk::PILOT_HEAT_TO_FLUE_W).unwrap_or(0.0) > 0.0,
            "the relit pilot's flue heat must return"
        );

        // Cool below the thermostat's call edge: the burner resumes too.
        eq.tank.node_temps_mut().fill(45.0);
        let mut p = ports();
        eq.step(&e, Duration::from_secs(60), &mut p).unwrap();
        assert!(
            eq.telemetry().get(tk::BURNER_POWER_W).unwrap_or(0.0) > 0.0,
            "the burner must resume once the tank has cooled below the call edge"
        );
    }

    /// A low-UA tank (0.5 W/K) with a large explicit standing pilot and no
    /// draw must stay bounded by the high-limit cutout: the pilot cycles off
    /// above `max_tank_temp_c` and relights as the tank cools, so 14 days of
    /// zero-draw operation never approaches the 100 C tank-temperature
    /// invariant.
    #[test]
    fn low_ua_zero_draw_tank_with_pilot_stays_below_the_high_limit() {
        let cfg = config_with_extras(&[
            ("pilot_power_w", Some(150.0.into())),
            ("pilot_fraction_to_tank", Some(0.80.into())),
            ("ua_w_per_k", Some(0.5.into())),
            ("initial_tank_temp_c", Some(40.0.into())),
            ("setpoint_c", Some(52.0.into())),
            ("max_tank_temp_c", Some(60.0.into())),
            ("draw_flow_rate_kg_s", Some(0.0.into())),
        ]);
        let mut e = env(21.0);
        e.time_res = ChronoDuration::seconds(3600);
        let mut eq = GasWH::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        let mut p = ports();
        let mut peak_temp_c = f64::NEG_INFINITY;
        for _ in 0..(14 * 24) {
            eq.step(&e, Duration::from_secs(3600), &mut p).unwrap();
            for &temp in eq.tank.node_temps() {
                peak_temp_c = peak_temp_c.max(temp);
            }
        }
        assert!(
            peak_temp_c <= 61.0,
            "the cutout must hold the zero-draw tank near max_tank_temp_c; \
             peak {peak_temp_c:.3} C"
        );
        assert!(
            peak_temp_c < 100.0,
            "the zero-draw tank must never approach the 100 C tank-temperature \
             invariant; peak {peak_temp_c:.3} C"
        );
    }

    /// Only the high-limit cutout extinguishes an untripped standing pilot:
    /// an ordinary mode override Off, a full-shed demand-response event, and
    /// a grid outage all leave the pilot burning.
    #[test]
    fn untripped_standing_pilot_survives_off_dr_and_grid_outage() {
        use hares_types::{ControlSignal, DRLevel, OperatingMode};

        let cfg = config_with_extras(&[
            ("pilot_power_w", Some(150.0.into())),
            ("pilot_fraction_to_tank", Some(0.80.into())),
            ("initial_tank_temp_c", Some(52.0.into())),
            ("setpoint_c", Some(52.0.into())),
            ("max_tank_temp_c", Some(60.0.into())),
            ("draw_flow_rate_kg_s", Some(0.0.into())),
        ]);
        let mut e = env(21.0);
        let mut eq = GasWH::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        // Ordinary mode override Off: the burner stops, the pilot stays lit.
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        })
        .unwrap();
        let mut p = ports();
        eq.step(&e, Duration::from_secs(60), &mut p).unwrap();
        assert_eq!(eq.telemetry().get(tk::BURNER_POWER_W), Some(0.0));
        assert!(eq.telemetry().get(tk::PILOT_POWER_W).unwrap_or(0.0) > 0.0);
        eq.apply_control(&ControlSignal::ModeOverrideRelease)
            .unwrap();

        // Full-shed demand response.
        eq.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::GridEmergency,
            duration_s: None,
        })
        .unwrap();
        let mut p = ports();
        eq.step(&e, Duration::from_secs(60), &mut p).unwrap();
        assert_eq!(eq.telemetry().get(tk::BURNER_POWER_W), Some(0.0));
        assert!(eq.telemetry().get(tk::PILOT_POWER_W).unwrap_or(0.0) > 0.0);

        // Grid outage: the pilot is fuel-side heat and keeps burning.
        e.grid.voltage_pu = 0.0;
        let mut p = ports();
        eq.step(&e, Duration::from_secs(60), &mut p).unwrap();
        assert!(eq.telemetry().get(tk::PILOT_POWER_W).unwrap_or(0.0) > 0.0);
        assert!(eq.telemetry().get(tk::PILOT_HEAT_TO_FLUE_W).unwrap_or(0.0) > 0.0);
    }

    /// At coarse timesteps the ideal-capacity burner duty subtracts the
    /// pilot's tank heat first, so an explicit standing pilot replaces burner
    /// heat one-for-one instead of overshooting the setpoint.
    #[test]
    fn ideal_capacity_subtracts_pilot_heat_from_the_burner_duty() {
        let make = |pilot_w: f64| {
            config_with_extras(&[
                ("pilot_power_w", Some(pilot_w.into())),
                ("pilot_fraction_to_tank", Some(0.80.into())),
                ("initial_tank_temp_c", Some(40.0.into())),
                ("setpoint_c", Some(52.0.into())),
                ("deadband_c", Some(2.0.into())),
                ("flue_loss_fraction", Some(0.0.into())),
                ("conversion_efficiency", Some(0.8.into())),
                ("energy_factor", None),
                ("uniform_energy_factor", None),
                ("max_tank_temp_c", Some(300.0.into())),
                ("draw_flow_rate_kg_s", Some(0.0.into())),
            ])
        };
        let mut e = env(21.0);
        e.time_res = ChronoDuration::seconds(300);

        let cfg_no = make(0.0);
        let cfg_yes = make(500.0);
        let mut eq_no = GasWH::new(cfg_no.clone());
        eq_no.init(&cfg_no, &e).unwrap();
        let mut eq_yes = GasWH::new(cfg_yes.clone());
        eq_yes.init(&cfg_yes, &e).unwrap();

        let mut p_no = ports();
        let mut p_yes = ports();
        eq_no.step(&e, Duration::from_secs(300), &mut p_no).unwrap();
        eq_yes
            .step(&e, Duration::from_secs(300), &mut p_yes)
            .unwrap();

        let burner_no = eq_no.telemetry().get(tk::BURNER_POWER_W).unwrap();
        let burner_yes = eq_yes.telemetry().get(tk::BURNER_POWER_W).unwrap();
        assert!(
            burner_no > 0.0 && burner_yes > 0.0,
            "both tanks must fire in ideal mode; no-pilot={burner_no}, pilot={burner_yes}"
        );
        assert!(
            burner_no - burner_yes > 0.0,
            "the pilot's tank heat must reduce the burner duty: \
             no-pilot={burner_no}, pilot={burner_yes}"
        );
        for (no_pilot, with_pilot) in eq_no.tank.node_temps().iter().zip(eq_yes.tank.node_temps()) {
            assert!(
                (no_pilot - with_pilot).abs() < 0.01,
                "the pilot must replace burner heat, not add to it: \
                 {no_pilot} vs {with_pilot}"
            );
        }
    }

    /// When the standing pilot covers the rest of an ongoing coarse-step
    /// heating call, the burner duty and its draft fan both fall to zero.
    #[test]
    fn ideal_capacity_fully_met_by_pilot_stops_the_draft_fan() {
        let cfg = config_with_extras(&[
            ("pilot_power_w", None),
            ("ignition_type", Some("standing pilot".into())),
            ("fan_power_w", Some(65.0.into())),
            ("initial_tank_temp_c", Some(51.9.into())),
            ("setpoint_c", Some(52.0.into())),
            ("deadband_c", Some(2.0.into())),
            ("draw_flow_rate_kg_s", Some(0.0.into())),
        ]);
        let mut e = env(21.0);
        e.time_res = ChronoDuration::seconds(300);
        let mut eq = GasWH::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();
        // A burner already in its on-cycle remains calling below setpoint.
        eq.burner_on = true;
        assert_eq!(eq.update_control(&e), hares_types::OperatingMode::Heating);

        let mut p = ports();
        eq.step(&e, Duration::from_secs(300), &mut p).unwrap();

        assert!(eq.telemetry().get(tk::PILOT_POWER_W).unwrap() > 0.0);
        assert_eq!(eq.telemetry().get(tk::BURNER_POWER_W), Some(0.0));
        assert_eq!(
            eq.telemetry().get(tk::FAN_ELECTRIC_W),
            Some(0.0),
            "a zero-duty burner must not run its draft fan"
        );
        assert_eq!(p.electrical.load_power_w, 0.0);
        assert_eq!(p.electrical.reactive_power_var, 0.0);
    }

    /// `pilot_fraction_to_tank` defaults to the main burner's net conversion
    /// efficiency to the tank and honours an explicit override.
    #[test]
    fn pilot_fraction_defaults_to_net_burner_conversion_efficiency() {
        let cfg = config_with_extras(&[
            ("pilot_power_w", Some(100.0.into())),
            ("conversion_efficiency", Some(0.8.into())),
            ("energy_factor", None),
            ("uniform_energy_factor", None),
            ("flue_loss_fraction", Some(0.25.into())),
            ("initial_tank_temp_c", Some(40.0.into())),
            ("max_tank_temp_c", Some(300.0.into())),
            ("draw_flow_rate_kg_s", Some(0.0.into())),
        ]);
        let mut eq = GasWH::new(cfg.clone());
        eq.init(&cfg, &env(21.0)).unwrap();
        assert!(
            (eq.pilot_fraction_to_tank - 0.6).abs() < 1e-12,
            "unset pilot fraction must default to burner_efficiency * (1 - flue_loss); \
             got {}",
            eq.pilot_fraction_to_tank
        );

        let cfg_override = config_with_extras(&[
            ("pilot_power_w", Some(100.0.into())),
            ("conversion_efficiency", Some(0.8.into())),
            ("energy_factor", None),
            ("uniform_energy_factor", None),
            ("flue_loss_fraction", Some(0.25.into())),
            ("pilot_fraction_to_tank", Some(0.95.into())),
            ("initial_tank_temp_c", Some(40.0.into())),
            ("max_tank_temp_c", Some(300.0.into())),
            ("draw_flow_rate_kg_s", Some(0.0.into())),
        ]);
        let mut eq_override = GasWH::new(cfg_override.clone());
        eq_override.init(&cfg_override, &env(21.0)).unwrap();
        assert!(
            (eq_override.pilot_fraction_to_tank - 0.95).abs() < 1e-12,
            "an explicit pilot fraction must win; got {}",
            eq_override.pilot_fraction_to_tank
        );
    }

    /// Non-physical burner efficiencies above 1.0 (such as a direct config with
    /// `energy_factor = 1.2` or `uniform_energy_factor = 1.2`) must fail closed
    /// at initialization in both debug and release builds rather than deriving
    /// a `pilot_fraction_to_tank > 1.0` that routes more heat to the tank than
    /// the pilot consumes and produces negative flue power. Valid efficiencies
    /// always keep both water and flue splits non-negative and bounded by the
    /// active pilot power.
    #[test]
    fn non_physical_efficiency_fails_closed_and_valid_pilot_splits_stay_bounded() {
        for (field, value) in [
            ("energy_factor", 1.2),
            ("uniform_energy_factor", 1.2),
            ("energy_factor", -0.1),
            ("uniform_energy_factor", -0.1),
        ] {
            let cfg = config_with_extras(&[
                ("pilot_power_w", Some(100.0.into())),
                ("conversion_efficiency", None),
                ("energy_factor", None),
                ("uniform_energy_factor", None),
                (field, Some(value.into())),
                ("flue_loss_fraction", Some(0.10.into())),
                ("pilot_fraction_to_tank", None),
            ]);
            let mut eq = GasWH::new(cfg.clone());
            let err = eq
                .init(&cfg, &env(21.0))
                .expect_err("non-physical efficiency must fail closed at init");
            assert!(
                matches!(err, hares_types::HaresError::Equipment(_)),
                "{field}={value}: expected HaresError::Equipment, got {err:?}"
            );
        }

        // Direct struct validation also rejects non-finite efficiencies.
        let mut nan_cfg: crate::GasWaterHeaterConfig = config().typed().unwrap();
        nan_cfg.conversion_efficiency = None;
        nan_cfg.energy_factor = Some(f64::NAN);
        assert!(
            matches!(
                nan_cfg.validate(),
                Err(hares_types::HaresError::Equipment(_))
            ),
            "non-finite energy_factor must fail GasWaterHeaterConfig::validate()"
        );

        // Valid boundary efficiencies (EF = 1.0, UEF = 1.0, conversion_efficiency = 0.80)
        // must initialize cleanly and produce non-negative water and flue heat
        // splits bounded by active pilot power.
        let valid_cases: &[(&str, f64, f64)] = &[
            ("energy_factor", 1.0, 0.0),
            ("energy_factor", 1.0, 0.10),
            ("uniform_energy_factor", 1.0, 0.10),
            ("conversion_efficiency", 0.80, 0.25),
        ];
        for &(field, value, flue_loss) in valid_cases {
            let pilot_w = 100.0;
            let cfg = config_with_extras(&[
                ("pilot_power_w", Some(pilot_w.into())),
                ("conversion_efficiency", None),
                ("energy_factor", None),
                ("uniform_energy_factor", None),
                (field, Some(value.into())),
                ("flue_loss_fraction", Some(flue_loss.into())),
                ("pilot_fraction_to_tank", None),
                ("initial_tank_temp_c", Some(52.0.into())),
                ("setpoint_c", Some(52.0.into())),
                ("draw_flow_rate_kg_s", Some(0.0.into())),
            ]);
            let e = env(21.0);
            let mut eq = GasWH::new(cfg.clone());
            eq.init(&cfg, &e)
                .unwrap_or_else(|err| panic!("{field}={value} must initialize cleanly: {err}"));
            assert!(
                (0.0..=1.0).contains(&eq.pilot_fraction_to_tank),
                "{field}={value}: derived pilot_fraction_to_tank must stay in [0, 1], got {}",
                eq.pilot_fraction_to_tank
            );

            let mut p = ports();
            eq.step(&e, Duration::from_secs(60), &mut p).unwrap();

            let active_pilot_w = eq.telemetry().get(tk::PILOT_POWER_W).unwrap();
            let to_water_w = eq.telemetry().get(tk::PILOT_HEAT_TO_WATER_W).unwrap();
            let to_flue_w = eq.telemetry().get(tk::PILOT_HEAT_TO_FLUE_W).unwrap();
            assert_eq!(active_pilot_w, pilot_w);
            assert!(
                to_water_w >= 0.0 && to_water_w <= active_pilot_w,
                "{field}={value}: pilot heat to water ({to_water_w}) must be in [0, {active_pilot_w}]"
            );
            assert!(
                to_flue_w >= 0.0 && to_flue_w <= active_pilot_w,
                "{field}={value}: pilot heat to flue ({to_flue_w}) must be in [0, {active_pilot_w}]"
            );
            assert!(
                ((to_water_w + to_flue_w) - active_pilot_w).abs() < 1e-9,
                "{field}={value}: split must sum to active pilot power"
            );
        }
    }

    /// The pilot's uncaptured heat leaves through the central flue: the zone's
    /// JacketLoss thermal port and the `tk::SKIN_LOSS_W` channel both equal the
    /// signed post-step standby skin loss times the skin-loss fraction, with no
    /// pilot ambient leakage added.
    #[test]
    fn pilot_flue_heat_does_not_leak_into_the_zone_jacket_loss() {
        use hares_types::ThermalCategory;

        let cfg = config_with_extras(&[
            ("pilot_power_w", Some(200.0.into())),
            ("pilot_fraction_to_tank", Some(0.75.into())),
            ("skin_loss_fraction", Some(0.5.into())),
            ("initial_tank_temp_c", Some(55.0.into())),
            ("setpoint_c", Some(55.0.into())),
            ("flue_loss_fraction", Some(0.0.into())),
            ("draw_flow_rate_kg_s", Some(0.0.into())),
            ("max_tank_temp_c", Some(300.0.into())),
        ]);
        let e = env(20.0);
        let mut eq = GasWH::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        let mut p = ports();
        eq.step(&e, Duration::from_secs(60), &mut p).unwrap();

        let expected_jacket_w = eq.tank.skin_loss_w() * 0.5;
        let jacket_w = p.thermal[0].sensible_for_category(ThermalCategory::JacketLoss);
        assert!(
            (jacket_w - expected_jacket_w).abs() < 1e-9,
            "the zone jacket loss must be post-step tank skin loss * skin fraction \
             ({expected_jacket_w}), got {jacket_w}"
        );
        assert!(
            (eq.telemetry().get(tk::SKIN_LOSS_W).unwrap() - expected_jacket_w).abs() < 1e-9,
            "tk::SKIN_LOSS_W must publish the same scaled skin loss as the JacketLoss port"
        );
        assert_eq!(
            eq.telemetry().get(tk::PILOT_HEAT_TO_FLUE_W),
            Some(200.0 * 0.25)
        );
        assert_eq!(eq.telemetry().get(tk::PILOT_HEAT_TO_AMBIENT_W), Some(0.0));
        // The burner is off, so the main-burner flue channel stays zero: the
        // pilot's flue heat is reported separately, not folded into it.
        assert_eq!(eq.telemetry().get(tk::FLUE_LOSS_W), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::BURNER_POWER_W), Some(0.0));
    }

    /// A checkpoint round-trips the pilot telemetry: `PILOT_POWER_W`,
    /// `PILOT_HEAT_TO_WATER_W`, and `PILOT_HEAT_TO_FLUE_W` restore from the
    /// persisted step, with `PILOT_HEAT_TO_AMBIENT_W` held at zero, for both
    /// an active and a high-limit-tripped step.
    #[test]
    fn checkpoint_round_trips_pilot_heat_telemetry() {
        let cfg = config_with_extras(&[
            ("pilot_power_w", Some(150.0.into())),
            ("pilot_fraction_to_tank", Some(0.80.into())),
            ("initial_tank_temp_c", Some(40.0.into())),
            ("max_tank_temp_c", Some(60.0.into())),
            ("draw_flow_rate_kg_s", Some(0.0.into())),
        ]);
        let e = env(21.0);
        let mut eq = GasWH::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        // Active step: the pilot is lit.
        let mut p = ports();
        eq.step(&e, Duration::from_secs(60), &mut p).unwrap();
        let active_pilot_w = eq.telemetry().get(tk::PILOT_POWER_W).unwrap();
        assert!(active_pilot_w > 0.0);
        let saved_active = eq.save_state().unwrap();

        let mut restored = GasWH::new(cfg.clone());
        restored.init(&cfg, &e).unwrap();
        restored.load_state(&saved_active).unwrap();
        assert_eq!(
            restored.telemetry().get(tk::PILOT_POWER_W),
            Some(active_pilot_w)
        );
        assert_eq!(
            restored.telemetry().get(tk::PILOT_HEAT_TO_WATER_W),
            Some(active_pilot_w * 0.80)
        );
        assert_eq!(
            restored.telemetry().get(tk::PILOT_HEAT_TO_FLUE_W),
            Some(active_pilot_w * (1.0 - 0.80))
        );
        assert_eq!(
            restored.telemetry().get(tk::PILOT_HEAT_TO_AMBIENT_W),
            Some(0.0)
        );

        // Tripped step: the persisted effective pilot power is zero.
        eq.tank.node_temps_mut().fill(61.0);
        let mut p = ports();
        eq.step(&e, Duration::from_secs(60), &mut p).unwrap();
        assert_eq!(eq.telemetry().get(tk::PILOT_POWER_W), Some(0.0));
        let saved_tripped = eq.save_state().unwrap();

        let mut restored_tripped = GasWH::new(cfg.clone());
        restored_tripped.init(&cfg, &e).unwrap();
        restored_tripped.load_state(&saved_tripped).unwrap();
        assert_eq!(
            restored_tripped.telemetry().get(tk::PILOT_POWER_W),
            Some(0.0)
        );
        assert_eq!(
            restored_tripped.telemetry().get(tk::PILOT_HEAT_TO_WATER_W),
            Some(0.0)
        );
        assert_eq!(
            restored_tripped.telemetry().get(tk::PILOT_HEAT_TO_FLUE_W),
            Some(0.0)
        );
        assert_eq!(
            restored_tripped
                .telemetry()
                .get(tk::PILOT_HEAT_TO_AMBIENT_W),
            Some(0.0)
        );

        // The checkpoint stores the tripped step's effective power, not a
        // permanent extinguished configuration. Cooling after restoration
        // must relight the configured pilot.
        restored_tripped.tank.node_temps_mut().fill(60.0);
        let mut p = ports();
        restored_tripped
            .step(&e, Duration::from_secs(60), &mut p)
            .unwrap();
        assert_eq!(
            restored_tripped.telemetry().get(tk::PILOT_POWER_W),
            Some(150.0)
        );
        assert_eq!(
            restored_tripped.telemetry().get(tk::PILOT_HEAT_TO_FLUE_W),
            Some(150.0 * (1.0 - 0.80))
        );
    }

    /// Checkpoint restore contract: a restored core output must satisfy the
    /// workspace's own `validate_core_contract` (presence rules and the
    /// mode/flow guard). Pre-fix, the restore published
    /// `CoreOutput::default()` — all fields `None` against the declared
    /// ELECTRIC/REACTIVE/FUEL/HAS_MODE capabilities.
    #[test]
    fn restored_checkpoint_output_satisfies_the_core_contract() {
        let mut eq = GasWH::new(config());
        eq.init(&config(), &env(21.0)).unwrap();

        let mut p = ports();
        eq.step(&env(21.0), Duration::from_secs(60), &mut p)
            .unwrap();
        let state = eq.save_state().unwrap();

        let mut restored = GasWH::new(config());
        restored.init(&config(), &env(21.0)).unwrap();
        restored.load_state(&state).unwrap();

        hares_types::validate_core_contract(
            restored.descriptor(),
            restored.core_output(),
            &mut Vec::new(),
        )
        .expect("a gas WH checkpoint must restore a contract-valid output");
    }

    #[test]
    fn state_round_trip_restores_burner_and_tank_state() {
        let mut eq = GasWH::new(config());
        eq.init(&config(), &env(21.0)).unwrap();

        let mut p = ports();
        eq.step(&env(21.0), Duration::from_secs(60), &mut p)
            .unwrap();
        let state = eq.save_state().unwrap();

        let mut restored = GasWH::new(config());
        restored.init(&config(), &env(21.0)).unwrap();
        restored.load_state(&state).unwrap();

        assert_eq!(restored.burner_on, eq.burner_on);
        assert_eq!(restored.tank.node_temps(), eq.tank.node_temps());
    }

    /// The draw source's position rides in the checkpoint: a restore
    /// continues the stochastic draw where the saved run left it, so the
    /// restored run's next draw equals the saved run's next draw. A
    /// checkpoint without the source state would rewind the draw to its
    /// seed and read a different flow.
    #[test]
    fn checkpoint_restore_continues_the_stochastic_draw_source() {
        use hares_types::{DayFilter, DistributionKind, ScheduleSourceConfig, TimeWindow};

        let mut typed: crate::GasWaterHeaterConfig = config().typed().unwrap();
        typed.draw_flow_rate_source = Some(ScheduleSourceConfig::TimeWindows {
            windows: vec![TimeWindow::with_noise(
                DayFilter::Any,
                0,
                1440,
                0.02,
                DistributionKind::LogNormal {
                    mu: 0.0,
                    sigma: 0.5,
                },
                Some(0.0),
                None,
            )],
            default: Some(0.02),
            seed: Some([7u8; 32]),
        });
        let wh_config =
            EquipmentConfig::from_typed("GWH".to_string(), "Gas Water Heater".to_string(), typed)
                .unwrap();
        let step_env = env(21.0);
        let mut wh = GasWH::new(wh_config.clone());
        wh.init(&wh_config, &step_env).unwrap();

        // Advance the stochastic draw a few steps, then checkpoint.
        let mut p = ports();
        for _ in 0..3 {
            wh.step(&step_env, Duration::from_secs(60), &mut p).unwrap();
        }
        let saved = wh.save_state().unwrap();

        // The saved run's next draw.
        let mut p = ports();
        wh.step(&step_env, Duration::from_secs(60), &mut p).unwrap();
        let flow_after_save = wh
            .telemetry()
            .get(tk::DRAW_FLOW_RATE_KG_S)
            .expect("draw flow");

        // The restored run's next draw: the source continues, not rewinds.
        wh.load_state(&saved).unwrap();
        let mut p = ports();
        wh.step(&step_env, Duration::from_secs(60), &mut p).unwrap();
        let flow_restored = wh
            .telemetry()
            .get(tk::DRAW_FLOW_RATE_KG_S)
            .expect("draw flow");
        assert_eq!(
            flow_restored.to_bits(),
            flow_after_save.to_bits(),
            "the restored run's next draw must be the saved run's next draw: the draw \
             source's position rides in the checkpoint"
        );
    }

    /// The same continuation for an unspecified-seed noisy draw source:
    /// the identity-derived key is stored on the source at init, and the
    /// restore replays from it - the capture and restore carry positions
    /// only, never a re-derivation. The warm-up boundary's rewind and the
    /// checkpoint's restore ride the same mechanism.
    #[test]
    fn checkpoint_restore_continues_an_unspecified_seed_draw_source() {
        use hares_types::{DayFilter, DistributionKind, ScheduleSourceConfig, TimeWindow};

        let mut typed: crate::GasWaterHeaterConfig = config().typed().unwrap();
        typed.draw_flow_rate_source = Some(ScheduleSourceConfig::TimeWindows {
            windows: vec![TimeWindow::with_noise(
                DayFilter::Any,
                0,
                1440,
                0.02,
                DistributionKind::LogNormal {
                    mu: 0.0,
                    sigma: 0.5,
                },
                Some(0.0),
                None,
            )],
            default: Some(0.02),
            seed: None,
        });
        let wh_config =
            EquipmentConfig::from_typed("GWH".to_string(), "Gas Water Heater".to_string(), typed)
                .unwrap();
        let step_env = env(21.0);
        let mut wh = GasWH::new(wh_config.clone());
        wh.init(&wh_config, &step_env).unwrap();

        let mut p = ports();
        for _ in 0..3 {
            wh.step(&step_env, Duration::from_secs(60), &mut p).unwrap();
        }
        let saved = wh.save_state().unwrap();

        // The saved run's next draw.
        let mut p = ports();
        wh.step(&step_env, Duration::from_secs(60), &mut p).unwrap();
        let flow_after_save = wh
            .telemetry()
            .get(tk::DRAW_FLOW_RATE_KG_S)
            .expect("draw flow");

        // The restored run's next draw: the derived key's stream continues.
        wh.load_state(&saved).unwrap();
        let mut p = ports();
        wh.step(&step_env, Duration::from_secs(60), &mut p).unwrap();
        let flow_restored = wh
            .telemetry()
            .get(tk::DRAW_FLOW_RATE_KG_S)
            .expect("draw flow");
        assert_eq!(
            flow_restored.to_bits(),
            flow_after_save.to_bits(),
            "the restored run's next draw must be the saved run's next draw: \
             the restore continues the derived key's stream, it never \
             re-derives the seed"
        );
    }

    /// Two unspecified-seed noisy draw sources in two same-configured
    /// heaters never share a keystream: the default key derives from the
    /// source's identity (the heater's name and the source's role), so the
    /// two heaters draw different flow series. The shared all-zero key
    /// this replaced drew identical flows in both heaters, correlating
    /// their hot-water use across the dwelling.
    #[test]
    fn two_unspecified_seed_draw_sources_draw_distinct_series() {
        use hares_types::{DayFilter, DistributionKind, ScheduleSourceConfig, TimeWindow};

        let noisy = || ScheduleSourceConfig::TimeWindows {
            windows: vec![TimeWindow::with_noise(
                DayFilter::Any,
                0,
                1440,
                0.02,
                DistributionKind::LogNormal {
                    mu: 0.0,
                    sigma: 0.5,
                },
                Some(0.0),
                None,
            )],
            default: Some(0.02),
            seed: None,
        };
        let build = |name: &str| {
            let mut typed: crate::GasWaterHeaterConfig = config().typed().unwrap();
            typed.draw_flow_rate_source = Some(noisy());
            let wh_config = EquipmentConfig::from_typed(
                name.to_string(),
                "Gas Water Heater".to_string(),
                typed,
            )
            .unwrap();
            let mut wh = GasWH::new(wh_config.clone());
            wh.init(&wh_config, &env(21.0)).unwrap();
            wh
        };
        let mut a = build("GWH A");
        let mut b = build("GWH B");
        let step_env = env(21.0);

        let mut any_differ = false;
        for _ in 0..20 {
            let mut p_a = ports();
            let mut p_b = ports();
            a.step(&step_env, Duration::from_secs(60), &mut p_a)
                .unwrap();
            b.step(&step_env, Duration::from_secs(60), &mut p_b)
                .unwrap();
            let flow_a = a
                .telemetry()
                .get(tk::DRAW_FLOW_RATE_KG_S)
                .expect("draw flow");
            let flow_b = b
                .telemetry()
                .get(tk::DRAW_FLOW_RATE_KG_S)
                .expect("draw flow");
            if flow_a.to_bits() != flow_b.to_bits() {
                any_differ = true;
                break;
            }
        }
        assert!(
            any_differ,
            "two unspecified-seed noisy draw sources must not draw identical series: \
             a shared keystream correlates the heaters' hot-water use"
        );
    }

    /// The across-homes closure: two dwellings' same-configured heaters
    /// carrying the HPXML generic equipment name ("Gas Water Heater")
    /// never share a keystream. The owner-and-role identity alone keys
    /// every home's identical unspecified-seed configuration to the same
    /// string and the same series; the derivation keys on the dwelling's
    /// building id, the config-stable per-dwelling value the per-dwelling
    /// stream derivations key on.
    #[test]
    fn two_homes_same_configured_draw_sources_draw_distinct_series() {
        use hares_types::{DayFilter, DistributionKind, ScheduleSourceConfig, TimeWindow};

        let build = |bldg_id: i64| {
            let mut typed: crate::GasWaterHeaterConfig = config().typed().unwrap();
            typed.draw_flow_rate_source = Some(ScheduleSourceConfig::TimeWindows {
                windows: vec![TimeWindow::with_noise(
                    DayFilter::Any,
                    0,
                    1440,
                    0.02,
                    DistributionKind::LogNormal {
                        mu: 0.0,
                        sigma: 0.5,
                    },
                    Some(0.0),
                    None,
                )],
                default: Some(0.02),
                seed: None,
            });
            let mut wh_config = EquipmentConfig::from_typed(
                "Gas Water Heater".to_string(),
                "Gas Water Heater".to_string(),
                typed,
            )
            .unwrap();
            wh_config.bldg_id = bldg_id;
            let mut wh = GasWH::new(wh_config.clone());
            wh.init(&wh_config, &env(21.0)).unwrap();
            wh
        };
        let mut home_a = build(1);
        let mut home_b = build(2);
        let step_env = env(21.0);

        let mut any_differ = false;
        for _ in 0..20 {
            let mut p_a = ports();
            let mut p_b = ports();
            home_a
                .step(&step_env, Duration::from_secs(60), &mut p_a)
                .unwrap();
            home_b
                .step(&step_env, Duration::from_secs(60), &mut p_b)
                .unwrap();
            let flow_a = home_a
                .telemetry()
                .get(tk::DRAW_FLOW_RATE_KG_S)
                .expect("draw flow");
            let flow_b = home_b
                .telemetry()
                .get(tk::DRAW_FLOW_RATE_KG_S)
                .expect("draw flow");
            if flow_a.to_bits() != flow_b.to_bits() {
                any_differ = true;
                break;
            }
        }
        assert!(
            any_differ,
            "two homes' same-configured unspecified-seed draw sources must \
             not draw identical series: the generic HPXML equipment name \
             keys every home's identical configuration to one keystream \
             without the dwelling identity"
        );
    }

    /// Checkpoint round-trip: REACTIVE_POWER_KVAR telemetry must survive
    /// save_state/load_state exactly (bit-for-bit), mirroring the persistence
    /// of ELECTRIC_KW and other per-step telemetry.
    #[test]
    fn state_round_trip_preserves_reactive_power_var() {
        let mut eq = GasWH::new(config());
        eq.init(&config(), &env(21.0)).unwrap();

        let mut p = ports();
        eq.step(&env(21.0), Duration::from_secs(60), &mut p)
            .unwrap();
        let pre_save = eq
            .telemetry()
            .get(tk::REACTIVE_POWER_KVAR)
            .expect("REACTIVE_POWER_KVAR telemetry present");

        let state = eq.save_state().unwrap();

        let mut restored = GasWH::new(config());
        restored.init(&config(), &env(21.0)).unwrap();
        restored.load_state(&state).unwrap();

        let post_load = restored
            .telemetry()
            .get(tk::REACTIVE_POWER_KVAR)
            .expect("REACTIVE_POWER_KVAR telemetry restored");
        assert_eq!(
            pre_save.to_bits(),
            post_load.to_bits(),
            "REACTIVE_POWER_KVAR must be bit-identical after save/load round-trip"
        );
    }

    #[test]
    fn out_of_domain_control_values_rejected_on_unchecked_path() {
        use hares_types::ControlSignal;

        // The arm silently clamps an out-of-domain LoadFraction into [0, 1]
        // (5.0 quietly becomes full on) and accepts any finite setpoint —
        // the DutyCycle arm in this same file rejects out-of-domain values,
        // and the central validator rejects both signals on the checked
        // path, so the same garbage must not silently become a different
        // constraint here.
        let mut eq = GasWH::new(config());
        eq.init(&config(), &env(21.0)).unwrap();

        for bad in [5.0, -0.5, f64::NAN] {
            let err = eq
                .apply_control_unchecked(&ControlSignal::LoadFraction { fraction: bad })
                .expect_err("out-of-domain LoadFraction must be rejected");
            assert!(
                format!("{err:?}").to_lowercase().contains("fraction"),
                "error must name the signal for {bad}, got {err:?}"
            );
        }

        for bad_setpoint in [5000.0, f64::NAN] {
            let err = eq
                .apply_control_unchecked(&ControlSignal::ThermalSetpoint {
                    heating_setpoint_c: Some(bad_setpoint),
                    cooling_setpoint_c: None,
                    deadband_c: None,
                })
                .expect_err("out-of-domain setpoint must be rejected");
            assert!(
                format!("{err:?}").to_lowercase().contains("setpoint"),
                "error must name the field for {bad_setpoint}, got {err:?}"
            );
        }
    }

    #[test]
    fn state_round_trip_preserves_dr_state() {
        use hares_types::{ControlSignal, DRLevel};

        let mut eq = GasWH::new(config());
        eq.init(&config(), &env(21.0)).unwrap();

        eq.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::Critical,
            duration_s: Some(300.0),
        })
        .unwrap();

        let saved = eq.save_state().unwrap();

        let mut restored = GasWH::new(config());
        restored.init(&config(), &env(21.0)).unwrap();
        restored.load_state(&saved).unwrap();

        assert_eq!(
            restored.dr_level,
            DRLevel::Critical,
            "dr_level must survive save/load"
        );
        assert!(
            restored.dr_setpoint_offset_c < 0.0,
            "dr_setpoint_offset_c must be negative after Critical DR (got {})",
            restored.dr_setpoint_offset_c
        );
        assert_eq!(
            restored.dr_duration_remaining_s,
            Some(300.0),
            "dr_duration_remaining_s must survive save/load"
        );
        assert!(
            restored.dr_load_fraction < 1.0,
            "dr_load_fraction must be < 1.0 after Critical DR (got {})",
            restored.dr_load_fraction
        );
    }

    /// DR Moderate applies a -3°C setpoint offset. A tank at 50°C that would
    /// normally call for heat (setpoint=52°C) must stop calling after the offset
    /// (effective setpoint = 49°C < 50°C).
    #[test]
    fn gas_wh_dr_moderate_reduces_setpoint() {
        // Tank at 49.9°C: strictly below the 50°C lower threshold (setpoint=52, deadband=2) →
        // normally heating. DR reduces setpoint by 3°C → effective setpoint=49°C, lower
        // threshold=47°C; 49.9°C > 47°C so burner stays off.
        let cfg = config_with_extras(&[
            ("initial_tank_temp_c", Some(49.9.into())),
            ("max_tank_temp_c", Some(300.0.into())),
        ]);
        let e = env(21.0);

        // Baseline: burner should be on.
        let mut eq_base = GasWH::new(cfg.clone());
        eq_base.init(&cfg, &e).unwrap();
        let mode_base = eq_base.update_control(&e);
        assert!(
            matches!(mode_base, hares_types::OperatingMode::Heating),
            "baseline must be heating with tank at 49.9°C; got {mode_base:?}"
        );

        // DR Moderate: effective setpoint = 52 + (-3) = 49°C. Tank at 49.9°C > 47°C lower
        // threshold → no call.
        let mut eq_dr = GasWH::new(cfg.clone());
        eq_dr.init(&cfg, &e).unwrap();
        eq_dr
            .apply_control(&hares_types::ControlSignal::DemandResponse {
                level: hares_types::DRLevel::Moderate,
                duration_s: None,
            })
            .unwrap();
        assert_eq!(
            eq_dr.dr_setpoint_offset_c, -3.0,
            "Moderate DR must set offset to -3°C"
        );
        let mode_dr = eq_dr.update_control(&e);
        assert_eq!(
            mode_dr,
            hares_types::OperatingMode::Off,
            "DR Moderate must suppress heating by reducing effective setpoint; got {mode_dr:?}"
        );
    }

    /// DR GridEmergency sets dr_load_fraction=0.0, forcing the burner off and
    /// producing zero fuel consumption even when the tank is cold.
    #[test]
    fn gas_wh_dr_grid_emergency_forces_off() {
        let e = env(21.0);
        // Cold tank: would normally fire the burner.
        let mut eq = GasWH::new(config());
        eq.init(&config(), &e).unwrap();

        eq.apply_control(&hares_types::ControlSignal::DemandResponse {
            level: hares_types::DRLevel::GridEmergency,
            duration_s: None,
        })
        .unwrap();
        assert_eq!(
            eq.dr_load_fraction, 0.0,
            "GridEmergency must set dr_load_fraction to 0"
        );

        let mut p = ports();
        eq.step(&e, Duration::from_secs(60), &mut p).unwrap();

        assert!(!eq.burner_on, "burner must be off during GridEmergency");
        assert_eq!(
            eq.telemetry().get(tk::BURNER_POWER_W).unwrap_or(1.0),
            0.0,
            "burner_power_w must be zero during GridEmergency"
        );
        // fuel_input_w = burner_input_w + pilot_power_w; with burner off, only
        // pilot remains. Verify burner contribution is zero -- pilot is a continuous flame
        // and is not subject to DR load shedding.
        assert_eq!(
            eq.telemetry().get(tk::FUEL_INPUT_W).unwrap_or(1.0),
            eq.pilot_power_w,
            "fuel_input_w during GridEmergency must equal pilot only (burner is off)"
        );
    }

    /// The DR duration is a timestep's clock, not a control pass's: the
    /// thermal pipeline runs `update_control` twice per step, so a
    /// countdown that lives there burns two timesteps of the event per
    /// step. A 4-step (240 s at 60 s) GridEmergency must keep the burner
    /// dark for the four steps its duration names, and the step after
    /// must fire.
    #[test]
    fn dr_duration_advances_once_per_timestep_not_per_control_pass() {
        let e = env(21.0);
        let cfg = config();
        let mut eq = GasWH::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();
        eq.apply_control(&hares_types::ControlSignal::DemandResponse {
            level: hares_types::DRLevel::GridEmergency,
            duration_s: Some(240.0),
        })
        .unwrap();

        for step in 0..4 {
            eq.update_control(&e);
            eq.update_control(&e);
            let mut p = ports();
            eq.step(&e, Duration::from_secs(60), &mut p).unwrap();
            let burner_w = eq.telemetry().get(tk::BURNER_POWER_W).unwrap_or(f64::NAN);
            assert_eq!(
                burner_w, 0.0,
                "step {step}: the event's four named steps must all hold the \
                 burner off, got {burner_w} W"
            );
        }

        eq.update_control(&e);
        eq.update_control(&e);
        let mut p = ports();
        eq.step(&e, Duration::from_secs(60), &mut p).unwrap();
        let burner_w = eq.telemetry().get(tk::BURNER_POWER_W).unwrap_or(0.0);
        assert!(
            burner_w > 0.0,
            "the event is over: the 40 C tank must fire the burner, got {burner_w} W"
        );
    }

    /// The standing pilot is opt-in: an unconfigured unit (neither
    /// `pilot_power_w` nor `ignition_type`) burns no pilot fuel and injects
    /// no standby heat, matching the standard HPXML system and the reference
    /// models whose EF/UEF already accounts for standby energy.
    #[test]
    fn pilot_defaults_to_zero_when_unconfigured() {
        let cfg = config_with_extras(&[
            ("pilot_power_w", None),
            ("setpoint_c", Some(52.0.into())),
            ("initial_tank_temp_c", Some(52.0.into())),
            ("draw_flow_rate_kg_s", Some(0.0.into())),
        ]);
        let e = env(21.0);
        let mut eq = GasWH::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();
        assert_eq!(
            eq.pilot_power_w, 0.0,
            "an unconfigured unit must default the standing pilot off"
        );

        let mut p = ports();
        eq.step(&e, Duration::from_secs(3600), &mut p).unwrap();
        assert_eq!(
            eq.telemetry().get(tk::FUEL_INPUT_W).unwrap_or(1.0),
            0.0,
            "an unconfigured unit must burn no gas at standby"
        );
        assert_eq!(
            eq.telemetry().get(tk::PILOT_HEAT_TO_WATER_W).unwrap_or(1.0),
            0.0,
            "an unconfigured unit must inject no pilot heat into the tank"
        );
    }

    /// Non-gas storage heaters share this equipment class but must not
    /// acquire a gas pilot merely because no ignition input was configured.
    #[test]
    fn unconfigured_non_gas_storage_heaters_burn_no_pilot() {
        for fuel_type in [
            hares_types::FuelType::Oil,
            hares_types::FuelType::Coal,
            hares_types::FuelType::Wood,
            hares_types::FuelType::WoodPellet,
        ] {
            let mut typed: crate::GasWaterHeaterConfig = config().typed().unwrap();
            typed.fuel_type = fuel_type;
            typed.pilot_power_w = None;
            typed.initial_tank_temp_c = typed.setpoint_c;
            let cfg = EquipmentConfig::from_typed(
                "GWH".to_string(),
                "Gas Water Heater".to_string(),
                typed,
            )
            .unwrap();
            let e = env(21.0);
            let mut eq = GasWH::new(cfg.clone());
            eq.init(&cfg, &e).unwrap();

            let mut p = ports();
            eq.step(&e, Duration::from_secs(60), &mut p).unwrap();

            assert_eq!(eq.pilot_power_w, 0.0, "{fuel_type:?}");
            assert_eq!(p.fuel.get(fuel_type), 0.0, "{fuel_type:?}");
            assert_eq!(
                eq.core_output()
                    .flows
                    .fuel_w
                    .expect("fuel output")
                    .consumption_w,
                0.0,
                "{fuel_type:?}"
            );
        }
    }

    #[test]
    fn pilot_defaults_to_zero_for_electronic_ignition_spellings() {
        for spelling in [
            "electronic",
            "electronic ignition",
            "electronicignition",
            "electronic_ignition",
            "IID",
            "intermittent",
            "intermittent ignition",
            " intermittent_ignition ",
            "spark",
            "none",
        ] {
            let cfg = config_with_extras(&[
                ("pilot_power_w", None),
                ("ignition_type", Some(spelling.into())),
            ]);
            let mut eq = GasWH::new(cfg.clone());
            eq.init(&cfg, &env(21.0)).unwrap();
            assert_eq!(
                eq.pilot_power_w, 0.0,
                "ignition_type '{spelling}' must suppress the standing pilot"
            );
        }
    }

    #[test]
    fn pilot_defaults_to_450_btu_h_for_standing_pilot_spellings() {
        let expected = super::default_standing_pilot_power_w();
        assert!(
            (expected - 131.881_981_5).abs() < 1e-6,
            "450 Btu/h must convert to ~131.882 W, got {expected}"
        );
        for spelling in ["StandingPilot", "standing pilot", "standing_pilot", "pilot"] {
            let cfg = config_with_extras(&[
                ("pilot_power_w", None),
                ("ignition_type", Some(spelling.into())),
            ]);
            let mut eq = GasWH::new(cfg.clone());
            eq.init(&cfg, &env(21.0)).unwrap();
            assert_eq!(
                eq.pilot_power_w, expected,
                "ignition_type '{spelling}' must select the 450 Btu/h pilot"
            );
        }
    }

    #[test]
    fn init_errors_on_unknown_ignition_type() {
        // A typo of "electronic" must not silently run a standing pilot for
        // the whole simulation.
        let cfg = config_with_extras(&[
            ("pilot_power_w", None),
            ("ignition_type", Some("electronicc".into())),
        ]);
        let mut eq = GasWH::new(cfg.clone());
        let err = eq
            .init(&cfg, &env(21.0))
            .expect_err("unknown ignition_type must fail init");
        assert!(
            matches!(&err, hares_types::HaresError::Equipment(_)),
            "unknown ignition_type must be an equipment configuration error, got {err:?}"
        );
        assert!(
            format!("{err:?}").contains("ignition_type"),
            "error must name the offending key, got {err:?}"
        );
    }

    #[test]
    fn explicit_pilot_power_overrides_ignition_type() {
        let cfg = config_with_extras(&[
            ("ignition_type", Some("electronic".into())),
            ("pilot_power_w", Some(7.0.into())),
        ]);
        let mut eq = GasWH::new(cfg.clone());
        eq.init(&cfg, &env(21.0)).unwrap();
        assert_eq!(
            eq.pilot_power_w, 7.0,
            "explicit pilot power must override inferred ignition default"
        );

        // An explicit 0 W wins over a standing-pilot ignition type: the
        // configured power is the physical input.
        let cfg_zero = config_with_extras(&[
            ("ignition_type", Some("standing pilot".into())),
            ("pilot_power_w", Some(0.0.into())),
        ]);
        let mut eq_zero = GasWH::new(cfg_zero.clone());
        eq_zero.init(&cfg_zero, &env(21.0)).unwrap();
        assert_eq!(
            eq_zero.pilot_power_w, 0.0,
            "explicit 0 W must override the standing-pilot ignition default"
        );

        // Explicit power makes the ignition-derived default irrelevant, so
        // an unused ignition string must not veto the configured power.
        let cfg_unused_ignition = config_with_extras(&[
            ("ignition_type", Some("not a real ignition type".into())),
            ("pilot_power_w", Some(7.0.into())),
        ]);
        let mut eq_unused_ignition = GasWH::new(cfg_unused_ignition.clone());
        eq_unused_ignition
            .init(&cfg_unused_ignition, &env(21.0))
            .expect("explicit pilot power must take precedence over ignition_type");
        assert_eq!(eq_unused_ignition.pilot_power_w, 7.0);
    }

    #[test]
    fn standby_step_at_setpoint_still_consumes_gas_from_pilot() {
        let cfg = config_with_extras(&[
            ("pilot_power_w", Some(150.0.into())),
            ("setpoint_c", Some(52.0.into())),
            ("initial_tank_temp_c", Some(52.0.into())),
            ("draw_flow_rate_kg_s", Some(0.0.into())),
        ]);
        let e = env(21.0);

        let mut eq = GasWH::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        let mut p = ports();
        eq.step(&e, Duration::from_secs(3600), &mut p).unwrap();

        assert_eq!(
            eq.telemetry().get(tk::BURNER_POWER_W).unwrap_or(1.0),
            0.0,
            "burner should be off at setpoint with no draw"
        );
        assert!(
            eq.telemetry().get(tk::FUEL_INPUT_W).unwrap_or(0.0) > 0.0,
            "standing-pilot unit should report non-zero gas consumption at standby"
        );
    }

    #[test]
    fn pilot_kw_and_fuel_input_kw_present_and_sum_correctly() {
        let cfg = config_with_extras(&[("initial_tank_temp_c", Some(40.0.into()))]);
        let e = env(21.0);

        let mut eq = GasWH::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        let mut p = ports();
        eq.step(&e, Duration::from_secs(60), &mut p).unwrap();

        eq.telemetry()
            .get(tk::FUEL_INPUT_W)
            .expect("FUEL_INPUT_W must be present");
        eq.telemetry()
            .get(tk::PILOT_KW)
            .expect("PILOT_KW must be present");
        let fuel_input_w = eq
            .telemetry()
            .get(tk::FUEL_INPUT_KW)
            .expect("FUEL_INPUT_KW must be present");

        assert!(
            fuel_input_w > 0.0,
            "burner must be firing for this test to be meaningful"
        );
        assert!(
            fuel_input_w > 0.0,
            "the fuel input sub-meter must be nonzero; got {fuel_input_w}"
        );
        let pilot_w = eq
            .telemetry()
            .get(tk::PILOT_POWER_W)
            .expect("PILOT_POWER_W must be present");
        assert!(
            pilot_w > 0.0,
            "the pilot sub-meter must be nonzero; got {pilot_w}"
        );
        assert!(
            pilot_w <= fuel_input_w,
            "pilot_w {pilot_w:.6} must not exceed fuel_input_w {fuel_input_w:.6}"
        );
    }

    /// At 5-minute timesteps, ideal capacity mode should modulate the burner
    /// below full rated power, preventing overshoot. Compare to the same
    /// scenario at 1-minute timesteps (non-ideal) which runs at full power.
    #[test]
    fn gas_wh_ideal_capacity_modulates_below_full_power() {
        use chrono::Duration as ChronoDuration;

        // burner_node at 40°C (12°C below setpoint=52), deadband=2 => calls for heat.
        let cfg = config_with_extras(&[
            ("initial_tank_temp_c", Some(40.0.into())),
            ("setpoint_c", Some(52.0.into())),
            ("deadband_c", Some(2.0.into())),
            ("flue_loss_fraction", Some(0.0.into())),
            ("max_tank_temp_c", Some(300.0.into())),
        ]);

        // Run at 5-minute timestep (ideal capacity active).
        let mut e_ideal = env(21.0);
        e_ideal.time_res = ChronoDuration::seconds(300);
        let mut eq_ideal = GasWH::new(cfg.clone());
        eq_ideal.init(&cfg, &e_ideal).unwrap();
        let mut p_ideal = ports();
        eq_ideal
            .step(&e_ideal, Duration::from_secs(300), &mut p_ideal)
            .unwrap();

        let burner_w_ideal = eq_ideal.telemetry().get(tk::BURNER_POWER_W).unwrap_or(0.0);

        // Run at 1-minute timestep (thermostat on/off, no ideal capacity).
        let mut e_therm = env(21.0);
        e_therm.time_res = ChronoDuration::seconds(60);
        let mut eq_therm = GasWH::new(cfg.clone());
        eq_therm.init(&cfg, &e_therm).unwrap();
        let mut p_therm = ports();
        eq_therm
            .step(&e_therm, Duration::from_secs(60), &mut p_therm)
            .unwrap();

        let burner_w_therm = eq_therm.telemetry().get(tk::BURNER_POWER_W).unwrap_or(0.0);

        assert!(
            burner_w_ideal > 0.0,
            "burner must fire in ideal mode (node far below setpoint)"
        );
        assert!(burner_w_therm > 0.0, "burner must fire in thermostat mode");
        assert!(
            burner_w_ideal < burner_w_therm,
            "ideal mode should modulate below thermostat full-power: \
             ideal={burner_w_ideal:.1} W, therm={burner_w_therm:.1} W"
        );
    }

    #[test]
    fn gas_wh_uses_conversion_efficiency_not_ef() {
        let cfg = EquipmentConfig::from_typed(
            "GWH".to_string(),
            "Gas Water Heater".to_string(),
            crate::GasWaterHeaterConfig {
                fan_power_w: None,
                equipment_id: None,
                zone_id: Some(1),
                loop_id: Some(1),
                fuel_type: hares_types::FuelType::Gas,
                tank_volume_m3: None,
                tank_height_m: None,
                energy_factor: Some(0.62),
                uniform_energy_factor: None,
                heating_capacity_w: None,
                ua_w_per_k: None,
                setpoint_c: Some(52.0),
                deadband_c: Some(2.0),
                max_tank_temp_c: None,
                initial_tank_temp_c: Some(40.0),
                tank_nodes: None,
                avg_water_draw_l_per_day: None,
                draw_flow_rate_kg_s: Some(0.0),
                draw_flow_rate_source: None,
                mains_temp_c_source: None,
                appliance_draw_flow_rate_source: None,
                pilot_power_w: Some(0.0),
                flue_loss_fraction: Some(0.0),
                skin_loss_fraction: None,
                ignition_type: None,
                performance_adjustment: None,
                zone_type: None,
                first_hour_rating_m3: None,
                jacket_r_value_m2_k_w: None,
                conversion_efficiency: Some(0.80),
                fixture_delivery_temp_c: None,
                hot_draw_temp_c: None,
                pilot_fraction_to_tank: None,
            },
        )
        .unwrap();
        let mut eq = GasWH::new(cfg.clone());
        eq.init(&cfg, &env(21.0)).unwrap();
        assert!(
            (eq.burner_efficiency_constant - 0.80).abs() < 1e-9,
            "burner_efficiency_constant must be conversion_efficiency (0.80), not EF (0.62), \
             got {:.4}",
            eq.burner_efficiency_constant
        );
    }

    #[test]
    fn gas_wh_fuel_consumption_tracks_burner_input() {
        // HARES uses conversion_efficiency directly as burner efficiency, unlike OCHRE
        // which derives it from EF via a regression. This is an intentional model
        // difference: conversion_efficiency is the physically meaningful parameter.
        let burner_input_w = 11_000.0_f64;
        let eta_c = 0.80_f64;
        let flue_loss_fraction = 0.0_f64;
        let cfg = EquipmentConfig::from_typed(
            "GWH".to_string(),
            "Gas Water Heater".to_string(),
            crate::GasWaterHeaterConfig {
                fan_power_w: None,
                equipment_id: None,
                zone_id: Some(1),
                loop_id: Some(1),
                fuel_type: hares_types::FuelType::Gas,
                tank_volume_m3: None,
                tank_height_m: None,
                energy_factor: Some(0.62),
                uniform_energy_factor: None,
                heating_capacity_w: Some(burner_input_w),
                ua_w_per_k: None,
                setpoint_c: Some(52.0),
                deadband_c: Some(2.0),
                max_tank_temp_c: None,
                initial_tank_temp_c: Some(40.0),
                tank_nodes: None,
                avg_water_draw_l_per_day: None,
                draw_flow_rate_kg_s: Some(0.0),
                draw_flow_rate_source: None,
                mains_temp_c_source: None,
                appliance_draw_flow_rate_source: None,
                pilot_power_w: Some(0.0),
                flue_loss_fraction: Some(flue_loss_fraction),
                skin_loss_fraction: None,
                ignition_type: None,
                performance_adjustment: None,
                zone_type: None,
                first_hour_rating_m3: None,
                jacket_r_value_m2_k_w: None,
                conversion_efficiency: Some(eta_c),
                fixture_delivery_temp_c: None,
                hot_draw_temp_c: None,
                pilot_fraction_to_tank: None,
            },
        )
        .unwrap();
        let mut eq = GasWH::new(cfg.clone());
        eq.init(&cfg, &env(21.0)).unwrap();

        let mut p = ports();
        eq.step(&env(21.0), Duration::from_secs(60), &mut p)
            .unwrap();

        let thermal_output_w = burner_input_w * eta_c * (1.0 - flue_loss_fraction);
        let expected_fuel_w = thermal_output_w / eta_c;
        let reported_fuel_w = eq
            .telemetry()
            .get(tk::FUEL_INPUT_W)
            .expect("FUEL_INPUT_W must be present");
        assert!(
            (reported_fuel_w - expected_fuel_w).abs() < 1.0,
            "fuel_w {reported_fuel_w:.2} W must match thermal_output/eta_c = {expected_fuel_w:.2} W"
        );
        assert!(
            (reported_fuel_w - burner_input_w * 0.62).abs() > 100.0 || reported_fuel_w == 0.0,
            "fuel consumption must NOT be derived from EF=0.62 when conversion_efficiency is set"
        );
    }

    #[test]
    fn outlet_temp_c_telemetry_present_with_draw() {
        let cfg = config_with_extras(&[
            ("initial_tank_temp_c", Some(55.0.into())),
            ("setpoint_c", Some(55.0.into())),
            ("draw_flow_rate_kg_s", Some(0.1.into())),
        ]);
        let e = env(21.0);

        let mut eq = GasWH::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        let mut p = ports();
        eq.step(&e, Duration::from_secs(60), &mut p).unwrap();

        let outlet = eq
            .telemetry()
            .get(tk::OUTLET_TEMP_C)
            .expect("OUTLET_TEMP_C must be present");
        assert!(
            outlet > 0.0,
            "OUTLET_TEMP_C should be > 0 when there is a draw, got {outlet}"
        );
    }

    #[test]
    fn outlet_temp_c_telemetry_present_without_draw() {
        let cfg = config_with_extras(&[
            ("initial_tank_temp_c", Some(55.0.into())),
            ("draw_flow_rate_kg_s", Some(0.0.into())),
        ]);
        let e = env(21.0);

        let mut eq = GasWH::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        let mut p = ports();
        eq.step(&e, Duration::from_secs(60), &mut p).unwrap();

        let outlet = eq
            .telemetry()
            .get(tk::OUTLET_TEMP_C)
            .expect("OUTLET_TEMP_C must be present");
        let tank_avg = eq
            .telemetry()
            .get(tk::TANK_AVG_TEMP_C)
            .expect("TANK_AVG_TEMP_C must be present");
        assert!(
            (outlet - tank_avg).abs() < 1.0,
            "OUTLET_TEMP_C should equal tank avg temp with no draw: outlet={outlet}, tank_avg={tank_avg}"
        );
    }

    #[test]
    fn uef_converted_to_ef_for_known_pairs() {
        // RESNET EF Calculator 2017 / OCHRE hpxml.py:1115: EF = 0.9066 * UEF + 0.0711
        // UEF 0.70 → EF = 0.9066 * 0.70 + 0.0711 = 0.70572
        let cfg_070 = config_with_extras(&[
            ("uniform_energy_factor", Some(0.70.into())),
            ("energy_factor", None),
            ("conversion_efficiency", None),
        ]);
        let mut eq_070 = GasWH::new(cfg_070.clone());
        eq_070.init(&cfg_070, &env(21.0)).unwrap();
        assert!(
            (eq_070.burner_efficiency_constant - 0.70572).abs() < 1e-4,
            "UEF 0.70 should convert to EF ~0.70572, got {:.5}",
            eq_070.burner_efficiency_constant
        );

        // UEF 0.58 → EF = 0.9066 * 0.58 + 0.0711 = 0.596928
        let cfg_058 = config_with_extras(&[
            ("uniform_energy_factor", Some(0.58.into())),
            ("energy_factor", None),
            ("conversion_efficiency", None),
        ]);
        let mut eq_058 = GasWH::new(cfg_058.clone());
        eq_058.init(&cfg_058, &env(21.0)).unwrap();
        assert!(
            (eq_058.burner_efficiency_constant - 0.596928).abs() < 1e-4,
            "UEF 0.58 should convert to EF ~0.59693, got {:.5}",
            eq_058.burner_efficiency_constant
        );
    }

    #[test]
    fn conversion_efficiency_takes_priority_over_uef() {
        // When conversion_efficiency, energy_factor, and uniform_energy_factor are all set,
        // conversion_efficiency wins.
        let cfg = config_with_extras(&[
            ("conversion_efficiency", Some(0.80.into())),
            ("energy_factor", Some(0.62.into())),
            ("uniform_energy_factor", Some(0.70.into())),
        ]);
        let mut eq = GasWH::new(cfg.clone());
        eq.init(&cfg, &env(21.0)).unwrap();
        assert!(
            (eq.burner_efficiency_constant - 0.80).abs() < 1e-9,
            "conversion_efficiency (0.80) must win over EF and UEF, got {:.4}",
            eq.burner_efficiency_constant
        );
        assert_eq!(
            eq.telemetry()
                .get(tk::BURNER_EFFICIENCY_SOURCE)
                .unwrap_or(-1.0),
            1.0,
            "source must be 1 (ConversionEfficiency)"
        );
    }

    #[test]
    fn energy_factor_takes_priority_over_uef() {
        // When energy_factor and uniform_energy_factor are set but conversion_efficiency
        // is not, energy_factor wins (used directly, no UEF conversion).
        let cfg = config_with_extras(&[
            ("energy_factor", Some(0.62.into())),
            ("uniform_energy_factor", Some(0.70.into())),
            ("conversion_efficiency", None),
        ]);
        let mut eq = GasWH::new(cfg.clone());
        eq.init(&cfg, &env(21.0)).unwrap();
        assert!(
            (eq.burner_efficiency_constant - 0.62).abs() < 1e-9,
            "energy_factor (0.62) must win over UEF (0.70), got {:.4}",
            eq.burner_efficiency_constant
        );
        assert_eq!(
            eq.telemetry()
                .get(tk::BURNER_EFFICIENCY_SOURCE)
                .unwrap_or(-1.0),
            2.0,
            "source must be 2 (EnergyFactor)"
        );
    }

    #[test]
    fn uniform_energy_factor_with_performance_adjustment() {
        // UEF 0.70 → EF = 0.70572, adjusted by performance_adjustment = 0.92
        // Expected: 0.70572 * 0.92 = 0.6492624
        let cfg = config_with_extras(&[
            ("uniform_energy_factor", Some(0.70.into())),
            ("energy_factor", None),
            ("conversion_efficiency", None),
            ("performance_adjustment", Some(0.92.into())),
        ]);
        let mut eq = GasWH::new(cfg.clone());
        eq.init(&cfg, &env(21.0)).unwrap();
        let expected = 0.70572 * 0.92;
        assert!(
            (eq.burner_efficiency_constant - expected).abs() < 1e-4,
            "UEF 0.70 adjusted by 0.92 should be {expected:.5}, got {:.5}",
            eq.burner_efficiency_constant
        );
    }

    #[test]
    fn uef_burner_efficiency_telemetry_populated() {
        let cfg = config_with_extras(&[
            ("uniform_energy_factor", Some(0.70.into())),
            ("energy_factor", None),
            ("conversion_efficiency", None),
        ]);
        let mut eq = GasWH::new(cfg.clone());
        eq.init(&cfg, &env(21.0)).unwrap();

        let efficiency = eq
            .telemetry()
            .get(tk::BURNER_EFFICIENCY)
            .expect("BURNER_EFFICIENCY must be present");
        let source = eq
            .telemetry()
            .get(tk::BURNER_EFFICIENCY_SOURCE)
            .expect("BURNER_EFFICIENCY_SOURCE must be present");

        assert!(
            (efficiency - 0.70572).abs() < 1e-4,
            "BURNER_EFFICIENCY must be converted UEF, got {efficiency}"
        );
        assert_eq!(
            source, 3.0,
            "BURNER_EFFICIENCY_SOURCE must be 3 (UniformEnergyFactor), got {source}"
        );
    }

    /// The skin-loss classification reads the raw EF/UEF test-procedure value,
    /// not the burner's conversion efficiency. OCHRE WaterHeater.py:712-718
    /// keys the jacket-loss fraction off Energy Factor, so a tank calibrated
    /// with `conversion_efficiency` alongside `energy_factor` or
    /// `uniform_energy_factor` (the normal HPXML path) still classifies by EF.
    #[test]
    fn skin_loss_fraction_reads_raw_ef_or_converted_uef_not_conversion_efficiency() {
        let init_with = |extras: &[(&str, Option<crate::config::ConfigValue>)]| {
            let cfg = config_with_extras(extras);
            let mut eq = GasWH::new(cfg.clone());
            eq.init(&cfg, &env(21.0)).unwrap();
            eq
        };

        // EF 0.59 and 0.67 are the atmospheric-tank range: both classify 0.64
        // even though conversion_efficiency 0.80 would classify 0.91.
        for ef in [0.59, 0.67] {
            let eq = init_with(&[
                ("energy_factor", Some(ef.into())),
                ("conversion_efficiency", Some(0.80.into())),
            ]);
            assert_eq!(
                eq.skin_loss_fraction, 0.64,
                "EF {ef} with conversion_efficiency 0.80 must classify 0.64, got {}",
                eq.skin_loss_fraction
            );
        }

        // A raw UEF converts through EF = 0.9066 * UEF + 0.0711 before the
        // (0.70, 0.80) cutoffs, even when conversion_efficiency is present.
        for (uef, expected) in [(0.60, 0.64), (0.72, 0.91), (0.82, 0.96)] {
            let eq = init_with(&[
                ("uniform_energy_factor", Some(uef.into())),
                ("energy_factor", None),
                ("conversion_efficiency", Some(0.80.into())),
            ]);
            assert_eq!(
                eq.skin_loss_fraction,
                expected,
                "UEF {uef} (EF {}) with conversion_efficiency 0.80 must classify {expected}, got {}",
                super::UEF_TO_EF_GAS_SLOPE * uef + super::UEF_TO_EF_GAS_INTERCEPT,
                eq.skin_loss_fraction
            );
        }

        // The OCHRE bands are EF < 0.70, EF < 0.80, and EF >= 0.80.
        for (ef, expected) in [(0.69, 0.64), (0.70, 0.91), (0.79, 0.91), (0.80, 0.96)] {
            let eq = init_with(&[
                ("energy_factor", Some(ef.into())),
                ("uniform_energy_factor", None),
                ("conversion_efficiency", None),
            ]);
            assert_eq!(
                eq.skin_loss_fraction, expected,
                "EF cutoff {ef} must classify {expected}, got {}",
                eq.skin_loss_fraction
            );
        }

        // Performance adjustment calibrates the burner, not the raw EF/UEF
        // test-procedure value used for skin-loss classification. Each raw
        // value is in the 0.91 band while its adjusted burner efficiency is
        // in the 0.64 band.
        for (field, value) in [("energy_factor", 0.75), ("uniform_energy_factor", 0.80)] {
            let eq = init_with(&[
                ("conversion_efficiency", None),
                ("energy_factor", None),
                ("uniform_energy_factor", None),
                (field, Some(value.into())),
                ("performance_adjustment", Some(0.80.into())),
            ]);
            assert!(
                eq.burner_efficiency_constant < 0.70,
                "{field} test setup must put the adjusted burner efficiency below 0.70"
            );
            assert_eq!(
                eq.skin_loss_fraction, 0.91,
                "{field} skin-loss classification must not use performance_adjustment"
            );
        }

        // Raw EF takes precedence when both test-procedure fields are present.
        let eq = init_with(&[
            ("energy_factor", Some(0.67.into())),
            ("uniform_energy_factor", Some(0.82.into())),
            ("conversion_efficiency", Some(0.80.into())),
        ]);
        assert_eq!(eq.skin_loss_fraction, 0.64);

        // The fallback to the burner efficiency applies only when the config
        // carries neither EF nor UEF.
        for (ce, expected) in [(0.65, 0.64), (0.75, 0.91), (0.90, 0.96)] {
            let eq = init_with(&[
                ("conversion_efficiency", Some(ce.into())),
                ("energy_factor", None),
                ("uniform_energy_factor", None),
            ]);
            assert_eq!(
                eq.skin_loss_fraction, expected,
                "conversion_efficiency {ce} with no EF/UEF must classify {expected}, got {}",
                eq.skin_loss_fraction
            );
        }
    }

    /// The jacket's factory skin insulation uses the same raw-EF/UEF authority
    /// as the skin-loss classification: EF < 0.7 (and a UEF converting below
    /// it, and a sub-0.7 conversion-efficiency fallback) select the 1-inch
    /// ThinFuel foam, otherwise the 2-inch Standard foam. The resolved tank UA
    /// matches the corresponding OpenStudio-HPXML side-wall oracle, and the
    /// per-node conductances sum back to it.
    #[test]
    fn gas_wh_jacket_selects_factory_skin_insulation_from_raw_ef_and_uef() {
        let ua_base = 4.0_f64;
        let volume_m3 = 0.2_f64;
        let height_m = 1.0_f64;
        let jacket_r_m2_k_w = hares_physics::units::r_value_ip_to_si(10.0);

        let build = |energy_factor: Option<f64>,
                     uniform_energy_factor: Option<f64>,
                     conversion_efficiency: Option<f64>| {
            let mut typed: crate::GasWaterHeaterConfig = config().typed().unwrap();
            typed.tank_volume_m3 = Some(volume_m3);
            typed.tank_height_m = Some(height_m);
            typed.ua_w_per_k = Some(ua_base);
            typed.jacket_r_value_m2_k_w = Some(jacket_r_m2_k_w);
            typed.energy_factor = energy_factor;
            typed.uniform_energy_factor = uniform_energy_factor;
            typed.conversion_efficiency = conversion_efficiency;
            let cfg = EquipmentConfig::from_typed(
                "GWH".to_string(),
                "Gas Water Heater".to_string(),
                typed,
            )
            .unwrap();
            let mut eq = GasWH::new(cfg.clone());
            eq.init(&cfg, &env(21.0)).unwrap();
            eq
        };
        let resolved_ua = |eq: &GasWH| {
            eq.resolved_parameters()
                .iter()
                .find(|p| p.name == "ua_w_k")
                .expect("the gas tank reports ua_w_k")
                .value
        };
        let standard = super::super::FactorySkinInsulation::Standard.pre_skin_r_m2_k_w();
        let thin = super::super::FactorySkinInsulation::ThinFuel.pre_skin_r_m2_k_w();
        let diameter_m = (4.0 * volume_m3 / (std::f64::consts::PI * height_m)).sqrt();
        let oracle = |r_pre: f64| {
            super::super::openstudio_uncapped_side_wall_ua(
                ua_base,
                height_m,
                diameter_m,
                jacket_r_m2_k_w,
                r_pre,
            )
        };

        let cases = [
            // Raw EF: 0.69 -> ThinFuel, 0.70 -> Standard, even beside a
            // conversion efficiency in the other band.
            (Some(0.69), None, Some(0.80), thin),
            (Some(0.70), None, Some(0.80), standard),
            // A UEF converting below 0.7 -> ThinFuel, above -> Standard.
            (None, Some(0.60), Some(0.80), thin),
            (None, Some(0.85), Some(0.80), standard),
            // No EF/UEF: the conversion-efficiency fallback classifies.
            (None, None, Some(0.65), thin),
            (None, None, Some(0.75), standard),
        ];
        for (ef, uef, ce, r_pre) in cases {
            let eq = build(ef, uef, ce);
            let ua = resolved_ua(&eq);
            assert!(
                (ua - oracle(r_pre)).abs() <= 1e-12,
                "EF {ef:?}/UEF {uef:?}/CE {ce:?}: the jacket must match the factory-skin \
                 oracle {}, got {ua}",
                oracle(r_pre)
            );
            let sum: f64 = eq.tank.ua_per_node().iter().sum();
            assert!(
                (sum - ua).abs() <= 1e-12 * ua.abs().max(1.0),
                "EF {ef:?}/UEF {uef:?}/CE {ce:?}: the per-node UAs must sum to {ua}, got {sum}"
            );
        }
    }

    /// The zone JacketLoss port and the `tk::SKIN_LOSS_W` channel publish the
    /// signed post-step tank skin loss scaled by the skin-loss fraction. A tank
    /// hotter than its ambient loses heat to the zone (positive); a tank cooler
    /// than its ambient draws heat from the zone (negative). Both writers agree
    /// with `tank.skin_loss_w() * skin_loss_fraction`, and the First-Law split
    /// `tank.skin_loss_w() == jacket + (1 - f) * tank.skin_loss_w()` holds.
    #[test]
    fn jacket_loss_matches_signed_post_step_skin_loss_in_port_and_telemetry() {
        use hares_types::ThermalCategory;

        let cases = [
            ("tank hotter than zone", 55.0_f64, 20.0_f64, 1.0_f64),
            ("tank cooler than zone", 40.0_f64, 60.0_f64, -1.0_f64),
        ];
        for (label, tank_c, ambient_c, sign) in cases {
            // The tank sits at its setpoint, so the thermostat holds the burner
            // off and the jacket reflects standby conduction alone.
            let cfg = config_with_extras(&[
                ("initial_tank_temp_c", Some(tank_c.into())),
                ("setpoint_c", Some(tank_c.into())),
                ("skin_loss_fraction", Some(0.5.into())),
                ("flue_loss_fraction", Some(0.0.into())),
                ("pilot_power_w", Some(0.0.into())),
                ("draw_flow_rate_kg_s", Some(0.0.into())),
                ("max_tank_temp_c", Some(300.0.into())),
            ]);
            let e = env(ambient_c);
            let mut eq = GasWH::new(cfg.clone());
            eq.init(&cfg, &e).unwrap();

            let mut p = ports();
            eq.step(&e, Duration::from_secs(60), &mut p).unwrap();

            let tank_skin_loss_w = eq.tank.skin_loss_w();
            let expected_jacket_w = tank_skin_loss_w * 0.5;
            assert!(
                tank_skin_loss_w.signum() == sign,
                "{label}: tank skin loss must be signed {sign}, got {tank_skin_loss_w}"
            );

            let jacket_w = p.thermal[0].sensible_for_category(ThermalCategory::JacketLoss);
            assert!(
                (jacket_w - expected_jacket_w).abs() < 1e-9,
                "{label}: JacketLoss port ({jacket_w}) must equal tank skin loss * fraction \
                 ({expected_jacket_w})"
            );
            let telemetry_w = eq.telemetry().get(tk::SKIN_LOSS_W).unwrap();
            assert!(
                (telemetry_w - expected_jacket_w).abs() < 1e-9,
                "{label}: tk::SKIN_LOSS_W ({telemetry_w}) must equal the JacketLoss port \
                 ({expected_jacket_w})"
            );

            // First-Law split: the zone share plus the flue-routed remainder
            // reconstruct the tank's total skin loss.
            let flue_routed_w = (1.0 - 0.5) * tank_skin_loss_w;
            assert!(
                (tank_skin_loss_w - (jacket_w + flue_routed_w)).abs() < 1e-9,
                "{label}: tank skin loss must split into the zone jacket share and the \
                 flue-routed remainder"
            );
        }
    }

    /// The zone port suppresses jacket power below 1 mW in either direction,
    /// while telemetry continues to publish the signed value.
    #[test]
    fn jacket_loss_port_threshold_applies_to_both_heat_transfer_directions() {
        use hares_types::ThermalCategory;

        for (label, ambient_c, should_emit) in [
            ("positive below threshold", 49.9995, false),
            ("negative below threshold", 50.0005, false),
            ("positive above threshold", 49.998, true),
            ("negative above threshold", 50.002, true),
        ] {
            let cfg = config_with_extras(&[
                ("initial_tank_temp_c", Some(50.0.into())),
                ("setpoint_c", Some(50.0.into())),
                ("ua_w_per_k", Some(2.0.into())),
                ("skin_loss_fraction", Some(0.5.into())),
                ("pilot_power_w", Some(0.0.into())),
                ("draw_flow_rate_kg_s", Some(0.0.into())),
                ("max_tank_temp_c", Some(300.0.into())),
            ]);
            let e = env(ambient_c);
            let mut eq = GasWH::new(cfg.clone());
            eq.init(&cfg, &e).unwrap();

            let mut p = ports();
            eq.step(&e, Duration::from_secs(60), &mut p).unwrap();

            let expected_w = eq.tank.skin_loss_w() * 0.5;
            assert_eq!(
                expected_w.abs() > 1e-3,
                should_emit,
                "{label}: test setup must land on the intended side of the threshold"
            );
            assert_eq!(eq.telemetry().get(tk::SKIN_LOSS_W), Some(expected_w));
            let jacket_w = p.thermal[0].sensible_for_category(ThermalCategory::JacketLoss);
            if should_emit {
                assert!(
                    (jacket_w - expected_w).abs() < 1e-12,
                    "{label}: expected {expected_w} W, got {jacket_w} W"
                );
            } else {
                assert_eq!(jacket_w, 0.0, "{label}: sub-threshold power must not emit");
            }
        }
    }

    #[test]
    fn gas_water_heater_without_efficiency_is_an_error() {
        // When no efficiency input is provided, construction fails naming
        // the water heater: the built-in 0.78 it used to fall back to would
        // silently re-rate the burner.
        let cfg = config_with_extras(&[
            ("conversion_efficiency", None),
            ("energy_factor", None),
            ("uniform_energy_factor", None),
        ]);
        let mut eq = GasWH::new(cfg.clone());
        let err = eq
            .init(&cfg, &env(21.0))
            .expect_err("a gas water heater with no efficiency field is a construction error");
        assert!(
            err.to_string().contains("GWH"),
            "the error names the water heater, got: {err}"
        );
    }

    /// Pilot heat must be injected at the burner node regardless of whether the
    /// main burner is firing. With pilot_power_w=100 W and fraction=0.80, the
    /// telemetry must report 80 W to the tank water and 20 W through the
    /// central flue, with the ambient channel held at zero.
    #[test]
    fn pilot_heat_to_water_is_injected_at_burner_node_regardless_of_burner_state() {
        let cfg = config_with_extras(&[
            ("pilot_power_w", Some(100.0.into())),
            ("pilot_fraction_to_tank", Some(0.80.into())),
            ("initial_tank_temp_c", Some(52.0.into())), // at setpoint → burner off
            ("setpoint_c", Some(52.0.into())),
            ("flue_loss_fraction", Some(0.0.into())),
            ("draw_flow_rate_kg_s", Some(0.0.into())),
        ]);
        let e = env(21.0);

        let mut eq = GasWH::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        let mut p = ports();
        eq.step(&e, Duration::from_secs(60), &mut p).unwrap();

        let to_water = eq
            .telemetry()
            .get(tk::PILOT_HEAT_TO_WATER_W)
            .expect("PILOT_HEAT_TO_WATER_W must be present");
        let to_flue = eq
            .telemetry()
            .get(tk::PILOT_HEAT_TO_FLUE_W)
            .expect("PILOT_HEAT_TO_FLUE_W must be present");
        let to_ambient = eq
            .telemetry()
            .get(tk::PILOT_HEAT_TO_AMBIENT_W)
            .expect("PILOT_HEAT_TO_AMBIENT_W must be present");

        assert!(
            (to_water - 80.0).abs() < 1e-9,
            "pilot heat to water should be 80.0 W (100.0 * 0.80), got {to_water}"
        );
        assert!(
            (to_flue - 20.0).abs() < 1e-9,
            "pilot heat to flue should be 20.0 W (100.0 * 0.20), got {to_flue}"
        );
        assert_eq!(
            to_ambient, 0.0,
            "pilot heat to ambient must be zero: uncaptured pilot heat exits the flue"
        );
        // Burner should NOT be firing — tank is at setpoint.
        assert_eq!(
            eq.telemetry().get(tk::BURNER_POWER_W).unwrap_or(1.0),
            0.0,
            "burner must be off when tank is at setpoint"
        );
    }

    /// Pilot energy is conserved: the sum of heat to the tank water and heat
    /// through the central flue must equal the active pilot power. The tank
    /// temperature must rise from the water-bound fraction, and the flue heat
    /// must not leak into the surrounding zone as a jacket loss.
    #[test]
    fn pilot_heat_routing_conserves_energy_and_heats_tank_correctly() {
        let cfg = config_with_extras(&[
            ("pilot_power_w", Some(100.0.into())),
            ("pilot_fraction_to_tank", Some(0.80.into())),
            ("initial_tank_temp_c", Some(30.0.into())),
            ("setpoint_c", Some(52.0.into())),
            ("flue_loss_fraction", Some(0.0.into())),
            ("draw_flow_rate_kg_s", Some(0.0.into())),
            ("skin_loss_fraction", Some(0.0.into())),
            ("max_tank_temp_c", Some(300.0.into())),
        ]);
        let e = env(20.0);

        let mut eq = GasWH::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        let tank_avg_before =
            super::weighted_average_tank_temp(eq.tank.node_temps(), eq.tank.node_volumes_m3());

        let mut p = ports();
        eq.step(&e, Duration::from_secs(60), &mut p).unwrap();

        let to_water = eq.telemetry().get(tk::PILOT_HEAT_TO_WATER_W).unwrap_or(0.0);
        let to_flue = eq.telemetry().get(tk::PILOT_HEAT_TO_FLUE_W).unwrap_or(0.0);

        // Conservation: pilot heat sum = active pilot power.
        let sum = to_water + to_flue;
        assert!(
            (sum - 100.0).abs() < 1e-9,
            "pilot heat must be conserved: {to_water} + {to_flue} = {sum}, expected 100.0"
        );
        assert_eq!(
            eq.telemetry().get(tk::PILOT_HEAT_TO_AMBIENT_W),
            Some(0.0),
            "pilot heat must not be routed to the ambient zone"
        );

        // Tank temperature must increase from pilot heat injection.
        let tank_avg_after = eq.telemetry().get(tk::TANK_AVG_TEMP_C).unwrap_or(0.0);
        assert!(
            tank_avg_after > tank_avg_before,
            "tank temperature must rise from pilot heat injection: \
             before={tank_avg_before:.3}°C, after={tank_avg_after:.3}°C"
        );
    }

    /// When a gas WH sits in standby (no draw, burner off because tank is at
    /// setpoint), continuous pilot heat injection into the tank water causes a
    /// small upward temperature drift over a multi-timestep period.
    #[test]
    fn standby_tank_temp_drifts_upward_from_continuous_pilot_heat_injection() {
        let cfg = config_with_extras(&[
            ("pilot_power_w", Some(150.0.into())),
            ("pilot_fraction_to_tank", Some(0.80.into())),
            ("initial_tank_temp_c", Some(52.0.into())), // at setpoint → burner off
            ("setpoint_c", Some(52.0.into())),
            ("deadband_c", Some(5.0.into())),
            ("flue_loss_fraction", Some(0.0.into())),
            ("draw_flow_rate_kg_s", Some(0.0.into())),
            ("max_tank_temp_c", Some(300.0.into())),
        ]);
        let e = env(20.0);

        let mut eq = GasWH::new(cfg.clone());
        eq.init(&cfg, &e).unwrap();

        // Record the tank's volume-weighted average temperature before the
        // standby period. After stepping, we call the telemetry which is updated
        // in step().
        let mut p = ports();
        eq.step(&e, Duration::from_secs(60), &mut p).unwrap();
        let temp_after_1m = eq.telemetry().get(tk::TANK_AVG_TEMP_C).unwrap_or(0.0);

        // Step for 1 hour (3600 s) in standby.
        let mut p2 = ports();
        eq.step(&e, Duration::from_secs(3600), &mut p2).unwrap();
        let temp_after_1h = eq.telemetry().get(tk::TANK_AVG_TEMP_C).unwrap_or(0.0);

        // The tank should drift upward because 150 W * 0.80 = 120 W is injected
        // continuously — even though the burner is off and no draw is occurring.
        assert!(
            temp_after_1h > temp_after_1m,
            "standby tank temp must drift upward from continuous pilot heat: \
             1m={temp_after_1m:.4}°C, 1h={temp_after_1h:.4}°C"
        );
        // The drift should be non-trivial (> 0.1°C) for 120 W over 1 hour.
        assert!(
            temp_after_1h - temp_after_1m > 0.1,
            "pilot heat drift should be > 0.1°C over 1 hour for 120 W injection, \
             got {:.4}°C",
            temp_after_1h - temp_after_1m
        );
    }

    /// A gas water heater in an HPXML location with no modeled zone runs
    /// against the "other heated space" ambient series instead of a zone id.
    /// The environment's precomputed fields carry the hand-computed table
    /// values for conditioned 22.0 °C and outdoor 2.0 °C, all distinct, so
    /// the read proves which source the equipment uses.
    #[test]
    fn gas_ambient_source_for_other_heated_space_location() {
        let cfg = ambient_test_config("other heated space");
        let mut eq = GasWH::new(cfg.clone());
        let e = ambient_test_env(22.0, 2.0);
        eq.init(&cfg, &e).unwrap();
        assert_eq!(
            eq.ambient_location(),
            Some(AmbientLocation::OtherHeatedSpace),
            "init must resolve the classified ambient placement"
        );
        assert_eq!(eq.descriptor().zone, None);
        // max(0.5 x 22.0 + 0.5 x 2.0, 20.0) = 20.0.
        assert!((eq.siting.dry_bulb_c(&e, "GWH Ambient").unwrap() - 20.0).abs() < 1e-9);
    }

    #[test]
    fn gas_errors_on_unresolved_zone_and_unclassified_location() {
        let cfg = ambient_test_config("in between somewhere");
        let mut eq = GasWH::new(cfg.clone());
        let err = eq
            .init(&cfg, &env(21.0))
            .expect_err("an unclassifiable location with no zone must fail init");
        let message = err.to_string();
        assert!(
            message.contains("GWH Ambient"),
            "the error must name the water heater, got: {message}"
        );
        assert!(
            message.contains("in between somewhere"),
            "the error must name the unresolved zone_type, got: {message}"
        );
    }

    /// Standing loss, pilot heat and flue loss of a tank in a location with
    /// no modeled zone leave through that location's ambient, never into a
    /// modeled zone.
    #[test]
    fn ambient_placed_gas_heater_contributes_nothing_to_any_zone() {
        let cfg = ambient_test_config("other multifamily buffer space");
        let mut eq = GasWH::new(cfg.clone());
        let e = ambient_test_env(22.0, 2.0);
        eq.init(&cfg, &e).unwrap();
        let mut p = ports();
        for _ in 0..10 {
            eq.step(&e, Duration::from_secs(60), &mut p).unwrap();
        }
        for zone in &p.thermal {
            assert_eq!(
                (
                    zone.sensible_gain_w,
                    zone.radiant_gain_w,
                    zone.latent_gain_w
                ),
                (0.0, 0.0, 0.0),
                "an ambient-placed gas tank must not add heat to {:?}",
                zone.zone
            );
        }
        assert!(
            eq.ports()
                .iter()
                .all(|port| port.port_type != hares_types::PortType::Thermal),
            "an ambient-placed tank declares no thermal port"
        );
    }

    /// Config for the ambient-placement tests: no zone_id, an HPXML
    /// `Location` string, otherwise the shared test defaults.
    fn ambient_test_config(zone_type: &str) -> EquipmentConfig {
        EquipmentConfig::from_typed(
            "GWH Ambient".to_string(),
            "Gas Water Heater".to_string(),
            crate::GasWaterHeaterConfig {
                equipment_id: None,
                zone_id: None,
                loop_id: Some(1),
                fuel_type: hares_types::FuelType::Gas,
                tank_volume_m3: None,
                tank_height_m: None,
                energy_factor: None,
                uniform_energy_factor: None,
                heating_capacity_w: None,
                ua_w_per_k: None,
                setpoint_c: Some(52.0),
                deadband_c: Some(2.0),
                max_tank_temp_c: None,
                initial_tank_temp_c: Some(40.0),
                tank_nodes: None,
                avg_water_draw_l_per_day: None,
                draw_flow_rate_kg_s: Some(0.0),
                draw_flow_rate_source: None,
                mains_temp_c_source: None,
                appliance_draw_flow_rate_source: None,
                pilot_power_w: Some(50.0),
                flue_loss_fraction: Some(0.2),
                skin_loss_fraction: None,
                ignition_type: None,
                performance_adjustment: None,
                zone_type: Some(zone_type.to_string()),
                first_hour_rating_m3: None,
                jacket_r_value_m2_k_w: None,
                conversion_efficiency: Some(DEFAULT_BURNER_EFFICIENCY),
                fixture_delivery_temp_c: None,
                hot_draw_temp_c: None,
                pilot_fraction_to_tank: None,
                fan_power_w: None,
            },
        )
        .unwrap()
    }

    /// Environment with a known conditioned-zone and outdoor temperature and
    /// the scheduled-space air the manager computes for conditioned 22.0 °C
    /// and outdoor 2.0 °C.
    fn ambient_test_env(conditioned_temp_c: f64, outdoor_temp_c: f64) -> EnvironmentState {
        let mut e = env(conditioned_temp_c);
        e.weather.outdoor_temp_c = outdoor_temp_c;
        e.ambient_other_space_c = super::super::siting::test_ambient_air();
        e
    }
}
