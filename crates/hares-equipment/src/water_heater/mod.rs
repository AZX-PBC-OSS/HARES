//! Water heater equipment models.

use std::time::Duration;

mod continuity;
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

    /// Validate the hour's accumulated volume before any step state mutates.
    fn validate_accumulation(
        &self,
        equipment_name: &str,
        draw_volume_l: f64,
        hour: u32,
    ) -> crate::Result<()> {
        let current = if self.last_hour == Some(hour) {
            self.current_hour_volume_l
        } else {
            0.0
        };
        let accumulated = current + draw_volume_l;
        if !draw_volume_l.is_finite() || !accumulated.is_finite() {
            return Err(HaresError::Equipment(format!(
                "{equipment_name}: accumulated DHW draw volume is non-finite: \
                 current {current} L + step {draw_volume_l} L in hour {hour}"
            )));
        }
        Ok(())
    }

    /// Register `draw_volume_l` for the given simulation hour (0-23), failing
    /// closed when the hour's accumulated volume would become non-finite.
    ///
    /// At hour boundaries the `observe` feature logs the completed hour's
    /// draw volume.
    pub(crate) fn accumulate(
        &mut self,
        equipment_name: &str,
        draw_volume_l: f64,
        hour: u32,
    ) -> crate::Result<()> {
        self.validate_accumulation(equipment_name, draw_volume_l, hour)?;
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
        Ok(())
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
    thermal_setpoint_band_c, validate_thermostat_band_c, validate_usage_multiplier,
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

/// Fixture and untempered appliance DHW draws after applying the latched
/// runtime usage multiplier.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ScaledDhwDraws {
    pub(crate) fixture_kg_s: f64,
    pub(crate) appliance_kg_s: f64,
    pub(crate) total_kg_s: f64,
}

/// Scale both DHW draw streams by the latched runtime usage multiplier.
///
/// A multiplier of `1.0` passes both streams through verbatim so the default
/// path stays bitwise identical to the unscaled draw. Non-finite operands,
/// non-finite scaled draws, and a non-finite summed flow fail closed before
/// the caller mutates tank state or writes a port contribution.
pub(crate) fn scale_dhw_draws(
    equipment_name: &str,
    fixture_kg_s: f64,
    appliance_kg_s: f64,
    multiplier: f64,
) -> crate::Result<ScaledDhwDraws> {
    if !fixture_kg_s.is_finite() || !appliance_kg_s.is_finite() {
        return Err(HaresError::Equipment(format!(
            "{equipment_name}: DHW draw streams must be finite, got fixture {fixture_kg_s} kg/s \
             and appliance {appliance_kg_s} kg/s"
        )));
    }
    if !multiplier.is_finite() || multiplier < 0.0 {
        return Err(HaresError::Equipment(format!(
            "{equipment_name}: runtime usage multiplier must be finite and >= 0, got \
             {multiplier}"
        )));
    }
    let (fixture_scaled, appliance_scaled) = if multiplier == 1.0 {
        (fixture_kg_s, appliance_kg_s)
    } else {
        (fixture_kg_s * multiplier, appliance_kg_s * multiplier)
    };
    let total_kg_s = fixture_scaled + appliance_scaled;
    if !fixture_scaled.is_finite() || !appliance_scaled.is_finite() || !total_kg_s.is_finite() {
        return Err(HaresError::Equipment(format!(
            "{equipment_name}: scaled DHW draw is non-finite: fixture {fixture_scaled} kg/s, \
             appliance {appliance_scaled} kg/s, total {total_kg_s} kg/s (multiplier \
             {multiplier})"
        )));
    }
    Ok(ScaledDhwDraws {
        fixture_kg_s: fixture_scaled,
        appliance_kg_s: appliance_scaled,
        total_kg_s,
    })
}

/// Convert a DHW mass flow [kg/s] to volume flow [m^3/s], failing closed on a
/// non-finite density or conversion.
pub(crate) fn dhw_flow_m3_s(
    equipment_name: &str,
    flow_kg_s: f64,
    density_kg_m3: f64,
) -> crate::Result<f64> {
    let flow_m3_s = flow_kg_s / density_kg_m3;
    if !density_kg_m3.is_finite() || !flow_m3_s.is_finite() {
        return Err(HaresError::Equipment(format!(
            "{equipment_name}: DHW mass-to-volume conversion is non-finite: {flow_kg_s} kg/s \
             at density {density_kg_m3} kg/m3"
        )));
    }
    Ok(flow_m3_s)
}

/// Volumetric DHW draw [L] over `dt`, failing closed on a non-finite volume.
pub(crate) fn dhw_draw_volume_l(
    equipment_name: &str,
    total_kg_s: f64,
    density_kg_m3: f64,
    dt: Duration,
) -> crate::Result<f64> {
    let dt_s = dt.as_secs_f64();
    let volume_l = total_kg_s * dt_s / density_kg_m3 * 1000.0;
    if !density_kg_m3.is_finite() || !volume_l.is_finite() {
        return Err(HaresError::Equipment(format!(
            "{equipment_name}: DHW draw volume is non-finite: {total_kg_s} kg/s over {dt_s} s \
             at density {density_kg_m3} kg/m3"
        )));
    }
    Ok(volume_l)
}

/// Conservative lower bound on liquid-water density [kg/m³] for the storage
/// observer guard. This is far below any liquid-water state on the Kell
/// correlation (whose minimum over the valid liquid range is about 917 kg/m³),
/// so a draw whose floor-density volume is finite cannot overflow after the
/// tank step lowers the top-node density.
const STORAGE_OBSERVER_DENSITY_FLOOR_KG_M3: f64 = 1.0;

/// Validate the storage draw volume and the post-step observer-volume bound
/// before control or tank state mutates.
///
/// `pre_step_density_kg_m3` validates the pre-step conversion arithmetic; the
/// same mass-time load is also checked at the observer density floor so the
/// post-step observer expression and its accumulation into `tracker` are
/// guaranteed finite.
pub(crate) fn validate_storage_draw_volumes_l(
    equipment_name: &str,
    total_kg_s: f64,
    pre_step_density_kg_m3: f64,
    dt: Duration,
    tracker: &DrawVolumeTracker,
    hour: u32,
) -> crate::Result<()> {
    dhw_draw_volume_l(equipment_name, total_kg_s, pre_step_density_kg_m3, dt)?;
    let observer_bound_l = dhw_draw_volume_l(
        equipment_name,
        total_kg_s,
        STORAGE_OBSERVER_DENSITY_FLOOR_KG_M3,
        dt,
    )?;
    tracker.validate_accumulation(equipment_name, observer_bound_l, hour)
}

/// Volumetric DHW draw [L] recorded by a storage heater's observer, evaluated
/// at the post-step top-node temperature's density.
pub(crate) fn storage_observer_draw_volume_l(
    equipment_name: &str,
    total_kg_s: f64,
    post_step_top_temp_c: f64,
    dt: Duration,
) -> crate::Result<f64> {
    dhw_draw_volume_l(
        equipment_name,
        total_kg_s,
        hares_physics::water_density_kg_m3(post_step_top_temp_c),
        dt,
    )
}

/// Validate a checkpointed runtime usage multiplier and return its canonical
/// value, naming the equipment when a corrupt value is restored.
pub(crate) fn restore_runtime_usage_multiplier(
    equipment_name: &str,
    stored: f64,
) -> crate::Result<f64> {
    validate_usage_multiplier(stored).map_err(|err| {
        HaresError::Equipment(format!(
            "{equipment_name} checkpoint has invalid runtime_usage_multiplier: {err}"
        ))
    })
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

/// Factory skin insulation on a storage water heater tank.
///
/// The exterior blanket model needs the tank's own pre-jacket side-wall
/// resistance. OpenStudio-HPXML's `apply_tank_jacket` assumes 2-inch factory
/// foam (`Standard`) except on fuel-fired storage tanks below the EF 0.7
/// threshold, which carry 1-inch foam (`ThinFuel`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FactorySkinInsulation {
    /// 2-inch factory foam (electric, heat pump, indirect, and fuel tanks with EF >= 0.7).
    Standard,
    /// 1-inch factory foam (fuel-fired storage tanks with EF < 0.7).
    ThinFuel,
}

impl FactorySkinInsulation {
    /// Classify a fuel-fired storage tank's factory skin insulation from its
    /// raw Energy Factor (OpenStudio-HPXML `waterheater.rb` threshold: EF < 0.7).
    pub(super) fn from_fuel_ef(ef: f64) -> Self {
        if ef < 0.7 {
            Self::ThinFuel
        } else {
            Self::Standard
        }
    }

    /// Pre-jacket cylindrical side-wall resistance [m^2*K/W]: factory foam
    /// (R-5 per inch) plus the interior and exterior surface films
    /// (Polly & Burch / OpenStudio-HPXML `waterheater.rb`). Converted through
    /// `r_value_ip_to_si` so this crate carries no imperial conversion constant.
    pub(super) fn pre_skin_r_m2_k_w(self) -> f64 {
        let foam_r_ip = match self {
            Self::Standard => 2.0 * 5.0,
            Self::ThinFuel => 1.0 * 5.0,
        };
        hares_physics::units::r_value_ip_to_si(foam_r_ip + 1.0 / 1.3 + 1.0 / 52.8)
    }
}

/// Apply an exterior side-wall blanket R-value to a storage tank's UA.
///
/// Bounded Model B' (Polly & Burch / OpenStudio-HPXML side-wall subtraction):
/// the blanket insulates only the cylindrical side wall, in parallel with the
/// unjacketed end caps, fittings, and flue paths. When the tank's pre-jacket
/// side-wall conductance sits below its area-weighted share of `ua_base` the
/// result is OpenStudio-HPXML's `apply_tank_jacket`; when a high-EF tank's
/// effective whole-tank resistance exceeds the factory skin resistance the
/// pre-jacket side conductance is capped at that share, so the adjusted UA
/// stays strictly positive and below `ua_base` instead of going negative.
///
/// Fails closed with `HaresError::Equipment` on any non-finite or out-of-domain
/// input, and returns `ua_base` bit for bit when no jacket is configured.
pub(super) fn apply_jacket_r_value(
    ua_base: f64,
    height_m: f64,
    diameter_m: f64,
    jacket_r_m2_k_w: Option<f64>,
    factory_insulation: FactorySkinInsulation,
) -> crate::Result<f64> {
    if !ua_base.is_finite() || ua_base < 0.0 {
        return Err(HaresError::Equipment(format!(
            "jacket UA adjustment requires a finite non-negative base conductance, \
             got ua_base={ua_base}"
        )));
    }
    let Some(jacket_r) = jacket_r_m2_k_w else {
        return Ok(ua_base);
    };
    if !jacket_r.is_finite() || jacket_r < 0.0 {
        return Err(HaresError::Equipment(format!(
            "jacket_r_value_m2_k_w must be finite and non-negative, got {jacket_r}"
        )));
    }
    // No blanket to model: a zero jacket or a zero base conductance is a no-op.
    if jacket_r == 0.0 || ua_base == 0.0 {
        return Ok(ua_base);
    }
    if !height_m.is_finite() || height_m <= 0.0 {
        return Err(HaresError::Equipment(format!(
            "jacket UA adjustment requires a finite positive height, got height_m={height_m}"
        )));
    }
    if !diameter_m.is_finite() || diameter_m <= 0.0 {
        return Err(HaresError::Equipment(format!(
            "jacket UA adjustment requires a finite positive diameter, \
             got diameter_m={diameter_m}"
        )));
    }

    let radius_m = 0.5 * diameter_m;
    let cap_area_m2 = std::f64::consts::PI * radius_m * radius_m;
    let side_area_m2 = std::f64::consts::PI * diameter_m * height_m;
    let total_area_m2 = side_area_m2 + 2.0 * cap_area_m2;
    for (field, area_m2) in [
        ("cap_area_m2", cap_area_m2),
        ("side_area_m2", side_area_m2),
        ("total_area_m2", total_area_m2),
    ] {
        if !area_m2.is_finite() || area_m2 <= 0.0 {
            return Err(HaresError::Equipment(format!(
                "jacket UA adjustment requires finite positive tank areas, \
                 got {field}={area_m2} from height_m={height_m}, diameter_m={diameter_m}"
            )));
        }
    }

    let r_pre_m2_k_w = factory_insulation.pre_skin_r_m2_k_w();
    let ua_side_cap = ua_base * (side_area_m2 / total_area_m2);
    let uncapped = ua_base >= total_area_m2 / r_pre_m2_k_w;
    let ua_side_pre = if uncapped {
        side_area_m2 / r_pre_m2_k_w
    } else {
        ua_side_cap
    };
    let ua_unjacketed = ua_base - ua_side_pre;
    // Rearranged `side_area / (R_side_pre + jacket_r)` with
    // `R_side_pre = side_area / ua_side_pre`: it avoids `Inf / Inf = NaN`
    // as `jacket_r` approaches `f64::MAX`.
    let ua_side_post = ua_side_pre / (1.0 + (ua_side_pre / side_area_m2) * jacket_r);
    let ua_adjusted = if uncapped && (r_pre_m2_k_w + jacket_r).is_finite() {
        // Preserve OpenStudio-HPXML's operation order where it is finite, so
        // uncapped equivalence holds to the reference's own rounding.
        ua_base - (jacket_r / (r_pre_m2_k_w + jacket_r)) * ua_side_pre
    } else {
        ua_unjacketed + ua_side_post
    };

    if !ua_adjusted.is_finite()
        || ua_adjusted <= 0.0
        || ua_adjusted < ua_unjacketed
        || ua_adjusted > ua_base
    {
        return Err(HaresError::Equipment(format!(
            "jacket UA adjustment produced an invalid conductance \
             ua_adjusted={ua_adjusted} for ua_base={ua_base}, \
             jacket_r_value_m2_k_w={jacket_r}"
        )));
    }
    Ok(ua_adjusted)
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

/// The uncapped OpenStudio-HPXML `apply_tank_jacket` side-wall subtraction:
/// `UA_adj = UA_base - (R_jacket / (R_pre + R_jacket)) * (A_side / R_pre)`.
///
/// Shared formula helper used by the storage water heaters' uncapped jacket
/// tests alongside externally reproduced numeric pins for tanks whose
/// pre-jacket side-wall conductance stays below its area-weighted share of the
/// base UA.
#[cfg(test)]
pub(super) fn openstudio_uncapped_side_wall_ua(
    ua_base: f64,
    height_m: f64,
    diameter_m: f64,
    jacket_r_m2_k_w: f64,
    r_pre_m2_k_w: f64,
) -> f64 {
    let side_area_m2 = std::f64::consts::PI * diameter_m * height_m;
    ua_base - (jacket_r_m2_k_w / (r_pre_m2_k_w + jacket_r_m2_k_w)) * (side_area_m2 / r_pre_m2_k_w)
}

#[cfg(test)]
mod tests {
    use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
    use hares_types::{
        BoundaryPolicy, DomainUpdate, EnvironmentState, GridState, HaresError, SCHEDULE_DOMAIN_ID,
        ScheduleSource, WeatherState,
    };

    use super::{
        DEFAULT_FIXTURE_DELIVERY_TEMP_C, FactorySkinInsulation, apply_jacket_r_value,
        draw_schedule_source, hysteresis_call, mains_temp_schedule_source,
        openstudio_uncapped_side_wall_ua, resolve_storage_step_inputs, tmv_hot_fraction,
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
                interzone_exchanges: Vec::new(),
            });
        }
        env
    }

    #[test]
    fn jacket_r_value_matches_openstudio_uncapped_side_wall_ua() {
        // R-10 (hr*ft^2*F/Btu) in SI; the oracle value below pins the result.
        let jacket_r_m2_k_w = hares_physics::units::r_value_ip_to_si(10.0);

        // Standard 2-inch factory foam: the base conductance keeps the
        // pre-jacket side-wall resistance below the area-weighted cap.
        let standard = FactorySkinInsulation::Standard;
        let standard_ua = apply_jacket_r_value(2.0, 1.5, 0.5, Some(jacket_r_m2_k_w), standard)
            .expect("a valid Standard jacket adjusts");
        let standard_oracle = openstudio_uncapped_side_wall_ua(
            2.0,
            1.5,
            0.5,
            jacket_r_m2_k_w,
            standard.pre_skin_r_m2_k_w(),
        );
        assert!(
            standard_ua.to_bits().abs_diff(standard_oracle.to_bits()) <= 1,
            "Standard jacket must match the OpenStudio-HPXML oracle {standard_oracle} \
             within one ULP, got {standard_ua}"
        );
        assert!(
            (standard_ua - 1.403_428_261_540_032_6).abs() < 1e-12,
            "the OpenStudio-HPXML Standard oracle moved: got {standard_ua}"
        );

        // ThinFuel 1-inch factory foam: a higher base conductance keeps the
        // thinner pre-skin side-wall resistance below the cap as well.
        let thin = FactorySkinInsulation::ThinFuel;
        let thin_ua = apply_jacket_r_value(4.0, 1.5, 0.5, Some(jacket_r_m2_k_w), thin)
            .expect("a valid ThinFuel jacket adjusts");
        let thin_oracle = openstudio_uncapped_side_wall_ua(
            4.0,
            1.5,
            0.5,
            jacket_r_m2_k_w,
            thin.pre_skin_r_m2_k_w(),
        );
        assert!(
            thin_ua.to_bits().abs_diff(thin_oracle.to_bits()) <= 1,
            "ThinFuel jacket must match the OpenStudio-HPXML oracle {thin_oracle} \
             within one ULP, got {thin_ua}"
        );
        assert!(
            (thin_ua - 2.535_957_655_632_764).abs() < 1e-12,
            "the OpenStudio-HPXML ThinFuel oracle moved: got {thin_ua}"
        );
    }

    #[test]
    fn jacket_r_value_matches_openstudio_within_one_ulp_at_the_cap_transition() {
        let height_m = 1.5;
        let diameter_m = 0.5;
        let jacket_r = hares_physics::units::r_value_ip_to_si(10.0);
        let radius_m = 0.5 * diameter_m;
        let cap_area_m2 = std::f64::consts::PI * radius_m * radius_m;
        let side_area_m2 = std::f64::consts::PI * diameter_m * height_m;
        let total_area_m2 = side_area_m2 + 2.0 * cap_area_m2;
        let capped_formula = |ua_base: f64| {
            let r_eff_tank = total_area_m2 / ua_base;
            ua_base * (2.0 * cap_area_m2 / total_area_m2) + side_area_m2 / (r_eff_tank + jacket_r)
        };

        for factory in [
            FactorySkinInsulation::Standard,
            FactorySkinInsulation::ThinFuel,
        ] {
            let r_pre = factory.pre_skin_r_m2_k_w();
            let boundary = total_area_m2 / r_pre;
            let below_step = boundary * (1.0 - 1.0e-6);
            let below_ulp = boundary.next_down();
            let above_ulp = boundary.next_up();
            let above_step = boundary * (1.0 + 1.0e-6);

            let adjusted_below_step =
                apply_jacket_r_value(below_step, height_m, diameter_m, Some(jacket_r), factory)
                    .expect("a small step below the cap transition is valid");
            let adjusted_below_ulp =
                apply_jacket_r_value(below_ulp, height_m, diameter_m, Some(jacket_r), factory)
                    .expect("one ULP below the cap transition is valid");
            let adjusted_at_boundary =
                apply_jacket_r_value(boundary, height_m, diameter_m, Some(jacket_r), factory)
                    .expect("the cap transition is a valid jacket adjustment");
            let adjusted_above_ulp =
                apply_jacket_r_value(above_ulp, height_m, diameter_m, Some(jacket_r), factory)
                    .expect("one ULP above the cap transition is valid");
            let adjusted_above_step =
                apply_jacket_r_value(above_step, height_m, diameter_m, Some(jacket_r), factory)
                    .expect("a small step above the cap transition is valid");

            // Below the boundary the capped branch runs and stays strictly
            // above the uncapped subtraction.
            let expected_below_step = capped_formula(below_step);
            let uncapped_below_step =
                openstudio_uncapped_side_wall_ua(below_step, height_m, diameter_m, jacket_r, r_pre);
            assert!(
                (adjusted_below_step - expected_below_step).abs() <= 1e-12,
                "the {factory:?} capped branch below the transition must match {expected_below_step}, \
                 got {adjusted_below_step}"
            );
            assert!(
                adjusted_below_step > uncapped_below_step + 1e-8,
                "below the {factory:?} boundary the capped branch ({adjusted_below_step}) must \
                 separate from the uncapped subtraction ({uncapped_below_step})"
            );

            let expected_below_ulp = capped_formula(below_ulp);
            assert!(
                adjusted_below_ulp
                    .to_bits()
                    .abs_diff(expected_below_ulp.to_bits())
                    <= 4,
                "one ULP below the {factory:?} boundary must match the capped formula within 4 ULP: \
                 adjusted={adjusted_below_ulp}, expected={expected_below_ulp}"
            );

            // At and above the boundary the uncapped branch matches the
            // OpenStudio-HPXML formula within 1 ULP.
            for (label, ua_base, adjusted) in [
                ("at boundary", boundary, adjusted_at_boundary),
                ("one ULP above", above_ulp, adjusted_above_ulp),
                ("step above", above_step, adjusted_above_step),
            ] {
                let oracle = openstudio_uncapped_side_wall_ua(
                    ua_base, height_m, diameter_m, jacket_r, r_pre,
                );
                let ulp_difference = adjusted.to_bits().abs_diff(oracle.to_bits());
                assert!(
                    ulp_difference <= 1,
                    "the {factory:?} {label} must match OpenStudio within one ULP: \
                     adjusted={adjusted}, oracle={oracle}, difference={ulp_difference} ULP"
                );
            }

            // Monotonicity across the transition (both branches increase with
            // ua_base) and tight ULP continuity across the 1-ULP branch switch,
            // where the capped parallel-sum form and the OpenStudio-HPXML
            // subtraction form may differ by rounding at the last bit.
            assert!(
                adjusted_below_step < adjusted_below_ulp
                    && adjusted_below_step < adjusted_at_boundary
                    && adjusted_at_boundary <= adjusted_above_ulp
                    && adjusted_above_ulp < adjusted_above_step,
                "the {factory:?} cap transition must be monotone across the boundary: \
                 below_step={adjusted_below_step}, below_ulp={adjusted_below_ulp}, \
                 at_boundary={adjusted_at_boundary}, above_ulp={adjusted_above_ulp}, \
                 above_step={adjusted_above_step}"
            );
            let across_below_ulp = adjusted_at_boundary
                .to_bits()
                .abs_diff(adjusted_below_ulp.to_bits());
            let across_above_ulp = adjusted_above_ulp
                .to_bits()
                .abs_diff(adjusted_at_boundary.to_bits());
            assert!(
                across_below_ulp <= 2 && across_above_ulp <= 2,
                "the {factory:?} cap transition must be continuous within 2 ULP: \
                 below_to_boundary={across_below_ulp} ULP, boundary_to_above={across_above_ulp} ULP"
            );
        }
    }

    #[test]
    fn jacket_r_value_extreme_resistance_stays_finite_when_uncapped() {
        let height_m = 1.5;
        let diameter_m = 0.5;
        let side_area_m2 = std::f64::consts::PI * diameter_m * height_m;

        for (factory, ua_base) in [
            (FactorySkinInsulation::Standard, 2.0),
            (FactorySkinInsulation::ThinFuel, 4.0),
        ] {
            let adjusted =
                apply_jacket_r_value(ua_base, height_m, diameter_m, Some(f64::MAX), factory)
                    .expect("an uncapped extreme jacket uses the overflow-safe asymptote");
            let unjacketed = ua_base - side_area_m2 / factory.pre_skin_r_m2_k_w();
            assert!(
                adjusted.is_finite() && adjusted > 0.0 && adjusted <= ua_base,
                "the {factory:?} asymptote must be finite, positive, and bounded: {adjusted}"
            );
            assert!(
                (adjusted - unjacketed).abs() <= 1e-12,
                "the {factory:?} asymptote must converge to {unjacketed}, got {adjusted}"
            );
        }
    }

    #[test]
    fn jacket_r_value_guard_conditions_fail_closed() {
        let standard = FactorySkinInsulation::Standard;

        // Exact bitwise no-ops: no jacket, a zero jacket, and a zero base UA.
        for (ua_base, jacket_r) in [(2.0, None), (2.0, Some(0.0)), (0.0, Some(1.761))] {
            let adjusted = apply_jacket_r_value(ua_base, 1.4, 0.55, jacket_r, standard)
                .expect("a no-op jacket adjustment succeeds");
            assert_eq!(
                adjusted.to_bits(),
                ua_base.to_bits(),
                "ua_base={ua_base}, jacket_r={jacket_r:?} must preserve every bit"
            );
        }

        // Invalid base conductance, jacket R-value, and tank dimensions each
        // fail closed with a typed error naming the offending field and value.
        let cases: [(&str, f64, f64, f64, Option<f64>); 17] = [
            ("ua_base", f64::NAN, 1.4, 0.55, Some(1.761)),
            ("ua_base", f64::INFINITY, 1.4, 0.55, Some(1.761)),
            ("ua_base", -1.0, 1.4, 0.55, Some(1.761)),
            // Base validation precedes the absent-jacket no-op.
            ("ua_base", f64::NAN, 1.4, 0.55, None),
            ("jacket_r_value_m2_k_w", 2.0, 1.4, 0.55, Some(f64::NAN)),
            ("jacket_r_value_m2_k_w", 2.0, 1.4, 0.55, Some(f64::INFINITY)),
            ("jacket_r_value_m2_k_w", 2.0, 1.4, 0.55, Some(-1.0)),
            // Jacket validation precedes the zero-base no-op.
            ("jacket_r_value_m2_k_w", 0.0, 1.4, 0.55, Some(-1.0)),
            ("height_m", 2.0, 0.0, 0.55, Some(1.761)),
            ("height_m", 2.0, f64::NAN, 0.55, Some(1.761)),
            ("height_m", 2.0, f64::INFINITY, 0.55, Some(1.761)),
            ("height_m", 2.0, -1.0, 0.55, Some(1.761)),
            ("diameter_m", 2.0, 1.4, 0.0, Some(1.761)),
            ("diameter_m", 2.0, 1.4, f64::NAN, Some(1.761)),
            ("diameter_m", 2.0, 1.4, f64::INFINITY, Some(1.761)),
            ("diameter_m", 2.0, 1.4, -1.0, Some(1.761)),
            // Finite dimensions whose derived cap area overflows f64.
            ("cap_area_m2", 2.0, f64::MAX, f64::MAX, Some(1.761)),
        ];
        for (field, ua_base, height_m, diameter_m, jacket_r) in cases {
            let err = apply_jacket_r_value(ua_base, height_m, diameter_m, jacket_r, standard)
                .expect_err("an out-of-domain jacket input must fail closed");
            assert!(
                matches!(err, HaresError::Equipment(_)),
                "{field}: expected HaresError::Equipment, got {err:?}"
            );
            let offending_value = match field {
                "ua_base" => ua_base,
                "jacket_r_value_m2_k_w" => jacket_r.expect("invalid jacket cases carry a value"),
                "height_m" => height_m,
                "diameter_m" => diameter_m,
                "cap_area_m2" => {
                    let radius_m = 0.5 * diameter_m;
                    std::f64::consts::PI * radius_m * radius_m
                }
                _ => unreachable!("the table covers every diagnostic field"),
            };
            let message = err.to_string();
            assert!(
                message.contains(field) && message.contains(&offending_value.to_string()),
                "the jacket error must name {field} and its value {offending_value}, got: {message}"
            );
        }
    }

    #[test]
    fn jacket_r_value_rejects_an_underflowed_zero_conductance() {
        // Finite extreme geometry can round the side-wall share to the whole
        // base UA while the post-jacket side conductance underflows to zero.
        // The resulting zero total UA violates the positive-conductance
        // invariant and must not escape as a successful adjustment.
        let diameter_m = 1.0e-160;
        let height_m = 1.0e-300 / (std::f64::consts::PI * diameter_m);
        let err = apply_jacket_r_value(
            1.0e-320,
            height_m,
            diameter_m,
            Some(f64::MAX),
            FactorySkinInsulation::Standard,
        )
        .expect_err("an underflowed zero adjusted UA must fail closed");
        assert!(matches!(err, HaresError::Equipment(_)));
        assert!(
            err.to_string().contains("ua_adjusted=0"),
            "the error must name the invalid adjusted value, got: {err}"
        );
    }

    #[test]
    fn jacket_r_value_caps_high_ef_tanks_and_converges_to_the_end_cap_asymptote() {
        // Shipped ResStock high-EF electric tank: 30 gal rated times the 0.9
        // electric volume correction (27 gal), 1.2 m tall. Its effective
        // whole-tank resistance exceeds the 2-inch factory skin resistance, so
        // the OpenStudio-HPXML subtraction would go negative and the
        // area-weighted cap must bind instead.
        let ua_base = 0.413_846_338_589_212_8;
        let volume_m3 = 27.0 * hares_physics::units::volume_gal_to_m3(1.0);
        let height_m = 1.2;
        let diameter_m = (4.0 * volume_m3 / (std::f64::consts::PI * height_m)).sqrt();
        let standard = FactorySkinInsulation::Standard;

        let ua_r6 = apply_jacket_r_value(
            ua_base,
            height_m,
            diameter_m,
            Some(hares_physics::units::r_value_ip_to_si(6.2)),
            standard,
        )
        .expect("the R-6.2 jacket adjusts");
        assert!(
            (ua_r6 - 0.325_611_144_613_209_2).abs() < 1e-12,
            "the capped R-6.2 conductance moved: got {ua_r6}"
        );
        assert!(
            ua_r6 > 0.0 && ua_r6 < ua_base,
            "the capped conductance must stay positive and below ua_base: {ua_r6}"
        );

        let ua_r20 = apply_jacket_r_value(
            ua_base,
            height_m,
            diameter_m,
            Some(hares_physics::units::r_value_ip_to_si(20.0)),
            standard,
        )
        .expect("the R-20 jacket adjusts");
        assert!(
            (ua_r20 - 0.228_982_753_320_205_15).abs() < 1e-12,
            "the capped R-20 conductance moved: got {ua_r20}"
        );
        assert!(
            ua_r20 > 0.0 && ua_r20 < ua_r6,
            "a thicker jacket must lower the capped conductance: {ua_r20} < {ua_r6}"
        );

        // As the jacket R grows without bound the adjusted UA converges to the
        // unjacketed end-cap conductance (the base UA minus the area-weighted
        // side-wall cap), staying finite and positive all the way to f64::MAX.
        let radius_m = 0.5 * diameter_m;
        let cap_area_m2 = std::f64::consts::PI * radius_m * radius_m;
        let side_area_m2 = std::f64::consts::PI * diameter_m * height_m;
        let unjacketed_bound = ua_base * (2.0 * cap_area_m2) / (side_area_m2 + 2.0 * cap_area_m2);
        for jacket_r in [1.0e12, f64::MAX] {
            let ua = apply_jacket_r_value(ua_base, height_m, diameter_m, Some(jacket_r), standard)
                .expect("an extreme jacket R converges instead of overflowing");
            assert!(
                ua.is_finite() && ua > 0.0,
                "the asymptote must stay finite and positive at jacket R {jacket_r}: {ua}"
            );
            assert!(
                (ua - unjacketed_bound).abs() < 1e-9,
                "the adjusted UA must converge to the unjacketed end-cap conductance \
                 {unjacketed_bound} at jacket R {jacket_r}, got {ua}"
            );
        }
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

    use super::{dhw_draw_volume_l, dhw_flow_m3_s, scale_dhw_draws};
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
            interzone_exchanges: Vec::new(),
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

    #[test]
    fn scale_dhw_draws_passes_through_at_one_and_scales_both_streams_once() {
        let passthrough = scale_dhw_draws("WH", 0.03, 0.01, 1.0).expect("1.0 is valid");
        assert_eq!(passthrough.fixture_kg_s.to_bits(), 0.03_f64.to_bits());
        assert_eq!(passthrough.appliance_kg_s.to_bits(), 0.01_f64.to_bits());
        assert_eq!(
            passthrough.total_kg_s.to_bits(),
            (0.03_f64 + 0.01_f64).to_bits()
        );

        let doubled = scale_dhw_draws("WH", 0.03, 0.01, 2.0).expect("2.0 is valid");
        assert_eq!(doubled.fixture_kg_s, 0.06);
        assert_eq!(doubled.appliance_kg_s, 0.02);
        assert_eq!(doubled.total_kg_s, 0.08);

        let zero = scale_dhw_draws("WH", 0.03, 0.01, 0.0).expect("0.0 is valid");
        assert_eq!(zero.fixture_kg_s, 0.0);
        assert_eq!(zero.appliance_kg_s, 0.0);
        assert_eq!(zero.total_kg_s, 0.0);
    }

    #[test]
    fn scale_dhw_draws_rejects_non_finite_operands_scaled_draws_and_sums() {
        for (fixture, appliance, multiplier) in [
            (f64::NAN, 0.0, 1.0),
            (0.0, f64::INFINITY, 1.0),
            (0.0, 0.0, f64::NAN),
            (0.0, 0.0, -1.0),
            (f64::MAX, 0.0, 2.0),
            (f64::MAX, f64::MAX, 1.0),
        ] {
            let err = scale_dhw_draws("WH", fixture, appliance, multiplier)
                .expect_err("non-finite or overflowing draw must fail closed");
            assert!(
                err.to_string().contains("WH"),
                "error must name the equipment: {err}"
            );
        }
    }

    #[test]
    fn dhw_conversions_fail_closed_on_non_finite_density_or_overflow() {
        assert!(dhw_flow_m3_s("WH", 0.01, f64::NAN).is_err());
        assert!(dhw_flow_m3_s("WH", 0.01, 0.0).is_err());
        assert!(dhw_flow_m3_s("WH", 0.01, 1000.0).is_ok());
        assert!(dhw_draw_volume_l("WH", 0.01, f64::NAN, Duration::from_secs(60)).is_err());
        assert!(dhw_draw_volume_l("WH", f64::MAX, 1000.0, Duration::from_secs(60)).is_err());
        assert!(dhw_draw_volume_l("WH", 0.01, 1000.0, Duration::from_secs(60)).is_ok());
    }
}
