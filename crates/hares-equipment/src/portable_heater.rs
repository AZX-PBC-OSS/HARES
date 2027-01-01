//! Dedicated plug-in portable resistance heater model.
//!
//! The portable heater is a plug load, not central space-conditioning
//! equipment: it delivers unity Joule heating as an internal gain,
//! responds to bus voltage through its pure-resistance ZIP row, and never
//! enters the central HVAC plan, the operable-window interlock, or the
//! seasonal HVAC efficiency denominators.

use std::borrow::Cow;
use std::time::Duration;

use hares_physics::constants::{SETPOINT_PLAUSIBILITY_MAX_C, SETPOINT_PLAUSIBILITY_MIN_C};
use hares_physics::zip::{PowerFactorCache, ResolvedZip};
use hares_types::{
    BusAvailability, ControlCapabilities, ControlSignal, CoreCapabilities, CoreFlows, CoreOutput,
    CorePerformance, CoreState, ElectricPower, EndUse, EnvironmentState, EquipmentDescriptor,
    EquipmentId, ExecutionStage, FuelType, HaresError, OperatingMode, PortContribution,
    PortDeclaration, PortSlots, Telemetry, TelemetryField, TelemetrySlotCache, ThermalCategory,
    ThermostatBandClass, telemetry_keys as tk, validate_thermostat_band_c,
};
use serde::{Deserialize, Serialize};

use crate::config::{ConfigValue, constructor_equipment_id, constructor_zone_id};
use crate::load_zone::resolve_load_zone;
use crate::raw_params::{ParamKind, RawParam};
use crate::{Equipment, EquipmentConfig, EquipmentRegistry, load_versioned, try_save_versioned};

const KEY_RATED_POWER_W: &str = "rated_power_w";
const KEY_RADIANT_FRACTION: &str = "radiant_fraction";
const KEY_LOCAL_SETPOINT_C: &str = "local_setpoint_c";
const KEY_DEADBAND_C: &str = "deadband_c";
const KEY_INITIAL_ON: &str = "initial_on";

/// The parameters a `Portable Heater` raw config reads.
pub(crate) const PORTABLE_HEATER_PARAMS: &[RawParam] = &[
    RawParam::key(crate::config::KEY_EQUIPMENT_ID, ParamKind::Number),
    RawParam::key(crate::config::KEY_ZONE_ID, ParamKind::Number),
    RawParam::key(KEY_RATED_POWER_W, ParamKind::Number),
    RawParam::key(KEY_RADIANT_FRACTION, ParamKind::Number),
    RawParam::key(KEY_LOCAL_SETPOINT_C, ParamKind::Number),
    RawParam::key(KEY_DEADBAND_C, ParamKind::Number),
    RawParam::key(KEY_INITIAL_ON, ParamKind::Bool),
];

/// Version 1: the heater's mutable control state and last published step
/// outputs.
const PORTABLE_HEATER_CHECKPOINT_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct PortableHeaterState {
    thermostat_on: bool,
    load_fraction: f64,
    power_limit_w: Option<f64>,
    mode_override: Option<OperatingMode>,
    power_setpoint_override: Option<f64>,
    operating_mode: OperatingMode,
    last_electric_w: f64,
    last_reactive_var: f64,
    last_nominal_draw_w: Option<f64>,
}

/// Slot caches for the hot-loop telemetry writes, so a steady-state step
/// resolves each dense slot without hashing its key.
#[derive(Debug, Default)]
struct PortableHeaterTelemetryCaches {
    electric_kw: TelemetrySlotCache,
    reactive_power_kvar: TelemetrySlotCache,
    total_sensible_gain_w: TelemetrySlotCache,
    latent_gain_w: TelemetrySlotCache,
    operating_mode: TelemetrySlotCache,
}

/// Plug-in portable resistance heater.
pub struct PortableHeater {
    descriptor: EquipmentDescriptor,
    ports: Vec<PortDeclaration>,
    telemetry: Telemetry,
    core_output: CoreOutput,
    /// Pure-resistance governing ZIP row (or an explicit ZIP sidecar).
    zip: ResolvedZip,
    /// Memo of `zip.pf`'s tangent, refreshed when `zip` is assigned.
    zip_pf_cache: PowerFactorCache,
    rated_power_w: f64,
    radiant_fraction: f64,
    local_setpoint_c: Option<f64>,
    deadband_c: f64,
    thermostat_on: bool,
    load_fraction: f64,
    power_limit_w: Option<f64>,
    mode_override: Option<OperatingMode>,
    power_setpoint_override: Option<f64>,
    operating_mode: OperatingMode,
    last_electric_w: f64,
    last_reactive_var: f64,
    last_nominal_draw_w: Option<f64>,
    telemetry_caches: PortableHeaterTelemetryCaches,
}

impl PortableHeater {
    /// Constructs an uninitialized portable heater from `config`; validation
    /// and zone resolution run in `init`.
    #[must_use]
    pub fn new(config: EquipmentConfig) -> Self {
        let zone = constructor_zone_id(&config);
        let descriptor = EquipmentDescriptor {
            id: EquipmentId(constructor_equipment_id(&config)),
            name: config.name,
            end_use: EndUse::PLUG_LOADS,
            equipment_type: Cow::Borrowed("Portable Heater"),
            zone,
            fuel: FuelType::Electric,
            stage: ExecutionStage::Independent,
            control_capabilities: ControlCapabilities::POWER_SETPOINT
                | ControlCapabilities::POWER_LIMIT
                | ControlCapabilities::LOAD_FRACTION
                | ControlCapabilities::MODE_OVERRIDE,
            core_capabilities: CoreCapabilities::ELECTRIC
                | CoreCapabilities::REACTIVE
                | CoreCapabilities::HAS_MODE,
            telemetry_fields: portable_heater_telemetry_fields(),
            zone_type: None,
        };
        Self {
            descriptor,
            ports: vec![PortDeclaration::electrical()],
            telemetry: default_telemetry(),
            core_output: zero_core_output(OperatingMode::Off),
            zip: ResolvedZip::governing(hares_physics::zip::ZipLoad::constant_power()),
            zip_pf_cache: PowerFactorCache::new(0.0),
            rated_power_w: 0.0,
            radiant_fraction: 0.0,
            local_setpoint_c: None,
            deadband_c: 1.0,
            thermostat_on: false,
            load_fraction: 1.0,
            power_limit_w: None,
            mode_override: None,
            power_setpoint_override: None,
            operating_mode: OperatingMode::Off,
            last_electric_w: 0.0,
            last_reactive_var: 0.0,
            last_nominal_draw_w: None,
            telemetry_caches: PortableHeaterTelemetryCaches::default(),
        }
    }

    fn init_from_config(
        &mut self,
        config: &EquipmentConfig,
        env: &EnvironmentState,
    ) -> crate::Result<()> {
        let equipment = config.name.as_str();
        let rated_power_w = raw_number(config, KEY_RATED_POWER_W, equipment)?.ok_or_else(|| {
            HaresError::InvalidEquipmentParameter {
                equipment: equipment.to_string(),
                key: KEY_RATED_POWER_W.to_string(),
                reason: "missing required parameter".to_string(),
            }
        })?;
        if !rated_power_w.is_finite() || rated_power_w <= 0.0 {
            return Err(HaresError::InvalidEquipmentParameter {
                equipment: equipment.to_string(),
                key: KEY_RATED_POWER_W.to_string(),
                reason: format!("must be a finite positive power in watts, got {rated_power_w}"),
            });
        }
        let radiant_fraction = raw_number(config, KEY_RADIANT_FRACTION, equipment)?.unwrap_or(0.0);
        if !radiant_fraction.is_finite() || !(0.0..=1.0).contains(&radiant_fraction) {
            return Err(HaresError::InvalidEquipmentParameter {
                equipment: equipment.to_string(),
                key: KEY_RADIANT_FRACTION.to_string(),
                reason: format!("must be within [0, 1], got {radiant_fraction}"),
            });
        }
        let local_setpoint_c = raw_number(config, KEY_LOCAL_SETPOINT_C, equipment)?;
        if let Some(setpoint_c) = local_setpoint_c
            && (!setpoint_c.is_finite()
                || !(SETPOINT_PLAUSIBILITY_MIN_C..=SETPOINT_PLAUSIBILITY_MAX_C)
                    .contains(&setpoint_c))
        {
            return Err(HaresError::InvalidEquipmentParameter {
                equipment: equipment.to_string(),
                key: KEY_LOCAL_SETPOINT_C.to_string(),
                reason: format!(
                    "must be a finite Celsius setpoint within [{SETPOINT_PLAUSIBILITY_MIN_C}, \
                     {SETPOINT_PLAUSIBILITY_MAX_C}], got {setpoint_c}"
                ),
            });
        }
        let deadband_c = raw_number(config, KEY_DEADBAND_C, equipment)?.unwrap_or(1.0);
        validate_thermostat_band_c(ThermostatBandClass::Cycling, KEY_DEADBAND_C, deadband_c)
            .map_err(|err| HaresError::InvalidEquipmentParameter {
                equipment: equipment.to_string(),
                key: KEY_DEADBAND_C.to_string(),
                reason: err.to_string(),
            })?;
        let initial_on = raw_bool(config, KEY_INITIAL_ON, equipment)?.unwrap_or(false);

        self.rated_power_w = rated_power_w;
        self.radiant_fraction = radiant_fraction;
        self.local_setpoint_c = local_setpoint_c;
        self.deadband_c = deadband_c;
        self.thermostat_on = initial_on;
        self.load_fraction = 1.0;
        self.power_limit_w = None;
        self.mode_override = None;
        self.power_setpoint_override = None;
        self.operating_mode = OperatingMode::Off;
        self.last_electric_w = 0.0;
        self.last_reactive_var = 0.0;
        self.last_nominal_draw_w = None;

        self.zip = crate::config::resolve_zip(config);
        crate::config::validate_zip_sums(&self.zip, &self.descriptor.name)?;
        self.zip_pf_cache = PowerFactorCache::new(self.zip.pf);

        let zone = resolve_load_zone(config, &EndUse::PLUG_LOADS, true, env)?.ok_or_else(|| {
            HaresError::Equipment(format!(
                "{}: portable heater internal gains require a zone; set zone_id or choose \
                 an instance name that resolves to a dwelling zone",
                config.name
            ))
        })?;
        self.descriptor.zone = Some(zone);
        self.ports.clear();
        self.ports.push(PortDeclaration::electrical());
        self.ports.push(PortDeclaration::thermal(zone));
        self.telemetry = default_telemetry();
        self.core_output = zero_core_output(OperatingMode::Off);
        Ok(())
    }

    /// Evaluates the local thermostat's symmetric hysteresis latch against
    /// the current zone temperature. Idempotent for a fixed temperature.
    fn advance_thermostat(&mut self, env: &EnvironmentState) -> crate::Result<()> {
        let Some(setpoint_c) = self.local_setpoint_c else {
            return Ok(());
        };
        let Some(zone_id) = self.descriptor.zone else {
            return Ok(());
        };
        let zone = env
            .zones
            .iter()
            .find(|zone| zone.id == zone_id)
            .ok_or_else(|| {
                HaresError::Equipment(format!(
                    "{}: zone {} is not in this step's environment",
                    self.descriptor.name, zone_id.0
                ))
            })?;
        if !zone.temperature_c.is_finite() {
            return Err(HaresError::Equipment(format!(
                "{}: zone {} temperature is not finite",
                self.descriptor.name, zone_id.0
            )));
        }
        let half_band_c = self.deadband_c * 0.5;
        if self.thermostat_on {
            if zone.temperature_c >= setpoint_c + half_band_c {
                self.thermostat_on = false;
            }
        } else if zone.temperature_c < setpoint_c - half_band_c {
            self.thermostat_on = true;
        }
        Ok(())
    }

    /// The step's un-scaled base draw and whether it is a voltage-invariant
    /// commanded setpoint. Precedence: dead bus or space-heating unavailable
    /// period (`Power Outage` / `No Space Heating`), sticky Off, one-shot
    /// `PowerSetpoint`, sticky `ModeOverride(Heating | On)`, local
    /// thermostat or `initial_on`.
    fn control_base_power(&self, env: &EnvironmentState) -> (f64, bool) {
        if !env.grid.bus_energized(self.electrical_bus_id())
            || env.unavailable_periods.zeroes_space_heating()
        {
            return (0.0, true);
        }
        if self.mode_override == Some(OperatingMode::Off) {
            return (0.0, true);
        }
        if let Some(command_w) = self.power_setpoint_override {
            let limit_w = self.power_limit_w.unwrap_or(f64::INFINITY);
            let base_w = command_w.min(self.rated_power_w).min(limit_w);
            return (base_w.max(0.0), true);
        }
        if matches!(
            self.mode_override,
            Some(OperatingMode::Heating | OperatingMode::On)
        ) || self.thermostat_on
        {
            let mut base_w = self.rated_power_w * self.load_fraction;
            if let Some(limit_w) = self.power_limit_w {
                base_w = base_w.min(limit_w);
            }
            return (base_w.max(0.0), false);
        }
        (0.0, true)
    }

    fn operating_mode_for(&self, env: &EnvironmentState) -> OperatingMode {
        let (base_w, _) = self.control_base_power(env);
        if base_w > 0.0 && env.grid.bus_energized(self.electrical_bus_id()) {
            OperatingMode::Heating
        } else {
            OperatingMode::Off
        }
    }
}

impl Equipment for PortableHeater {
    fn writes_only_declared_ports(&self) -> bool {
        true
    }

    fn descriptor(&self) -> &EquipmentDescriptor {
        &self.descriptor
    }

    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        vec![
            hares_types::ResolvedParameter::new(
                KEY_RATED_POWER_W,
                self.rated_power_w,
                hares_types::Unit::Watt,
            ),
            hares_types::ResolvedParameter::new(
                KEY_RADIANT_FRACTION,
                self.radiant_fraction,
                hares_types::Unit::Dimensionless,
            ),
        ]
    }

    fn rename(&mut self, name: String) {
        self.descriptor.name = name;
    }

    fn set_equipment_id(&mut self, id: EquipmentId) -> crate::Result<()> {
        crate::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
    }

    fn ports(&self) -> &[PortDeclaration] {
        &self.ports
    }

    fn init(&mut self, config: &EquipmentConfig, env: &EnvironmentState) -> crate::Result<()> {
        self.init_from_config(config, env)?;
        crate::config::stamp_electrical_bus(&mut self.ports, config)?;
        Ok(())
    }

    fn update_control(&mut self, env: &EnvironmentState) -> OperatingMode {
        if let Err(err) = self.advance_thermostat(env) {
            tracing::warn!(
                equipment = %self.descriptor.name,
                error = %err,
                "portable heater thermostat evaluation failed"
            );
            self.operating_mode = OperatingMode::Off;
            return OperatingMode::Off;
        }
        let mode = self.operating_mode_for(env);
        self.operating_mode = mode;
        mode
    }

    fn step(
        &mut self,
        env: &EnvironmentState,
        _dt: Duration,
        ports: &mut PortSlots,
    ) -> std::result::Result<(), HaresError> {
        self.advance_thermostat(env)?;
        let bus_id = self.electrical_bus_id();
        let voltage_pu = env.grid.bus_voltage_pu(bus_id);
        let (base_w, voltage_invariant) = self.control_base_power(env);
        let full_electric_w = if base_w > 0.0 {
            if voltage_invariant {
                base_w
            } else {
                base_w * self.zip.deep_sag_real_multiplier(voltage_pu)
            }
        } else {
            0.0
        };
        let full_reactive_var = if full_electric_w > 0.0 {
            self.zip
                .reactive_var_cached(&self.zip_pf_cache, full_electric_w, voltage_pu)
        } else {
            0.0
        };
        let availability = BusAvailability::of(&env.grid, bus_id);
        let switchover_unserved_w = availability.unserved(full_electric_w);
        let electric_w = availability.served(full_electric_w);
        let reactive_var = availability.served(full_reactive_var);
        let mode = if electric_w > 0.0 {
            OperatingMode::Heating
        } else {
            OperatingMode::Off
        };

        if electric_w > 0.0 {
            ports.accumulate(&PortContribution::Electrical {
                active_power_w: electric_w,
                reactive_power_var: reactive_var,
                bus_id,
                switchover_unserved_w,
            })?;
        }
        if let Some(zone) = self.descriptor.zone
            && electric_w > 0.0
        {
            let radiant_w = electric_w * self.radiant_fraction;
            let convective_w = electric_w - radiant_w;
            ports.accumulate(&PortContribution::Thermal {
                zone,
                sensible_gain_w: convective_w,
                radiant_gain_w: radiant_w,
                latent_gain_w: 0.0,
                category: ThermalCategory::InternalGain,
            })?;
        }

        self.power_setpoint_override = None;
        self.operating_mode = mode;
        self.last_electric_w = electric_w;
        self.last_reactive_var = reactive_var;
        self.last_nominal_draw_w =
            (voltage_invariant && base_w > 0.0 && electric_w > 0.0).then_some(base_w);
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.electric_kw,
            tk::ELECTRIC_KW,
            electric_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.reactive_power_kvar,
            tk::REACTIVE_POWER_KVAR,
            reactive_var,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.total_sensible_gain_w,
            tk::TOTAL_SENSIBLE_GAIN_W,
            electric_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.latent_gain_w,
            tk::LATENT_GAIN_W,
            0.0,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.operating_mode,
            tk::OPERATING_MODE,
            mode.as_code(),
        );
        self.core_output = core_output_for(electric_w, reactive_var, mode);
        Ok(())
    }

    fn telemetry(&self) -> &Telemetry {
        &self.telemetry
    }

    fn core_output(&self) -> &CoreOutput {
        &self.core_output
    }

    fn resolved_zip(&self) -> Option<ResolvedZip> {
        Some(self.zip)
    }

    fn nominal_electric_draw_w(&self) -> Option<f64> {
        self.last_nominal_draw_w
    }

    fn checkpoint_version() -> u32 {
        PORTABLE_HEATER_CHECKPOINT_VERSION
    }

    fn save_state(&self) -> crate::Result<Vec<u8>> {
        try_save_versioned(
            &PortableHeaterState {
                thermostat_on: self.thermostat_on,
                load_fraction: self.load_fraction,
                power_limit_w: self.power_limit_w,
                mode_override: self.mode_override,
                power_setpoint_override: self.power_setpoint_override,
                operating_mode: self.operating_mode,
                last_electric_w: self.last_electric_w,
                last_reactive_var: self.last_reactive_var,
                last_nominal_draw_w: self.last_nominal_draw_w,
            },
            Self::checkpoint_version(),
            "PortableHeater",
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
        crate::serial::rollback_core_snapshot(
            state,
            "PortableHeater",
            self.descriptor().id,
            |snap| {
                snap.extra_none("PortableHeater", self.descriptor().id)?;
                self.load_state(&snap.checkpoint)?;
                self.telemetry.clone_from(&snap.telemetry);
                self.core_output.clone_from(&snap.core_output);
                Ok(())
            },
        )
    }

    fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
        let decoded: PortableHeaterState = load_versioned(
            state,
            Self::checkpoint_version(),
            "PortableHeater",
            self.descriptor().id,
        )?;
        let owner = self.descriptor.name.as_str();
        if !decoded.load_fraction.is_finite() || !(0.0..=1.0).contains(&decoded.load_fraction) {
            return Err(HaresError::Equipment(format!(
                "{owner}: PortableHeater checkpoint load_fraction {} is not a finite \
                 fraction in [0, 1]",
                decoded.load_fraction
            )));
        }
        if decoded
            .power_limit_w
            .is_some_and(|limit_w| !limit_w.is_finite() || limit_w < 0.0)
        {
            return Err(HaresError::Equipment(format!(
                "{owner}: PortableHeater checkpoint power_limit_w {:?} is not a finite \
                 non-negative power",
                decoded.power_limit_w
            )));
        }
        if decoded
            .power_setpoint_override
            .is_some_and(|power_w| !power_w.is_finite() || power_w < 0.0)
        {
            return Err(HaresError::Equipment(format!(
                "{owner}: PortableHeater checkpoint power_setpoint_override {:?} is not a \
                 finite non-negative power",
                decoded.power_setpoint_override
            )));
        }
        if let Some(mode) = decoded.mode_override
            && !matches!(
                mode,
                OperatingMode::Off | OperatingMode::Heating | OperatingMode::On
            )
        {
            return Err(HaresError::Equipment(format!(
                "{owner}: PortableHeater checkpoint mode_override {mode:?} is not one of \
                 Off, Heating, or On"
            )));
        }
        if !matches!(
            decoded.operating_mode,
            OperatingMode::Off | OperatingMode::Heating
        ) {
            return Err(HaresError::Equipment(format!(
                "{owner}: PortableHeater checkpoint operating_mode {:?} is not Off or Heating",
                decoded.operating_mode
            )));
        }
        if !decoded.last_electric_w.is_finite() || decoded.last_electric_w < 0.0 {
            return Err(HaresError::Equipment(format!(
                "{owner}: PortableHeater checkpoint last_electric_w {} is not a finite \
                 non-negative power",
                decoded.last_electric_w
            )));
        }
        if !decoded.last_reactive_var.is_finite() {
            return Err(HaresError::Equipment(format!(
                "{owner}: PortableHeater checkpoint last_reactive_var {} is not finite",
                decoded.last_reactive_var
            )));
        }
        if decoded
            .last_nominal_draw_w
            .is_some_and(|power_w| !power_w.is_finite() || power_w <= 0.0)
        {
            return Err(HaresError::Equipment(format!(
                "{owner}: PortableHeater checkpoint last_nominal_draw_w {:?} is not a finite \
                 positive power",
                decoded.last_nominal_draw_w
            )));
        }
        let mode_matches_power = match decoded.operating_mode {
            OperatingMode::Off => decoded.last_electric_w == 0.0,
            OperatingMode::Heating => decoded.last_electric_w > 0.0,
            _ => false,
        };
        if !mode_matches_power {
            return Err(HaresError::Equipment(format!(
                "{owner}: PortableHeater checkpoint operating_mode {:?} contradicts \
                 last_electric_w {}",
                decoded.operating_mode, decoded.last_electric_w
            )));
        }
        if decoded.operating_mode == OperatingMode::Off && decoded.last_reactive_var != 0.0 {
            return Err(HaresError::Equipment(format!(
                "{owner}: PortableHeater checkpoint operating_mode Off contradicts \
                 last_reactive_var {}",
                decoded.last_reactive_var
            )));
        }

        self.thermostat_on = decoded.thermostat_on;
        self.load_fraction = decoded.load_fraction;
        self.power_limit_w = decoded.power_limit_w;
        self.mode_override = decoded.mode_override;
        self.power_setpoint_override = decoded.power_setpoint_override;
        self.operating_mode = decoded.operating_mode;
        self.last_electric_w = decoded.last_electric_w;
        self.last_reactive_var = decoded.last_reactive_var;
        self.last_nominal_draw_w = decoded.last_nominal_draw_w;
        self.telemetry.insert(tk::ELECTRIC_KW, self.last_electric_w);
        self.telemetry
            .insert(tk::REACTIVE_POWER_KVAR, self.last_reactive_var);
        self.telemetry
            .insert(tk::TOTAL_SENSIBLE_GAIN_W, self.last_electric_w);
        self.telemetry.insert(tk::LATENT_GAIN_W, 0.0);
        self.telemetry
            .insert(tk::OPERATING_MODE, self.operating_mode.as_code());
        self.core_output = core_output_for(
            self.last_electric_w,
            self.last_reactive_var,
            self.operating_mode,
        );
        Ok(())
    }

    fn validate_signal(&self, signal: &ControlSignal) -> crate::Result<()> {
        crate::validate_equipment_signal(self, signal)?;
        if let ControlSignal::ModeOverride { mode } = signal {
            validate_mode_override(*mode)?;
        }
        Ok(())
    }

    fn apply_signal(&mut self, signal: &ControlSignal) -> crate::Result<()> {
        match signal {
            ControlSignal::LoadFraction { fraction } => {
                if !fraction.is_finite() {
                    return Err(HaresError::Control(
                        "PortableHeater LoadFraction must be finite".to_string(),
                    ));
                }
                self.load_fraction = fraction.clamp(0.0, 1.0);
                Ok(())
            }
            ControlSignal::PowerLimit { max_power_w, .. } => {
                if !max_power_w.is_finite() || *max_power_w < 0.0 {
                    return Err(HaresError::Control(
                        "PortableHeater PowerLimit max_power_w must be finite and >= 0".to_string(),
                    ));
                }
                self.power_limit_w = Some(*max_power_w);
                Ok(())
            }
            ControlSignal::PowerSetpoint { active_power_w, .. } => {
                if !active_power_w.is_finite() {
                    return Err(HaresError::Control(
                        "PortableHeater PowerSetpoint active_power_w must be finite".to_string(),
                    ));
                }
                self.power_setpoint_override = Some(active_power_w.max(0.0));
                Ok(())
            }
            ControlSignal::ModeOverride { mode } => {
                validate_mode_override(*mode)?;
                self.mode_override = Some(*mode);
                Ok(())
            }
            ControlSignal::ModeOverrideRelease => {
                self.mode_override = None;
                Ok(())
            }
            _ => Err(HaresError::Control(format!(
                "PortableHeater does not accept control signal: {signal:?}"
            ))),
        }
    }
}

pub fn register_with_registry(registry: &mut EquipmentRegistry) {
    registry.register(
        "Portable Heater",
        Box::new(|config| Box::new(PortableHeater::new(config))),
    );
}

fn validate_mode_override(mode: OperatingMode) -> crate::Result<()> {
    if !matches!(
        mode,
        OperatingMode::Off | OperatingMode::Heating | OperatingMode::On
    ) {
        return Err(HaresError::Control(format!(
            "PortableHeater ModeOverride accepts Off, Heating, or On, got {mode:?}"
        )));
    }
    Ok(())
}

fn raw_number(config: &EquipmentConfig, key: &str, equipment: &str) -> crate::Result<Option<f64>> {
    match config.raw_value(key, ParamKind::Number) {
        None => Ok(None),
        Some(ConfigValue::Float(value)) => Ok(Some(*value)),
        Some(other) => Err(HaresError::InvalidEquipmentParameter {
            equipment: equipment.to_string(),
            key: key.to_string(),
            reason: format!("must be a number, got {other}"),
        }),
    }
}

fn raw_bool(config: &EquipmentConfig, key: &str, equipment: &str) -> crate::Result<Option<bool>> {
    match config.raw_value(key, ParamKind::Bool) {
        None => Ok(None),
        Some(ConfigValue::Bool(value)) => Ok(Some(*value)),
        Some(other) => Err(HaresError::InvalidEquipmentParameter {
            equipment: equipment.to_string(),
            key: key.to_string(),
            reason: format!("must be true or false, got {other}"),
        }),
    }
}

fn default_telemetry() -> Telemetry {
    let mut telemetry = Telemetry::with_capacity(5);
    telemetry.insert(tk::ELECTRIC_KW, 0.0);
    telemetry.insert(tk::REACTIVE_POWER_KVAR, 0.0);
    telemetry.insert(tk::TOTAL_SENSIBLE_GAIN_W, 0.0);
    telemetry.insert(tk::LATENT_GAIN_W, 0.0);
    telemetry.insert(tk::OPERATING_MODE, 0.0);
    telemetry
}

fn portable_heater_telemetry_fields() -> Vec<TelemetryField> {
    vec![
        TelemetryField::power_kw(tk::ELECTRIC_KW, "ZIP-adjusted active electrical power draw"),
        TelemetryField::power_kvar(
            tk::REACTIVE_POWER_KVAR,
            "ZIP-adjusted reactive electrical power",
        ),
        TelemetryField::power_w(
            tk::TOTAL_SENSIBLE_GAIN_W,
            "Total sensible thermal gain (convective + radiant) to assigned zone",
        ),
        TelemetryField::power_w(tk::LATENT_GAIN_W, "Latent thermal gain to assigned zone"),
        TelemetryField::code_code(
            tk::OPERATING_MODE,
            hares_types::MODE_LABELS,
            "Operating mode code: 0=Off, 1=Heating",
        ),
    ]
}

fn zero_core_output(mode: OperatingMode) -> CoreOutput {
    core_output_for(0.0, 0.0, mode)
}

fn core_output_for(electric_w: f64, reactive_var: f64, mode: OperatingMode) -> CoreOutput {
    CoreOutput {
        flows: CoreFlows {
            electric_w: Some(ElectricPower::Consumption(electric_w)),
            reactive_power_var: Some(reactive_var),
            fuel_w: None,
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
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::Duration;

    use chrono::{FixedOffset, TimeZone};
    use hares_types::{
        ControlCapabilities, CoreCapabilities, EndUse, EnvironmentState, ExecutionStage,
        OperatingMode, PortSlots, ThermalCategory, ZoneId, ZoneState, telemetry_keys as tk,
    };

    use super::{
        KEY_DEADBAND_C, KEY_INITIAL_ON, KEY_LOCAL_SETPOINT_C, KEY_RADIANT_FRACTION,
        KEY_RATED_POWER_W, PortableHeater, PortableHeaterState,
    };
    use crate::config::ConfigValue;
    use crate::{
        ComponentRollback, Equipment, EquipmentConfig, load_versioned, try_save_versioned,
    };

    fn base_config(floats: &[(&str, f64)], bools: &[(&str, bool)]) -> EquipmentConfig {
        let mut raw: HashMap<String, ConfigValue> = HashMap::new();
        raw.insert("zone_id".to_string(), ConfigValue::Float(1.0));
        raw.insert(KEY_RATED_POWER_W.to_string(), ConfigValue::Float(1500.0));
        for &(key, value) in floats {
            raw.insert(key.to_string(), ConfigValue::Float(value));
        }
        for &(key, value) in bools {
            raw.insert(key.to_string(), ConfigValue::Bool(value));
        }
        EquipmentConfig::raw("Portable".to_string(), "Portable Heater".to_string(), raw)
    }

    fn env_with(zone_temp_c: f64, voltage_pu: f64) -> EnvironmentState {
        EnvironmentState {
            zones: vec![ZoneState::new(ZoneId(1), zone_temp_c, 0.008, 200.0)],
            weather: hares_types::WeatherState::default(),
            grid: hares_types::GridState {
                voltage_pu,
                frequency_hz: 60.0,
                nominal_frequency_hz: 60.0,
                island_bus_voltage_pu: None,
                main_energized_fraction: 1.0,
                sub_buses: Vec::new(),
            },
            domains: hares_types::DomainSlots::default(),
            schedule_row: Some(0),
            unavailable_periods: hares_types::UnavailablePeriodState::default(),
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            equipment_telemetry: HashMap::new(),
            equipment_core: HashMap::new(),
            dst_offset_secs: 0,
            current_time: FixedOffset::east_opt(0)
                .expect("UTC offset")
                .with_ymd_and_hms(2026, 1, 15, 12, 0, 0)
                .single()
                .expect("valid timestamp"),
            time_res: chrono::Duration::minutes(1),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    fn default_env() -> EnvironmentState {
        env_with(21.0, 1.0)
    }

    fn initialize(config: &EquipmentConfig) -> PortableHeater {
        let mut heater = PortableHeater::new(config.clone());
        heater
            .init(config, &default_env())
            .expect("portable heater initializes");
        heater
    }

    fn step_into(heater: &mut PortableHeater, env: &EnvironmentState) -> PortSlots {
        let mut ports = PortSlots::from_declarations(heater.ports());
        heater.update_control(env);
        heater
            .step(env, Duration::from_secs(60), &mut ports)
            .expect("portable heater step succeeds");
        ports
    }

    fn electric_port_w(ports: &PortSlots) -> f64 {
        ports.electrical.load_power_w
    }

    fn thermal_gain_w(ports: &PortSlots) -> (f64, f64, f64) {
        let zone = ports
            .thermal
            .iter()
            .find(|acc| acc.zone == ZoneId(1))
            .expect("zone 1 thermal accumulator");
        (
            zone.sensible_gain_w,
            zone.radiant_gain_w,
            zone.latent_gain_w,
        )
    }

    #[test]
    fn descriptor_and_zip_row_match_the_contract() {
        let config = base_config(&[], &[]);
        let heater = initialize(&config);
        let desc = heater.descriptor();
        assert_eq!(desc.equipment_type.as_ref(), "Portable Heater");
        assert_eq!(desc.end_use, EndUse::PLUG_LOADS);
        assert_eq!(desc.stage, ExecutionStage::Independent);
        assert_eq!(
            desc.core_capabilities,
            CoreCapabilities::ELECTRIC | CoreCapabilities::REACTIVE | CoreCapabilities::HAS_MODE
        );
        assert!(!desc.core_capabilities.contains(CoreCapabilities::THERMAL));
        assert_eq!(
            desc.control_capabilities,
            ControlCapabilities::POWER_SETPOINT
                | ControlCapabilities::POWER_LIMIT
                | ControlCapabilities::LOAD_FRACTION
                | ControlCapabilities::MODE_OVERRIDE
        );
        assert!(
            !desc
                .control_capabilities
                .contains(ControlCapabilities::THERMAL_SETPOINT)
        );
        assert!(heater.thermostat_axes().is_none());
        assert!(heater.hvac_load_fraction().is_none());
        assert!(
            heater.usage_group().is_none(),
            "the portable heater does not accept UsageMultiplier, so it must not join \
             the @plug_loads reserved action group"
        );
        let zip = heater.resolved_zip().expect("resolved zip row");
        assert_eq!(zip.zp, 1.0);
        assert_eq!(zip.ip, 0.0);
        assert_eq!(zip.pp, 0.0);
        assert_eq!(zip.zq, 0.0);
        assert_eq!(zip.iq, 0.0);
        assert_eq!(zip.pq, 0.0);
        assert_eq!(zip.pf, 1.0);
        assert!(zip.real_power_zip_applies);
    }

    #[test]
    fn init_rejects_invalid_configuration_values() {
        let env = default_env();
        let cases: [(&str, f64); 8] = [
            (KEY_RATED_POWER_W, 0.0),
            (KEY_RATED_POWER_W, -100.0),
            (KEY_RATED_POWER_W, f64::NAN),
            (KEY_RATED_POWER_W, f64::INFINITY),
            (KEY_RADIANT_FRACTION, -0.1),
            (KEY_RADIANT_FRACTION, 1.1),
            (KEY_DEADBAND_C, 0.0),
            (KEY_LOCAL_SETPOINT_C, f64::NAN),
        ];
        for (key, value) in cases {
            let config = base_config(&[(key, value)], &[]);
            let mut heater = PortableHeater::new(config.clone());
            let err = heater
                .init(&config, &env)
                .expect_err("invalid config must fail");
            assert!(
                err.to_string().contains(key),
                "{key}={value}: error names key, got {err}"
            );
        }
        let mut raw = HashMap::new();
        raw.insert("zone_id".to_string(), ConfigValue::Float(1.0));
        let missing =
            EquipmentConfig::raw("Portable".to_string(), "Portable Heater".to_string(), raw);
        let mut heater = PortableHeater::new(missing.clone());
        let err = heater
            .init(&missing, &env)
            .expect_err("missing rated power must fail");
        assert!(err.to_string().contains(KEY_RATED_POWER_W), "{err}");
    }

    #[test]
    fn init_rejects_a_zone_less_internal_gain_heater() {
        let mut raw = HashMap::new();
        raw.insert(KEY_RATED_POWER_W.to_string(), ConfigValue::Float(1500.0));
        let config = EquipmentConfig::raw(
            "Outdoor Portable Heater".to_string(),
            "Portable Heater".to_string(),
            raw,
        );
        let mut heater = PortableHeater::new(config.clone());
        let err = heater
            .init(&config, &default_env())
            .expect_err("an internal-gain heater must have a zone for its heat");
        assert!(err.to_string().contains("zone"), "{err}");
    }

    #[test]
    fn unity_joule_heating_closure_across_radiant_fractions() {
        for radiant_fraction in [0.0, 0.25, 0.5, 0.75, 1.0] {
            let config = base_config(&[(KEY_RADIANT_FRACTION, radiant_fraction)], &[]);
            let mut heater = initialize(&config);
            heater
                .apply_control(&hares_types::ControlSignal::ModeOverride {
                    mode: OperatingMode::Heating,
                })
                .expect("mode override accepted");
            let ports = step_into(&mut heater, &default_env());
            let electric_w = electric_port_w(&ports);
            let (convective_w, radiant_w, latent_w) = thermal_gain_w(&ports);
            assert_eq!(electric_w, 1500.0);
            assert_eq!(latent_w, 0.0);
            assert_eq!(
                (convective_w + radiant_w).to_bits(),
                electric_w.to_bits(),
                "radiant_fraction={radiant_fraction}: closure must be exact"
            );
            assert_eq!(radiant_w.to_bits(), (1500.0 * radiant_fraction).to_bits());
            assert_eq!(
                convective_w.to_bits(),
                (1500.0 * (1.0 - radiant_fraction)).to_bits()
            );
            assert_eq!(
                heater.telemetry().get(tk::TOTAL_SENSIBLE_GAIN_W),
                Some(1500.0)
            );
            assert_eq!(heater.telemetry().get(tk::LATENT_GAIN_W), Some(0.0));
            assert_eq!(heater.telemetry().get(tk::REACTIVE_POWER_KVAR), Some(0.0));
            let co = heater.core_output();
            assert_eq!(
                co.flows.electric_w,
                Some(hares_types::ElectricPower::Consumption(1500.0))
            );
            assert_eq!(co.flows.reactive_power_var, Some(0.0));
            assert_eq!(co.flows.thermal_output_w, None);
            assert_eq!(co.state.operating_mode, Some(OperatingMode::Heating));
            let zone = ports.thermal[0];
            assert_eq!(
                zone.sensible_by_category[ThermalCategory::InternalGain.index()],
                convective_w
            );
            assert_eq!(
                zone.radiant_by_category[ThermalCategory::InternalGain.index()],
                radiant_w
            );
        }
    }

    #[test]
    fn unity_joule_heating_closure_holds_for_non_dyadic_splits() {
        for radiant_fraction in [0.1, 0.37, 0.63, 0.9] {
            let config = base_config(&[(KEY_RADIANT_FRACTION, radiant_fraction)], &[]);
            let mut heater = initialize(&config);
            heater
                .apply_control(&hares_types::ControlSignal::ModeOverride {
                    mode: OperatingMode::Heating,
                })
                .expect("mode override accepted");
            let ports = step_into(&mut heater, &env_with(21.0, 0.73));
            let electric_w = electric_port_w(&ports);
            let (convective_w, radiant_w, latent_w) = thermal_gain_w(&ports);
            assert_eq!(latent_w, 0.0);
            assert_eq!(
                (convective_w + radiant_w).to_bits(),
                electric_w.to_bits(),
                "radiant_fraction={radiant_fraction}: convective={convective_w}, \
                 radiant={radiant_w}, electric={electric_w}"
            );
        }
    }

    #[test]
    fn resistive_voltage_squared_scaling_and_voltage_invariant_setpoint() {
        let config = base_config(&[], &[]);
        let mut heater = initialize(&config);
        heater
            .apply_control(&hares_types::ControlSignal::ModeOverride {
                mode: OperatingMode::Heating,
            })
            .expect("mode override accepted");
        for voltage_pu in [1.0, 0.9, 0.5] {
            let ports = step_into(&mut heater, &env_with(21.0, voltage_pu));
            let expected = 1500.0 * voltage_pu * voltage_pu;
            assert_eq!(
                electric_port_w(&ports).to_bits(),
                expected.to_bits(),
                "rated draw at {voltage_pu} pu must be rated * V^2"
            );
            let (convective_w, radiant_w, _) = thermal_gain_w(&ports);
            assert_eq!(
                (convective_w + radiant_w).to_bits(),
                expected.to_bits(),
                "heat follows the voltage-scaled draw"
            );
            assert_eq!(ports.electrical.reactive_power_var, 0.0);
        }

        // One-shot PowerSetpoint is voltage-invariant (Rule R1).
        let mut setpoint_heater = initialize(&config);
        for voltage_pu in [1.0, 0.9, 0.5] {
            setpoint_heater
                .apply_control(&hares_types::ControlSignal::PowerSetpoint {
                    active_power_w: 900.0,
                    reactive_power_var: None,
                    min_soc: None,
                    max_soc: None,
                })
                .expect("setpoint accepted");
            let ports = step_into(&mut setpoint_heater, &env_with(21.0, voltage_pu));
            assert_eq!(
                electric_port_w(&ports),
                900.0,
                "PowerSetpoint commands exact watts at {voltage_pu} pu"
            );
            assert_eq!(thermal_gain_w(&ports).0, 900.0);
        }
    }

    #[test]
    fn dead_bus_zeros_draw_and_heat() {
        let config = base_config(&[], &[(KEY_INITIAL_ON, true)]);
        let mut heater = initialize(&config);
        let ports = step_into(&mut heater, &env_with(21.0, 0.0));
        assert_eq!(electric_port_w(&ports), 0.0);
        assert_eq!(thermal_gain_w(&ports), (0.0, 0.0, 0.0));
        assert_eq!(
            heater.core_output().state.operating_mode,
            Some(OperatingMode::Off)
        );
        assert_eq!(heater.telemetry().get(tk::ELECTRIC_KW), Some(0.0));
    }

    #[test]
    fn power_setpoint_clamps_to_rated_and_zeroes_on_a_dead_bus() {
        let config = base_config(&[], &[]);
        let over_rated_w = 5_000.0;

        let mut nominal = initialize(&config);
        nominal
            .apply_control(&hares_types::ControlSignal::PowerSetpoint {
                active_power_w: over_rated_w,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .expect("setpoint accepted");
        let ports = step_into(&mut nominal, &env_with(21.0, 1.0));
        assert_eq!(
            electric_port_w(&ports),
            1500.0,
            "a PowerSetpoint above rated power clamps to the rated draw"
        );
        let (convective_w, radiant_w, _) = thermal_gain_w(&ports);
        assert_eq!(convective_w + radiant_w, 1500.0);

        let mut dead = initialize(&config);
        dead.apply_control(&hares_types::ControlSignal::PowerSetpoint {
            active_power_w: 1500.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .expect("setpoint accepted");
        let ports = step_into(&mut dead, &env_with(21.0, 0.0));
        assert_eq!(
            electric_port_w(&ports),
            0.0,
            "a PowerSetpoint on a dead bus draws nothing"
        );
        assert_eq!(thermal_gain_w(&ports), (0.0, 0.0, 0.0));
        assert_eq!(
            dead.core_output().state.operating_mode,
            Some(OperatingMode::Off)
        );
        assert_eq!(dead.telemetry().get(tk::ELECTRIC_KW), Some(0.0));
    }

    #[test]
    fn control_precedence_ladder() {
        let base = base_config(&[], &[]);
        let mut idle = initialize(&base);
        let ports = step_into(&mut idle, &default_env());
        assert_eq!(electric_port_w(&ports), 0.0, "initial_on defaults false");

        let mut initially_on = initialize(&base_config(&[], &[(KEY_INITIAL_ON, true)]));
        let ports = step_into(&mut initially_on, &default_env());
        assert_eq!(electric_port_w(&ports), 1500.0);

        let mut heater = initialize(&base);
        heater
            .apply_control(&hares_types::ControlSignal::LoadFraction { fraction: 0.5 })
            .expect("load fraction accepted");
        heater
            .apply_control(&hares_types::ControlSignal::PowerLimit {
                max_power_w: 600.0,
                ramp_rate_w_per_s: Some(1.0),
            })
            .expect("power limit accepted");
        let ports = step_into(&mut heater, &default_env());
        assert_eq!(
            electric_port_w(&ports),
            0.0,
            "load fraction and limit alone do not turn an off heater on"
        );

        // ModeOverride(Heating) applies load_fraction and immediate
        // PowerLimit without ramp delay; sticky across steps.
        heater
            .apply_control(&hares_types::ControlSignal::ModeOverride {
                mode: OperatingMode::Heating,
            })
            .expect("heating override accepted");
        let ports = step_into(&mut heater, &default_env());
        // 1500 * 0.5 = 750, capped by 600.
        assert_eq!(electric_port_w(&ports), 600.0);
        let ports = step_into(&mut heater, &default_env());
        assert_eq!(
            electric_port_w(&ports),
            600.0,
            "override and limit are sticky"
        );

        // PowerSetpoint overrides LoadFraction and ModeOverride, capped by
        // rated and current PowerLimit, and is one-shot.
        heater
            .apply_control(&hares_types::ControlSignal::PowerSetpoint {
                active_power_w: 1_000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .expect("setpoint accepted");
        let ports = step_into(&mut heater, &default_env());
        assert_eq!(electric_port_w(&ports), 600.0);
        let ports = step_into(&mut heater, &default_env());
        assert_eq!(
            electric_port_w(&ports),
            600.0,
            "after the one-shot step the sticky override path resumes"
        );

        // ModeOverride(Off) wins over the one-shot PowerSetpoint.
        heater
            .apply_control(&hares_types::ControlSignal::PowerSetpoint {
                active_power_w: 1_200.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .expect("setpoint accepted");
        heater
            .apply_control(&hares_types::ControlSignal::ModeOverride {
                mode: OperatingMode::Off,
            })
            .expect("off override accepted");
        let ports = step_into(&mut heater, &default_env());
        assert_eq!(electric_port_w(&ports), 0.0);
        heater
            .apply_control(&hares_types::ControlSignal::ModeOverrideRelease)
            .expect("release accepted");
        let ports = step_into(&mut heater, &default_env());
        assert_eq!(
            electric_port_w(&ports),
            0.0,
            "release clears the Off override and returns to the underlying idle control"
        );

        // Both On and Heating modes activate the element.
        for mode in [OperatingMode::On, OperatingMode::Heating] {
            heater
                .apply_control(&hares_types::ControlSignal::ModeOverride { mode })
                .expect("mode accepted");
            let ports = step_into(&mut heater, &default_env());
            assert_eq!(electric_port_w(&ports), 600.0);
        }
        let standby = hares_types::ControlSignal::ModeOverride {
            mode: OperatingMode::Standby,
        };
        heater
            .validate_signal(&standby)
            .expect_err("pre-flight validation rejects Standby without applying it");
        heater
            .apply_control(&standby)
            .expect_err("Standby mode is not accepted");
    }

    #[test]
    fn local_thermostat_hysteresis_and_release() {
        let config = base_config(
            &[
                (KEY_LOCAL_SETPOINT_C, 20.0),
                (KEY_DEADBAND_C, 2.0),
                (KEY_RADIANT_FRACTION, 0.0),
            ],
            &[],
        );
        let mut heater = initialize(&config);
        let power_at = |heater: &mut PortableHeater, temp: f64| {
            let ports = step_into(heater, &env_with(temp, 1.0));
            electric_port_w(&ports)
        };
        assert_eq!(power_at(&mut heater, 20.0), 0.0, "middle of band stays off");
        assert_eq!(
            power_at(&mut heater, 18.9),
            1500.0,
            "below lower edge turns on"
        );
        assert_eq!(power_at(&mut heater, 20.5), 1500.0, "inside band holds on");
        assert_eq!(power_at(&mut heater, 21.0), 0.0, "upper edge turns off");
        assert_eq!(power_at(&mut heater, 19.5), 0.0, "inside band holds off");
        assert_eq!(
            power_at(&mut heater, 18.99),
            1500.0,
            "below lower edge turns on"
        );

        heater
            .apply_control(&hares_types::ControlSignal::ModeOverride {
                mode: OperatingMode::Off,
            })
            .expect("off accepted");
        assert_eq!(power_at(&mut heater, 18.0), 0.0);
        heater
            .apply_control(&hares_types::ControlSignal::ModeOverrideRelease)
            .expect("release accepted");
        assert_eq!(
            power_at(&mut heater, 18.0),
            1500.0,
            "release returns to the local thermostat latch"
        );
    }

    #[test]
    fn load_fraction_and_power_limit_composition() {
        let config = base_config(&[], &[]);
        let mut heater = initialize(&config);
        heater
            .apply_control(&hares_types::ControlSignal::ModeOverride {
                mode: OperatingMode::On,
            })
            .expect("on accepted");
        heater
            .apply_control(&hares_types::ControlSignal::LoadFraction { fraction: 0.8 })
            .expect("fraction accepted");
        let ports = step_into(&mut heater, &default_env());
        assert_eq!(electric_port_w(&ports), 1200.0);

        heater
            .apply_control(&hares_types::ControlSignal::PowerLimit {
                max_power_w: 500.0,
                ramp_rate_w_per_s: None,
            })
            .expect("limit accepted");
        let ports = step_into(&mut heater, &default_env());
        assert_eq!(electric_port_w(&ports), 500.0);

        heater
            .apply_control(&hares_types::ControlSignal::PowerSetpoint {
                active_power_w: 2000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .expect("setpoint accepted");
        let ports = step_into(&mut heater, &default_env());
        assert_eq!(
            electric_port_w(&ports),
            500.0,
            "setpoint capped by the immediate power limit"
        );
    }

    #[test]
    fn checkpoint_round_trip_preserves_sticky_state_and_outputs() {
        let config = base_config(&[(KEY_LOCAL_SETPOINT_C, 20.0)], &[]);
        let mut heater = initialize(&config);
        let mut env = env_with(18.0, 1.0);
        // Turn the thermostat latch on, then set sticky controls and a
        // pending one-shot setpoint before the checkpoint.
        heater.update_control(&env);
        heater
            .apply_control(&hares_types::ControlSignal::LoadFraction { fraction: 0.75 })
            .expect("fraction accepted");
        heater
            .apply_control(&hares_types::ControlSignal::PowerLimit {
                max_power_w: 1000.0,
                ramp_rate_w_per_s: None,
            })
            .expect("limit accepted");
        heater
            .apply_control(&hares_types::ControlSignal::PowerSetpoint {
                active_power_w: 800.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .expect("setpoint accepted");
        let ports = step_into(&mut heater, &env);
        assert_eq!(electric_port_w(&ports), 800.0);
        let saved = heater.save_state().expect("state saves");

        let mut restored = initialize(&config);
        restored.load_state(&saved).expect("state loads");
        assert_eq!(restored.telemetry().get(tk::ELECTRIC_KW), Some(800.0));
        assert_eq!(
            restored.core_output().state.operating_mode,
            Some(OperatingMode::Heating)
        );
        assert_eq!(restored.save_state().expect("resave"), saved);

        // Continue both with the same env and compare bitwise. The zone is
        // inside the thermostat band, so the preserved latch stays on and
        // the sticky load fraction and power limit compose to 1000 W.
        env.zones[0].temperature_c = 19.5;
        let expected = step_into(&mut heater, &env);
        let actual = step_into(&mut restored, &env);
        assert_eq!(electric_port_w(&actual), 1000.0);
        assert_eq!(electric_port_w(&actual), electric_port_w(&expected));
        assert_eq!(thermal_gain_w(&actual), thermal_gain_w(&expected));
        assert_eq!(
            restored.save_state().expect("resave"),
            heater.save_state().expect("resave")
        );
    }

    #[test]
    fn checkpoint_restores_pending_setpoint_and_mode_override() {
        let config = base_config(&[], &[]);
        let mut heater = initialize(&config);
        heater
            .apply_control(&hares_types::ControlSignal::ModeOverride {
                mode: OperatingMode::On,
            })
            .expect("mode override accepted");
        heater
            .apply_control(&hares_types::ControlSignal::LoadFraction { fraction: 0.75 })
            .expect("load fraction accepted");
        heater
            .apply_control(&hares_types::ControlSignal::PowerLimit {
                max_power_w: 1000.0,
                ramp_rate_w_per_s: None,
            })
            .expect("power limit accepted");
        heater
            .apply_control(&hares_types::ControlSignal::PowerSetpoint {
                active_power_w: 800.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .expect("power setpoint accepted");
        let saved = heater
            .save_state()
            .expect("state saves before the setpoint step");

        let mut restored = initialize(&config);
        restored.load_state(&saved).expect("state loads");
        let expected = step_into(&mut heater, &default_env());
        let actual = step_into(&mut restored, &default_env());
        assert_eq!(electric_port_w(&actual), 800.0);
        assert_eq!(electric_port_w(&actual), electric_port_w(&expected));

        let expected = step_into(&mut heater, &default_env());
        let actual = step_into(&mut restored, &default_env());
        assert_eq!(
            electric_port_w(&actual),
            1000.0,
            "the one-shot setpoint is consumed, then the restored sticky controls resume"
        );
        assert_eq!(electric_port_w(&actual), electric_port_w(&expected));
        assert_eq!(
            restored.save_state().expect("restored state resaves"),
            heater.save_state().expect("continuous state resaves")
        );
    }

    #[test]
    fn checkpoint_rejects_wrong_version_and_malformed_state() {
        let config = base_config(&[], &[]);
        let mut heater = initialize(&config);
        let env = default_env();
        heater.update_control(&env);
        let saved = heater.save_state().expect("state saves");

        let mut wrong_version = saved.clone();
        wrong_version[..4].copy_from_slice(&2u32.to_le_bytes());
        let err = heater
            .load_state(&wrong_version)
            .expect_err("wrong version rejected");
        assert!(err.to_string().contains("version mismatch"), "{err}");
        assert_eq!(heater.save_state().expect("state unchanged"), saved);

        let truncated = &saved[..2];
        heater
            .load_state(truncated)
            .expect_err("truncated blob rejected");
        assert_eq!(heater.save_state().expect("state unchanged"), saved);

        let mut corrupted = saved.clone();
        let last = corrupted.len() - 1;
        corrupted[last] ^= 0xff;
        heater
            .load_state(&corrupted)
            .expect_err("corrupted blob rejected");
        assert_eq!(heater.save_state().expect("state unchanged"), saved);

        let invalid = PortableHeaterState {
            thermostat_on: false,
            load_fraction: 1.5,
            power_limit_w: None,
            mode_override: None,
            power_setpoint_override: None,
            operating_mode: OperatingMode::Off,
            last_electric_w: 0.0,
            last_reactive_var: 0.0,
            last_nominal_draw_w: None,
        };
        let invalid_blob = try_save_versioned(&invalid, 1, "PortableHeater").expect("blob builds");
        let err = heater
            .load_state(&invalid_blob)
            .expect_err("invalid field rejected");
        assert!(err.to_string().contains("load_fraction"), "{err}");

        let mismatched = PortableHeaterState {
            thermostat_on: false,
            load_fraction: 1.0,
            power_limit_w: None,
            mode_override: None,
            power_setpoint_override: None,
            operating_mode: OperatingMode::Heating,
            last_electric_w: 0.0,
            last_reactive_var: 0.0,
            last_nominal_draw_w: None,
        };
        let mismatched_blob =
            try_save_versioned(&mismatched, 1, "PortableHeater").expect("blob builds");
        let err = heater
            .load_state(&mismatched_blob)
            .expect_err("mode/power mismatch rejected");
        assert!(err.to_string().contains("contradicts"), "{err}");

        let reactive_idle = PortableHeaterState {
            thermostat_on: false,
            load_fraction: 1.0,
            power_limit_w: None,
            mode_override: None,
            power_setpoint_override: None,
            operating_mode: OperatingMode::Off,
            last_electric_w: 0.0,
            last_reactive_var: 25.0,
            last_nominal_draw_w: None,
        };
        let reactive_idle_blob =
            try_save_versioned(&reactive_idle, 1, "PortableHeater").expect("blob builds");
        let err = heater
            .load_state(&reactive_idle_blob)
            .expect_err("an idle heater cannot publish a reactive flow");
        assert!(err.to_string().contains("reactive"), "{err}");
        assert_eq!(heater.save_state().expect("state unchanged"), saved);

        // The real struct is also loadable by load_versioned with the
        // expected version.
        let decoded: PortableHeaterState =
            load_versioned(&saved, 1, "PortableHeater", heater.descriptor().id)
                .expect("valid blob decodes");
        assert_eq!(decoded.operating_mode, OperatingMode::Off);
    }

    #[test]
    fn rollback_restores_state_outputs_and_telemetry() {
        let config = base_config(&[], &[]);
        let mut heater = initialize(&config);
        let env = default_env();
        heater
            .apply_control(&hares_types::ControlSignal::ModeOverride {
                mode: OperatingMode::On,
            })
            .expect("on accepted");
        let _ = step_into(&mut heater, &env);
        let saved = heater.save_rollback_state().expect("rollback saved");
        let before_state = heater.save_state().expect("state saves");
        let before_core = heater.core_output().clone();
        let before_telemetry = heater.telemetry().clone();

        heater
            .apply_control(&hares_types::ControlSignal::PowerSetpoint {
                active_power_w: 250.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .expect("setpoint accepted");
        let _ = step_into(&mut heater, &env);
        assert_eq!(heater.telemetry().get(tk::ELECTRIC_KW), Some(250.0));

        assert!(matches!(
            heater.rollback_state(&saved),
            ComponentRollback::Restored
        ));
        assert_eq!(heater.save_state().expect("state"), before_state);
        assert_eq!(heater.core_output(), &before_core);
        assert_eq!(heater.telemetry(), &before_telemetry);
    }

    #[test]
    fn steady_state_step_allocates_nothing() {
        let config = base_config(&[(KEY_LOCAL_SETPOINT_C, 20.0)], &[(KEY_INITIAL_ON, true)]);
        let mut heater = initialize(&config);
        let mut env = env_with(18.0, 1.0);
        let mut ports = PortSlots::from_declarations(heater.ports());
        heater.update_control(&env);
        heater
            .step(&env, Duration::from_secs(60), &mut ports)
            .expect("warm step");
        ports.zero();
        let before = hares_types::alloc_count::thread_allocations()
            .expect("hares-equipment unit test binary installs the counting allocator");
        heater.update_control(&env);
        heater
            .step(&env, Duration::from_secs(60), &mut ports)
            .expect("measured step");
        let after = hares_types::alloc_count::thread_allocations()
            .expect("hares-equipment unit test binary installs the counting allocator");
        assert_eq!(
            after - before,
            0,
            "steady-state PortableHeater step allocated {} times",
            after - before
        );
        env.zones[0].temperature_c = 21.0;
        ports.zero();
        let before = hares_types::alloc_count::thread_allocations().unwrap();
        heater.update_control(&env);
        heater
            .step(&env, Duration::from_secs(60), &mut ports)
            .expect("measured off step");
        let after = hares_types::alloc_count::thread_allocations().unwrap();
        assert_eq!(after - before, 0, "off transition step allocated");
    }

    #[test]
    fn unavailable_periods_zero_portable_heater_output() {
        let step_with_periods = |periods: hares_types::UnavailablePeriodState| {
            let cfg = base_config(&[(KEY_RADIANT_FRACTION, 0.25)], &[(KEY_INITIAL_ON, true)]);
            let mut heater = initialize(&cfg);
            let mut env = default_env();
            let mut ports = PortSlots::from_declarations(heater.ports());
            heater.update_control(&env);
            heater
                .step(&env, Duration::from_secs(60), &mut ports)
                .expect("baseline step");
            let baseline_thermal = ports.thermal.first().expect("zone thermal accumulator");
            assert_eq!(
                (
                    heater.telemetry().get(tk::ELECTRIC_KW),
                    baseline_thermal.sensible_gain_w,
                    baseline_thermal.radiant_gain_w,
                    heater.telemetry().get(tk::OPERATING_MODE),
                ),
                (
                    Some(1500.0),
                    1125.0,
                    375.0,
                    Some(OperatingMode::Heating.as_code())
                ),
                "precondition: the heater publishes live electric and thermal output"
            );

            env.unavailable_periods = periods;
            ports.zero();
            heater.update_control(&env);
            heater
                .step(&env, Duration::from_secs(60), &mut ports)
                .expect("unavailable-period step");
            let thermal = ports.thermal.first().expect("zone thermal accumulator");
            (
                heater
                    .telemetry()
                    .get(tk::ELECTRIC_KW)
                    .expect("electric draw published"),
                thermal.sensible_gain_w,
                thermal.radiant_gain_w,
                heater.telemetry().get(tk::OPERATING_MODE),
            )
        };

        let outage = hares_types::UnavailablePeriodState {
            power_outage: true,
            ..Default::default()
        };
        assert_eq!(
            step_with_periods(outage),
            (0.0, 0.0, 0.0, Some(OperatingMode::Off.as_code())),
            "an HPXML Power Outage must zero electric, sensible, and radiant output and turn Off"
        );

        let no_heat = hares_types::UnavailablePeriodState {
            no_space_heating: true,
            ..Default::default()
        };
        assert_eq!(
            step_with_periods(no_heat),
            (0.0, 0.0, 0.0, Some(OperatingMode::Off.as_code())),
            "an HPXML No Space Heating period must zero all heat output and turn Off"
        );
    }
}
