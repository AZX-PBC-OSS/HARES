//! Water heater equipment models.

pub mod gas;
pub mod heat_pump_wh;
pub(crate) mod hpwh_compressor;
pub mod indirect_tank;
pub mod resistance;
pub(crate) mod siting;
pub mod tank;
pub mod tankless;
pub mod wh_config;

pub use hpwh_compressor::{
    DEFAULT_RATED_COP as DEFAULT_HPWH_RATED_COP, HPWH_COMPRESSOR_ELECTRICAL_INPUT_W,
};
pub use tank::{DrawResult, StratifiedTank, StratifiedTankConfig, TemperedDrawConfig};

/// Tracks hourly draw volumes for observer capture.
///
/// The observer capture (`observe` feature) logs the hourly draw volume distribution
/// each simulated hour so that the active schedule's temporal pattern can be verified.
#[derive(Debug, Clone)]
pub(crate) struct DrawVolumeTracker {
    /// Accumulated draw volume for the current hour [L].
    current_hour_volume_l: f64,
    /// Hour index (0-23) of the most recent observation.
    last_hour: Option<u32>,
}

impl DrawVolumeTracker {
    pub(crate) const fn new() -> Self {
        Self {
            current_hour_volume_l: 0.0,
            last_hour: None,
        }
    }

    /// Register `draw_volume_l` for the given simulation hour (0-23).
    ///
    /// At hour boundaries the `observe` feature logs the completed hour's
    /// draw volume.
    pub(crate) fn accumulate(&mut self, draw_volume_l: f64, hour: u32) {
        if self.last_hour != Some(hour) {
            // Hour boundary: flush the completed hour.
            #[cfg(feature = "observe")]
            if let Some(completed_hour) = self.last_hour {
                let vol = self.current_hour_volume_l;
                tracing::info!(
                    hour = completed_hour,
                    draw_volume_l = vol,
                    "hourly hot water draw volume"
                );
            }
            self.current_hour_volume_l = 0.0;
            self.last_hour = Some(hour);
        }

        self.current_hour_volume_l += draw_volume_l;
    }
}

// Shared physical constants and defaults used by multiple water heater types.
pub(crate) const DEFAULT_SETPOINT_C: f64 = 51.666_666_7;
pub(crate) const DEFAULT_UA_W_PER_K: f64 = 2.0;
pub(crate) const DEFAULT_TANK_HEIGHT_M: f64 = 1.2;
pub(crate) const DEFAULT_TANK_DIAMETER_M: f64 = 0.5;
pub(crate) const DEFAULT_CONDUCTIVITY_W_M_K: f64 = 0.6;
/// 50 US gallons in m³ (50 × 0.003785411784).
pub(crate) const DEFAULT_TANK_VOLUME_M3: f64 = 0.189_270_589_2;
pub(crate) const DEFAULT_MAX_TANK_TEMP_C: f64 = 60.0;
/// Default fixture delivery temperature [deg C] (~105 F per OCHRE
/// `Water.py:225` and OpenStudio-HPXML `hotwater_appliances.rb:356`).
pub(crate) const DEFAULT_FIXTURE_DELIVERY_TEMP_C: f64 = 40.6;

/// Thermostatic mixing valve (TMV) hot-water mass/volume fraction in `[0.0, 1.0]`.
///
/// Fraction of a mixed draw at `target_temp_c` supplied from the hot stream at
/// `supply_temp_c` when blended with cold mains at `mains_temp_c`:
/// - `target_temp_c <= mains_temp_c` -> `0.0` (cold mains already satisfies target;
///   EnergyPlus `WaterUse.cc:1028-1030`).
/// - `supply_temp_c <= target_temp_c` -> `1.0` (100% hot, no cold dilution;
///   EnergyPlus `WaterUse.cc:1059-1061`, OCHRE `Water.py:315-316`).
/// - `mains_temp_c < target_temp_c < supply_temp_c` ->
///   `((target_temp_c - mains_temp_c) / (supply_temp_c - mains_temp_c).max(1e-9)).clamp(0.0, 1.0)`.
#[inline]
#[must_use]
pub(crate) fn tmv_hot_fraction(target_temp_c: f64, supply_temp_c: f64, mains_temp_c: f64) -> f64 {
    if target_temp_c <= mains_temp_c {
        // Equal temperatures retain the legacy subtraction's signed zero for
        // bitwise storage-tank parity; unequal values clamp to positive zero.
        if target_temp_c == mains_temp_c {
            target_temp_c - mains_temp_c
        } else {
            0.0
        }
    } else if supply_temp_c <= target_temp_c {
        1.0
    } else {
        ((target_temp_c - mains_temp_c) / (supply_temp_c - mains_temp_c).max(1e-9)).clamp(0.0, 1.0)
    }
}

/// The freeze-protection setpoint an unavailable period holds a water
/// heater's tank at: OpenStudio-HPXML sets the water heater's setpoint to
/// 2 C for the flagged steps of a period whose table row zeroes
/// `water_heater` (`resources/schedules.rb:673-676`, the
/// `WaterHeaterSetpoint` branch: "Temperature of tank < 2C indicates of
/// possibility of freeze"; `:1452-1454` in the detailed-schedule path),
/// and does not switch the heater off, so standby losses continue
/// (`resources/waterheater.rb:18, 183-188, 2053`, v1.12.0).
pub(crate) const FREEZE_PROTECTION_SETPOINT_C: f64 = 2.0;

/// A water heater's control setpoint for the step: the equipment's own
/// effective setpoint, or the freeze-protection 2 C when the step's
/// unavailable periods zero the `water_heater` row.
pub(crate) fn step_setpoint_c(env: &EnvironmentState, effective_setpoint_c: f64) -> f64 {
    if env.unavailable_periods.zeroes_water_heater() {
        FREEZE_PROTECTION_SETPOINT_C
    } else {
        effective_setpoint_c
    }
}

#[cfg(test)]
use hares_types::BoundaryPolicy;
use hares_types::{
    EnvironmentState, HaresError, LoopId, ScheduleSource, ThermostatBandClass,
    thermal_setpoint_band_c, validate_thermostat_band_c,
};

use crate::EquipmentRegistry;

/// Well-known LoopId for the shared domestic hot-water channel: the loop the
/// water heaters declare as their DHW demand/distribution port and the
/// indirect tank writes its DHW delivery on.
pub const DHW_DEMAND_LOOP: LoopId = LoopId(u16::MAX - 1);

pub fn register_with_registry(registry: &mut EquipmentRegistry) {
    resistance::register_with_registry(registry);
    gas::register_with_registry(registry);
    heat_pump_wh::register_with_registry(registry);
    tankless::register_with_registry(registry);
    indirect_tank::register_with_registry(registry);

    // "Water Heating" is ambiguous -- the resolver must specify the fuel type.
    registry.register_error(
        "Water Heating",
        "ambiguous water heater class 'Water Heating': \
         the HPXML resolver must emit a fuel-specific class name \
         (e.g. 'Gas Water Heater', 'Electric Resistance Water Heater', \
         'Heat Pump Water Heater')",
    );
}

/// Resolve per-step storage-water-heater inputs `(mains_temp_c, draw_rate_kg_s)`.
///
/// Priority:
/// 1. Canonical weather mains temperature
/// 2. Schedule-column mains temperature when weather is unavailable
/// 3. Config default from equipment init
///
/// A configured schedule source whose read fails is an error naming the
/// equipment: corrupt schedule data is not the absence of a schedule.
pub(super) fn resolve_storage_step_inputs(
    env: &EnvironmentState,
    equipment_name: &str,
    default_mains_temp_c: f64,
    default_draw_rate_kg_s: f64,
    draw_rate_kg_s_source: Option<&mut ScheduleSource>,
    mains_temp_c_source: Option<&mut ScheduleSource>,
) -> crate::Result<(f64, f64)> {
    // `value_at` rejects non-finite values, so a read that returns is finite.
    let mains_temp_c = if env.weather.mains_temp_c.is_finite() {
        env.weather.mains_temp_c
    } else if let Some(source) = mains_temp_c_source {
        source
            .value_at(env)
            .map_err(|err| HaresError::Equipment(format!("{equipment_name}: {err}")))?
    } else {
        resolve_mains_temp_c(env, default_mains_temp_c)
    };

    let draw_rate_kg_s = if let Some(source) = draw_rate_kg_s_source {
        source
            .value_at(env)
            .map_err(|err| HaresError::Equipment(format!("{equipment_name}: {err}")))?
            .max(0.0)
    } else {
        default_draw_rate_kg_s
    };

    Ok((mains_temp_c, draw_rate_kg_s))
}

#[cfg(test)]
fn resolve_schedule_col(config: &crate::EquipmentConfig, keys: &[&str]) -> Option<usize> {
    keys.iter()
        .find_map(|&key| parse_usize(config.get_f64(key)))
}

#[cfg(test)]
pub(super) fn draw_schedule_source(config: &crate::EquipmentConfig) -> Option<ScheduleSource> {
    resolve_schedule_col(
        config,
        &[
            "draw_flow_rate_schedule_col",
            "draw_rate_schedule_col",
            "draw_schedule_col",
            "hot_water_draw_schedule_col",
            "hot_water_delivered_schedule_col",
        ],
    )
    .map(|col_idx| ScheduleSource::ColumnRef {
        col_idx,
        boundary: BoundaryPolicy::Clamp,
    })
}

#[cfg(test)]
pub(super) fn mains_temp_schedule_source(
    config: &crate::EquipmentConfig,
) -> Option<ScheduleSource> {
    resolve_schedule_col(
        config,
        &[
            "mains_temp_schedule_col",
            "inlet_temp_schedule_col",
            "water_mains_temp_schedule_col",
        ],
    )
    .map(|col_idx| ScheduleSource::ColumnRef {
        col_idx,
        boundary: BoundaryPolicy::Clamp,
    })
}

/// Resolve mains water temperature for this timestep.
///
/// Priority:
/// 1. Canonical weather field (`env.weather.mains_temp_c`)
/// 2. Config default (`default_mains_temp_c`)
pub(super) fn resolve_mains_temp_c(env: &EnvironmentState, default_mains_temp_c: f64) -> f64 {
    if env.weather.mains_temp_c.is_finite() {
        return env.weather.mains_temp_c;
    }
    default_mains_temp_c
}

pub(super) fn require_mains_temp_c(
    env: &EnvironmentState,
    equipment_name: &str,
) -> crate::Result<f64> {
    let mains_temp_c = env.weather.mains_temp_c;
    if mains_temp_c.is_finite() {
        Ok(mains_temp_c)
    } else {
        Err(HaresError::Equipment(format!(
            "{equipment_name} requires finite env.weather.mains_temp_c at init"
        )))
    }
}

/// Apply insulation jacket R-value correction to tank UA.
/// Shared by resistance, gas, and heat-pump water heater modules.
pub(super) fn apply_jacket_r_value(
    ua_base: f64,
    height_m: f64,
    diameter_m: f64,
    jacket_r_m2_k_w: Option<f64>,
) -> f64 {
    let Some(jacket_r) = jacket_r_m2_k_w else {
        return ua_base;
    };
    if jacket_r <= 0.0 || ua_base <= 0.0 {
        return ua_base;
    }
    let lateral_area_m2 = std::f64::consts::PI * diameter_m * height_m;
    let r_total = 1.0 / ua_base + jacket_r / lateral_area_m2;
    1.0 / r_total
}

/// What a `ThermalSetpoint` sets on a water heater's thermostat.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct TankThermostatUpdate {
    /// The tank setpoint, from `heating_setpoint_c`.
    named_setpoint_c: Option<f64>,
    /// The tank deadband, from `deadband_c` (see `hares_types::thermostat_band`).
    pub band_c: Option<f64>,
    /// The release form: setpoint and deadband return to their configured
    /// values, as an HVAC thermostat returns to its schedule and band.
    release: bool,
}

impl TankThermostatUpdate {
    /// The setpoint after the update: the named one, the configured one on
    /// release, otherwise the current one.
    pub fn setpoint_c(&self, current_c: f64, configured_c: f64) -> f64 {
        Self::after(self.named_setpoint_c, self.release, current_c, configured_c)
    }

    /// Whether the update moves the setpoint: a named one, or the release.
    pub fn changes_setpoint(&self) -> bool {
        self.named_setpoint_c.is_some() || self.release
    }

    /// The deadband after the update: the signalled band, the configured
    /// one on release, otherwise the current one.
    pub fn deadband_c(&self, current_c: f64, configured_c: f64) -> f64 {
        Self::after(self.band_c, self.release, current_c, configured_c)
    }

    fn after(named: Option<f64>, release: bool, current_c: f64, configured_c: f64) -> f64 {
        match (named, release) {
            (Some(value_c), _) => value_c,
            (None, true) => configured_c,
            (None, false) => current_c,
        }
    }
}

/// The thermostat contract every storage water heater shares, checked on
/// an initialised `eq` through its (setpoint, deadband) and a deadband
/// writer: rejections leave the thermostat unchanged, a named signal sets
/// both, the release restores both configured values, a cooling setpoint is
/// refused, and a checkpoint carrying a band outside the tank class is
/// refused on restore.
#[cfg(test)]
pub(super) fn assert_tank_thermostat_contract<E: crate::Equipment>(
    eq: &mut E,
    thermostat: fn(&E) -> (f64, f64),
    set_deadband: fn(&mut E, f64),
) {
    use hares_types::ControlSignal;
    let configured = thermostat(eq);
    for (setpoint, db) in [
        (None, 0.0),
        (None, 3.0),
        (Some(50.0), 0.0),
        (Some(50.0), 1e-17),
    ] {
        eq.apply_signal(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: setpoint,
            cooling_setpoint_c: None,
            deadband_c: Some(db),
        })
        .expect_err("a release carrying a deadband or a sub-band deadband is rejected");
        assert_eq!(thermostat(eq), configured);
    }
    let event_setpoint_c = configured.0 + 5.0;
    eq.apply_signal(&ControlSignal::ThermalSetpoint {
        heating_setpoint_c: Some(event_setpoint_c),
        cooling_setpoint_c: None,
        deadband_c: Some(3.0),
    })
    .unwrap();
    assert_eq!(thermostat(eq), (event_setpoint_c, 3.0));
    eq.apply_signal(&ControlSignal::thermal_release()).unwrap();
    assert_eq!(
        thermostat(eq),
        configured,
        "the release restores the configured setpoint and deadband"
    );
    eq.apply_signal(&ControlSignal::ThermalSetpoint {
        heating_setpoint_c: None,
        cooling_setpoint_c: Some(50.0),
        deadband_c: None,
    })
    .expect_err("a water heater has no cooling setpoint");
    assert_eq!(thermostat(eq), configured);

    set_deadband(eq, hares_types::MAX_TANK_THERMOSTAT_BAND_C + 1.0);
    let checkpoint = eq.save_state().unwrap();
    set_deadband(eq, configured.1);
    assert!(matches!(
        eq.load_state(&checkpoint).unwrap_err(),
        HaresError::ThermostatBand { .. }
    ));
}

/// A checkpointed tank deadband, held to the tank class like any other
/// source of it.
pub(super) fn restored_tank_deadband_c(deadband_c: f64) -> crate::Result<f64> {
    validate_thermostat_band_c(ThermostatBandClass::Tank, "deadband_c", deadband_c)?;
    Ok(deadband_c)
}

/// Reads a `ThermalSetpoint` under the contract every water heater shares
/// with HVAC: a named setpoint overrides it, `deadband_c` is the switching
/// band, held to the tank class, and comes only with a named setpoint, and
/// the release form returns the setpoint and deadband to their configured
/// values. A water
/// heater has no cooling setpoint, so naming one is an error rather than a
/// value substituted for the tank setpoint.
pub(super) fn tank_thermostat_update(
    heating_setpoint_c: Option<f64>,
    cooling_setpoint_c: Option<f64>,
    deadband_c: Option<f64>,
) -> crate::Result<TankThermostatUpdate> {
    if let Some(cooling) = cooling_setpoint_c {
        return Err(HaresError::Control(format!(
            "a water heater has no cooling setpoint, got cooling_setpoint_c {cooling}"
        )));
    }
    if let Some(sp) = heating_setpoint_c
        && !sp.is_finite()
    {
        return Err(HaresError::Control(format!(
            "invalid water-heater setpoint: {sp}"
        )));
    }
    Ok(TankThermostatUpdate {
        named_setpoint_c: heating_setpoint_c,
        band_c: thermal_setpoint_band_c(
            ThermostatBandClass::Tank,
            heating_setpoint_c,
            cooling_setpoint_c,
            deadband_c,
        )?,
        release: heating_setpoint_c.is_none(),
    })
}

/// Thermostat hysteresis logic shared by all storage water heater types.
///
/// We use `<` for both transitions to match OCHRE's strict deadband floor.
/// The thermostat stays off when temperature is exactly at `setpoint_c - deadband_c`.
pub(super) fn hysteresis_call(
    sensor_temp_c: f64,
    setpoint_c: f64,
    deadband_c: f64,
    currently_on: bool,
) -> bool {
    sensor_temp_c
        < if currently_on {
            setpoint_c
        } else {
            setpoint_c - deadband_c
        }
}

/// Volume-weighted average temperature across all tank nodes.
pub(super) fn weighted_average_tank_temp(node_temps: &[f64], node_volumes_m3: &[f64]) -> f64 {
    let total_volume = node_volumes_m3.iter().sum::<f64>();
    if total_volume <= 0.0 {
        return 0.0;
    }
    node_temps
        .iter()
        .zip(node_volumes_m3.iter())
        .map(|(temp, vol)| temp * vol)
        .sum::<f64>()
        / total_volume
}

/// Rate-limit a setpoint change to model real thermostat motor slew.
///
/// Returns `target_c` clamped so that the absolute change from `current_c`
/// does not exceed `max_rate_c_per_s * dt_s`.
pub(super) fn ramp_limited_setpoint(
    current_c: f64,
    target_c: f64,
    max_rate_c_per_s: f64,
    dt_s: f64,
) -> f64 {
    let max_delta = max_rate_c_per_s * dt_s;
    target_c.clamp(current_c - max_delta, current_c + max_delta)
}

/// Parse an `f64` config value as a `usize` node index.
/// Returns `None` for non-finite, negative, or fractional values.
pub(super) fn parse_usize(raw: Option<f64>) -> Option<usize> {
    let value = raw?;
    if !value.is_finite() || value < 0.0 || value.fract() != 0.0 {
        return None;
    }
    Some(value as usize)
}

#[cfg(test)]
mod tests {
    use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
    use hares_types::{
        BoundaryPolicy, DomainUpdate, EnvironmentState, GridState, SCHEDULE_DOMAIN_ID,
        ScheduleSource, WeatherState,
    };

    use super::{
        DEFAULT_FIXTURE_DELIVERY_TEMP_C, apply_jacket_r_value, draw_schedule_source,
        hysteresis_call, mains_temp_schedule_source, resolve_storage_step_inputs, tmv_hot_fraction,
    };
    use crate::EquipmentConfig;
    use crate::config::resolve_reactive_zip;

    /// Document the shared hysteresis floor: at exactly `setpoint - deadband`,
    /// an inactive heater remains off, matching OCHRE's strict boundary.
    #[test]
    fn hysteresis_boundary_exact_deadband_floor_remains_off() {
        let setpoint = 52.0_f64;
        let deadband = 2.0_f64;
        let boundary = setpoint - deadband; // 50.0

        // Exactly at boundary: off → off (strict `<` threshold)
        assert!(
            !hysteresis_call(boundary, setpoint, deadband, false),
            "at exactly setpoint-deadband, inactive heater should remain off"
        );
        // One epsilon above boundary: off → off
        assert!(
            !hysteresis_call(boundary + 1e-9, setpoint, deadband, false),
            "just above setpoint-deadband, inactive heater stays off"
        );
        // Below boundary: off → on
        assert!(hysteresis_call(boundary - 0.5, setpoint, deadband, false));

        // Active heater at boundary: on → on (< setpoint)
        assert!(hysteresis_call(boundary, setpoint, deadband, true));
        // Active heater exactly at setpoint: on → off (not < setpoint)
        assert!(!hysteresis_call(setpoint, setpoint, deadband, true));
    }

    /// Legacy inline TMV ratio the storage sites used before the shared
    /// primitive existed: the outer guards in `step_tempered` leave the raw
    /// volume untouched (ratio 1.0) when the tank outlet is at or below the
    /// delivery target, and otherwise blend by the open-coded ratio.
    fn legacy_storage_tmv_ratio(target_temp_c: f64, supply_temp_c: f64, mains_temp_c: f64) -> f64 {
        if supply_temp_c <= target_temp_c {
            1.0
        } else {
            ((target_temp_c - mains_temp_c) / (supply_temp_c - mains_temp_c).max(1e-9))
                .clamp(0.0, 1.0)
        }
    }

    #[test]
    fn tmv_hot_fraction_regimes_match_specification() {
        // Cold mains already at or above the target: no hot water needed.
        assert_eq!(tmv_hot_fraction(40.6, 51.666_7, 40.6), 0.0);
        assert_eq!(tmv_hot_fraction(35.0, 51.666_7, 40.0), 0.0);

        // Supply at or below the target: 100% hot, no cold dilution.
        assert_eq!(tmv_hot_fraction(40.6, 40.6, 10.0), 1.0);
        assert_eq!(tmv_hot_fraction(40.6, 35.0, 10.0), 1.0);

        // Interior mixing: linear blend between mains and supply.
        let fraction = tmv_hot_fraction(40.6, 51.666_666_7, 10.0);
        assert_eq!(fraction, (40.6 - 10.0) / (51.666_666_7 - 10.0));
        assert!(fraction > 0.0 && fraction < 1.0);

        // Degenerate supply == mains: the regime branches, not the blend.
        assert_eq!(tmv_hot_fraction(30.0, 20.0, 20.0), 1.0);
        assert_eq!(tmv_hot_fraction(20.0, 20.0, 20.0), 0.0);

        // The clamp is defensive: with target < supply the blend is always
        // inside [0, 1], including the guarded tiny-denominator case.
        let tiny_gap = 1e-12_f64;
        let target = 20.0 + tiny_gap / 2.0;
        let clamped = tmv_hot_fraction(target, 20.0 + tiny_gap, 20.0);
        assert_eq!(clamped, (target - 20.0) / 1e-9);
        assert!(clamped > 0.0 && clamped < 1.0);
    }

    #[test]
    fn tmv_hot_fraction_is_bitwise_identical_to_legacy_storage_ratio() {
        let targets = [
            2.0,
            10.0,
            17.05,
            22.06,
            28.08,
            35.5,
            DEFAULT_FIXTURE_DELIVERY_TEMP_C,
            43.0,
            51.666_666_7,
            60.0,
            65.0_f64.next_up(),
        ];
        let supplies = [
            0.0,
            10.0,
            17.05,
            22.06,
            28.08,
            40.0,
            DEFAULT_FIXTURE_DELIVERY_TEMP_C,
            43.0,
            51.666_666_7,
            60.0,
            60.0_f64.next_up(),
        ];
        let mains_temps = [
            0.0,
            4.4,
            10.0,
            17.05,
            22.06,
            28.08,
            40.0,
            DEFAULT_FIXTURE_DELIVERY_TEMP_C,
            51.666_666_7,
        ];

        for &target in &targets {
            for &supply in &supplies {
                for &mains in &mains_temps {
                    // The storage sites only multiply by the ratio when the
                    // outer guards guarantee the tank outlet (supply) is above
                    // the delivery target; below that the raw volume flows
                    // untouched, so the equivalence domain is supply > target.
                    if supply <= target {
                        continue;
                    }
                    let shared = tmv_hot_fraction(target, supply, mains);
                    let legacy = legacy_storage_tmv_ratio(target, supply, mains);
                    assert_eq!(
                        shared.to_bits(),
                        legacy.to_bits(),
                        "tmv_hot_fraction({target}, {supply}, {mains}) diverged from the \
                         legacy storage-tank ratio"
                    );
                    assert!((0.0..=1.0).contains(&shared));
                }
            }
        }

        // Zero Celsius is valid configuration and weather input. Preserve the
        // legacy subtraction's sign when equal temperatures have unlike zero signs.
        let shared = tmv_hot_fraction(-0.0, 60.0, 0.0);
        let legacy = legacy_storage_tmv_ratio(-0.0, 60.0, 0.0);
        assert_eq!(shared.to_bits(), legacy.to_bits());
    }

    fn base_config() -> EquipmentConfig {
        EquipmentConfig::from_typed(
            "WH".to_string(),
            "Resistance Water Heater".to_string(),
            crate::water_heater::wh_config::ElectricResistanceWaterHeaterConfig {
                equipment_id: None,
                zone_id: Some(1),
                loop_id: Some(1),
                tank_volume_m3: None,
                tank_height_m: None,
                energy_factor: None,
                uniform_energy_factor: None,
                heating_capacity_w: None,
                ua_w_per_k: None,
                setpoint_c: None,
                deadband_c: None,
                max_tank_temp_c: None,
                initial_tank_temp_c: None,
                tank_nodes: None,
                avg_water_draw_l_per_day: None,
                draw_flow_rate_kg_s: None,
                draw_flow_rate_source: None,
                mains_temp_c_source: None,
                appliance_draw_flow_rate_source: None,
                performance_adjustment: None,
                zone_type: None,
                first_hour_rating_m3: None,
                element_power_w: None,
                max_setpoint_ramp_rate_c_per_min: None,
                element_priority_mode: None,
                jacket_r_value_m2_k_w: None,
                max_combined_power_w: None,
                fixture_delivery_temp_c: None,
                hot_draw_temp_c: None,
                branch_circuit: None,
            },
        )
        .unwrap()
    }

    fn env_with_payloads(schedule_payload: Option<Vec<f64>>) -> EnvironmentState {
        // Use NaN to exercise the non-finite mains-temperature path in tests.
        let weather = WeatherState {
            mains_temp_c: f64::NAN,
            ..Default::default()
        };

        let mut env = EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: Vec::new(),
            weather,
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
            equipment_core: Default::default(),
            dst_offset_secs: 0,
            current_time: FixedOffset::east_opt(0)
                .expect("UTC offset")
                .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
                .single()
                .expect("valid timestamp"),
            time_res: ChronoDuration::seconds(60),
            price_signal: Default::default(),
            electrical: Default::default(),
        };
        if let Some(payload) = schedule_payload {
            env.domains.schedule.set_from(&DomainUpdate {
                domain_id: SCHEDULE_DOMAIN_ID,
                zone_temperatures_c: Vec::new(),
                custom_payload: Some(payload),
            });
        }
        env
    }

    #[test]
    fn jacket_r_value_reduces_effective_ua() {
        let ua_base = 2.0_f64;
        let height_m = 1.5_f64;
        let diameter_m = 0.5_f64;
        let jacket_r_m2_k_w = 1.761_101_84_f64; // 10 hr·ft²·°F/BTU

        let ua_adjusted =
            apply_jacket_r_value(ua_base, height_m, diameter_m, Some(jacket_r_m2_k_w));
        let lateral_area_m2 = std::f64::consts::PI * diameter_m * height_m;
        let ua_expected = 1.0 / (1.0 / ua_base + jacket_r_m2_k_w / lateral_area_m2);

        assert!(
            ua_adjusted < ua_base,
            "jacket insulation should reduce tank UA: {ua_adjusted} < {ua_base}"
        );
        assert!(
            (ua_adjusted - ua_expected).abs() < 1e-12,
            "expected UA {ua_expected}, got {ua_adjusted}"
        );
    }

    #[test]
    fn jacket_r_value_guard_conditions_keep_base_ua() {
        let ua_base = 2.0_f64;
        let height_m = 1.4_f64;
        let diameter_m = 0.55_f64;

        // Missing jacket config: no adjustment.
        assert_eq!(
            apply_jacket_r_value(ua_base, height_m, diameter_m, None),
            ua_base
        );

        // Non-positive jacket R-value: no adjustment.
        assert_eq!(
            apply_jacket_r_value(ua_base, height_m, diameter_m, Some(0.0)),
            ua_base
        );
    }

    #[test]
    fn storage_step_inputs_use_schedule_when_configured() {
        let mut env = env_with_payloads(Some(vec![6.0, 10.0, 999.0]));
        env.weather.mains_temp_c = f64::NAN;
        let mut draw_source = ScheduleSource::ColumnRef {
            col_idx: 1,
            boundary: BoundaryPolicy::Clamp,
        };
        let mut mains_source = ScheduleSource::ColumnRef {
            col_idx: 0,
            boundary: BoundaryPolicy::Clamp,
        };
        let (mains_temp_c, draw_rate_kg_s) = resolve_storage_step_inputs(
            &env,
            "Test Water Heater",
            15.0,
            0.05,
            Some(&mut draw_source),
            Some(&mut mains_source),
        )
        .expect("a schedule read from a present payload succeeds");

        assert!((mains_temp_c - 6.0).abs() < 1e-12);
        assert!((draw_rate_kg_s - 10.0).abs() < 1e-12);
    }

    #[test]
    fn a_failing_schedule_read_is_an_error_naming_the_equipment() {
        // The draw source reads a column the one-element payload does not
        // carry: the read fails the step naming the equipment, it does not
        // fall back to the configured draw.
        let mut env = env_with_payloads(Some(vec![10.0]));
        env.weather.mains_temp_c = f64::NAN;
        let mut draw_source = ScheduleSource::ColumnRef {
            col_idx: 5,
            boundary: BoundaryPolicy::Error,
        };
        let mut mains_source = ScheduleSource::ColumnRef {
            col_idx: 0,
            boundary: BoundaryPolicy::Clamp,
        };
        let err = resolve_storage_step_inputs(
            &env,
            "Gas Water Heater",
            15.0,
            0.08,
            Some(&mut draw_source),
            Some(&mut mains_source),
        )
        .expect_err("an out-of-bounds draw read must fail");
        let msg = err.to_string();
        assert!(
            msg.contains("Gas Water Heater"),
            "the error must name the equipment: {msg}"
        );
    }

    #[test]
    fn storage_step_inputs_use_weather_when_schedule_absent() {
        let mut env = env_with_payloads(Some(vec![f64::NAN]));
        env.weather.mains_temp_c = 12.5;
        // No sources configured: the documented priority falls to the
        // weather mains temperature and the config default draw.
        let (mains_temp_c, draw_rate_kg_s) =
            resolve_storage_step_inputs(&env, "Test Water Heater", 15.0, 0.08, None, None)
                .expect("no sources configured, nothing to read");

        assert!((mains_temp_c - 12.5).abs() < 1e-12);
        assert!((draw_rate_kg_s - 0.08).abs() < 1e-12);
    }

    #[test]
    fn storage_step_inputs_prefer_canonical_weather_mains_temp() {
        let mut env = env_with_payloads(Some(vec![f64::NAN]));
        env.weather.mains_temp_c = 14.25;

        let (mains_temp_c, draw_rate_kg_s) =
            resolve_storage_step_inputs(&env, "Test Water Heater", 15.0, 0.08, None, None)
                .expect("no sources configured, nothing to read");

        assert!((mains_temp_c - 14.25).abs() < 1e-12);
        assert!((draw_rate_kg_s - 0.08).abs() < 1e-12);
    }

    #[test]
    fn schedule_sources_parse_supported_aliases() {
        let mut cfg = base_config();
        cfg.test_extras_mut()
            .insert("draw_flow_rate_schedule_col".to_string(), 7.0.into());
        cfg.test_extras_mut()
            .insert("mains_temp_schedule_col".to_string(), 2.0.into());

        assert_eq!(
            draw_schedule_source(&cfg),
            Some(ScheduleSource::ColumnRef {
                col_idx: 7,
                boundary: BoundaryPolicy::Clamp,
            })
        );
        assert_eq!(
            mains_temp_schedule_source(&cfg),
            Some(ScheduleSource::ColumnRef {
                col_idx: 2,
                boundary: BoundaryPolicy::Clamp,
            })
        );
    }

    #[test]
    fn resolve_reactive_zip_rejects_invalid_reactive_sum() {
        // Migrated from the deleted WaterHeaterZip::from_config validation:
        // a reactive coefficient set that does not sum to 1.0 (with a
        // nonzero pf) must be rejected at init.
        let mut cfg = base_config();
        cfg.zip = Some(hares_physics::zip::ZipLoad::reactive_only(
            0.5, 0.3, 0.3, 0.9,
        )); // reactive sum = 1.1
        let result = resolve_reactive_zip(&cfg);
        assert!(result.is_err(), "reactive zq+iq+pq=1.1 must be rejected");
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("reactive ZIP coefficients"),
            "error message should mention the reactive sum, got: {err_msg}"
        );
    }

    #[test]
    fn resolve_reactive_zip_governs_the_real_side_through_the_class_row() {
        // The declared deep-sag response: whatever the source ZIP says
        // about the real side, the resolver now returns it verbatim as the
        // governing row: the water heater's draw evaluates the row's real
        // polynomial at the actual bus voltage (the brownout round's F1:
        // the resistance WH's element drew its rated watts bitwise at 1.0
        // and 0.5 pu while the table scored the row pure impedance).
        let mut cfg = base_config();
        cfg.zip = Some(hares_physics::zip::ZipLoad {
            zp: 0.825,
            ip: -0.44,
            pp: 0.615,
            zq: 0.0,
            iq: 0.0,
            pq: 1.0,
            pf: 0.97,
            v0: 1.0,
        });
        let zip = resolve_reactive_zip(&cfg).expect("valid zip");
        assert_eq!((zip.zp, zip.ip, zip.pp), (0.825, -0.44, 0.615));
        assert_eq!(zip.pf, 0.97);
        assert!(zip.real_power_zip_applies);
        // The real side scales at the bus voltage through the deep-sag
        // form; at nominal it is the exact identity.
        for v in [0.9, 1.0, 1.1] {
            let p_w = 2.4;
            let expected = p_w * zip.deep_sag_real_multiplier(v);
            let (real, _) = zip.apply(p_w, v);
            assert_eq!(real.to_bits(), expected.to_bits(), "v={v}");
        }
    }

    #[test]
    fn resolve_reactive_zip_falls_back_to_class_defaults() {
        // base_config() carries no sidecar; "Resistance Water Heater" is not
        // a class-table name, so the resolver lands on constant power
        // (pf = 0 sentinel, zero reactive).
        let cfg = base_config();
        let zip = resolve_reactive_zip(&cfg).expect("constant power fallback");
        assert_eq!(zip.zip, hares_physics::zip::ZipLoad::constant_power());
        assert!(zip.real_power_zip_applies);

        // A production class name resolves the literature row whole: the
        // real coefficients are the row's own (they govern the voltage
        // response) and the reactive coefficients are unchanged.
        let mut cfg = base_config();
        cfg.ochre_class = "Heat Pump Water Heater".to_string();
        let zip = resolve_reactive_zip(&cfg).expect("HPWH class row");
        assert_eq!(zip.pf, 0.97);
        assert_eq!((zip.zp, zip.ip, zip.pp), (0.825, -0.44, 0.615));
        assert!(zip.real_power_zip_applies);
        let class_row =
            hares_physics::zip::zip_defaults_for_class("Heat Pump Water Heater").expect("row");
        assert_eq!(
            (zip.zq, zip.iq, zip.pq),
            (class_row.zq, class_row.iq, class_row.pq)
        );
    }
}

#[cfg(test)]
mod dhw_integration_tests {
    use std::time::Duration;

    use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
    use hares_types::{
        BoundaryPolicy, DomainUpdate, EnvironmentState, GridState, PortSlots, SCHEDULE_DOMAIN_ID,
        ScheduleSourceConfig, WeatherState, ZoneId, ZoneState,
    };

    use crate::water_heater::resistance::ResistanceWH;
    use crate::{Equipment, EquipmentConfig};

    fn base_env() -> EnvironmentState {
        let mut env = EnvironmentState {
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
                .with_ymd_and_hms(2026, 3, 18, 0, 0, 0)
                .single()
                .expect("valid UTC timestamp"),
            time_res: ChronoDuration::minutes(1),
            price_signal: Default::default(),
            electrical: Default::default(),
        };
        env.domains.schedule.set_from(&DomainUpdate {
            domain_id: SCHEDULE_DOMAIN_ID,
            zone_temperatures_c: Vec::new(),
            custom_payload: Some(vec![1.0, 1.0]),
        });
        env
    }

    fn wh_config(appliance_draw_kg_s: f64) -> EquipmentConfig {
        EquipmentConfig::from_typed(
            "WH".to_string(),
            "Resistance Water Heater".to_string(),
            crate::water_heater::wh_config::ElectricResistanceWaterHeaterConfig {
                equipment_id: None,
                zone_id: Some(1),
                // The loop id the loop allocator would assign: a water
                // heater's supply loop is stated input, never the sentinel.
                loop_id: Some(1),
                tank_volume_m3: None,
                tank_height_m: None,
                energy_factor: None,
                uniform_energy_factor: None,
                heating_capacity_w: None,
                ua_w_per_k: None,
                setpoint_c: Some(52.0),
                deadband_c: Some(2.0),
                max_tank_temp_c: Some(300.0),
                initial_tank_temp_c: Some(52.0),
                tank_nodes: None,
                avg_water_draw_l_per_day: None,
                draw_flow_rate_kg_s: Some(0.0),
                draw_flow_rate_source: None,
                mains_temp_c_source: None,
                // The wet appliances' untempered draw arrives through its
                // schedule source; a flat daily profile stands in for the
                // normalized column here (the tagged `Constant` config does
                // not round-trip through the typed payload).
                appliance_draw_flow_rate_source: Some(ScheduleSourceConfig::DailyProfile {
                    weekday: [1.0; 24],
                    weekend: [1.0; 24],
                    month_multipliers: [1.0; 12],
                    max_value: appliance_draw_kg_s,
                }),
                performance_adjustment: None,
                zone_type: None,
                first_hour_rating_m3: None,
                element_power_w: None,
                max_setpoint_ramp_rate_c_per_min: None,
                element_priority_mode: None,
                jacket_r_value_m2_k_w: None,
                max_combined_power_w: None,
                fixture_delivery_temp_c: None,
                hot_draw_temp_c: None,
                branch_circuit: None,
            },
        )
        .unwrap()
    }

    /// Run a resistance water heater for one step with the given untempered
    /// appliance draw on its schedule source. Returns the average tank
    /// temperature after the step.
    fn wh_step_with_appliance_draw(appliance_draw_kg_s: f64) -> f64 {
        let env = base_env();
        let cfg = wh_config(appliance_draw_kg_s);
        let mut wh = ResistanceWH::new(cfg.clone());
        wh.init(&cfg, &env).unwrap();

        let mut slots = PortSlots::from_declarations(wh.ports());
        wh.step(&env, Duration::from_secs(60), &mut slots).unwrap();

        wh.telemetry().get("tank_avg_temp_c").unwrap()
    }

    #[test]
    fn water_heater_with_appliance_demand_draws_more_than_without() {
        let temp_no_demand = wh_step_with_appliance_draw(0.0);
        // 0.1 kg/s is a substantial draw (6 L/min).
        let temp_with_demand = wh_step_with_appliance_draw(0.1);

        assert!(
            temp_with_demand < temp_no_demand,
            "tank temp with appliance demand ({temp_with_demand:.4} C) must be \
             lower than without ({temp_no_demand:.4} C)"
        );
    }

    #[test]
    fn water_heater_draw_increases_with_larger_appliance_demand() {
        let temp_small = wh_step_with_appliance_draw(0.01);
        let temp_large = wh_step_with_appliance_draw(0.1);

        assert!(
            temp_large < temp_small,
            "larger appliance demand ({temp_large:.4} C) must cool the tank \
             more than smaller demand ({temp_small:.4} C)"
        );
    }

    /// The water heater's reported draw_flow_rate_kg_s includes the
    /// untempered appliance draw from its schedule source, and the tank
    /// cools with it.
    #[test]
    fn appliance_draw_from_the_schedule_source_reaches_the_water_heater() {
        let env = base_env();
        let wh_cfg = wh_config(0.01);
        let mut wh = ResistanceWH::new(wh_cfg.clone());
        wh.init(&wh_cfg, &env).unwrap();

        let mut slots = PortSlots::from_declarations(wh.ports());
        wh.step(&env, Duration::from_secs(60), &mut slots).unwrap();

        let wh_draw = wh.telemetry().get("draw_flow_rate_kg_s").unwrap_or(0.0);
        assert!(
            (wh_draw - 0.01).abs() < 1e-9,
            "the water heater's draw must equal the appliance schedule source's \
             0.01 kg/s, got {wh_draw}"
        );

        // Tank must have cooled from 52°C due to the cold-water draw.
        let tank_temp = wh.telemetry().get("tank_avg_temp_c").unwrap();
        assert!(
            tank_temp < 52.0,
            "tank must cool below initial 52°C with draw, got {tank_temp:.4} C"
        );
    }

    /// Water heater schedule draw + appliance draw are additive, the schedule
    /// part tempered and the appliance part untempered.
    #[test]
    fn schedule_draw_and_appliance_draw_are_additive() {
        use crate::water_heater::wh_config::ElectricResistanceWaterHeaterConfig as WhCfg;

        let env = base_env();

        // WH with a schedule (fixture) draw of 0.05 kg/s and an appliance
        // draw of 0.01 kg/s.
        let base_cfg = wh_config(0.01);
        let mut typed: WhCfg = base_cfg.typed().expect("typed resistance config");
        typed.draw_flow_rate_kg_s = Some(0.05);
        let wh_cfg = EquipmentConfig::from_typed(
            "WH".to_string(),
            "Resistance Water Heater".to_string(),
            typed,
        )
        .unwrap();

        let mut wh = ResistanceWH::new(wh_cfg.clone());
        wh.init(&wh_cfg, &env).unwrap();

        let mut slots = PortSlots::from_declarations(wh.ports());

        wh.step(&env, Duration::from_secs(60), &mut slots).unwrap();

        let wh_draw = wh.telemetry().get("draw_flow_rate_kg_s").unwrap_or(0.0);
        let expected = 0.05 + 0.01;
        assert!(
            (wh_draw - expected).abs() < 1e-6,
            "total draw must be schedule ({}) + appliance ({}) = {expected}, got {wh_draw}",
            0.05,
            0.01,
        );
    }

    /// The appliance draw source's column reference reads the schedule
    /// domain's payload, the channel every schedule-driven source reads.
    #[test]
    fn appliance_draw_column_source_reads_the_schedule_payload() {
        use crate::water_heater::wh_config::ElectricResistanceWaterHeaterConfig as WhCfg;

        let env = base_env();
        let base_cfg = wh_config(0.0);
        let mut typed: WhCfg = base_cfg.typed().expect("typed resistance config");
        typed.appliance_draw_flow_rate_source = Some(ScheduleSourceConfig::ColumnRef {
            col_idx: 1,
            boundary: BoundaryPolicy::Clamp,
        });
        let wh_cfg = EquipmentConfig::from_typed(
            "WH".to_string(),
            "Resistance Water Heater".to_string(),
            typed,
        )
        .unwrap();

        let mut wh = ResistanceWH::new(wh_cfg.clone());
        wh.init(&wh_cfg, &env).unwrap();

        // The payload's second column is 1.0: the draw reads it directly.
        let mut slots = PortSlots::from_declarations(wh.ports());
        wh.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        let wh_draw = wh.telemetry().get("draw_flow_rate_kg_s").unwrap_or(0.0);
        assert!(
            (wh_draw - 1.0).abs() < 1e-12,
            "column draw read 1.0, got {wh_draw}"
        );
    }
}
