//! Air conditioner curve helpers and telemetry -- typed config structs live in cooling_config.

use hares_types::{Telemetry, TelemetryField, telemetry_keys as tk};

pub(super) use super::cooling_config::{
    CentralAirConditionerConfig, DEFAULT_MIN_OAT_COMPRESSOR_COOLING_C, DehumidifierConfig,
    RoomAcConfig,
};
pub(super) use super::heat_pump_config::{HeatPumpCoolerConfig, HeatPumpHeaterConfig};

pub(super) const DEFAULT_AC_CAPACITY_CURVE: [f64; 6] =
    [1.5509, -0.07505, 0.0031, 0.0024, -0.00005, -0.00043];
pub(super) const DEFAULT_AC_EIR_CURVE: [f64; 6] =
    [-0.30428, 0.11805, -0.00342, -0.00626, 0.0007, -0.00047];
pub(super) const DEFAULT_ROOM_AC_CAPACITY_CURVE: [f64; 6] =
    [0.6405, 0.01568, 0.0004531, 0.001615, -0.0001825, 0.00006614];
pub(super) const DEFAULT_ROOM_AC_EIR_CURVE: [f64; 6] =
    [2.287, -0.1732, 0.004745, 0.01662, 0.000484, -0.001306];

pub(super) fn default_telemetry() -> Telemetry {
    let mut telemetry = Telemetry::with_capacity(37);
    telemetry.insert(tk::ELECTRIC_KW, 0.0);
    telemetry.insert(tk::REACTIVE_POWER_KVAR, 0.0);
    telemetry.insert(tk::SENSIBLE_COOLING_W, 0.0);
    telemetry.insert(tk::LATENT_COOLING_W, 0.0);
    telemetry.insert(tk::COIL_SENSIBLE_COOLING_W, 0.0);
    telemetry.insert(tk::COIL_LATENT_COOLING_W, 0.0);
    telemetry.insert(tk::LATENT_GAINS_W, 0.0);
    telemetry.insert(tk::FAN_HEAT_W, 0.0);
    // No SHR insert: the sensible heat ratio is undefined while the unit is
    // not cooling. The step writes it only when the step's sensible cooling
    // is above 0, so a never-cooled unit's SHR output cell is null, not a
    // 1.0 sentinel. The step's cached write registers the key on its first
    // cooling step and reuses its dense slot after, so the steady state pays
    // neither allocation nor key hashing.
    telemetry.insert(tk::OPERATING_MODE, 0.0);
    telemetry.insert(tk::SPEED_INDEX, 0.0);
    telemetry.insert(tk::COP, 0.0);
    telemetry.insert(tk::RUNTIME_FRACTION, 0.0);
    telemetry.insert(tk::COMPRESSOR_KW, 0.0);
    telemetry.insert(tk::FAN_KW, 0.0);
    telemetry.insert(tk::CRANKCASE_KW, 0.0);
    // OCHRE HVAC.py:575: main_power = total_input - fan.
    telemetry.insert(tk::MAIN_POWER_KW, 0.0);
    // ASHRAE 152: duct_loss = served_capacity * (1 - dse).
    telemetry.insert(tk::DUCT_LOSS_W, 0.0);
    telemetry.insert(tk::SUPPLY_TEMP_C, 0.0);
    telemetry.insert(tk::APPARATUS_DEW_POINT_C, 0.0);
    telemetry.insert(tk::BYPASS_FACTOR, 0.0);
    telemetry.insert(tk::MAX_CAPACITY_FRACTION, 1.0);
    telemetry.insert(tk::HEATING_SETPOINT_C, 0.0);
    telemetry.insert(tk::COOLING_SETPOINT_C, 0.0);
    telemetry.insert(tk::SCHEDULE_HEATING_SETPOINT_C, 0.0);
    telemetry.insert(tk::SCHEDULE_COOLING_SETPOINT_C, 0.0);
    telemetry.insert(tk::RUNTIME_HEATING_SETPOINT_C, 0.0);
    telemetry.insert(tk::RUNTIME_COOLING_SETPOINT_C, 0.0);
    telemetry.insert(tk::SPEED_FRAC, 0.0);
    telemetry.insert(tk::HIGH_SIDE_CURVE_CLAMPED_SPEED_FRAC, 0.0);
    // Observe-gated diagnostics: an unknown telemetry key latches a typed
    // error surfaced at the end of the step, so every observe-only set site
    // must have its key pre-populated here.
    telemetry.insert(tk::LATENT_DEGRADATION_ACTIVE, 0.0);
    telemetry.insert(tk::SHR_BEFORE_DEGRADATION, 1.0);
    telemetry.insert(tk::PART_LOAD_RATIO, 0.0);
    telemetry.insert(tk::PART_LOAD_FACTOR, 0.0);
    telemetry.insert(tk::STARTUP_MULTIPLIER, 0.0);
    telemetry.insert(tk::TIME_SINCE_START_MIN, 0.0);
    telemetry.insert(tk::STARTUP_TIMER_RESET_COUNT, 0.0);
    telemetry.insert(tk::DUTY_CYCLE, 0.0);
    telemetry.insert(tk::TIME_AT_CURRENT_SPEED_S, 0.0);
    telemetry.insert(tk::MODE_DURATION_S, 0.0);
    telemetry.insert(tk::MIN_ON_TIME_S, 0.0);
    telemetry.insert(tk::MIN_OFF_TIME_S, 0.0);
    telemetry.insert(tk::PUMP_POWER_KW, 0.0);
    telemetry.insert(tk::COOLING_OAT_LOCKOUT, 0.0);
    telemetry
}

pub(super) fn telemetry_fields() -> Vec<TelemetryField> {
    vec![
        TelemetryField::power_kw(
            tk::ELECTRIC_KW,
            "Total cooling electric power: compressor + fan + crankcase",
        ),
        TelemetryField::power_kvar(
            tk::REACTIVE_POWER_KVAR,
            "Reactive power (positive = inductive/lagging), per component: compressor pf 0.96, fan pf 0.87, crankcase resistive Q=0",
        ),
        TelemetryField::power_w(
            tk::SENSIBLE_COOLING_W,
            "Delivered sensible cooling magnitude",
        ),
        TelemetryField::power_w(tk::LATENT_COOLING_W, "Delivered latent cooling magnitude"),
        TelemetryField::power_w(
            tk::COIL_SENSIBLE_COOLING_W,
            "Served sensible cooling at the coil (positive magnitude, pre-DSE, space_fraction-scaled); distinguishes coil output from fan waste heat",
        ),
        TelemetryField::power_w(
            tk::COIL_LATENT_COOLING_W,
            "Served latent cooling at the coil (pre-DSE, space_fraction-scaled)",
        ),
        TelemetryField::power_w(
            tk::LATENT_GAINS_W,
            "Served pre-DSE latent cooling; matches OCHRE HVAC.py:595 Latent Gains column",
        )
        .not_nullable(),
        TelemetryField::power_w(
            tk::FAN_HEAT_W,
            "Supply fan waste heat added to the zone (positive); per E+ I/O Ref: fan motor heat in the supply air stream",
        ),
        TelemetryField::ratio(tk::EBM_EFFICIENCY, "EBM efficiency (COP = 1/EIR)"),
        TelemetryField::power_kw(
            tk::EBM_BASELINE_POWER_KW,
            "EBM baseline power to hold setpoint",
        ),
        TelemetryField::stock_kwh(tk::EBM_ENERGY_KWH, "EBM current energy state"),
        TelemetryField::stock_kwh(
            tk::EBM_MIN_ENERGY_KWH,
            "EBM minimum energy at turn-on threshold",
        ),
        TelemetryField::stock_kwh(
            tk::EBM_MAX_ENERGY_KWH,
            "EBM maximum energy at turn-off threshold",
        ),
        TelemetryField::power_kw(tk::EBM_MAX_POWER_KW, "EBM maximum electrical power"),
        TelemetryField::ratio(tk::SHR, "Sensible heat ratio"),
        TelemetryField::code_code(
            tk::OPERATING_MODE,
            hares_types::MODE_LABELS,
            "Operating mode code: 0=Off, 2=Cooling",
        ),
        TelemetryField::code_code(
            tk::SPEED_INDEX,
            &["0", "1", "2", "3"],
            "Active compressor speed stage index (0-based)",
        ),
        TelemetryField::ratio(tk::COP, "Coefficient of performance (AHRI: excludes fan)"),
        TelemetryField::ratio(tk::RUNTIME_FRACTION, "Runtime fraction (PLR/PLF) [0..1]")
            .not_nullable(),
        TelemetryField::power_kw(
            tk::COMPRESSOR_KW,
            "Compressor-only electric power (space_fraction-scaled)",
        ),
        TelemetryField::power_kw(
            tk::FAN_KW,
            "Supply fan electric power (space_fraction-scaled)",
        )
        .not_nullable(),
        TelemetryField::power_kw(
            tk::CRANKCASE_KW,
            "Crankcase heater electric power (space_fraction-scaled, resistive Q=0)",
        ),
        TelemetryField::power_kw(
            tk::MAIN_POWER_KW,
            "Main (compressor-only) power per OCHRE HVAC.py:575: total_input - fan",
        ),
        TelemetryField::power_w(
            tk::DUCT_LOSS_W,
            "Duct distribution losses per ASHRAE 152: served_capacity * (1 - dse)",
        ),
        TelemetryField::temp_c(tk::SUPPLY_TEMP_C, "Supply air temperature leaving the coil"),
        TelemetryField::temp_c(
            tk::APPARATUS_DEW_POINT_C,
            "Apparatus dew point temperature at the coil",
        ),
        TelemetryField::ratio(
            tk::BYPASS_FACTOR,
            "Coil bypass factor (fraction of air bypassing the coil)",
        ),
        TelemetryField::ratio(
            tk::MAX_CAPACITY_FRACTION,
            "External max-capacity fraction control [0..1]",
        ),
        TelemetryField::temp_c(
            tk::HEATING_SETPOINT_C,
            "Active heating setpoint temperature",
        ),
        TelemetryField::temp_c(
            tk::COOLING_SETPOINT_C,
            "Active cooling setpoint temperature",
        ),
        TelemetryField::temp_c(
            tk::SCHEDULE_HEATING_SETPOINT_C,
            "Schedule-stage heating setpoint (before runtime override)",
        ),
        TelemetryField::temp_c(
            tk::SCHEDULE_COOLING_SETPOINT_C,
            "Schedule-stage cooling setpoint (before runtime override)",
        ),
        TelemetryField::temp_c(
            tk::RUNTIME_HEATING_SETPOINT_C,
            "Runtime override heating setpoint (0.0 when no override active)",
        ),
        TelemetryField::temp_c(
            tk::RUNTIME_COOLING_SETPOINT_C,
            "Runtime override cooling setpoint (0.0 when no override active)",
        ),
        TelemetryField::ratio(
            tk::SPEED_FRAC,
            "Interpolation weight between speed stages [0..1]",
        ),
        TelemetryField::ratio(
            tk::HIGH_SIDE_CURVE_CLAMPED_SPEED_FRAC,
            "speed_frac recorded when high-side curve index clamped to last valid stage; 0 means no clamping this step",
        ),
        TelemetryField::ratio(
            tk::PART_LOAD_RATIO,
            "Cycling fraction at lowest speed stage [0..1]",
        ),
        TelemetryField::ratio(
            tk::PART_LOAD_FACTOR,
            "EIR degradation correction from cycling (PLF)",
        ),
        TelemetryField::ratio(
            tk::STARTUP_MULTIPLIER,
            "Capacity ramp multiplier on compressor restart (Winkler 2009)",
        ),
        TelemetryField::timer_min(
            tk::TIME_SINCE_START_MIN,
            "Elapsed time since compressor startup; preserved across off-steps, reset on off→on transition",
        ),
        TelemetryField::running_total(
            tk::STARTUP_TIMER_RESET_COUNT,
            hares_types::Unit::Count,
            "Cumulative startup-timer resets (off→on transitions) since init; difference consecutive rows for resets per hour",
        ),
        TelemetryField::ratio(
            tk::DUTY_CYCLE,
            "Thermostat on/off fraction this timestep [0..1]",
        ),
        TelemetryField::timer_s(
            tk::TIME_AT_CURRENT_SPEED_S,
            "Seconds since the last speed-stage change",
        ),
        TelemetryField::timer_s(
            tk::MODE_DURATION_S,
            "Seconds since the last thermostat mode change",
        ),
        TelemetryField::constant_mean(
            tk::MIN_ON_TIME_S,
            hares_types::Unit::Second,
            "Minimum compressor on-time for short-cycle protection",
        ),
        TelemetryField::constant_mean(
            tk::MIN_OFF_TIME_S,
            hares_types::Unit::Second,
            "Minimum compressor off-time for short-cycle protection",
        ),
        TelemetryField::state_flag(
            tk::COOLING_OAT_LOCKOUT,
            "1.0 when cooling compressor is locked out by minimum outdoor temperature; 0.0 otherwise",
        ),
        TelemetryField::power_kw(
            tk::PUMP_POWER_KW,
            "Ground-loop circulation pump electrical power (GSHP only; zero for air-source)",
        ),
    ]
}

/// The cooling biquadratic curve pair the AC path falls back to when the
/// config carries no curves of its own: the central-AC pair, or the
/// room-AC pair for a window/through-wall unit. Interleaved
/// `[capacity, EIR]`.
pub(super) fn default_cooling_curve_pair(is_room_ac: bool) -> Vec<[f64; 6]> {
    vec![
        if is_room_ac {
            DEFAULT_ROOM_AC_CAPACITY_CURVE
        } else {
            DEFAULT_AC_CAPACITY_CURVE
        },
        if is_room_ac {
            DEFAULT_ROOM_AC_EIR_CURVE
        } else {
            DEFAULT_AC_EIR_CURVE
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fallback pair is the central-AC pair for a central unit and the
    /// room-AC pair for a window/through-wall unit.
    #[test]
    fn default_cooling_curve_pair_selects_by_unit_class() {
        assert_eq!(
            default_cooling_curve_pair(false),
            vec![DEFAULT_AC_CAPACITY_CURVE, DEFAULT_AC_EIR_CURVE]
        );
        assert_eq!(
            default_cooling_curve_pair(true),
            vec![DEFAULT_ROOM_AC_CAPACITY_CURVE, DEFAULT_ROOM_AC_EIR_CURVE]
        );
    }
}
