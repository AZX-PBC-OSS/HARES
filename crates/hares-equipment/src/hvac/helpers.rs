//! Shared helper utilities for HVAC equipment implementations.
//!
//! # Config access policy
//!
//! `get_f64`, `get_str`, `get_bool`, and `first_f64` must not appear in built-in
//! equipment `init()` bodies. Built-in equipment uses typed config structs;
//! these accessors remain available only for compatibility helpers and
//! custom-equipment adapter paths outside init.

use std::time::Duration;

use hares_types::normalize_ascii;
use hares_types::{
    BusId, ControlCapabilities, ControlSignal, DRLevel, EnvironmentState, EquipmentDescriptor,
    FuelType, HaresError, HvacControllerSnapshot, HvacControllerUpdate, LoopId, OperatingMode,
    PortDeclaration, ResolvedHvacController, Telemetry, TelemetrySlotCache, ThermostatAxes,
    ThermostatAxis, ZoneId, demand_response_command,
};

use crate::{ConfigPayload, EquipmentConfig};

use super::equivalent_battery::EquivalentBatteryWindow;
use super::hvac_core::MAX_CONDITIONED_ZONE_TEMP_C;
use super::thermostat::{DrSetpoint, ThermostatMode, ThermostatSetpointState, lookup_zone_temp};

use crate::HvacEquipment;

#[doc(hidden)]
/// Compatibility helper for legacy/raw config paths outside built-in `init()`
/// bodies. Do not use this in new built-in equipment initialization code.
pub fn first_f64(config: &EquipmentConfig, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|key| config.get_f64(key))
}

fn validate_u16_id(raw: f64) -> bool {
    raw.is_finite() && raw >= 0.0 && raw.fract() == 0.0 && raw <= u16::MAX as f64
}

/// The zone a config names, fail-closed: delegates to the single strict
/// parser in [`crate::config`], so a malformed zone (0, negative,
/// fractional, out of range, non-finite, or a wrong type) is a typed error
/// rather than reading as absent.
pub fn zone_id_from_config(config: &EquipmentConfig) -> crate::Result<Option<ZoneId>> {
    crate::config::parse_zone_id_key(config, crate::config::KEY_ZONE_ID)
}

/// The zone a unit that conditions the dwelling's own air serves: the
/// config's zone_id, else the zone the unit already carries, else the
/// dwelling zone map's indoor (conditioned) zone. A unit with none of these
/// has no zone to condition: a typed error naming it.
pub(crate) fn resolve_served_zone(
    config: &EquipmentConfig,
    current: Option<ZoneId>,
) -> crate::Result<ZoneId> {
    zone_id_from_config(config)?
        .or(current)
        .or_else(|| {
            config
                .zone_map
                .as_ref()
                .and_then(|map| map.get(hares_types::ZoneRole::Indoor))
        })
        .ok_or_else(|| {
            HaresError::Equipment(format!(
                "{}: no zone_id and no conditioned zone in the dwelling zone map; \
                 the unit has no zone to serve",
                config.name
            ))
        })
}

/// `leading` followed by the served zone's thermal (and, for units that
/// move moisture, humidity) port; no zone port while the zone is unresolved.
pub(crate) fn served_zone_ports(
    leading: &[PortDeclaration],
    zone: Option<ZoneId>,
    humidity: bool,
) -> Vec<PortDeclaration> {
    let zone_ports = zone.into_iter().flat_map(|zone| {
        std::iter::once(PortDeclaration::thermal(zone))
            .chain(humidity.then(|| PortDeclaration::humidity(zone)))
    });
    leading.iter().copied().chain(zone_ports).collect()
}

/// Parse an optional `ZoneId` from a named config key, fail-closed: the
/// single strict parser in [`crate::config`], so a malformed value is a
/// typed error rather than reading as absent.
pub fn parse_zone_id_key(config: &EquipmentConfig, key: &str) -> crate::Result<Option<ZoneId>> {
    crate::config::parse_zone_id_key(config, key)
}

pub fn loop_id_from_config(config: &EquipmentConfig, keys: &[&str]) -> Option<LoopId> {
    let raw = first_f64(config, keys).or_else(|| typed_first_f64(config, keys))?;
    if !validate_u16_id(raw) {
        return None;
    }
    Some(LoopId(raw as u16))
}

/// The typed config's loop id, or the init error naming the equipment.
///
/// Every resolved loop-side equipment carries the loop id its wiring or loop
/// allocation assigned; an equipment whose config names none cannot declare
/// its hydronic loop, and loop 0 is the unassigned sentinel, not a loop.
pub fn require_loop_id(loop_id: Option<u16>, kind: &str, name: &str) -> crate::Result<LoopId> {
    loop_id.map(LoopId).ok_or_else(|| {
        HaresError::Equipment(format!(
            "{kind} '{name}': its config carries no fluid loop id. Every resolved \
             loop-side equipment carries the loop id its wiring or loop allocation \
             assigned, and an equipment without one cannot declare its hydronic loop"
        ))
    })
}

pub fn lookup_zone(
    env: &EnvironmentState,
    zone_id: ZoneId,
) -> crate::Result<&hares_types::ZoneState> {
    env.zones
        .iter()
        .find(|zone| zone.id == zone_id)
        .ok_or_else(|| HaresError::Equipment(format!("zone {zone_id:?} not found")))
}

fn typed_f64(config: &EquipmentConfig, key: &str) -> Option<f64> {
    match &config.payload {
        ConfigPayload::Typed { data, .. } => data.get(key).and_then(|v| v.as_f64()),
        ConfigPayload::Raw { .. } => None,
    }
}

fn typed_first_f64(config: &EquipmentConfig, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|key| typed_f64(config, key))
}

pub fn parse_fuel_type(raw: Option<&str>) -> Option<FuelType> {
    match normalize_ascii(raw?).as_str() {
        "electric" | "electricity" | "elec" => Some(FuelType::Electric),
        "gas" | "natural_gas" | "natural gas" => Some(FuelType::Gas),
        "propane" => Some(FuelType::Propane),
        "oil" | "fuel_oil" | "fuel oil" | "fuel oil 1" | "fuel oil 2" | "fuel oil 4"
        | "fuel oil 5/6" | "kerosene" | "diesel" => Some(FuelType::Oil),
        "wood" => Some(FuelType::Wood),
        "wood pellets" | "wood_pellets" | "wood pellet" | "woodpellet" | "wood_pellet" => {
            Some(FuelType::WoodPellet)
        }
        "coal" | "anthracite coal" | "anthracite_coal" | "bituminous coal" | "bituminous_coal"
        | "coke" => Some(FuelType::Coal),
        "none" | "no_fuel" | "no fuel" | "nofuel" => Some(FuelType::None),
        _ => None,
    }
}

/// Read the combustion fuel for an infallible equipment constructor.
///
/// Constructors expose a descriptor before `init()` runs, so the descriptor
/// must not retain the natural-gas placeholder when the config declares
/// another fuel. An absent or malformed value still maps to that placeholder;
/// the fallible typed `init()` boundary validates the config before stepping.
pub fn combustion_fuel_from_config(config: &EquipmentConfig) -> FuelType {
    let raw = match &config.payload {
        ConfigPayload::Typed { data, .. } => data.get("fuel_type").and_then(|value| value.as_str()),
        ConfigPayload::Raw { .. } => config.get_str("fuel_type"),
    };
    parse_fuel_type(raw).unwrap_or(FuelType::Gas)
}

/// Resolves the current thermostat schedule on a control path that returns
/// before `update_mode`, consuming any matching preparation marker from Step 1c
/// so stateful schedule sources are read at most once per timestep.
///
/// The ordinary thermostat path resolves in `update_mode` (or
/// `update_heating_control`); calling this there as well would advance stateful
/// schedule sources twice within a control pass. A shortcut resolves once per
/// timestep when preparation skipped the read, so typed setpoint inspection
/// never exposes the preceding step's tier. A read failure follows the ordinary
/// path: the following equipment step fails with its cause.
pub fn resolve_setpoints_for_control_shortcut(hvac: &mut HvacEquipment, env: &EnvironmentState) {
    if let Err(err) = hvac
        .thermostat_fsm
        .consume_or_resolve_profile_setpoints(env)
    {
        let err = HaresError::Equipment(format!("{:?}: {err}", hvac.config.equipment_type));
        hvac.record_control_error(err);
    }
}

/// Grid-outage gate shared by all HVAC `update_control` implementations
/// (water-heater precedent: force off at the **root of dispatch**, never by
/// zeroing only the reported draw).
///
/// Returns `true` and zeroes the duty cycle when the home bus is
/// de-energized ([`hares_types::GridState::bus_energized`] is `false`):
/// no supply power exists, so the equipment cannot run regardless of
/// thermostat calls, `ModeOverride`, or DR state — callers must place this
/// check *before* mode-override handling and return `OperatingMode::Off`.
/// Battery-/generator-backed (islanded) homes keep an energized bus, so
/// this gate stays open for them by construction.
///
/// Timers and thermostat hysteresis resume normally once power returns;
/// callers with compressor off-timers must advance them as for any forced
/// off (mirroring the heat-pump water heater's outage behaviour).
pub fn outage_forces_off(
    hvac: &mut HvacEquipment,
    env: &EnvironmentState,
    bus_id: hares_types::BusId,
) -> bool {
    if env.grid.bus_energized(bus_id) {
        return false;
    }
    resolve_setpoints_for_control_shortcut(hvac, env);
    hvac.runtime.duty_cycle = 0.0;
    true
}

/// The unavailable-period gate shared by all HVAC `update_control`
/// implementations, beside the outage gate: a step whose
/// [`UnavailablePeriodState`] zeroes the unit's axis's row (`space_heating`
/// under a `Power Outage` or a `No Space Heating` period, `space_cooling`
/// likewise) forces the duty cycle to 0 with the setpoint unchanged.
/// OpenStudio-HPXML zeroes every system's heating (cooling) load fraction
/// during the period and leaves the thermostat setpoints alone
/// (`resources/hvac.rb:42-71`, `resources/schedules.rb:1438-1441, 1455`,
/// v1.12.0). `heating_axis` and `cooling_axis` state the axes this unit
/// serves.
///
/// Returns `true` and zeroes the duty cycle when the gate closes.
pub fn unavailable_period_forces_off(
    hvac: &mut HvacEquipment,
    env: &EnvironmentState,
    heating_axis: bool,
    cooling_axis: bool,
) -> bool {
    let flags = env.unavailable_periods;
    let period_off = (heating_axis && flags.zeroes_space_heating())
        || (cooling_axis && flags.zeroes_space_cooling());
    if !period_off {
        return false;
    }
    resolve_setpoints_for_control_shortcut(hvac, env);
    hvac.runtime.duty_cycle = 0.0;
    true
}

/// Floor for the band span a cycling unit's runtime fraction divides by, so
/// a narrow hysteresis does not saturate the fraction a hair's breadth past
/// the release edge.
pub const MIN_LOAD_FRACTION_DEADBAND_C: f64 = 0.5;

/// The runtime fraction of rated capacity a cycling unit delivers within the
/// step: the zone's position between the thermostat's release edge (fraction
/// 0) and its full-capacity edge (fraction 1), clamped to [0, 1].
///
/// A cycling unit no longer runs whole steps at full capacity or off: it
/// delivers within the step the fraction of capacity the zone needs to reach
/// and hold the setpoint band, and its electric or fuel input follows the
/// runtime fraction with the part-load degradation applied where the
/// reference applies one (EnergyPlus `DXCoils.cc:9859`:
/// `CoolingCoilRuntimeFraction = PartLoadRatio / PLF`, the PLF curve clamped
/// to [0.7, 1]; fuel and resistance coils scale their delivered load and
/// energy by the part-load ratio per `HeatingCoils.cc:1873-1874`). OCHRE
/// runs the same part-load delivery through duty-cycle control at sub-hourly
/// resolution (HVAC.py:315-317, 328-333).
///
/// `released_c` is the threshold the unit's mode releases at (the heating
/// turn-off, the cooling turn-off) and `full_c` the one it turns on at (the
/// heating turn-on, the cooling turn-on): one formula for both axes, the
/// band signed so the fraction runs 0 at the release edge to 1 at the call
/// edge. The span is held to at least [`MIN_LOAD_FRACTION_DEADBAND_C`] so a
/// narrow hysteresis modulates over the same 0.5 C the wider bands do.
#[must_use]
pub fn cycling_load_fraction(zone_temp_c: f64, released_c: f64, full_c: f64) -> f64 {
    let band = full_c - released_c;
    if band.abs() <= f64::EPSILON {
        // A degenerate band resolves no fraction; the thresholds are
        // validated to at least MIN_THERMOSTAT_BAND_C apart at construction.
        return 0.0;
    }
    let span = band.signum() * band.abs().max(MIN_LOAD_FRACTION_DEADBAND_C);
    ((zone_temp_c - released_c) / span).clamp(0.0, 1.0)
}

/// Nets the zone's non-HVAC port share out of a cycling unit's band-position
/// duty estimate.
///
/// The band-position fraction reads the zone's net response, which already
/// carries the non-HVAC gains' effect, and those gains also enter the zone
/// through their own ports in the same step. The HVAC's own share of the
/// delivery therefore excludes them: the delivery is the band estimate less
/// the share, the same netting `solve_ideal_capacity_for_target` applies to
/// its capacity. Netting shifts the controller's settling point up by the
/// share over the effective capacity, which is what aligns the cycling
/// path's hold with the ideal path's.
///
/// A saturated band estimate (1.0) stays 1.0: the unit is at capacity, so
/// there is no part-load estimate to correct and the thermostat's
/// full-fraction pin keeps its exact value.
#[must_use]
pub fn netted_cycling_duty(
    band_fraction: f64,
    non_hvac_input_w: f64,
    rated_capacity_w: f64,
) -> f64 {
    if band_fraction >= 1.0 || band_fraction <= 0.0 {
        return band_fraction.clamp(0.0, 1.0);
    }
    if rated_capacity_w <= 0.0 {
        return band_fraction;
    }
    (band_fraction - non_hvac_input_w / rated_capacity_w).clamp(0.0, 1.0)
}

fn simple_heating_dr_setpoint_offset_c(level: hares_types::DRLevel) -> f64 {
    match level {
        hares_types::DRLevel::Normal | hares_types::DRLevel::GridEmergency => 0.0,
        hares_types::DRLevel::Moderate => -1.0,
        hares_types::DRLevel::High => -2.0,
        hares_types::DRLevel::Critical => -3.0,
    }
}

/// The setpoint tiers a simple heating unit reports through
/// [`crate::Equipment::thermostat_setpoint_state`]: one heating axis, with
/// the current demand-response level's offset composed onto the scheduled
/// tier, mirroring [`update_heating_control`]. Reading the level rather than
/// the dispatch scratch offset keeps an early-return shed or mode override
/// from exposing a previous event's adjustment.
pub(crate) fn simple_heating_setpoint_state(
    hvac: &HvacEquipment,
    dr_level: hares_types::DRLevel,
) -> ThermostatSetpointState {
    hvac.thermostat_fsm.setpoint_state(
        ThermostatAxes::One(ThermostatAxis::Heating),
        DrSetpoint::on_scheduled_tier(
            ThermostatAxis::Heating,
            simple_heating_dr_setpoint_offset_c(dr_level),
        ),
    )
}

/// Preparation half of the single-commit control split for simple heating
/// equipment (furnaces, boilers, baseboards).
///
/// Resolves the current-step schedule setpoints the solver's pre-dispatch
/// `ideal_target()` reads, without committing any control state. The
/// committing pass ([`update_heating_control`] via the owner's
/// `update_control`) runs after actor dispatch; this pass runs before it, so
/// the pair reads each stateful schedule source exactly once per timestep.
///
/// The early exits mirror the committing pass's forced-off branches, so
/// preparation never reads a schedule the commit will not use for
/// `ideal_target()`: a de-energized bus, an unavailable heating period, a
/// forced mode override, a `GridEmergency` shed, or the conditioned-zone
/// safety cutoff. A schedule read failure is recorded on the core, naming the
/// equipment, for the committing pass to fail closed on.
pub fn prepare_heating_control(
    hvac: &mut HvacEquipment,
    env: &EnvironmentState,
    bus_id: hares_types::BusId,
    mode_override: Option<OperatingMode>,
    dr_level: hares_types::DRLevel,
    equipment_name: &str,
) {
    // A de-energized bus or an unavailable heating period forces the unit off
    // before the committing pass runs the thermostat.
    if !env.grid.bus_energized(bus_id) || env.unavailable_periods.zeroes_space_heating() {
        return;
    }
    // A forced mode override or a GridEmergency shed bypasses thermostat
    // resolution in the committing pass. DR levels below GridEmergency apply
    // a setpoint offset and still read the schedule.
    if matches!(
        mode_override,
        Some(OperatingMode::Off | OperatingMode::Heating | OperatingMode::On)
    ) || dr_level == hares_types::DRLevel::GridEmergency
    {
        return;
    }
    // The safety cutoff forces the unit off in the committing pass before it
    // runs the thermostat.
    if conditioned_zone_over_safe_temp(hvac, env) {
        return;
    }

    if let Err(err) = hvac.prepare_schedule_setpoints(env) {
        hvac.record_control_error(HaresError::Equipment(format!("{equipment_name}: {err}")));
    }
}
/// Whether the served conditioned zone is above the runaway-temperature safety
/// cutoff. Pure: the preparation early exit, the committing safety cutoff, and
/// the Step 1c preview share this one predicate, so they agree on the boundary.
/// A missing or unreadable zone is not over the cutoff; the committing pass
/// reads the same zone and fails for its own reason.
#[must_use]
fn conditioned_zone_over_safe_temp(hvac: &HvacEquipment, env: &EnvironmentState) -> bool {
    hvac.config
        .zone_id
        .and_then(|zone_id| lookup_zone(env, zone_id).ok())
        .is_some_and(|zone| zone.temperature_c > MAX_CONDITIONED_ZONE_TEMP_C)
}

/// Apply the conditioned-zone runaway-temperature cutoff. Forced heating and
/// ordinary thermostat control share this guard; only outages and unavailable
/// periods precede it.
fn simple_heating_safety_cutoff(
    hvac: &mut HvacEquipment,
    env: &EnvironmentState,
    equipment_name: &str,
) -> bool {
    if !conditioned_zone_over_safe_temp(hvac, env) {
        return false;
    }
    if let Some(zone_id) = hvac.config.zone_id
        && let Ok(zone) = lookup_zone(env, zone_id)
    {
        tracing::warn!(
            equipment = equipment_name,
            zone_temp_c = zone.temperature_c,
            equipment_type = ?hvac.config.equipment_type,
            zone_id = zone_id.0,
            max_safe_temp = MAX_CONDITIONED_ZONE_TEMP_C,
            "Safety cutoff: conditioned zone temperature exceeds max safe limit; forcing heating equipment Off"
        );
    }
    resolve_setpoints_for_control_shortcut(hvac, env);
    hvac.runtime.duty_cycle = 0.0;
    true
}

/// Shared `update_control` logic for simple heating equipment.
///
/// Runs the thermostat FSM and returns the resulting `OperatingMode`.
/// On a `Heating` call a cycling unit's duty cycle is the runtime fraction
/// the zone needs ([`cycling_load_fraction`]); an ideal-capacity unit's duty
/// is preserved for the solver's dispatch to set. All other modes set duty
/// to 0.0 and return `Off`.
///
/// A thermostat control error (a setpoint source whose schedule read
/// fails, a zone the environment lost) is an error naming the equipment;
/// the caller records it for the following step to fail with.
pub fn update_heating_control(
    hvac: &mut HvacEquipment,
    env: &EnvironmentState,
    equipment_name: &str,
) -> crate::Result<OperatingMode> {
    // A unit declared to serve none of its axis load (`space_fraction <= 0.0`)
    // stays in `Standby`: it delivers no heat and draws no power. The declared
    // fraction no longer scales runtime output; the sequential allocator owns
    // the served share, and the override guard above the callers' normal
    // thermostat path prevents forced heating from bypassing this contract.
    if hvac.config.space_fraction <= 0.0 {
        hvac.runtime.duty_cycle = 0.0;
        return Ok(OperatingMode::Standby);
    }
    if simple_heating_safety_cutoff(hvac, env, equipment_name) {
        return Ok(OperatingMode::Off);
    }

    // Consume any matching preparation marker or resolve the current schedule
    // before composing DR onto it. The shared tier resolver preserves a
    // disabled sentinel rather than offsetting it.
    hvac.thermostat_fsm
        .consume_or_resolve_profile_setpoints(env)
        .map_err(|err| HaresError::Equipment(format!("{equipment_name}: {err}")))?;
    let saved_runtime_setpoints = hvac.thermostat_fsm.runtime_setpoints;
    if hvac.runtime.dr_setpoint_offset_c != 0.0 {
        let runtime_heating_c = hvac
            .thermostat_fsm
            .setpoint_state(
                ThermostatAxes::One(ThermostatAxis::Heating),
                DrSetpoint::on_scheduled_tier(
                    ThermostatAxis::Heating,
                    hvac.runtime.dr_setpoint_offset_c,
                ),
            )
            .runtime_heating_c;
        hvac.thermostat_fsm.runtime_setpoints = Some(super::RuntimeSetpointOverride {
            heating_c: runtime_heating_c,
            cooling_c: None,
            deadband_c: saved_runtime_setpoints.and_then(|r| r.deadband_c),
        });
    }

    // Keep the temporary tier in force through both mode and duty-band
    // evaluation. Restore the explicit ThermalSetpoint/ThermalSetpointDelta
    // override only after all control reads are complete.
    let result = match hvac.update_mode_at_current_schedule(env) {
        Ok(super::thermostat::ThermostatMode::Heating) => {
            if !hvac.use_ideal_capacity(env) {
                // Cycling (on/off) mode: deliver the runtime fraction the
                // zone needs to reach and hold the setpoint band.
                let zone_temp_c = hvac
                    .config
                    .zone_id
                    .and_then(|zone| lookup_zone(env, zone).ok())
                    .map(|zone| zone.temperature_c)
                    .unwrap_or(f64::NAN);
                let ((heat_zero, heat_full), _) = hvac.thermostat_fsm.duty_bands();
                let band_fraction = cycling_load_fraction(zone_temp_c, heat_zero, heat_full);
                hvac.runtime.duty_cycle = netted_cycling_duty(
                    band_fraction,
                    hvac.runtime.non_hvac_input_w,
                    hvac.rated_capacity_w(super::thermostat::ThermostatMode::Heating),
                );
            } else {
                hvac.runtime.duty_cycle = hvac.runtime.duty_cycle.clamp(0.0, 1.0);
            }
            Ok(OperatingMode::Heating)
        }
        Ok(_) => {
            if !hvac.use_ideal_capacity(env) {
                hvac.runtime.duty_cycle = 0.0;
            }
            Ok(OperatingMode::Off)
        }
        Err(err) => Err(HaresError::Equipment(format!("{equipment_name}: {err}"))),
    };
    hvac.record_cross_tier_warning(equipment_name);

    hvac.thermostat_fsm.runtime_setpoints = saved_runtime_setpoints;
    result
}

/// Apply solver-driven ideal heating capacity for simple heating equipment.
///
/// `capacity_w` is interpreted as post-DSE delivered heating capacity [W]. The
/// control inverts the effective duct DSE to recover the pre-DSE capacity the
/// unit must generate, then converts that to a duty-cycle fraction against the
/// rated thermal capacity. A `forced_off` unit (a zero declared fraction, a
/// forced mode override, a GridEmergency shed, a DR-suppressed call, or a
/// step-local outage/unavailable/safety cutoff) keeps its duty at 0.0: an
/// `IdealCapacity` signal must never re-arm a unit whose current-step controls
/// forced it off.
pub fn apply_simple_heating_ideal_capacity_control(
    hvac: &mut HvacEquipment,
    signal: &ControlSignal,
    rated_capacity_w: f64,
    forced_off: bool,
) {
    if let ControlSignal::IdealCapacity { capacity_w, .. } = signal {
        let duty = if forced_off || rated_capacity_w <= 0.0 {
            0.0
        } else {
            hvac.pre_dse_capacity_w(*capacity_w).max(0.0) / rated_capacity_w
        };
        hvac.thermostat_fsm.thermostat.use_ideal_capacity = true;
        hvac.runtime.duty_cycle = duty.clamp(0.0, 1.0);
    }
}

/// The step's forced-off state for a simple heating unit: a zero declared
/// fraction, a de-energized bus, an unavailable heating period, a forced
/// `Off`, a GridEmergency shed, the conditioned-zone safety cutoff, or a DR
/// offset that suppresses a base thermostat heating call. The caller refreshes
/// this after schedule preparation and before the committing pass so a late
/// ideal-capacity signal observes the current step's control state.
#[must_use]
pub fn simple_heating_forced_off(
    hvac: &HvacEquipment,
    env: &EnvironmentState,
    bus_id: BusId,
    mode_override: Option<OperatingMode>,
    dr_level: hares_types::DRLevel,
) -> bool {
    if hvac.has_control_error()
        || hvac.config.space_fraction <= 0.0
        || !env.grid.bus_energized(bus_id)
        || env.unavailable_periods.zeroes_space_heating()
        || matches!(mode_override, Some(OperatingMode::Off))
    {
        return true;
    }
    let Some(zone_id) = hvac.config.zone_id else {
        return false;
    };
    let Ok(zone) = lookup_zone(env, zone_id) else {
        return false;
    };
    // The committing pass applies the safety cutoff before forced heating,
    // and forced heating before DR.
    if zone.temperature_c > MAX_CONDITIONED_ZONE_TEMP_C {
        return true;
    }
    if matches!(
        mode_override,
        Some(OperatingMode::Heating | OperatingMode::On)
    ) {
        return false;
    }
    if dr_level == hares_types::DRLevel::GridEmergency {
        return true;
    }
    let offset_c = simple_heating_dr_setpoint_offset_c(dr_level);
    offset_c != 0.0
        && hvac
            .thermostat_fsm
            .preview_mode_at_prepared(env, zone.temperature_c)
            == ThermostatMode::Heating
        && hvac
            .thermostat_fsm
            .preview_mode_at_prepared_with_scheduled_dr(
                env,
                zone.temperature_c,
                ThermostatAxis::Heating,
                offset_c,
            )
            != ThermostatMode::Heating
}

/// The forced-off state the simple-heating ideal-capacity guard reads: a zero
/// declared fraction, an actor-forced `Off`, a GridEmergency shed, or the
/// step-local `control_forced_off`. Kept separate from `control_forced_off` so
/// a direct `apply_control` or predicate call without a preparation pass still
/// observes the override and the shed.
#[must_use]
pub fn simple_heating_ideal_forced_off(
    hvac: &HvacEquipment,
    mode_override: Option<OperatingMode>,
    dr_level: hares_types::DRLevel,
) -> bool {
    // Configured zero service precedes every override: a late ideal-capacity
    // signal must not re-arm a unit whose declared fraction holds it out of
    // service.
    if hvac.config.space_fraction <= 0.0 {
        return true;
    }
    if hvac.control_forced_off || matches!(mode_override, Some(OperatingMode::Off)) {
        return true;
    }
    if matches!(
        mode_override,
        Some(OperatingMode::Heating | OperatingMode::On)
    ) {
        return false;
    }
    dr_level == hares_types::DRLevel::GridEmergency
}

/// Pure Step 1c preview of a simple heating unit's direct call, matching the
/// committing [`update_heating_control`] decision without mutating state.
///
/// The caller must have run the unit's `prepare_control` for this step so the
/// schedule tier is current. A de-energized bus, an unavailable heating
/// period, a forced `Off`, a GridEmergency shed, a conditioned-zone safety
/// cutoff, a zero space fraction, or a non-positive rated capacity returns
/// `false`; a forced `Heating`/`On` override returns `true`; otherwise the
/// thermostat's prepared mode decides.
#[must_use]
pub fn preview_simple_heating_call(
    hvac: &HvacEquipment,
    env: &EnvironmentState,
    bus_id: BusId,
    mode_override: Option<OperatingMode>,
    dr_level: hares_types::DRLevel,
    rated_capacity_w: f64,
) -> bool {
    if hvac.has_control_error()
        || !env.grid.bus_energized(bus_id)
        || env.unavailable_periods.zeroes_space_heating()
        || matches!(mode_override, Some(OperatingMode::Off))
        || hvac.config.space_fraction <= 0.0
        || !hvac.has_served_zone_delivery()
        || rated_capacity_w <= 0.0
    {
        return false;
    }
    let Some(zone_id) = hvac.config.zone_id else {
        return false;
    };
    let Ok(zone) = lookup_zone(env, zone_id) else {
        return false;
    };
    if conditioned_zone_over_safe_temp(hvac, env) {
        return false;
    }
    // Match `apply_simple_mode_override_in_control`: forced heating precedes
    // DR, but not the conditioned-zone safety cutoff.
    if matches!(
        mode_override,
        Some(OperatingMode::Heating | OperatingMode::On)
    ) {
        return true;
    }
    if dr_level == hares_types::DRLevel::GridEmergency {
        return false;
    }
    hvac.thermostat_fsm
        .preview_mode_at_prepared_with_scheduled_dr(
            env,
            zone.temperature_c,
            ThermostatAxis::Heating,
            simple_heating_dr_setpoint_offset_c(dr_level),
        )
        == ThermostatMode::Heating
}

/// Whether a simple heating unit's solved ideal capacity will deliver, the
/// simple-heating arm of [`crate::Equipment::ideal_capacity_has_delivery`].
///
/// Heating capacity is positive; a solved capacity at or below 1.0 W, a zero
/// space fraction, a non-positive rated capacity, or a forced-off unit
/// delivers nothing.
#[must_use]
pub fn simple_heating_ideal_capacity_has_delivery(
    hvac: &HvacEquipment,
    use_ideal: bool,
    rated_capacity_w: f64,
    solved_capacity_w: f64,
) -> bool {
    use_ideal
        && solved_capacity_w > 1.0
        && hvac.config.space_fraction > 0.0
        && hvac.has_served_zone_delivery()
        && rated_capacity_w > 0.0
        && !hvac.control_forced_off
}

/// Apply `ModeOverride` and `DemandResponse` signals for simple heating-only
/// equipment. Returns `true` when the signal was consumed; the caller should
/// not forward it to `HvacEquipment::apply_control_signal`.
///
/// A demand-response command resolves through [`demand_response_command`], so
/// a non-positive duration releases the unit to `Normal` immediately. A
/// positive duration is stored for the shared step-end countdown
/// ([`advance_simple_heating_dr_duration`]).
pub fn apply_simple_mode_override_and_dr(
    mode_override: &mut Option<OperatingMode>,
    dr_level: &mut DRLevel,
    dr_duration_remaining_s: &mut Option<f64>,
    signal: &ControlSignal,
    equipment_name: &str,
) -> crate::Result<bool> {
    match signal {
        ControlSignal::ModeOverride { mode } => {
            *mode_override = Some(*mode);
            tracing::debug!(
                equipment = equipment_name,
                mode = ?mode,
                "ModeOverride applied"
            );
            Ok(true)
        }
        ControlSignal::ModeOverrideRelease => {
            *mode_override = None;
            tracing::debug!(equipment = equipment_name, "ModeOverrideRelease applied");
            Ok(true)
        }
        ControlSignal::DemandResponse { level, duration_s } => {
            let (resolved_level, resolved_duration_s) =
                demand_response_command(*level, *duration_s);
            *dr_level = resolved_level;
            *dr_duration_remaining_s = resolved_duration_s;
            tracing::debug!(
                equipment = equipment_name,
                level = ?resolved_level,
                duration_s = ?resolved_duration_s,
                "DemandResponse applied"
            );
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// Advances a simple heating unit's finite demand-response timer by one step
/// after the step completes, releasing the event to `Normal` once the timer
/// reaches zero. Mirrors the cooling core's step-end countdown so the release
/// lands before the next step's control pass and the step covered by the event
/// keeps the event's own dispatch level.
pub fn advance_simple_heating_dr_duration(
    hvac: &mut HvacEquipment,
    dr_level: &mut DRLevel,
    dr_duration_remaining_s: &mut Option<f64>,
    dt: Duration,
) {
    let Some(remaining) = dr_duration_remaining_s.as_mut() else {
        return;
    };
    *remaining -= dt.as_secs_f64();
    if *remaining <= 0.0 {
        *dr_duration_remaining_s = None;
        *dr_level = DRLevel::Normal;
        hvac.runtime.dr_setpoint_offset_c = 0.0;
    }
}

/// Builds the persistent controller snapshot for a simple heating checkpoint:
/// the controller metadata and the thermostat's configured switching band.
#[must_use]
pub fn simple_hvac_controller_snapshot(hvac: &HvacEquipment) -> HvacControllerSnapshot {
    HvacControllerSnapshot::new(
        hvac.controller,
        hvac.thermostat_fsm.configured_hysteresis_c(),
    )
}

/// Validates a checkpointed finite demand-response duration before a restore
/// mutates any state.
///
/// The step-end countdown clears a timer as soon as it reaches zero, so any
/// stored value must be finite and strictly positive.
///
/// # Errors
///
/// [`HaresError::Equipment`] when a stored duration is non-finite or
/// non-positive.
pub fn validate_checkpointed_dr_duration_s(
    dr_duration_remaining_s: Option<f64>,
    equipment_name: &str,
) -> crate::Result<()> {
    if let Some(remaining) = dr_duration_remaining_s
        && (!remaining.is_finite() || remaining <= 0.0)
    {
        return Err(HaresError::Equipment(format!(
            "{equipment_name}: checkpointed demand-response duration must be finite and \
             positive, got {remaining}"
        )));
    }
    Ok(())
}

/// Validates a simple heating unit's checkpointed controller snapshot and
/// finite demand-response timer before the restore mutates any state.
///
/// The snapshot's metadata must satisfy its static demand-response capability,
/// and a stored DR duration must satisfy
/// [`validate_checkpointed_dr_duration_s`].
///
/// # Errors
///
/// [`HaresError::Control`] when the metadata declares remote DR addressability
/// without static demand-response capability, and [`HaresError::Equipment`]
/// for an invalid stored DR duration.
pub fn validate_checkpointed_simple_heating_controller(
    snapshot: &HvacControllerSnapshot,
    dr_duration_remaining_s: Option<f64>,
    supports_remote_dr: bool,
    equipment_name: &str,
) -> crate::Result<()> {
    snapshot
        .metadata()
        .validate_remote_dr_support(supports_remote_dr)?;
    validate_checkpointed_dr_duration_s(dr_duration_remaining_s, equipment_name)
}

/// Validates a simple heating controller update through the shared HVAC core
/// without mutating any state. The static demand-response capability comes
/// from the owning equipment descriptor.
///
/// # Errors
///
/// The same errors as [`HvacEquipment::prepare_hvac_controller_update`].
pub fn prepare_simple_hvac_controller_update(
    hvac: &HvacEquipment,
    descriptor: &EquipmentDescriptor,
    update: HvacControllerUpdate,
) -> crate::Result<ResolvedHvacController> {
    let supports_remote_dr = descriptor
        .control_capabilities
        .contains(ControlCapabilities::DEMAND_RESPONSE);
    hvac.prepare_hvac_controller_update(update, supports_remote_dr)
}

/// Applies a simple heating controller update atomically through the shared
/// HVAC core. The static demand-response capability comes from the owning
/// equipment descriptor.
///
/// # Errors
///
/// The same errors as [`HvacEquipment::apply_hvac_controller`].
pub fn apply_simple_hvac_controller_update(
    hvac: &mut HvacEquipment,
    descriptor: &EquipmentDescriptor,
    update: HvacControllerUpdate,
) -> crate::Result<bool> {
    let supports_remote_dr = descriptor
        .control_capabilities
        .contains(ControlCapabilities::DEMAND_RESPONSE);
    hvac.apply_hvac_controller(update, supports_remote_dr)
}

/// Apply ModeOverride and DemandResponse effects in `update_control` for simple
/// heating-only equipment.
///
/// Returns `Some(mode)` when a configured Standby or control override took
/// effect (the caller should return that mode immediately). Returns `None` if
/// normal thermostat control should proceed. When `Some(Off)` is returned, the
/// caller should also zero the duty cycle.
pub fn apply_simple_mode_override_in_control(
    hvac: &mut HvacEquipment,
    mode_override: &mut Option<OperatingMode>,
    dr_level: hares_types::DRLevel,
    equipment_name: &str,
    env: &EnvironmentState,
) -> Option<OperatingMode> {
    // Configured zero service precedes every override: forcing heat must not
    // re-arm a unit whose declared fraction holds it out of service.
    if hvac.config.space_fraction <= 0.0 {
        hvac.runtime.duty_cycle = 0.0;
        return Some(OperatingMode::Standby);
    }
    // Forced heating takes priority over thermostat and DR control, not over
    // the conditioned-zone safety cutoff.
    if matches!(
        *mode_override,
        Some(OperatingMode::Heating | OperatingMode::On)
    ) && simple_heating_safety_cutoff(hvac, env, equipment_name)
    {
        return Some(OperatingMode::Off);
    }
    // ModeOverride takes priority over all thermostat and DR control.
    if let Some(mode) = *mode_override {
        match mode {
            OperatingMode::Off => {
                hvac.runtime.duty_cycle = 0.0;
                tracing::debug!(
                    equipment = equipment_name,
                    "ModeOverride Off: forcing equipment off"
                );
                return Some(OperatingMode::Off);
            }
            OperatingMode::Heating | OperatingMode::On => {
                hvac.runtime.duty_cycle = 1.0;
                hvac.thermostat_fsm.mode = super::ThermostatMode::Heating;
                tracing::debug!(
                    equipment = equipment_name,
                    mode = ?mode,
                    "ModeOverride: forcing equipment to Heating at full duty"
                );
                return Some(OperatingMode::Heating);
            }
            _ => { /* unrecognised modes fall through to normal control */ }
        }
    }

    // DemandResponse curtailing: GridEmergency forces equipment off.
    if dr_level == hares_types::DRLevel::GridEmergency {
        hvac.runtime.duty_cycle = 0.0;
        tracing::debug!(
            equipment = equipment_name,
            "DemandResponse GridEmergency: forcing equipment off"
        );
        return Some(OperatingMode::Off);
    }

    // DR setpoint offset: lower the effective heating setpoint to curtail.
    hvac.runtime.dr_setpoint_offset_c = simple_heating_dr_setpoint_offset_c(dr_level);

    None
}

/// Resolve duct DSE from equipment config.
///
/// Checks for a direct `duct_dse` override first, then builds ASHRAE 152
/// inputs from raw duct parameters and computes DSE dynamically.
///
/// `capacity_low_w` and `fan_flow_low_m3_s` must be `Some` for multi-speed
/// systems so the ASHRAE 152 low-speed branch uses actual low-speed values.
/// Passing `None` for a multi-speed system causes the low-speed branch to fall
/// back to high-speed values, which underestimates duct losses.
pub struct DuctDseContext {
    pub is_heating: bool,
    pub capacity_w: f64,
    pub fan_flow_m3_s: f64,
    pub n_speeds: u8,
    pub capacity_low_w: Option<f64>,
    pub fan_flow_low_m3_s: Option<f64>,
    pub is_heat_pump: bool,
}

pub fn resolve_duct_dse(config: &EquipmentConfig, ctx: &DuctDseContext) -> crate::Result<f64> {
    // Direct override takes priority.
    if let Some(dse) = first_f64(config, &["duct_dse", "duct_distribution_efficiency"]) {
        return Ok(dse.clamp(0.0, 1.0));
    }

    // Check for raw duct params from ASHRAE 152 passthrough.
    let Some(zone_type_str) = config.get_str("duct_zone_type") else {
        return Ok(1.0);
    };
    let Some(zone_type) = parse_ashrae152_zone_type(zone_type_str) else {
        return Ok(1.0);
    };

    let lat = config.get_f64("duct_latitude_deg").unwrap_or(40.0);
    let lon = config.get_f64("duct_longitude_deg").unwrap_or(-100.0);
    let house_vol = config.get_f64("duct_house_volume_m3").ok_or_else(|| {
        HaresError::Equipment(format!(
            "{}: duct_zone_type is set but duct_house_volume_m3 is not; the duct \
             distribution efficiency needs the conditioned volume",
            config.name
        ))
    })?;
    let supply_leak = config.get_f64("duct_supply_leakage_frac").unwrap_or(0.0);
    let supply_area = config.get_f64("duct_supply_area_m2").unwrap_or(0.0);
    let supply_r = config.get_f64("duct_supply_r_m2_k_w").unwrap_or(0.0);
    let return_leak = config.get_f64("duct_return_leakage_frac").unwrap_or(0.0);
    let return_area = config.get_f64("duct_return_area_m2").unwrap_or(0.0);
    let return_r = config.get_f64("duct_return_r_m2_k_w").unwrap_or(0.0);

    // Need positive capacity and fan flow for meaningful DSE calculation.
    if ctx.capacity_w <= 0.0 || ctx.fan_flow_m3_s <= 0.0 {
        return Ok(1.0);
    }

    let (supply_class, return_class) = zone_type.default_leakage_class(ctx.is_heating);
    let supply_class = if supply_leak == 0.0 {
        Some(supply_class)
    } else {
        None
    };
    let return_class = if return_leak == 0.0 {
        Some(return_class)
    } else {
        None
    };

    let input = hares_physics::ashrae152::DuctDseInput {
        zone_type,
        latitude_deg: lat,
        longitude_deg: lon,
        house_volume_m3: house_vol,
        supply_leakage_frac: supply_leak,
        supply_leakage_class: supply_class,
        supply_area_m2: supply_area,
        supply_r_nominal_m2_k_w: supply_r,
        return_leakage_frac: return_leak,
        return_leakage_class: return_class,
        return_area_m2: return_area,
        return_r_nominal_m2_k_w: return_r,
        is_heating: ctx.is_heating,
        capacity_w: ctx.capacity_w,
        fan_flow_m3_s: ctx.fan_flow_m3_s,
        n_speeds: ctx.n_speeds,
        capacity_low_w: ctx.capacity_low_w,
        fan_flow_low_m3_s: ctx.fan_flow_low_m3_s,
        is_heat_pump: ctx.is_heat_pump,
        burial_depth_m: None,
        soil_conductivity_w_m_k: None,
    };

    hares_physics::ashrae152::calculate_dse(&input)
}

fn parse_ashrae152_zone_type(s: &str) -> Option<hares_physics::ashrae152::Ashrae152ZoneType> {
    use hares_physics::ashrae152::Ashrae152ZoneType;
    match s {
        "attic_vented" => Some(Ashrae152ZoneType::AtticVented),
        "attic_vented_radiant_barrier" => Some(Ashrae152ZoneType::AtticVentedRadiantBarrier),
        "attic_unvented" => Some(Ashrae152ZoneType::AtticUnvented),
        "attic_unvented_radiant_barrier" => Some(Ashrae152ZoneType::AtticUnventedRadiantBarrier),
        "garage" => Some(Ashrae152ZoneType::Garage),
        "unvent_unins_crawlspace" => Some(Ashrae152ZoneType::UnventUninsulatedCrawlspace),
        "unvent_crawlspace_ins_floor_wall" => Some(Ashrae152ZoneType::UnventCrawlspaceInsFloorWall),
        "unvent_crawlspace_ins_floor" => Some(Ashrae152ZoneType::UnventCrawlspaceInsFloor),
        "vent_unins_crawlspace" => Some(Ashrae152ZoneType::VentUninsulatedCrawlspace),
        "vent_crawlspace_ins_floor_wall" => Some(Ashrae152ZoneType::VentCrawlspaceInsFloorWall),
        "vent_crawlspace_ins_floor" => Some(Ashrae152ZoneType::VentCrawlspaceInsFloor),
        "unins_basement" => Some(Ashrae152ZoneType::UninsulatedBasement),
        "basement_ins_walls" => Some(Ashrae152ZoneType::BasementInsWalls),
        "basement_ins_ceiling" => Some(Ashrae152ZoneType::BasementInsCeiling),
        "under_slab" => Some(Ashrae152ZoneType::UnderSlab),
        "ext_walls" => Some(Ashrae152ZoneType::ExteriorWalls),
        _ => None,
    }
}

// ── Equivalent Battery Model telemetry helpers ───────────────────────────

/// Slot caches for the shared HVAC helper writers' telemetry channels, so a
/// steady-state step writes each dense slot without hashing its key. A schema
/// change (re-init or restore) refreshes a cache in place.
#[derive(Debug, Default)]
pub(crate) struct HvacHelperTelemetryCaches {
    ebm_efficiency: TelemetrySlotCache,
    ebm_baseline_power_kw: TelemetrySlotCache,
    ebm_energy_kwh: TelemetrySlotCache,
    ebm_min_energy_kwh: TelemetrySlotCache,
    ebm_max_energy_kwh: TelemetrySlotCache,
    ebm_max_power_kw: TelemetrySlotCache,
    pub(crate) high_side_curve_clamped_speed_frac: TelemetrySlotCache,
}

/// Register EBM telemetry keys on an equipment's telemetry map.
///
/// Call once during equipment init. Pre-registers all six EBM keys with 0.0
/// so the telemetry output schema is stable regardless of whether the EBM
/// gate (`zone_capacitance_j_per_k > 0`) is open at runtime.
pub fn register_ebm_telemetry_keys(telemetry: &mut Telemetry) {
    telemetry.insert(hares_types::telemetry_keys::EBM_EFFICIENCY, 0.0);
    telemetry.insert(hares_types::telemetry_keys::EBM_BASELINE_POWER_KW, 0.0);
    telemetry.insert(hares_types::telemetry_keys::EBM_ENERGY_KWH, 0.0);
    telemetry.insert(hares_types::telemetry_keys::EBM_MIN_ENERGY_KWH, 0.0);
    telemetry.insert(hares_types::telemetry_keys::EBM_MAX_ENERGY_KWH, 0.0);
    telemetry.insert(hares_types::telemetry_keys::EBM_MAX_POWER_KW, 0.0);
}

/// Publish the high-side curve-index clamp diagnostic for a fractional-stage
/// biquadratic blend: a warning plus the diagnostic telemetry when the blend
/// reused the last speed stage's curve because the low stage was already the
/// last. The clamp is a configuration smell (the bracket has no high side) and
/// is never silent. `direction` names the load direction in the warning.
///
/// `telemetry` and `caches` are read only under the `observe` feature, so a
/// build without it carries the parameters unused.
#[cfg_attr(not(feature = "observe"), allow(unused_variables))]
pub fn publish_high_side_curve_clamp(
    telemetry: &mut Telemetry,
    caches: &mut HvacHelperTelemetryCaches,
    direction: &str,
    high_side_clamped: bool,
    speed_index: usize,
    num_speeds: usize,
    speed_frac: f64,
) {
    if !high_side_clamped {
        return;
    }
    tracing::warn!(
        speed_index,
        num_speeds,
        speed_frac,
        direction,
        "high-side curve index clamped to the last speed stage"
    );
    #[cfg(feature = "observe")]
    {
        telemetry.set_existing_cached(
            &mut caches.high_side_curve_clamped_speed_frac,
            hares_types::telemetry_keys::HIGH_SIDE_CURVE_CLAMPED_SPEED_FRAC,
            speed_frac,
        );
    }
}

/// The step's equivalent battery window, or `None` when the zone capacitance
/// (`hvac.config.zone_capacitance_j_per_k`, set by the dwelling from the
/// envelope solver) is zero and the model is disabled.
///
/// A step computes it first, before it commits any state, so a failure here
/// leaves the equipment exactly as it was; [`write_ebm_telemetry`] completes
/// it with the step's load once the step has run.
///
/// # Errors
///
/// The window's own errors, and an error when the equipment's zone is not
/// in `env`.
pub(crate) fn step_equivalent_battery(
    hvac: &HvacEquipment,
    env: &EnvironmentState,
) -> crate::Result<Option<EquivalentBatteryWindow>> {
    let cap_j = hvac.config.zone_capacitance_j_per_k;
    if cap_j <= 0.0 {
        return Ok(None);
    }
    let zone_temp_c = lookup_zone_temp(env, hvac.config.served_zone()?)?;
    hvac.equivalent_battery_window(zone_temp_c, cap_j, hvac.eir_at_stage(0))
        .map(Some)
}

/// Completes a step's equivalent battery window with the step's load and
/// publishes it; a disabled model leaves the pre-registered 0.0
/// placeholders.
///
/// `capacity_ideal_w` is the thermal output the step delivers [W] (sensible
/// plus latent cooling for an AC, heating for a heater), the EBM's
/// `capacity_ideal` input (OCHRE HVAC.py:640), giving
/// `baseline_power_w = capacity_ideal_w * rated_eir / 1000`. OCHRE solves
/// the steady-state hold load every step (`solve_ideal_capacity()`,
/// HVAC.py:434-435); the delivered output equals it while the thermostat
/// holds the setpoint and is zero while the unit is off.
///
/// # Errors
///
/// [`EquivalentBatteryWindow::with_load`]'s error for a negative load.
pub(crate) fn write_ebm_telemetry(
    window: Option<EquivalentBatteryWindow>,
    capacity_ideal_w: f64,
    telemetry: &mut Telemetry,
    caches: &mut HvacHelperTelemetryCaches,
) -> crate::Result<()> {
    use hares_types::telemetry_keys as tk;

    let Some(window) = window else {
        return Ok(());
    };
    let ebm = window.with_load(capacity_ideal_w)?;
    telemetry.set_existing_cached(
        &mut caches.ebm_efficiency,
        tk::EBM_EFFICIENCY,
        ebm.efficiency,
    );
    telemetry.set_existing_cached(
        &mut caches.ebm_baseline_power_kw,
        tk::EBM_BASELINE_POWER_KW,
        ebm.baseline_power_w,
    );
    telemetry.set_existing_cached(
        &mut caches.ebm_energy_kwh,
        tk::EBM_ENERGY_KWH,
        ebm.energy_j.unwrap_or(0.0),
    );
    telemetry.set_existing_cached(
        &mut caches.ebm_min_energy_kwh,
        tk::EBM_MIN_ENERGY_KWH,
        ebm.min_energy_j,
    );
    telemetry.set_existing_cached(
        &mut caches.ebm_max_energy_kwh,
        tk::EBM_MAX_ENERGY_KWH,
        ebm.max_energy_j.unwrap_or(0.0),
    );
    telemetry.set_existing_cached(
        &mut caches.ebm_max_power_kw,
        tk::EBM_MAX_POWER_KW,
        ebm.max_power_w.unwrap_or(0.0),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use hares_types::FuelType;

    use crate::{
        EquipmentConfig,
        hvac::heating_config::{ElectricBoilerConfig, GasFurnaceConfig},
    };

    use crate::config::{ConfigPayload, ConfigValue};

    use super::{
        DuctDseContext, HvacHelperTelemetryCaches, advance_simple_heating_dr_duration,
        apply_simple_mode_override_and_dr, cycling_load_fraction, loop_id_from_config,
        netted_cycling_duty, parse_fuel_type, parse_zone_id_key, register_ebm_telemetry_keys,
        resolve_duct_dse, simple_heating_ideal_capacity_has_delivery, step_equivalent_battery,
        validate_checkpointed_simple_heating_controller, write_ebm_telemetry, zone_id_from_config,
    };
    use hares_types::{
        ControlSignal, DRLevel, HvacControllerConnectivity, HvacControllerMetadata,
        HvacControllerSnapshot, HvacControllerWiring, OperatingMode, RemoteDrAddressability,
    };

    /// The simple-heating delivery predicate refuses a non-positive rated
    /// capacity, a zero space fraction, a sub-threshold or wrong-sign solve,
    /// and a step-local forced-off unit.
    #[test]
    fn simple_heating_delivery_predicate_tracks_fraction_and_forced_off() {
        use crate::hvac::hvac_core::{HvacEquipment, HvacEquipmentType};
        use hares_types::ZoneId;

        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        hvac.config.space_fraction = 1.0;
        hvac.control_forced_off = false;
        assert!(simple_heating_ideal_capacity_has_delivery(
            &hvac, true, 10_000.0, 5_000.0
        ));
        assert!(!simple_heating_ideal_capacity_has_delivery(
            &hvac, false, 10_000.0, 5_000.0
        ));
        assert!(!simple_heating_ideal_capacity_has_delivery(
            &hvac, true, 0.0, 5_000.0
        ));
        assert!(!simple_heating_ideal_capacity_has_delivery(
            &hvac, true, 10_000.0, 1.0
        ));
        assert!(!simple_heating_ideal_capacity_has_delivery(
            &hvac, true, 10_000.0, -5_000.0
        ));

        hvac.config.space_fraction = 0.0;
        assert!(!simple_heating_ideal_capacity_has_delivery(
            &hvac, true, 10_000.0, 5_000.0
        ));

        hvac.config.space_fraction = 1.0;
        hvac.control_forced_off = true;
        assert!(!simple_heating_ideal_capacity_has_delivery(
            &hvac, true, 10_000.0, 5_000.0
        ));
    }

    /// The fraction runs 0 at the release edge, 1 at the call edge, and
    /// clamps outside; one formula covers both axes (the heating band's
    /// edges arrive descending, the cooling's ascending).
    #[test]
    fn cycling_load_fraction_runs_zero_at_the_release_edge_to_one_at_the_call_edge() {
        // Cooling: release 23.8, full call 24.8.
        assert!((cycling_load_fraction(23.8, 23.8, 24.8)).abs() < 1e-12);
        assert!((cycling_load_fraction(24.3, 23.8, 24.8) - 0.5).abs() < 1e-12);
        assert!((cycling_load_fraction(24.8, 23.8, 24.8) - 1.0).abs() < 1e-12);
        assert!((cycling_load_fraction(26.0, 23.8, 24.8) - 1.0).abs() < 1e-12);
        assert!((cycling_load_fraction(23.0, 23.8, 24.8)).abs() < 1e-12);
        // Heating: release 20.2 (descending to the call edge 19.2).
        assert!((cycling_load_fraction(20.2, 20.2, 19.2)).abs() < 1e-12);
        assert!((cycling_load_fraction(19.7, 20.2, 19.2) - 0.5).abs() < 1e-12);
        assert!((cycling_load_fraction(19.0, 20.2, 19.2) - 1.0).abs() < 1e-12);
        // A narrow hysteresis modulates over the floored 0.5 C span.
        assert!((cycling_load_fraction(24.2, 23.98, 24.08) - 0.44).abs() < 1e-12);
    }

    /// The netting keeps the saturated edges exact (a full-fraction step
    /// stays full for the RTF pin, a released step stays zero), subtracts
    /// the non-HVAC share over rated capacity in the part-load region, and
    /// clamps at zero when the share exceeds the estimate.
    #[test]
    fn netted_cycling_duty_keeps_the_edges_and_nets_the_share() {
        assert!((netted_cycling_duty(1.0, 500.0, 7_000.0) - 1.0).abs() < 1e-12);
        assert!(netted_cycling_duty(0.0, 500.0, 7_000.0).abs() < 1e-12);
        assert!((netted_cycling_duty(0.5, 700.0, 7_000.0) - 0.4).abs() < 1e-12);
        assert!(netted_cycling_duty(0.05, 700.0, 7_000.0).abs() < 1e-12);
        assert!((netted_cycling_duty(0.5, 700.0, 0.0) - 0.5).abs() < 1e-12);
    }

    #[test]
    fn parse_fuel_type_covers_all_variants() {
        let cases: &[(&str, FuelType)] = &[
            ("electric", FuelType::Electric),
            ("electricity", FuelType::Electric),
            ("Electric", FuelType::Electric),
            ("ELECTRICITY", FuelType::Electric),
            ("gas", FuelType::Gas),
            ("natural_gas", FuelType::Gas),
            ("natural gas", FuelType::Gas),
            ("Gas", FuelType::Gas),
            ("propane", FuelType::Propane),
            ("Propane", FuelType::Propane),
            ("oil", FuelType::Oil),
            ("fuel_oil", FuelType::Oil),
            ("fuel oil", FuelType::Oil),
            ("wood", FuelType::Wood),
            ("Wood", FuelType::Wood),
            ("WOOD", FuelType::Wood),
            ("coal", FuelType::Coal),
            ("Coal", FuelType::Coal),
            ("anthracite coal", FuelType::Coal),
            ("anthracite_coal", FuelType::Coal),
            ("bituminous coal", FuelType::Coal),
            ("bituminous_coal", FuelType::Coal),
            ("coke", FuelType::Coal),
            ("wood pellets", FuelType::WoodPellet),
            ("wood_pellets", FuelType::WoodPellet),
            ("wood pellet", FuelType::WoodPellet),
            ("woodpellet", FuelType::WoodPellet),
            ("wood_pellet", FuelType::WoodPellet),
            ("none", FuelType::None),
            ("no_fuel", FuelType::None),
            ("no fuel", FuelType::None),
            ("nofuel", FuelType::None),
        ];

        for &(input, expected) in cases {
            let got = parse_fuel_type(Some(input));
            assert_eq!(
                got,
                Some(expected),
                "parse_fuel_type({input:?}) should be {expected:?}, got {got:?}"
            );
        }

        assert_eq!(parse_fuel_type(None), None, "None input should return None");
        assert_eq!(
            parse_fuel_type(Some("unknown_fuel")),
            None,
            "unknown fuel should return None"
        );
    }

    #[test]
    fn typed_configs_preserve_identity_fields_for_helper_accessors() {
        let gas_furnace = EquipmentConfig::from_typed(
            "GF".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                equipment_id: Some(42),
                zone_id: Some(7),
                capacity_w: 10_000.0,
                afue: 0.96,
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();
        assert_eq!(
            crate::config::equipment_id_from_config(&gas_furnace).unwrap(),
            Some(42)
        );
        assert_eq!(
            zone_id_from_config(&gas_furnace).unwrap(),
            Some(hares_types::ZoneId(7))
        );

        let boiler = EquipmentConfig::from_typed(
            "EB".to_string(),
            "Electric Boiler".to_string(),
            ElectricBoilerConfig {
                equipment_id: Some(11),
                zone_id: Some(3),
                loop_id: Some(9),
                capacity_w: 8_000.0,
                eir: 1.0,
                ..ElectricBoilerConfig::default()
            },
        )
        .unwrap();
        assert_eq!(
            loop_id_from_config(&boiler, &["loop_id", "hydronic_loop_id"]),
            Some(hares_types::LoopId(9))
        );
    }

    #[test]
    fn zone_id_0_rejected_by_zone_id_from_config() {
        let config = EquipmentConfig::from_typed(
            "Z0".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                zone_id: Some(0),
                capacity_w: 10_000.0,
                afue: 0.96,
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();
        let err = zone_id_from_config(&config)
            .expect_err("zone_id=0 must fail closed (zones are 1-indexed)");
        assert!(
            err.to_string().contains("zone_id") && err.to_string().contains("Z0"),
            "the error must name the key and equipment, got: {err}"
        );
    }

    #[test]
    fn zone_id_1_accepted_by_zone_id_from_config() {
        let config = EquipmentConfig::from_typed(
            "Z1".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                zone_id: Some(1),
                capacity_w: 10_000.0,
                afue: 0.96,
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();
        assert_eq!(
            zone_id_from_config(&config).unwrap(),
            Some(hares_types::ZoneId(1)),
            "zone_id=1 must be accepted"
        );
    }

    #[test]
    fn zone_id_0_rejected_by_parse_zone_id_key() {
        let config = EquipmentConfig::from_typed(
            "Z0".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                zone_id: Some(0),
                capacity_w: 10_000.0,
                afue: 0.96,
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();
        assert!(
            parse_zone_id_key(&config, "zone_id").is_err(),
            "parse_zone_id_key must fail closed on zone_id=0"
        );
    }

    #[test]
    fn loop_id_0_still_accepted_by_loop_id_from_config() {
        let config = EquipmentConfig::from_typed(
            "L0".to_string(),
            "Electric Boiler".to_string(),
            ElectricBoilerConfig {
                loop_id: Some(0),
                zone_id: Some(1),
                capacity_w: 8_000.0,
                eir: 1.0,
                ..ElectricBoilerConfig::default()
            },
        )
        .unwrap();
        assert_eq!(
            loop_id_from_config(&config, &["loop_id", "hydronic_loop_id"]),
            Some(hares_types::LoopId(0)),
            "loop_id=0 must still be accepted (validate_u16_id permits 0)"
        );
    }

    #[test]
    fn zone_id_none_when_zone_id_key_absent_from_config() {
        let config = EquipmentConfig::from_typed(
            "ZN".to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                zone_id: None,
                capacity_w: 10_000.0,
                afue: 0.96,
                ..GasFurnaceConfig::default()
            },
        )
        .unwrap();
        assert_eq!(
            zone_id_from_config(&config).unwrap(),
            None,
            "zone_id_from_config must return None when zone_id key is absent from the typed config"
        );
    }

    fn duct_dse_context() -> DuctDseContext {
        DuctDseContext {
            is_heating: true,
            capacity_w: 12_000.0,
            fan_flow_m3_s: 0.5,
            n_speeds: 1,
            capacity_low_w: None,
            fan_flow_low_m3_s: None,
            is_heat_pump: false,
        }
    }

    fn raw_duct_config(zone_type: &str, supply_leak: f64, return_leak: f64) -> EquipmentConfig {
        EquipmentConfig::with_payload(
            "test".to_string(),
            "Gas Furnace".to_string(),
            ConfigPayload::Raw {
                data: std::collections::HashMap::from([
                    (
                        "duct_zone_type".to_string(),
                        ConfigValue::Text(zone_type.to_string()),
                    ),
                    ("duct_latitude_deg".to_string(), ConfigValue::Float(40.0)),
                    ("duct_longitude_deg".to_string(), ConfigValue::Float(-105.0)),
                    (
                        "duct_house_volume_m3".to_string(),
                        ConfigValue::Float(400.0),
                    ),
                    (
                        "duct_supply_leakage_frac".to_string(),
                        ConfigValue::Float(supply_leak),
                    ),
                    (
                        "duct_return_leakage_frac".to_string(),
                        ConfigValue::Float(return_leak),
                    ),
                    ("duct_supply_area_m2".to_string(), ConfigValue::Float(20.0)),
                    ("duct_supply_r_m2_k_w".to_string(), ConfigValue::Float(0.5)),
                    ("duct_return_area_m2".to_string(), ConfigValue::Float(12.0)),
                    ("duct_return_r_m2_k_w".to_string(), ConfigValue::Float(0.5)),
                ]),
            },
        )
    }

    #[test]
    fn zero_explicit_leakage_defaults_to_zone_type_class() {
        let attic_dse = resolve_duct_dse(
            &raw_duct_config("attic_unvented", 0.0, 0.0),
            &duct_dse_context(),
        )
        .unwrap();
        let basement_dse = resolve_duct_dse(
            &raw_duct_config("unins_basement", 0.0, 0.0),
            &duct_dse_context(),
        )
        .unwrap();

        assert!(
            attic_dse < basement_dse,
            "attic DSE ({attic_dse}) must be < basement DSE ({basement_dse}): \
             attic defaults to Unsealed (more leakage), basement to WellSealed (less leakage)"
        );
        assert!(
            (0.0..1.0).contains(&attic_dse),
            "attic DSE {attic_dse} must be in (0,1): class-default leakage must not be zero"
        );
        assert!(
            (0.0..1.0).contains(&basement_dse),
            "basement DSE {basement_dse} must be in (0,1): class-default leakage must not be zero"
        );
    }

    #[test]
    fn raw_duct_leakage_outside_fraction_domain_is_rejected() {
        for (label, supply, return_leak, invalid_value) in [
            ("supply at one", 1.0, 0.05, "1"),
            ("return at one", 0.08, 1.0, "1"),
            ("supply above one", 1.5, 0.05, "1.5"),
            ("return above one", 0.08, 1.5, "1.5"),
            ("supply below zero", -0.1, 0.05, "-0.1"),
            ("return below zero", 0.08, -0.1, "-0.1"),
            ("supply NaN", f64::NAN, 0.05, "NaN"),
            ("return NaN", 0.08, f64::NAN, "NaN"),
        ] {
            let err = resolve_duct_dse(
                &raw_duct_config("attic_unvented", supply, return_leak),
                &duct_dse_context(),
            )
            .expect_err("out-of-range raw leakage must not be clamped into a valid DSE");
            assert!(
                matches!(err, hares_types::HaresError::Physics(_)),
                "{label}: expected a typed physics error, got {err:?}"
            );
            assert!(
                err.to_string().contains(invalid_value),
                "{label}: the error must retain the rejected input, got {err}"
            );
        }
    }

    /// Duct parameters with no conditioned volume are an error naming the
    /// unit, not a 400 m3 house.
    #[test]
    fn duct_dse_without_a_house_volume_errors() {
        use std::collections::HashMap;

        let config = EquipmentConfig::with_payload(
            "Unhoused".to_string(),
            "Gas Furnace".to_string(),
            ConfigPayload::Raw {
                data: HashMap::from([
                    (
                        "duct_zone_type".to_string(),
                        ConfigValue::Text("attic_unvented".to_string()),
                    ),
                    ("duct_latitude_deg".to_string(), ConfigValue::Float(40.0)),
                    ("duct_longitude_deg".to_string(), ConfigValue::Float(-105.0)),
                ]),
            },
        );
        let err =
            resolve_duct_dse(&config, &duct_dse_context()).expect_err("no house volume must fail");
        assert!(
            err.to_string().contains("Unhoused")
                && err.to_string().contains("duct_house_volume_m3"),
            "got: {err}"
        );
    }

    #[test]
    fn ebm_telemetry_writes_nonzero_baseline_when_capacitance_and_load_are_nonzero() {
        use crate::hvac::ThermalSetpoints;
        use crate::hvac::hvac_core::{HvacEquipment, HvacEquipmentType};
        use crate::hvac::thermostat::{ThermostatConfig, ThermostatFsm, ThermostatMode};
        use hares_types::Telemetry;
        use hares_types::telemetry_keys as tk;

        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, hares_types::ZoneId(1));
        hvac.thermostat_fsm = ThermostatFsm::new(ThermalSetpoints {
            heating_c: 20.0,
            cooling_c: 25.0,
        });
        hvac.thermostat_fsm.thermostat = ThermostatConfig {
            hysteresis_c: 1.0,
            deadband_offset: 0.2,
            ..ThermostatConfig::default()
        };
        hvac.thermostat_fsm.mode = ThermostatMode::Heating;
        hvac.config.heating_capacities_w = vec![10_000.0];
        hvac.config.eir_by_stage = vec![0.25];
        hvac.config.zone_capacitance_j_per_k = 7200000.0;

        let mut telemetry = Telemetry::new();
        register_ebm_telemetry_keys(&mut telemetry);

        let env = crate::hvac::thermostat::tests::env_with_zone_temp(18.0);
        let window = step_equivalent_battery(&hvac, &env).unwrap();
        write_ebm_telemetry(
            window,
            3000.0,
            &mut telemetry,
            &mut HvacHelperTelemetryCaches::default(),
        )
        .unwrap();

        let efficiency = telemetry.get(tk::EBM_EFFICIENCY).unwrap();
        let baseline = telemetry.get(tk::EBM_BASELINE_POWER_KW).unwrap();
        assert!(
            efficiency > 0.0,
            "EBM efficiency should be COP = 1/EIR = 1/0.25 = 4.0, got {efficiency}"
        );
        assert!(
            baseline > 0.0,
            "EBM baseline_power_w should be > 0 when capacity_ideal_w > 0, got {baseline}"
        );
        let expected_baseline = 3000.0 * 0.25;
        assert!(
            (baseline - expected_baseline).abs() < 1e-6,
            "EBM baseline_power_w should be capacity_ideal_w * eir = {expected_baseline} W, got {baseline}"
        );
    }

    #[test]
    fn ebm_telemetry_noop_when_capacitance_is_zero() {
        use crate::hvac::hvac_core::{HvacEquipment, HvacEquipmentType};
        use hares_types::Telemetry;
        use hares_types::telemetry_keys as tk;

        let hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, hares_types::ZoneId(1));
        let mut telemetry = Telemetry::new();
        register_ebm_telemetry_keys(&mut telemetry);

        let env = crate::hvac::thermostat::tests::env_with_zone_temp(20.0);
        let window = step_equivalent_battery(&hvac, &env).unwrap();
        assert!(window.is_none());
        write_ebm_telemetry(
            window,
            5000.0,
            &mut telemetry,
            &mut HvacHelperTelemetryCaches::default(),
        )
        .unwrap();

        let baseline = telemetry.get(tk::EBM_BASELINE_POWER_KW).unwrap();
        assert_eq!(
            baseline, 0.0,
            "EBM baseline should stay at 0.0 when zone_capacitance_j_per_k is 0 (disabled)"
        );
    }

    #[test]
    fn simple_mode_override_release_clears_a_stored_override() {
        let mut mode_override = Some(OperatingMode::Off);
        let mut dr_level = hares_types::DRLevel::Normal;
        let mut dr_duration_remaining_s = None;
        let released = apply_simple_mode_override_and_dr(
            &mut mode_override,
            &mut dr_level,
            &mut dr_duration_remaining_s,
            &ControlSignal::ModeOverrideRelease,
            "Test Heater",
        )
        .expect("the release must be consumed by the mode-override arm");
        assert!(
            released,
            "the release must land on the override arm, not the catch-all"
        );
        assert_eq!(
            mode_override, None,
            "the release must clear the stored override"
        );
    }

    #[test]
    fn demand_response_duration_zero_releases_immediately_and_positive_duration_is_stored() {
        let mut mode_override = None;
        let mut dr_level = DRLevel::Normal;
        let mut duration = None;
        assert!(
            apply_simple_mode_override_and_dr(
                &mut mode_override,
                &mut dr_level,
                &mut duration,
                &ControlSignal::DemandResponse {
                    level: DRLevel::GridEmergency,
                    duration_s: Some(0.0),
                },
                "Test Heater",
            )
            .expect("the DR signal is consumed")
        );
        assert_eq!(
            dr_level,
            DRLevel::Normal,
            "a zero duration releases to Normal"
        );
        assert_eq!(duration, None);

        apply_simple_mode_override_and_dr(
            &mut mode_override,
            &mut dr_level,
            &mut duration,
            &ControlSignal::DemandResponse {
                level: DRLevel::Critical,
                duration_s: Some(30.0),
            },
            "Test Heater",
        )
        .expect("a finite DR event is consumed");
        assert_eq!(dr_level, DRLevel::Critical);
        assert_eq!(duration, Some(30.0));

        apply_simple_mode_override_and_dr(
            &mut mode_override,
            &mut dr_level,
            &mut duration,
            &ControlSignal::DemandResponse {
                level: DRLevel::Normal,
                duration_s: None,
            },
            "Test Heater",
        )
        .expect("a Normal release is consumed");
        assert_eq!(dr_level, DRLevel::Normal);
        assert_eq!(duration, None);
    }

    #[test]
    fn finite_demand_response_counts_down_and_releases_at_step_end() {
        use crate::hvac::hvac_core::{HvacEquipment, HvacEquipmentType};
        use hares_types::ZoneId;
        use std::time::Duration;

        let mut hvac = HvacEquipment::new(HvacEquipmentType::GasFurnace, ZoneId(1));
        let mut dr_level = DRLevel::High;
        let mut duration = Some(120.0);
        hvac.runtime.dr_setpoint_offset_c = -2.0;

        advance_simple_heating_dr_duration(
            &mut hvac,
            &mut dr_level,
            &mut duration,
            Duration::from_secs(60),
        );
        assert_eq!(duration, Some(60.0));
        assert_eq!(dr_level, DRLevel::High);
        assert_eq!(hvac.runtime.dr_setpoint_offset_c, -2.0);

        advance_simple_heating_dr_duration(
            &mut hvac,
            &mut dr_level,
            &mut duration,
            Duration::from_secs(60),
        );
        assert_eq!(duration, None);
        assert_eq!(dr_level, DRLevel::Normal);
        assert_eq!(hvac.runtime.dr_setpoint_offset_c, 0.0);

        let mut unbounded_dr = DRLevel::Moderate;
        let mut unbounded_duration = None;
        advance_simple_heating_dr_duration(
            &mut hvac,
            &mut unbounded_dr,
            &mut unbounded_duration,
            Duration::from_secs(3600),
        );
        assert_eq!(unbounded_dr, DRLevel::Moderate);
        assert_eq!(unbounded_duration, None);
    }

    #[test]
    fn checkpointed_controller_validation_rejects_invalid_duration_and_unsupported_addressability()
    {
        let default_snapshot = HvacControllerSnapshot::new(HvacControllerMetadata::default(), 1.0);
        assert!(
            validate_checkpointed_simple_heating_controller(
                &default_snapshot,
                Some(5.0),
                true,
                "Test Heater",
            )
            .is_ok()
        );
        for invalid in [f64::NAN, f64::INFINITY, 0.0, -1.0] {
            let err = validate_checkpointed_simple_heating_controller(
                &default_snapshot,
                Some(invalid),
                true,
                "Test Heater",
            )
            .expect_err("a non-finite or non-positive timer is corrupt");
            assert!(
                matches!(err, hares_types::HaresError::Equipment(_)),
                "{err:?}"
            );
        }

        let addressable_metadata = HvacControllerMetadata::new(
            HvacControllerConnectivity::Smart {
                remote_dr_addressable: RemoteDrAddressability::Addressable,
            },
            HvacControllerWiring::LowVoltage,
        );
        let addressable_snapshot = HvacControllerSnapshot::new(addressable_metadata, 1.0);
        let err = validate_checkpointed_simple_heating_controller(
            &addressable_snapshot,
            None,
            false,
            "Test Heater",
        )
        .expect_err("addressability needs static demand-response capability");
        assert!(
            matches!(err, hares_types::HaresError::Control(_)),
            "{err:?}"
        );
        assert!(
            validate_checkpointed_simple_heating_controller(
                &addressable_snapshot,
                None,
                true,
                "Test Heater",
            )
            .is_ok()
        );
    }
}
