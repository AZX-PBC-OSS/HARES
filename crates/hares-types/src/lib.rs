//! Shared types used across HARES crates.
//!
//! This crate is the leaf of the dependency DAG. It defines the cross-cutting
//! types that multiple sibling crates need without introducing circular deps:
//! port contributions, environment state, control signals, equipment descriptors.

// The `unit!` macro of `uom` expands calls to the crate's hidden
// `unit_units!` macro, so the crate must be in the macro namespace the
// documented `#[macro_use]` way (`si_units.rs` defines the `therm` and
// `btu_it_per_hour` units with it).
#[macro_use]
extern crate uom;

#[cfg(feature = "profiling")]
pub mod alloc_count;
pub mod bus;
#[cfg(feature = "observe")]
pub mod clamp_census;
pub mod control_signal;
pub mod diversity;
pub mod domain_solver;
pub mod dst;
pub mod duct_sealing;
pub mod electrical_service;
pub mod envelope_patch;
pub mod environment;
pub mod equipment;
pub mod error;
pub mod fluid;
pub mod health;
pub mod hvac_controller;
pub mod island_transfer;
pub mod memory;
pub(crate) mod mode_flow_guard;
pub mod output;
pub mod panic_hook;
pub mod ports;
pub mod removed_keys;
pub mod resolved;
pub mod rng;
pub mod scenario;
pub mod schedule;
pub mod schema;
pub mod si_units;
pub mod telemetry;
pub mod telemetry_keys;
pub mod text;
pub mod thermostat_axis;
pub mod thermostat_band;
pub mod warning;
pub mod zone;
pub mod zone_map;

pub use bus::*;
pub use control_signal::*;
pub use domain_solver::*;
pub use dst::*;
pub use duct_sealing::*;
pub use electrical_service::*;
pub use envelope_patch::*;
pub use environment::*;
pub use equipment::*;
pub use error::*;
pub use fluid::*;
pub use health::*;
pub use hvac_controller::*;
pub use island_transfer::IslandTransfer;
pub use memory::{ProcessMemory, process_memory};
pub use output::*;
pub use resolved::*;
pub use scenario::*;
pub use schema::{
    Bounds, DescribeFields, FieldMeta, FieldSchema, ValueType, describe, field_schema,
};
pub use warning::*;

// `mode_flow_guard` itself stays crate-private: the consistency checks are
// internal plumbing for `validate_core_contract`.

/// Crate-level result alias.
pub type Result<T> = std::result::Result<T, HaresError>;
pub use ports::*;
pub use schedule::*;
pub use telemetry::*;
pub use text::{normalize_ascii, parse_trimmed_f64};
pub use thermostat_axis::{ThermostatAxes, ThermostatAxis};
pub use thermostat_band::{
    MAX_HVAC_THERMOSTAT_BAND_C, MAX_TANK_THERMOSTAT_BAND_C, MIN_THERMOSTAT_BAND_C,
    ThermostatBandClass, thermal_setpoint_band_c, validate_thermal_setpoint_deadband,
    validate_thermostat_band_c,
};
pub use zone::{
    Conditioning, InterzoneExchange, OccupancyAssignment, SpaceKind, ZoneKey, ZoneMapError, ZoneRef,
};
pub use zone_map::{ZoneMap, ZoneRecord, ZoneRole};

#[cfg(test)]
pub mod test_utils {
    use chrono::{FixedOffset, TimeZone};

    use crate::{EnvironmentState, GridState, SurfaceIrradiance, WeatherState, ZoneId, ZoneState};

    /// Returns a sensible-default `EnvironmentState` with one zone at 21 °C.
    pub fn default_env() -> EnvironmentState {
        env_with_zone_temp(21.0)
    }

    /// Returns an `EnvironmentState` with one zone at `temp_c` and otherwise
    /// typical indoor/outdoor conditions.
    pub fn env_with_zone_temp(temp_c: f64) -> EnvironmentState {
        EnvironmentState {
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: temp_c,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            }],
            ambient_other_space_c: crate::AmbientOtherSpaceTemps::default(),
            weather: WeatherState {
                outdoor_temp_c: 10.0,
                outdoor_humidity_ratio: 0.005,
                outdoor_wet_bulb_c: 7.0,
                outdoor_enthalpy_j_kg: 22_800.0,
                wind_speed_m_s: 2.0,
                wind_dir_deg: 0.0,
                ground_temp_c: 12.0,
                sky_temp_c: 8.0,
                pressure_kpa: 101.325,
                solar_irradiance: vec![SurfaceIrradiance {
                    surface_id: 1,
                    direct_w_m2: 0.0,
                    diffuse_w_m2: 0.0,
                    reflected_w_m2: 0.0,
                    angle_of_incidence_rad: 0.0,
                }],
                ghi_w_m2: 0.0,
                dni_w_m2: 0.0,
                dhi_w_m2: 0.0,
                solar_altitude_deg: 0.0,
                solar_azimuth_deg: 180.0,
                mains_temp_c: 10.0,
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
            unavailable_periods: crate::environment::UnavailablePeriodState::default(),
            domains: crate::domain_solver::DomainSlots::default(),
            equipment_telemetry: std::collections::HashMap::new(),
            equipment_core: std::collections::HashMap::new(),
            dst_offset_secs: 0,
            current_time: FixedOffset::east_opt(0)
                .expect("offset")
                .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
                .single()
                .expect("valid timestamp"),
            time_res: chrono::Duration::seconds(60),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }
}
