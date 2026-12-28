//! Dwelling telemetry payloads used by control and RL integrations.

use std::collections::BTreeMap;

use chrono::{DateTime, FixedOffset};
use hares_input::hpxml::ZoneType;
use hares_types::{BusId, EndUse, EvConnectionState, HaresError, ZoneId};

use crate::observation::{HEAT_FLOW_CHANNEL_COUNT, telemetry_observe_fields};

/// The volume-weighted mean air temperature (C) across a dwelling's
/// conditioned zones. A single conditioned zone returns its own temperature
/// unchanged (0-ULP with the per-zone channel); several return
/// `sum(T_i V_i) / sum(V_i)`, and zero conditioned volume returns `None`.
/// `zones` yields `(temperature_c, volume_m3, is_conditioned)` in the
/// dwelling's zone order, so the live and snapshot executors sum in the same
/// order and match on bits. `None` is the observation vocabulary's `NaN`:
/// the snapshot carries the absence as a value, never a NaN that would
/// defeat the telemetry's structural equality.
pub(crate) fn conditioned_air_temp_c(zones: impl Iterator<Item = (f64, f64, bool)>) -> Option<f64> {
    let mut weighted = 0.0;
    let mut volume = 0.0;
    let mut single = None;
    let mut count = 0usize;
    for (temp_c, zone_volume_m3, is_conditioned) in zones {
        if !is_conditioned {
            continue;
        }
        count += 1;
        single = Some(temp_c);
        weighted += temp_c * zone_volume_m3;
        volume += zone_volume_m3;
    }
    volume_weighted_conditioned_mean(weighted, volume, single, count)
}

/// The final volume-weighted conditioned-air temperature from the running
/// accumulator both executors build: the single zone's own temperature, the
/// weighted mean of several, or `None` when no conditioned volume exists.
/// Shared so the live and snapshot paths reduce their identical
/// accumulators identically.
pub(crate) fn volume_weighted_conditioned_mean(
    weighted_c_m3: f64,
    volume_m3: f64,
    single_c: Option<f64>,
    conditioned_count: usize,
) -> Option<f64> {
    if conditioned_count == 0 || volume_m3 <= 0.0 || volume_m3.is_nan() {
        return None;
    }
    if conditioned_count == 1 {
        single_c
    } else {
        Some(weighted_c_m3 / volume_m3)
    }
}

/// The EV observation pair for one connection state: `(ev_connected,
/// ev_connected_soc)`. Only [`EvConnectionState::HomePluggedIn`] is
/// connected and reports the pack's SOC; away charging and a disconnected
/// vehicle report 0.0 and `None` (the observation vocabulary's `NaN`).
pub(crate) fn ev_connected_and_soc(
    state: EvConnectionState,
    soc: Option<f64>,
) -> (f64, Option<f64>) {
    match state {
        EvConnectionState::HomePluggedIn => (1.0, soc),
        EvConnectionState::AwayPluggedIn | EvConnectionState::Disconnected => (0.0, None),
    }
}

/// Electrical telemetry for one bus: the utility main bus or a backed
/// sub-bus. A sub-bus carries its own voltage, energization, and island
/// state so a caller can see which buses survived an outage.
#[derive(Debug, Clone, PartialEq)]
pub struct BusTelemetry {
    pub bus_id: BusId,
    /// The bus voltage (pu): the utility or island voltage when energized,
    /// 0.0 when de-energized.
    pub voltage_pu: f64,
    /// Whether the bus carries voltage for a positive fraction of the step.
    pub energized: bool,
    /// Whether the utility is out and this bus is held by an island source.
    pub islanded: bool,
    /// The switchover-unserved energy (J) on this bus this step: active
    /// energy its loads could not consume because an immediate island
    /// transfer energized the bus for only part of the step, at the bus's
    /// ZIP scale. Zero on every step but a transfer transition.
    pub switchover_unserved_energy_j: f64,
}

/// Dense telemetry snapshot for one dwelling timestep.
///
/// Matching `NaN` panel-headroom and remote-DR-addressability channels compare
/// equal, so an initialized dwelling without a breaker rating or with
/// unspecified addressability remains comparable in state-equality checks.
/// Every other field keeps its ordinary `PartialEq` semantics.
#[derive(Debug, Clone)]
pub struct DwellingTelemetry {
    pub timestep_index: u64,
    pub current_time: DateTime<FixedOffset>,
    pub zone_names: Vec<String>,
    /// Zone ids aligned index-for-index with `zone_names` and
    /// `zone_temperatures_c`, ascending by zone id.
    pub zone_ids: Vec<ZoneId>,
    /// Per-zone types aligned with `zone_ids`.
    pub zone_types: Vec<ZoneType>,
    /// Per-zone conditioned classification aligned with `zone_ids`: true for
    /// space classified as conditioned.
    pub zone_is_conditioned: Vec<bool>,
    pub zone_temperatures_c: Vec<f64>,
    pub equipment_names: Vec<String>,
    pub equipment_modes: Vec<f64>,
    pub equipment_soc: Vec<f64>,
    pub equipment_power_w: Vec<f64>,
    /// Per-equipment grid-code trip state (0.0 online, 1.0 tripped), one
    /// entry per equipment in the same order as `equipment_names`. 0.0
    /// for equipment without a `der_1547` block (the layer's unconfigured
    /// contract: the pre-1547 behavior, the excursion counted in the
    /// equipment's own telemetry).
    pub equipment_der1547_tripped: Vec<f64>,
    /// Per-equipment remote demand-response addressability aligned with
    /// `equipment_names`: `1.0` when addressable, `0.0` when explicitly not
    /// addressable, and `NaN` for unspecified HVAC metadata and non-HVAC
    /// equipment.
    pub equipment_remote_dr_addressable: Vec<f64>,
    /// Number of matched HVAC units skipped this step during broadcast
    /// `ByEndUse` active demand-response dispatch as structured expected
    /// non-delivery because the unit is explicitly not remote demand-response
    /// addressable. Transient per-step state: reset at assembly, on warm-up
    /// restore, on checkpoint restore, and every step.
    pub dr_non_addressable_signals: f64,
    pub setpoint_heat_c: Vec<f64>,
    pub setpoint_cool_c: Vec<f64>,
    /// Per-zone energy balance residual (W) from the zone-air first-law check.
    /// One entry per zone in the same order as `zone_names`.
    pub energy_balance_residuals: Vec<f64>,
    pub total_power_w: f64,
    pub reactive_power_var: f64,
    /// The instantaneous unity-power-factor active import headroom (W) below
    /// the declared panel capacity at the current reactive power, from
    /// `((S_cap - |Q|) * (S_cap + |Q|)).sqrt() - P`. `NaN` before the first
    /// step, without a declared main breaker, or on negative or non-finite
    /// inputs (even during a utility outage); otherwise exactly `0.0` during a
    /// raw utility outage (`voltage_pu == 0.0`), and `NaN` when `|Q| > S_cap`.
    pub panel_headroom_w: f64,
    /// The instantaneous apparent-power headroom (VA) below the declared panel
    /// capacity, `S_cap - libm::hypot(P, Q)`. `NaN` before the first step,
    /// without a declared main breaker, or on negative or non-finite inputs
    /// (even during a utility outage); otherwise exactly `0.0` during a raw
    /// utility outage (`voltage_pu == 0.0`).
    pub panel_headroom_va: f64,
    /// The grid interchange (W): the net active power crossing the
    /// service connection. Exactly 0.0 whenever the utility is out (the
    /// breaker is open: during an island the imbalance surfaces as the
    /// island's internal response, `island_unserved_w` / `island_excess_w`,
    /// never as a phantom grid load); the meter's net flow otherwise.
    pub grid_interchange_w: f64,
    /// True when any bus is islanded: the utility is out and an on-site
    /// source holds at least one bus (main or sub-bus) energized.
    pub islanded: bool,
    /// The main bus voltage (pu): the utility voltage when the utility is
    /// up, the island-formed main voltage during an outage with a main
    /// island source, or 0.0 when the main bus is de-energized. Sub-bus
    /// voltages are reported separately in `bus_telemetry`.
    pub bus_voltage_pu: f64,
    /// The instantaneous grid frequency (Hz): the utility service
    /// frequency, or the value a runtime `set_frequency` disturbance sets.
    pub grid_frequency_hz: f64,
    /// Per-bus electrical telemetry, main bus first then each sub-bus. Empty
    /// on a single-bus dwelling, so a legacy caller sees no new surface.
    pub bus_telemetry: Vec<BusTelemetry>,
    /// The switchover-unserved energy (J) across every bus this step: active
    /// energy loads could not consume because an immediate island transfer
    /// energized their bus for only part of the step. Zero on every step but
    /// a transfer transition, so legacy runs report zero.
    pub switchover_unserved_energy_j: f64,
    /// The declared nominal grid service frequency (Hz): the service's own
    /// frequency, invariant under runtime disturbances (distinct from
    /// [`DwellingTelemetry::grid_frequency_hz`]).
    pub nominal_frequency_hz: f64,
    /// Load (W) the island sources failed to cover during islanded operation
    /// (would-be phantom grid import). Always 0.0 when not islanded.
    pub island_unserved_w: f64,
    /// Surplus on-site generation (W) the island could not absorb during
    /// islanded operation (would-be phantom grid export). Always 0.0 when not
    /// islanded.
    pub island_excess_w: f64,
    pub outdoor_temp_c: f64,
    /// Outdoor humidity ratio [kg water / kg dry air], typically 0.001 to 0.030.
    pub outdoor_humidity_ratio: f64,
    /// The environment's published schedule row for the step: a zero-based
    /// row index on the simulation step grid, selected by the table's
    /// timestamp origin (calendar addressing for a synthetic annual table,
    /// elapsed seconds divided by the sim step from the first timestamp
    /// for an explicitly timestamped one). Every origin wraps cyclically,
    /// and an upsampled table's published row divides by
    /// `schedule_upsample_factor` once more to reach its held source row.
    /// `None` when the state was built without one.
    pub schedule_row: Option<usize>,
    /// The occupant count the occupancy gains read this step: the
    /// schedule's occupancy column value times the resident scale. 0.0
    /// when the dwelling carries no occupancy column (an intentionally
    /// unoccupied dwelling); NaN before the first step, where no
    /// schedule row has been read yet.
    pub occupants_present: f64,
    /// The completed step's total combustion fuel power (W), captured beside
    /// `StepResult::gas_power_w` before `ports.zero()`. 0.0 on a dwelling
    /// with no fuel equipment. The field carries the last completed step's
    /// raw value; the observation vocabulary reports it as `NaN` while
    /// [`DwellingTelemetry::diagnostics_valid`] is `false`.
    pub gas_power_w: f64,
    /// The volume-weighted mean air temperature (C) across the dwelling's
    /// conditioned zones: the single conditioned zone's own temperature
    /// (0-ULP with `zone_temperatures_c`), or `sum(T_i V_i) / sum(V_i)`
    /// across several; `None` when no conditioned volume exists (the
    /// observation vocabulary reports it as `NaN`).
    pub conditioned_living_air_temp_c: Option<f64>,
    /// Non-air RC thermal mass node temperatures, sorted ascending by the
    /// solver's stable node id. State-backed: valid before the first step
    /// and after a restore.
    pub mass_node_temperatures: Vec<(hares_envelope::NodeId, f64)>,
    /// The electric-resistance strip fraction across the dwelling's electric
    /// backup units, `None` when no electric backup hardware exists or an
    /// active unit has no committed step reading (the observation vocabulary
    /// reports it as `NaN`).
    pub aux_strip_frac: Option<f64>,
    /// Per-equipment EV home-connection flag aligned with `equipment_names`:
    /// `Some(1.0)` for `HomePluggedIn`, `Some(0.0)` for away or
    /// disconnected, `None` for equipment that is not a vehicle. Empty when
    /// the dwelling carries no EV equipment.
    pub equipment_ev_connected: Vec<Option<f64>>,
    /// Per-equipment connected-only SOC aligned with `equipment_names`:
    /// `Some(soc)` for `HomePluggedIn`, `None` for away, disconnected, or
    /// equipment that is not a vehicle (the observation vocabulary reports
    /// `None` as `NaN`). Empty when the dwelling carries no EV equipment. The
    /// legacy `equipment_soc` retains the physical SOC regardless of
    /// connection.
    pub equipment_ev_connected_soc: Vec<Option<f64>>,
    /// Per-standard-end-use electric power (W), aligned with
    /// `EndUse::STANDARD_END_USES`: the shared hybrid DC-PV/Battery
    /// attribution the recorder's aggregate columns use. The observation
    /// vocabulary reports every entry as `NaN` while
    /// [`DwellingTelemetry::diagnostics_valid`] is `false`.
    pub end_use_electric_w: [f64; EndUse::STANDARD_COUNT],
    /// Per-standard-end-use fuel power (W), aligned with
    /// `EndUse::STANDARD_END_USES`. The observation vocabulary reports every
    /// entry as `NaN` while [`DwellingTelemetry::diagnostics_valid`] is
    /// `false`.
    pub end_use_fuel_w: [f64; EndUse::STANDARD_COUNT],
    /// Per-path envelope heat flow (W), aligned with the observation
    /// vocabulary's `heat_flow[...]` channel order. The observation
    /// vocabulary reports every entry as `NaN` while
    /// [`DwellingTelemetry::diagnostics_valid`] is `false`.
    pub heat_flow_w: [f64; HEAT_FLOW_CHANNEL_COUNT],
    /// Whether the last completed step's port- and step-derived diagnostics
    /// are valid to report. `false` before the first step and after any
    /// restore, when the observation vocabulary gates `gas_power_w`,
    /// `aux_strip_frac`, the per-end-use rollups and `heat_flow[*]` to
    /// `NaN` rather than reporting a plausible stale value.
    pub diagnostics_valid: bool,
    /// Per-actor telemetry: actor_name → channel_name → value.
    ///
    /// `BTreeMap` (not `HashMap`) so iteration order is deterministic:
    /// bare-name observation fields resolve to the same actor on every run,
    /// and downstream views (e.g. the Python `actors` dict) list actors and
    /// channels in a stable order.
    pub actor_telemetry: BTreeMap<String, BTreeMap<String, f64>>,
    /// 0/1 flag indicating whether the dwelling has been marked as permanently
    /// failed after a prior panic and will not be stepped again.
    pub dwelling_failed: bool,
    /// `true` when at least one simulation `step()` has completed.
    /// Before the first step all fields reflect construction-time defaults
    /// rather than simulated state; consumers should treat all observation
    /// vector entries as `f64::NAN` when this flag is `false`.
    pub initialized: bool,
}

/// Element-wise float equality treating two `NaN` entries as equal, so a
/// telemetry snapshot carrying a `NaN` addressability placeholder stays
/// reflexive under structural equality.
fn nan_aware_slice_eq(a: &[f64], b: &[f64]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(&x, &y)| x == y || (x.is_nan() && y.is_nan()))
}

/// The observation value for one HVAC controller's remote DR addressability:
/// `1.0` addressable, `0.0` not addressable, and `NaN` when the equipment is
/// not an HVAC unit or its addressability is unspecified.
pub(crate) fn remote_dr_addressable_value(
    controller: Option<hares_types::ResolvedHvacController>,
) -> f64 {
    match controller.and_then(|controller| controller.remote_dr_addressable()) {
        Some(true) => 1.0,
        Some(false) => 0.0,
        None => f64::NAN,
    }
}

impl PartialEq for DwellingTelemetry {
    fn eq(&self, other: &Self) -> bool {
        let Self {
            timestep_index,
            current_time,
            zone_names,
            zone_ids,
            zone_types,
            zone_is_conditioned,
            zone_temperatures_c,
            equipment_names,
            equipment_modes,
            equipment_soc,
            equipment_power_w,
            equipment_der1547_tripped,
            equipment_remote_dr_addressable,
            dr_non_addressable_signals,
            setpoint_heat_c,
            setpoint_cool_c,
            energy_balance_residuals,
            total_power_w,
            reactive_power_var,
            panel_headroom_w,
            panel_headroom_va,
            grid_interchange_w,
            islanded,
            bus_voltage_pu,
            grid_frequency_hz,
            bus_telemetry,
            switchover_unserved_energy_j,
            nominal_frequency_hz,
            island_unserved_w,
            island_excess_w,
            outdoor_temp_c,
            outdoor_humidity_ratio,
            schedule_row,
            occupants_present,
            gas_power_w,
            conditioned_living_air_temp_c,
            mass_node_temperatures,
            aux_strip_frac,
            equipment_ev_connected,
            equipment_ev_connected_soc,
            end_use_electric_w,
            end_use_fuel_w,
            heat_flow_w,
            diagnostics_valid,
            actor_telemetry,
            dwelling_failed,
            initialized,
        } = self;
        let Self {
            timestep_index: other_timestep_index,
            current_time: other_current_time,
            zone_names: other_zone_names,
            zone_ids: other_zone_ids,
            zone_types: other_zone_types,
            zone_is_conditioned: other_zone_is_conditioned,
            zone_temperatures_c: other_zone_temperatures_c,
            equipment_names: other_equipment_names,
            equipment_modes: other_equipment_modes,
            equipment_soc: other_equipment_soc,
            equipment_power_w: other_equipment_power_w,
            equipment_der1547_tripped: other_equipment_der1547_tripped,
            equipment_remote_dr_addressable: other_equipment_remote_dr_addressable,
            dr_non_addressable_signals: other_dr_non_addressable_signals,
            setpoint_heat_c: other_setpoint_heat_c,
            setpoint_cool_c: other_setpoint_cool_c,
            energy_balance_residuals: other_energy_balance_residuals,
            total_power_w: other_total_power_w,
            reactive_power_var: other_reactive_power_var,
            panel_headroom_w: other_panel_headroom_w,
            panel_headroom_va: other_panel_headroom_va,
            grid_interchange_w: other_grid_interchange_w,
            islanded: other_islanded,
            bus_voltage_pu: other_bus_voltage_pu,
            grid_frequency_hz: other_grid_frequency_hz,
            bus_telemetry: other_bus_telemetry,
            switchover_unserved_energy_j: other_switchover_unserved_energy_j,
            nominal_frequency_hz: other_nominal_frequency_hz,
            island_unserved_w: other_island_unserved_w,
            island_excess_w: other_island_excess_w,
            outdoor_temp_c: other_outdoor_temp_c,
            outdoor_humidity_ratio: other_outdoor_humidity_ratio,
            schedule_row: other_schedule_row,
            occupants_present: other_occupants_present,
            gas_power_w: other_gas_power_w,
            conditioned_living_air_temp_c: other_conditioned_living_air_temp_c,
            mass_node_temperatures: other_mass_node_temperatures,
            aux_strip_frac: other_aux_strip_frac,
            equipment_ev_connected: other_equipment_ev_connected,
            equipment_ev_connected_soc: other_equipment_ev_connected_soc,
            end_use_electric_w: other_end_use_electric_w,
            end_use_fuel_w: other_end_use_fuel_w,
            heat_flow_w: other_heat_flow_w,
            diagnostics_valid: other_diagnostics_valid,
            actor_telemetry: other_actor_telemetry,
            dwelling_failed: other_dwelling_failed,
            initialized: other_initialized,
        } = other;

        timestep_index == other_timestep_index
            && current_time == other_current_time
            && zone_names == other_zone_names
            && zone_ids == other_zone_ids
            && zone_types == other_zone_types
            && zone_is_conditioned == other_zone_is_conditioned
            && zone_temperatures_c == other_zone_temperatures_c
            && equipment_names == other_equipment_names
            && equipment_modes == other_equipment_modes
            && equipment_soc == other_equipment_soc
            && equipment_power_w == other_equipment_power_w
            && equipment_der1547_tripped == other_equipment_der1547_tripped
            && nan_aware_slice_eq(
                equipment_remote_dr_addressable,
                other_equipment_remote_dr_addressable,
            )
            && dr_non_addressable_signals == other_dr_non_addressable_signals
            && setpoint_heat_c == other_setpoint_heat_c
            && setpoint_cool_c == other_setpoint_cool_c
            && energy_balance_residuals == other_energy_balance_residuals
            && total_power_w == other_total_power_w
            && reactive_power_var == other_reactive_power_var
            && (panel_headroom_w == other_panel_headroom_w
                || panel_headroom_w.is_nan() && other_panel_headroom_w.is_nan())
            && (panel_headroom_va == other_panel_headroom_va
                || panel_headroom_va.is_nan() && other_panel_headroom_va.is_nan())
            && grid_interchange_w == other_grid_interchange_w
            && islanded == other_islanded
            && bus_voltage_pu == other_bus_voltage_pu
            && grid_frequency_hz == other_grid_frequency_hz
            && bus_telemetry == other_bus_telemetry
            && switchover_unserved_energy_j == other_switchover_unserved_energy_j
            && nominal_frequency_hz == other_nominal_frequency_hz
            && island_unserved_w == other_island_unserved_w
            && island_excess_w == other_island_excess_w
            && outdoor_temp_c == other_outdoor_temp_c
            && outdoor_humidity_ratio == other_outdoor_humidity_ratio
            && schedule_row == other_schedule_row
            && occupants_present == other_occupants_present
            && gas_power_w == other_gas_power_w
            && conditioned_living_air_temp_c == other_conditioned_living_air_temp_c
            && mass_node_temperatures == other_mass_node_temperatures
            && aux_strip_frac == other_aux_strip_frac
            && equipment_ev_connected == other_equipment_ev_connected
            && equipment_ev_connected_soc == other_equipment_ev_connected_soc
            && end_use_electric_w == other_end_use_electric_w
            && end_use_fuel_w == other_end_use_fuel_w
            && heat_flow_w == other_heat_flow_w
            && diagnostics_valid == other_diagnostics_valid
            && actor_telemetry == other_actor_telemetry
            && dwelling_failed == other_dwelling_failed
            && initialized == other_initialized
    }
}

/// Per-run warn-once gates for the observation dispatch's actor-telemetry
/// fallbacks. The run's dwelling owns the state and the caller that owns
/// the run's observation field list threads it through the dispatch, so
/// the first dot-notation and bare-name fallback resolution in a run each
/// warn once, and a fresh run (a dwelling rebuilt from its blueprint)
/// starts with fresh gates instead of inheriting the previous run's.
#[derive(Debug, Default, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ObservationWarnOnce {
    /// The dot-notation fallback (`<actor>.<channel>`) warned this run.
    pub(crate) dot: bool,
    /// The bare-name fallback warned this run.
    pub(crate) bare: bool,
}

impl DwellingTelemetry {
    /// Verifies that the per-equipment electric power sum matches the
    /// solver's total within `max(0.001, 1e-6 * |total|)` (a 1 mW floor).
    ///
    /// The caller supplies the equipment sum at the solver's load scale: the
    /// solver scales the aggregate premise load by the voltage-dependent ZIP
    /// factor, so `run_timestep` applies the same factor to the load portion
    /// of the per-equipment sum before calling here (the identity at the
    /// constant-power default, `z == 1.0`).
    ///
    /// Raised from `run_timestep` (where the inputs are computed) in every
    /// build profile: a mismatch is a physics violation and fails the step
    /// with a typed error.
    pub fn verify_consistency(
        step: u64,
        sum_equipment_power_w: f64,
        total_power_w: f64,
    ) -> Result<(), HaresError> {
        let tolerance = 0.001_f64.max(1e-6 * total_power_w.abs());
        let diff = (sum_equipment_power_w - total_power_w).abs();
        if diff > tolerance {
            return Err(HaresError::InvalidState(format!(
                "telemetry electrical consistency at step {step}: \
                 sum(equipment_power_w) {sum_equipment_power_w:.6} W does not match \
                 total_power_w {total_power_w:.6} W (diff {diff:.6} W)"
            )));
        }
        Ok(())
    }

    /// Selects named observation channels into a flat contiguous vector.
    ///
    /// `warned` is the run's own [`ObservationWarnOnce`] state, supplied by
    /// the caller that owns the field list across the run; the fallback
    /// resolutions consume it so each warns once per run.
    pub fn observation_vec(
        &self,
        fields: &[&str],
        warned: &mut ObservationWarnOnce,
    ) -> Result<Vec<f64>, HaresError> {
        let out = telemetry_observe_fields(self, fields, warned)?;

        #[cfg(feature = "observe")]
        tracing::debug!(
            fields = ?fields,
            observation = ?out,
            "observation vector built via Rust dispatch"
        );

        Ok(out)
    }

    /// Reads `fields` from this snapshot via the same field resolver and
    /// channel reader `Dwelling::observe_into` runs on the live dwelling, so
    /// the two readers produce bitwise-identical values. A one-shot read: the
    /// fallback warnings consume a throwaway run's warn gates.
    pub fn to_observation_vec(&self, fields: &[&str]) -> Result<Vec<f64>, HaresError> {
        self.observation_vec(fields, &mut ObservationWarnOnce::default())
    }
}

#[cfg(test)]
mod tests {
    use super::DwellingTelemetry;
    use super::ObservationWarnOnce;
    use crate::observation::{FieldBinding, HEAT_FLOW_CHANNEL_COUNT, MissingFieldPolicy};
    use chrono::{FixedOffset, TimeZone};
    use std::collections::BTreeMap;

    fn sample() -> DwellingTelemetry {
        DwellingTelemetry {
            timestep_index: 3,
            current_time: FixedOffset::east_opt(0)
                .unwrap()
                .with_ymd_and_hms(2026, 1, 1, 0, 3, 0)
                .single()
                .unwrap(),
            zone_names: vec!["Indoor".to_string()],
            zone_ids: vec![hares_types::ZoneId(1)],
            zone_types: vec![hares_input::hpxml::ZoneType::Conditioned],
            zone_is_conditioned: vec![true],
            zone_temperatures_c: vec![21.0],
            equipment_names: vec!["Battery".to_string()],
            equipment_modes: vec![1.0],
            equipment_soc: vec![0.5],
            equipment_power_w: vec![1.2],
            equipment_der1547_tripped: vec![0.0],
            equipment_remote_dr_addressable: vec![f64::NAN],
            dr_non_addressable_signals: 0.0,
            setpoint_heat_c: vec![20.0],
            setpoint_cool_c: vec![24.0],
            energy_balance_residuals: vec![0.0],
            total_power_w: 1.2,
            reactive_power_var: 0.0,
            panel_headroom_w: 14_000.0,
            panel_headroom_va: 14_000.0,
            grid_interchange_w: 1.2,
            islanded: false,
            bus_voltage_pu: 1.0,
            grid_frequency_hz: 60.0,
            bus_telemetry: Vec::new(),
            switchover_unserved_energy_j: 0.0,
            nominal_frequency_hz: 60.0,
            island_unserved_w: 0.0,
            island_excess_w: 0.0,
            outdoor_temp_c: 10.0,
            outdoor_humidity_ratio: 0.008,
            schedule_row: Some(7),
            occupants_present: 2.0,
            gas_power_w: 0.0,
            conditioned_living_air_temp_c: Some(21.0),
            mass_node_temperatures: Vec::new(),
            aux_strip_frac: Some(0.0),
            equipment_ev_connected: vec![None],
            equipment_ev_connected_soc: vec![None],
            end_use_electric_w: [0.0; hares_types::EndUse::STANDARD_COUNT],
            end_use_fuel_w: [0.0; hares_types::EndUse::STANDARD_COUNT],
            heat_flow_w: [0.0; HEAT_FLOW_CHANNEL_COUNT],
            diagnostics_valid: true,
            actor_telemetry: BTreeMap::new(),
            dwelling_failed: false,
            initialized: true,
        }
    }

    #[test]
    fn conditioned_air_temp_single_zone_is_the_zone_temperature() {
        // A single conditioned zone returns its own temperature, on bits.
        let value = super::conditioned_air_temp_c([(21.5_f64, 250.0_f64, true)].into_iter());
        assert_eq!(value.map(f64::to_bits), Some(21.5_f64.to_bits()));
    }

    #[test]
    fn conditioned_air_temp_is_the_volume_weighted_mean_of_several_zones() {
        // Two conditioned zones: (20 C * 100 m3 + 30 C * 300 m3) / 400 m3.
        let value =
            super::conditioned_air_temp_c([(20.0, 100.0, true), (30.0, 300.0, true)].into_iter());
        assert_eq!(value.map(f64::to_bits), Some(27.5_f64.to_bits()));
        // Unconditioned zones are excluded from both sums.
        let value = super::conditioned_air_temp_c(
            [
                (20.0, 100.0, true),
                (99.0, 1000.0, false),
                (30.0, 300.0, true),
            ]
            .into_iter(),
        );
        assert_eq!(value.map(f64::to_bits), Some(27.5_f64.to_bits()));
    }

    #[test]
    fn conditioned_air_temp_is_none_without_conditioned_volume() {
        assert!(super::conditioned_air_temp_c(std::iter::empty()).is_none());
        assert!(
            super::conditioned_air_temp_c([(20.0, 100.0, false)].into_iter()).is_none(),
            "no conditioned zone is None"
        );
        assert!(
            super::conditioned_air_temp_c([(20.0, 0.0, true)].into_iter()).is_none(),
            "one conditioned zone with zero volume is None"
        );
        assert!(
            super::conditioned_air_temp_c([(20.0, 0.0, true), (30.0, 0.0, true)].into_iter())
                .is_none(),
            "zero conditioned volume is None"
        );
    }

    #[test]
    fn ev_connected_and_soc_distinguishes_the_connection_states() {
        use hares_types::EvConnectionState;
        assert_eq!(
            super::ev_connected_and_soc(EvConnectionState::HomePluggedIn, Some(0.4)),
            (1.0, Some(0.4))
        );
        let (connected, soc) =
            super::ev_connected_and_soc(EvConnectionState::AwayPluggedIn, Some(0.4));
        assert_eq!(connected, 0.0);
        assert_eq!(soc, None);
        let (connected, soc) =
            super::ev_connected_and_soc(EvConnectionState::Disconnected, Some(0.4));
        assert_eq!(connected, 0.0);
        assert_eq!(soc, None);
        // A home-plugged EV with no published SOC reports no connected SOC.
        let (connected, soc) = super::ev_connected_and_soc(EvConnectionState::HomePluggedIn, None);
        assert_eq!(connected, 1.0);
        assert_eq!(soc, None);
    }

    #[test]
    fn unrated_headroom_preserves_snapshot_equality() {
        let mut telemetry = sample();
        telemetry.panel_headroom_w = f64::NAN;
        telemetry.panel_headroom_va = f64::NAN;
        assert_eq!(telemetry, telemetry.clone());
    }

    #[test]
    fn remote_dr_addressability_nan_entries_preserve_snapshot_equality() {
        let mut telemetry = sample();
        telemetry.equipment_remote_dr_addressable = vec![1.0, 0.0, f64::NAN];
        assert_eq!(telemetry, telemetry.clone());
        let mut different = telemetry.clone();
        different.equipment_remote_dr_addressable[2] = 1.0;
        assert_ne!(telemetry, different);
    }

    #[test]
    fn dr_non_addressable_and_remote_dr_observation_channels_read_their_fields() {
        let mut t = sample();
        t.equipment_names = vec![
            "Addressable".to_string(),
            "NotAddressable".to_string(),
            "Unspecified".to_string(),
            "Load".to_string(),
        ];
        t.equipment_remote_dr_addressable = vec![1.0, 0.0, f64::NAN, f64::NAN];
        t.dr_non_addressable_signals = 3.0;
        let fields = [
            "dr_non_addressable_signals",
            "remote_dr_addressable[Addressable]",
            "remote_dr_addressable[NotAddressable]",
            "remote_dr_addressable[Unspecified]",
            "remote_dr_addressable[Load]",
        ];
        let obs = t.to_observation_vec(&fields).unwrap();
        assert_eq!(obs[0], 3.0);
        assert_eq!(obs[1], 1.0);
        assert_eq!(obs[2], 0.0);
        assert!(obs[3].is_nan());
        assert!(obs[4].is_nan());

        let mut warned = ObservationWarnOnce::default();
        let plan = crate::observation::ObservationPlan::from_telemetry(
            &t,
            &fields,
            &mut warned,
            MissingFieldPolicy::Error,
            crate::observation::AS_ASSEMBLED_THERMAL_EPOCH,
        )
        .expect("the new channels plan");
        assert_eq!(
            plan.field_units(),
            vec![
                hares_types::Unit::Count,
                hares_types::Unit::Boolean,
                hares_types::Unit::Boolean,
                hares_types::Unit::Boolean,
                hares_types::Unit::Boolean,
            ]
        );
        let mut planned = vec![0.0; fields.len()];
        crate::observation::telemetry_observe_into(&t, &plan, &mut planned)
            .expect("the snapshot executor reads the new channels");
        for (a, b) in obs.iter().zip(&planned) {
            assert_eq!(a.to_bits(), b.to_bits());
        }

        let before = hares_types::alloc_count::thread_allocations()
            .expect("the unit-test binary installs the counting allocator");
        for _ in 0..96 {
            crate::observation::telemetry_observe_into(&t, &plan, &mut planned)
                .expect("every snapshot read succeeds");
        }
        let after = hares_types::alloc_count::thread_allocations()
            .expect("the unit-test binary installs the counting allocator");
        assert_eq!(
            after, before,
            "steady-state snapshot reads of the new channels allocate nothing"
        );
    }

    #[test]
    fn observation_fields_follow_order() {
        let t = sample();
        let obs = t
            .to_observation_vec(&[
                "zone_temp[Indoor]",
                "equipment_soc[Battery]",
                "outdoor_temp",
            ])
            .unwrap();
        assert_eq!(obs, vec![21.0, 0.5, 10.0]);
    }

    #[test]
    fn observation_vec_length_matches_field_count_narrow() {
        let t = sample();
        let fields = &[
            "outdoor_temp",
            "zone_temp[Indoor]",
            "total_power_w",
            "equipment_soc[Battery]",
            "setpoint_heat[Indoor]",
        ];
        let obs = t.to_observation_vec(fields).unwrap();
        assert_eq!(obs.len(), fields.len());
    }

    #[test]
    fn observation_vec_length_matches_field_count_wide() {
        let t = sample();
        let base = &[
            "outdoor_temp",
            "outdoor_humidity_ratio",
            "total_power_w",
            "reactive_power_var",
            "zone_temp[Indoor]",
            "setpoint_heat[Indoor]",
            "setpoint_cool[Indoor]",
            "zone_energy_balance[Indoor]",
            "equipment_soc[Battery]",
            "equipment_power[Battery]",
        ];
        let mut fields = Vec::new();
        while fields.len() < 55 {
            fields.extend_from_slice(base);
        }
        fields.truncate(55);
        let obs = t.to_observation_vec(&fields).unwrap();
        assert_eq!(obs.len(), 55);
    }

    #[test]
    fn observation_vec_includes_reactive_power() {
        let mut t = sample();
        t.reactive_power_var = 1.5;
        let obs = t.to_observation_vec(&["reactive_power_var"]).unwrap();
        assert_eq!(obs, vec![1.5]);
    }

    #[test]
    fn unknown_field_returns_err() {
        let t = sample();
        let err = t.to_observation_vec(&["nope"]).unwrap_err();
        assert!(err.to_string().contains("unknown telemetry field"));
    }

    #[test]
    fn zone_energy_balance_bracket_key() {
        let mut t = sample();
        t.energy_balance_residuals = vec![150.0];
        let obs = t
            .to_observation_vec(&["zone_energy_balance[Indoor]"])
            .unwrap();
        assert_eq!(obs, vec![150.0]);
    }

    #[test]
    fn outdoor_humidity_ratio_observation_has_plausible_range() {
        let t = sample();
        // Humidity ratio in mild conditions is typically 0.001 to 0.030 kg/kg.
        assert!(
            (0.001..=0.030).contains(&t.outdoor_humidity_ratio),
            "outdoor_humidity_ratio={} outside plausible outdoor range 0.001 to 0.030 kg/kg",
            t.outdoor_humidity_ratio,
        );
        let obs = t.to_observation_vec(&["outdoor_humidity_ratio"]).unwrap();
        assert_eq!(obs, vec![t.outdoor_humidity_ratio]);
    }

    #[test]
    fn old_outdoor_rh_key_is_rejected() {
        let t = sample();
        let err = t.to_observation_vec(&["outdoor_rh"]).unwrap_err();
        assert!(err.to_string().contains("unknown telemetry field"));
    }

    /// A 1 kW load publishes 1000 W: the type's own unit is watts, and
    /// the plan's `equipment_power[...]` column reads the field as is
    /// (no /1000 anywhere between the producer and the observation).
    #[test]
    fn one_kw_load_publishes_1000_w_through_the_plan() {
        use hares_types::ElectricPower;

        // The type level: the constructor's unit is W, so the 1 kW load's
        // net consumption is 1000.0.
        let load = ElectricPower::consumption(1000.0).expect("a 1 kW load");
        assert_eq!(load.net_consumption_w(), 1000.0);

        // The plan level: the telemetry snapshot's equipment power field
        // is the same W the producer sent, read through the plan's
        // `equipment_power[...]` on bits.
        let mut t = sample();
        t.equipment_power_w = vec![1000.0];
        let mut warned = ObservationWarnOnce::default();
        let plan = crate::observation::ObservationPlan::from_telemetry(
            &t,
            &["equipment_power[Battery]"],
            &mut warned,
            MissingFieldPolicy::Error,
            crate::observation::AS_ASSEMBLED_THERMAL_EPOCH,
        )
        .expect("the equipment field resolves");
        assert!(
            plan.field_bindings()
                .all(|binding| binding == FieldBinding::Bound),
            "a strict plan refuses an absent binding, so every field it holds is bound"
        );
        let mut out = vec![0.0_f64; 1];
        crate::observation::telemetry_observe_into(&t, &plan, &mut out).expect("the read succeeds");
        assert_eq!(
            out[0].to_bits(),
            1000.0_f64.to_bits(),
            "equipment_power[Battery] publishes the 1 kW load as 1000 W, on bits"
        );
    }

    /// The lenient plan policy fills an absent binding with its channel's
    /// placeholder instead of refusing the whole plan: an absent EV's
    /// connection is unknown (NaN) while an absent unit's power carries no
    /// flow (0.0), and each keeps the field's declared SI unit.
    #[test]
    fn lenient_policy_fills_absent_bindings_by_channel() {
        let t = sample();
        let mut warned = ObservationWarnOnce::default();
        let plan = crate::observation::ObservationPlan::from_telemetry(
            &t,
            &["ev_connected", "equipment_power[Absent]"],
            &mut warned,
            MissingFieldPolicy::NaN,
            crate::observation::AS_ASSEMBLED_THERMAL_EPOCH,
        )
        .expect("the lenient policy resolves the absent bindings");
        assert_eq!(
            plan.field_bindings().collect::<Vec<_>>(),
            vec![FieldBinding::Missing, FieldBinding::Missing],
            "the lenient plan reports each absent binding"
        );
        assert_eq!(
            plan.field_units(),
            vec![hares_types::Unit::Boolean, hares_types::Unit::Watt]
        );
        let mut out = vec![0.0_f64; 2];
        crate::observation::telemetry_observe_into(&t, &plan, &mut out).expect("the read succeeds");
        assert!(out[0].is_nan(), "an absent EV connection is unknown");
        assert_eq!(out[1], 0.0, "an absent power channel carries no flow");
    }

    /// Leniency covers an absent binding, not an ambiguous one: a multi-EV
    /// surface still requires the named channel form.
    #[test]
    fn lenient_policy_still_rejects_an_ambiguous_ev_alias() {
        let mut t = sample();
        t.equipment_names = vec!["EV1".to_string(), "EV2".to_string()];
        t.equipment_modes = vec![0.0, 0.0];
        t.equipment_soc = vec![0.4, 0.5];
        t.equipment_power_w = vec![0.0, 0.0];
        t.equipment_der1547_tripped = vec![0.0, 0.0];
        t.equipment_remote_dr_addressable = vec![f64::NAN, f64::NAN];
        t.equipment_ev_connected = vec![Some(1.0), Some(1.0)];
        t.equipment_ev_connected_soc = vec![Some(0.4), Some(0.5)];
        for field in ["ev_connected", "ev_connected_soc"] {
            let mut warned = ObservationWarnOnce::default();
            let err = crate::observation::ObservationPlan::from_telemetry(
                &t,
                &[field],
                &mut warned,
                MissingFieldPolicy::NaN,
                crate::observation::AS_ASSEMBLED_THERMAL_EPOCH,
            )
            .err()
            .expect("an ambiguous alias is not an absent binding");
            assert!(err.to_string().contains("ambiguous"), "{field}: {err}");
        }
    }

    #[test]
    fn actor_telemetry_fallbacks_consume_their_own_run_state_only() {
        let mut t = sample();
        t.actor_telemetry.insert(
            "hp".to_string(),
            BTreeMap::from([("power".to_string(), 2.0)]),
        );

        let mut warned = ObservationWarnOnce::default();
        t.observation_vec(&["hp.power"], &mut warned).unwrap();
        assert!(
            warned.dot,
            "the dot fallback's first use in a run consumes the run's warn gate"
        );
        t.observation_vec(&["power"], &mut warned).unwrap();
        assert!(
            warned.bare,
            "the bare fallback's first use in a run consumes its gate"
        );

        // A fresh state is a fresh run's: nothing is inherited.
        let mut fresh = ObservationWarnOnce::default();
        t.observation_vec(&["hp.power"], &mut fresh).unwrap();
        assert!(
            fresh.dot && !fresh.bare,
            "a fresh run's state starts unconsumed"
        );
    }

    #[test]
    fn consistency_check_fails_on_mismatched_electrical_power() {
        let err = DwellingTelemetry::verify_consistency(0, 3.0, 10.0)
            .expect_err("sum(equipment_power)=3 W != total=10 W must fail");
        let msg = err.to_string();
        assert!(msg.contains("does not match"), "got: {msg}");
        assert!(
            msg.contains(" W"),
            "error must label its values in W, got: {msg}"
        );
        assert!(
            !msg.contains("kW"),
            "error must not label watt values kW, got: {msg}"
        );
    }

    #[test]
    fn consistency_check_passes_when_power_matches() {
        DwellingTelemetry::verify_consistency(0, 6.0, 6.0)
            .expect("equal sums must pass the consistency check");
    }

    #[test]
    fn consistency_check_detects_small_mismatch() {
        let err = DwellingTelemetry::verify_consistency(0, 10.0, 10.1)
            .expect_err("0.1 W mismatch exceeds 0.001 W tolerance and must fail");
        assert!(err.to_string().contains("does not match"), "got: {err}");
    }

    #[test]
    fn consistency_check_tolerates_up_to_one_milliwatt_error() {
        DwellingTelemetry::verify_consistency(0, 100.0001, 100.0)
            .expect("0.0001 W error is within 0.001 W absolute tolerance");
        DwellingTelemetry::verify_consistency(0, 0.001, 0.0)
            .expect("an error exactly at the 0.001 W floor must pass");
    }

    // --- actor_telemetry resolution ---

    #[test]
    fn actor_telemetry_dot_notation_resolves_field() {
        let mut t = sample();
        let mut channels = BTreeMap::new();
        channels.insert("price".to_string(), 0.12);
        t.actor_telemetry.insert("market".to_string(), channels);
        let obs = t.to_observation_vec(&["market.price"]).unwrap();
        assert_eq!(obs, vec![0.12]);
    }

    #[test]
    fn actor_telemetry_bare_name_resolves_field() {
        let mut t = sample();
        let mut channels = BTreeMap::new();
        channels.insert("dr_flag".to_string(), 1.0);
        t.actor_telemetry.insert("dr_actor".to_string(), channels);
        let obs = t.to_observation_vec(&["dr_flag"]).unwrap();
        assert_eq!(obs, vec![1.0]);
    }

    #[test]
    fn actor_telemetry_builtin_wins_over_actor_fallback() {
        let mut t = sample();
        // Put a bogus outdoor_temp in actor_telemetry: built-in must win.
        let mut channels = BTreeMap::new();
        channels.insert("outdoor_temp".to_string(), 999.0);
        t.actor_telemetry.insert("weather".to_string(), channels);
        let obs = t.to_observation_vec(&["outdoor_temp"]).unwrap();
        assert_eq!(
            obs,
            vec![10.0],
            "built-in outdoor_temp must not be overridden by actor_telemetry"
        );
    }

    #[test]
    fn actor_telemetry_respects_dot_notation_priority() {
        // Dot notation is tried before bare-name fallback.  If both an
        // actor.xyz and a bare xyz exist, dot notation wins.
        let mut t = sample();
        let mut ch_a = BTreeMap::new();
        ch_a.insert("val".to_string(), 1.0);
        t.actor_telemetry.insert("a".to_string(), ch_a);
        let mut ch_b = BTreeMap::new();
        ch_b.insert("a.val".to_string(), 2.0);
        t.actor_telemetry.insert("b".to_string(), ch_b);
        let obs = t.to_observation_vec(&["a.val"]).unwrap();
        assert_eq!(obs, vec![1.0]);
    }

    #[test]
    fn actor_telemetry_nonexistent_actor_still_fails() {
        let t = sample();
        let err = t.to_observation_vec(&["nonexistent.channel"]).unwrap_err();
        assert!(err.to_string().contains("unknown telemetry field"));
    }

    // --- time_sin / time_cos ---

    #[test]
    fn time_sin_at_midnight_is_zero() {
        use chrono::TimeZone;
        let mut t = sample();
        t.current_time = FixedOffset::east_opt(0)
            .unwrap()
            .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
            .single()
            .unwrap();
        let obs = t.to_observation_vec(&["time_sin"]).unwrap();
        assert!((obs[0] - 0.0).abs() < 1e-10, "sin(0) ≈ 0, got {}", obs[0]);
    }

    #[test]
    fn time_cos_at_midnight_is_one() {
        use chrono::TimeZone;
        let mut t = sample();
        t.current_time = FixedOffset::east_opt(0)
            .unwrap()
            .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
            .single()
            .unwrap();
        let obs = t.to_observation_vec(&["time_cos"]).unwrap();
        assert!((obs[0] - 1.0).abs() < 1e-10, "cos(0) ≈ 1, got {}", obs[0]);
    }

    #[test]
    fn time_sin_cos_at_six_am() {
        use chrono::TimeZone;
        // 6:00 → 6/24 = 0.25 → 2π·0.25 = π/2
        // sin(π/2) = 1, cos(π/2) ≈ 0
        let mut t = sample();
        t.current_time = FixedOffset::east_opt(0)
            .unwrap()
            .with_ymd_and_hms(2026, 1, 1, 6, 0, 0)
            .single()
            .unwrap();
        let obs = t.to_observation_vec(&["time_sin"]).unwrap();
        assert!((obs[0] - 1.0).abs() < 1e-10, "sin(π/2) ≈ 1, got {}", obs[0]);
        let obs = t.to_observation_vec(&["time_cos"]).unwrap();
        assert!((obs[0] - 0.0).abs() < 1e-10, "cos(π/2) ≈ 0, got {}", obs[0]);
    }

    #[test]
    fn time_sin_cos_at_noon() {
        use chrono::TimeZone;
        // 12:00 → 12/24 = 0.5 → 2π·0.5 = π
        // sin(π) ≈ 0, cos(π) = -1
        let mut t = sample();
        t.current_time = FixedOffset::east_opt(0)
            .unwrap()
            .with_ymd_and_hms(2026, 1, 1, 12, 0, 0)
            .single()
            .unwrap();
        let obs = t.to_observation_vec(&["time_sin"]).unwrap();
        assert!((obs[0] - 0.0).abs() < 1e-10, "sin(π) ≈ 0, got {}", obs[0]);
        let obs = t.to_observation_vec(&["time_cos"]).unwrap();
        assert!((obs[0] + 1.0).abs() < 1e-10, "cos(π) = -1, got {}", obs[0]);
    }

    #[test]
    fn time_sin_cos_respects_minutes() {
        use chrono::TimeZone;
        // 1:30 = 1.5 hours. sin(2π·1.5/24) ≈ sin(π/8) ≈ 0.382683
        let mut t = sample();
        t.current_time = FixedOffset::east_opt(0)
            .unwrap()
            .with_ymd_and_hms(2026, 1, 1, 1, 30, 0)
            .single()
            .unwrap();
        let obs = t.to_observation_vec(&["time_sin"]).unwrap();
        let expected = (2.0 * std::f64::consts::PI * 1.5 / 24.0).sin();
        assert!((obs[0] - expected).abs() < 1e-10);
    }

    // --- initialized flag ---

    fn sample_uninitialized() -> DwellingTelemetry {
        let mut t = sample();
        t.initialized = false;
        t.timestep_index = 0;
        t
    }

    #[test]
    fn to_observation_vec_returns_nan_when_uninitialized() {
        let t = sample_uninitialized();
        let fields = &[
            "outdoor_temp",
            "outdoor_humidity_ratio",
            "total_power_w",
            "reactive_power_var",
            "zone_temp[Indoor]",
            "setpoint_heat[Indoor]",
            "setpoint_cool[Indoor]",
            "zone_energy_balance[Indoor]",
            "equipment_soc[Battery]",
            "equipment_power[Battery]",
            "battery_soc",
            "ev_soc",
            "time_sin",
            "time_cos",
        ];
        let obs = t.to_observation_vec(fields).unwrap();
        assert_eq!(obs.len(), fields.len());
        for &v in &obs {
            assert!(v.is_nan(), "expected NaN when initialized=false, got {v}");
        }
    }

    #[test]
    fn to_observation_vec_returns_valid_when_initialized() {
        let t = sample();
        assert!(t.initialized);
        let fields = &["outdoor_temp", "zone_temp[Indoor]", "total_power_w"];
        let obs = t.to_observation_vec(fields).unwrap();
        assert_eq!(obs.len(), fields.len());
        for &v in &obs {
            assert!(
                v.is_finite(),
                "expected finite when initialized=true, got {v}"
            );
        }
    }

    #[test]
    fn to_observation_vec_initialized_flag_is_settable() {
        let mut t = sample();
        t.initialized = false;
        let obs = t.to_observation_vec(&["outdoor_temp"]).unwrap();
        assert!(obs[0].is_nan(), "expected NaN for uninitialized");

        t.initialized = true;
        let obs = t.to_observation_vec(&["outdoor_temp"]).unwrap();
        assert!(obs[0].is_finite(), "expected finite for initialized");
    }

    // --- conformance: all known field keys ---

    /// All scalar (non-bracket, non-alias, non-temporal, non-actor) field keys
    /// that `to_observation_vec` handles.
    const SCALAR_OBSERVATION_KEYS: &[&str] = &[
        "outdoor_temp",
        "outdoor_humidity_ratio",
        "total_power_w",
        "reactive_power_var",
        "panel_headroom_w",
        "panel_headroom_va",
        "grid_interchange_w",
        "islanded",
        "bus_voltage_pu",
        "grid_frequency_hz",
        "nominal_frequency_hz",
        "schedule_row",
        "occupants_present",
        "clock_hour",
        "clock_day",
        "clock_step",
    ];

    /// Bracket-based keys with a known zone.
    const ZONE_BRACKET_KEYS: &[&str] = &[
        "zone_temp[Indoor]",
        "setpoint_heat[Indoor]",
        "setpoint_cool[Indoor]",
        "zone_energy_balance[Indoor]",
    ];

    /// Bracket-based keys with a known equipment.
    const EQUIP_BRACKET_KEYS: &[&str] = &["equipment_soc[Battery]", "equipment_power[Battery]"];

    /// Flat aliases whose canonical equipment is present in the sample.
    const FLAT_ALIAS_KEYS: &[&str] = &["battery_soc"];

    /// Temporal encoding keys.
    const TEMPORAL_KEYS: &[&str] = &["time_sin", "time_cos"];

    fn sample_with_ev() -> DwellingTelemetry {
        let mut t = sample();
        t.equipment_names = vec!["Battery".to_string(), "Electric Vehicle".to_string()];
        t.equipment_soc = vec![0.5, 0.8];
        t.equipment_modes = vec![1.0, 0.0];
        t.equipment_power_w = vec![1.2, 0.0];
        t.equipment_der1547_tripped = vec![0.0, 0.0];
        t.equipment_remote_dr_addressable = vec![f64::NAN, f64::NAN];
        t
    }

    #[test]
    fn all_scalar_observation_keys_produce_values() {
        let t = sample();
        let obs = t.to_observation_vec(SCALAR_OBSERVATION_KEYS).unwrap();
        assert_eq!(obs.len(), SCALAR_OBSERVATION_KEYS.len());
        for &v in &obs {
            assert!(
                v.is_finite() || v.is_nan(),
                "non-finite non-NaN in scalar observation: {v}"
            );
        }
    }

    #[test]
    fn reactive_power_var_is_observable() {
        let mut t = sample();
        t.reactive_power_var = 1.5;
        let obs = t.to_observation_vec(&["reactive_power_var"]).unwrap();
        assert_eq!(obs.len(), 1);
        assert!((obs[0] - 1.5).abs() < f64::EPSILON);
    }

    #[test]
    fn zone_energy_balance_bracket_is_observable() {
        let mut t = sample();
        t.energy_balance_residuals = vec![150.0];
        let obs = t
            .to_observation_vec(&["zone_energy_balance[Indoor]"])
            .unwrap();
        assert_eq!(obs, vec![150.0]);
    }

    #[test]
    fn all_zone_bracket_keys_produce_values() {
        let t = sample();
        let obs = t.to_observation_vec(ZONE_BRACKET_KEYS).unwrap();
        assert_eq!(obs.len(), ZONE_BRACKET_KEYS.len());
    }

    #[test]
    fn all_equipment_bracket_keys_produce_values() {
        let t = sample();
        let obs = t.to_observation_vec(EQUIP_BRACKET_KEYS).unwrap();
        assert_eq!(obs.len(), EQUIP_BRACKET_KEYS.len());
    }

    #[test]
    fn flat_alias_keys_produce_values() {
        let t = sample();
        let obs = t.to_observation_vec(FLAT_ALIAS_KEYS).unwrap();
        assert_eq!(obs.len(), FLAT_ALIAS_KEYS.len());
    }

    #[test]
    fn ev_soc_alias_produces_value() {
        let t = sample_with_ev();
        let obs = t.to_observation_vec(&["ev_soc"]).unwrap();
        assert_eq!(obs.len(), 1);
        assert!((obs[0] - 0.8).abs() < f64::EPSILON);
    }

    #[test]
    fn temporal_keys_produce_values() {
        let t = sample();
        let obs = t.to_observation_vec(TEMPORAL_KEYS).unwrap();
        assert_eq!(obs.len(), TEMPORAL_KEYS.len());
        for &v in &obs {
            assert!(v.is_finite());
        }
    }

    #[test]
    fn comprehensive_field_list_produces_correct_length() {
        let t = sample_with_ev();
        let mut fields: Vec<&str> = Vec::new();
        fields.extend_from_slice(SCALAR_OBSERVATION_KEYS);
        fields.extend_from_slice(ZONE_BRACKET_KEYS);
        fields.extend_from_slice(EQUIP_BRACKET_KEYS);
        fields.extend_from_slice(&["battery_soc", "ev_soc"]);
        fields.extend_from_slice(TEMPORAL_KEYS);
        let obs = t.to_observation_vec(&fields).unwrap();
        assert_eq!(obs.len(), fields.len());
        // All values should be finite (telemetry is initialized with real data).
        for &v in &obs {
            assert!(v.is_finite(), "expected finite, got {v}");
        }
    }

    #[test]
    fn unknown_zone_in_bracket_returns_err() {
        let t = sample();
        let err = t
            .to_observation_vec(&["zone_temp[NonExistent]"])
            .unwrap_err();
        assert!(err.to_string().contains("unknown zone"));
    }

    #[test]
    fn unknown_equipment_in_bracket_returns_err() {
        let t = sample();
        let err = t
            .to_observation_vec(&["equipment_power[NonExistent]"])
            .unwrap_err();
        assert!(err.to_string().contains("unknown equipment"));
    }

    #[test]
    fn ev_soc_alias_without_ev_returns_err() {
        let t = sample(); // only Battery
        let err = t.to_observation_vec(&["ev_soc"]).unwrap_err();
        assert!(
            err.to_string().contains("Electric Vehicle"),
            "expected error about missing EV, got: {err}"
        );
    }

    #[test]
    fn zone_energy_balance_unknown_zone_returns_err() {
        let t = sample();
        let err = t
            .to_observation_vec(&["zone_energy_balance[NonExistent]"])
            .unwrap_err();
        assert!(err.to_string().contains("unknown zone"));
    }

    #[test]
    fn mass_node_temp_resolves_canonical_ids_and_rejects_non_canonical_spellings() {
        let mut t = sample();
        t.mass_node_temperatures = vec![
            (hares_envelope::NodeId(0), 18.5),
            (hares_envelope::NodeId(1), 19.25),
            (hares_envelope::NodeId(42), 20.75),
        ];
        let fields = [
            "mass_node_temp[0]",
            "mass_node_temp[1]",
            "mass_node_temp[42]",
        ];
        let direct = t
            .to_observation_vec(&fields)
            .expect("canonical ids resolve");
        assert_eq!(direct, vec![18.5, 19.25, 20.75]);

        let mut warned = ObservationWarnOnce::default();
        let plan = crate::observation::ObservationPlan::from_telemetry(
            &t,
            &fields,
            &mut warned,
            MissingFieldPolicy::Error,
            7,
        )
        .expect("plan resolves canonical ids");
        assert!(plan.binds_mass_node_temp());
        assert_eq!(plan.required_thermal_epoch(), Some(7));
        plan.check_thermal_epoch(7)
            .expect("the snapshot plan matches the epoch it was stamped at");
        assert!(
            plan.check_thermal_epoch(0).is_err(),
            "a plan stamped with a rebuilt topology's epoch rejects the as-assembled epoch"
        );
        // A plan over channels no envelope patch can renumber stamps
        // nothing.
        let mut warned = ObservationWarnOnce::default();
        let zone_only_plan = crate::observation::ObservationPlan::from_telemetry(
            &t,
            &["zone_temp[Indoor]"],
            &mut warned,
            MissingFieldPolicy::Error,
            crate::observation::AS_ASSEMBLED_THERMAL_EPOCH,
        )
        .expect("zone-only plan resolves");
        assert!(!zone_only_plan.binds_mass_node_temp());
        assert_eq!(zone_only_plan.required_thermal_epoch(), None);
        let mut planned = vec![0.0; fields.len()];
        crate::observation::telemetry_observe_into(&t, &plan, &mut planned).expect("plan reads");
        for (a, b) in direct.iter().zip(&planned) {
            assert_eq!(a.to_bits(), b.to_bits());
        }

        for bad in [
            "mass_node_temp[01]",
            "mass_node_temp[+1]",
            "mass_node_temp[-1]",
            "mass_node_temp[ 1]",
            "mass_node_temp[99]",
        ] {
            let err = t
                .to_observation_vec(&[bad])
                .expect_err("non-canonical or unknown mass node must fail");
            assert!(
                err.to_string().contains("unknown RC mass node"),
                "{bad}: {err}"
            );
        }
    }
}
