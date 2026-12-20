//! Zero-cost step observer for deep simulation debugging.
//!
//! All types and the buffer are gated by `#[cfg(feature = "observe")]` at the
//! module level -- when the feature is off, this module does not exist and the
//! compiler eliminates every observation site in `run_timestep`.

use std::collections::VecDeque;

use chrono::{DateTime, FixedOffset};
use hares_control::{DispatchTarget, PriorityTier};
use hares_envelope::EnvelopeComponentGains;
use hares_types::{
    ControlSignal, DomainId, DomainUpdate, EndUse, FluidType, FuelType, HeatTransferDirection,
    LoopId, PortDeclaration, Telemetry, ZoneHeat, ZoneId,
};

/// One actor's telemetry channel keys: the actor's name and its sorted
/// key list, shared through the Arc. The key set is frozen at the
/// telemetry's seal (the unknown-key latch rejects new keys for the
/// run's life), so the list is a pure function of frozen state: cached
/// once per actor at the first observed push and cloned as an Arc per
/// step.
pub type ActorTelemetryKeys = std::sync::Arc<(String, Vec<String>)>;

/// Complete snapshot of a single simulation timestep, populated incrementally
/// at phase boundaries within `Dwelling::run_timestep`.
#[derive(Debug, Clone)]
pub struct StepSnapshot {
    pub step_index: u64,
    pub timestamp: DateTime<FixedOffset>,
    pub phases: PhaseSnapshots,
    /// Number of actors skipped this step due to interest filtering.
    pub actor_skips: usize,
    /// Number of actors whose `decide()` was called this step.
    pub actor_calls: usize,
    /// Number of actors that were unhealthy (error flag set) after `decide()` this step.
    pub actor_error_count: usize,
    /// Per-step moisture invariant capture from `check_moisture`.
    /// Populated whenever the `observe` feature is on; `None` only in
    /// builds without `observe`.
    #[cfg(feature = "observe")]
    pub moisture_invariant: Option<MoistureInvariantCapture>,
    /// sin(2π · fractional_hour / 24) for verifying time_sin observation field.
    pub time_sin: f64,
    /// cos(2π · fractional_hour / 24) for verifying time_cos observation field.
    pub time_cos: f64,
    /// Per-actor telemetry channel keys present at this timestep:
    /// actor_name → list of channel keys, shared through the Arc (the
    /// key set is frozen at the telemetry's seal; the list is cached
    /// once per actor and cloned as an Arc per step).
    pub actor_telemetry_keys: Vec<ActorTelemetryKeys>,
}

/// Incrementally populated captures for each phase of `run_timestep`.
#[derive(Debug, Clone, Default)]
pub struct PhaseSnapshots {
    pub post_environment: Option<EnvironmentCapture>,
    pub post_dispatch: Option<DispatchCapture>,
    pub post_nonthermal_equipment: Option<EquipmentPhaseCapture>,
    pub post_thermal_equipment: Option<EquipmentPhaseCapture>,
    pub post_solvers: Option<SolverCapture>,
    pub post_custom_solvers: Option<CustomSolverCapture>,
    pub post_zone_update: Option<ZoneUpdateCapture>,
}

/// Weather and zone state after environment update.
#[derive(Debug, Clone)]
pub struct EnvironmentCapture {
    pub outdoor_temp_c: f64,
    pub ghi_w_m2: f64,
    pub dni_w_m2: f64,
    pub dhi_w_m2: f64,
    pub solar_altitude_deg: f64,
    pub solar_azimuth_deg: f64,
    pub wind_speed_m_s: f64,
    pub mains_temp_c: f64,
    /// Raw water mains temperature in °F from the Burch-Christensen model
    /// before the EnergyPlus 32 °F minimum clamp is applied.
    pub raw_water_mains_temp_f: f64,
    /// Clamped water mains temperature in °F after the EnergyPlus 32 °F
    /// minimum is applied (max(raw, 32 °F)).
    pub clamped_water_mains_temp_f: f64,
    pub ground_temp_c: f64,
    pub sky_temp_c: f64,
    pub zone_temps_c: Vec<(ZoneId, f64)>,
    pub zone_humidity_ratios: Vec<(ZoneId, f64)>,
    pub solar_irradiance: Vec<hares_types::SurfaceIrradiance>,
    /// Whether the EPW HOLIDAYS/DAYLIGHT SAVINGS header permits leap year
    /// observation. Downstream tooling can use this to flag mismatches between
    /// file content and explicit header declarations.
    pub wf_allows_leap_years: bool,
    /// PV generation from `ElectricalSummary.pv_generation_w` (may carry forecast
    /// values in forecast-driven modes).
    pub pv_generation_w: f64,
    /// Actual PV generation from `ElectricalSummary.actual_pv_w` (observed).
    pub pv_actual_w: f64,
    /// Net grid power from `ElectricalSummary.net_grid_w` (positive = importing).
    pub net_grid_w: f64,
    /// Non-dispatchable load from `ElectricalSummary.base_load_w`.
    pub base_load_w: f64,
    /// Size of `latest_env.equipment_core` at observation time.
    /// Non-zero after at least one timestep has completed; zero on the first
    /// step or if the checkpoint restore did not populate equipment state.
    pub equipment_core_size: usize,
    /// Size of `latest_env.equipment_telemetry` at observation time.
    pub equipment_telemetry_size: usize,
    /// Raw day-of-year from `FixedOffset` clock before DST conversion.
    pub raw_day_of_year: u32,
    /// Day-of-year from DST-aware civil timezone (or same as raw when no timezone).
    pub civil_day_of_year: u32,
    /// Day-of-year in UTC. Used to diagnose discrepancies between UTC and
    /// civil day-of-year across DST transition boundaries.
    pub utc_day_of_year: u32,
}

/// Equipment telemetry + accumulated port state after an equipment phase.
#[derive(Debug, Clone)]
pub struct EquipmentPhaseCapture {
    pub equipment: Vec<EquipmentObservation>,
    pub ports: PortsCapture,
}

/// Per-equipment observation: identity, telemetry, port declarations, and contributions.
#[derive(Debug, Clone, Default)]
pub struct EquipmentObservation {
    pub name: String,
    pub equipment_type: String,
    pub end_use: EndUse,
    pub telemetry: Telemetry,
    /// The port declarations this equipment registered at init.
    pub port_declarations: Vec<PortDeclaration>,
    /// What this equipment contributed to the shared port accumulators during its `step()`.
    pub contribution: EquipmentContribution,
    /// Snapshot of the aggregate port accumulators visible to this equipment before its `step()`.
    pub pre_step_ports: PortsCapture,
}

/// Per-equipment port contribution: the delta this equipment added to `PortSlots` during one step.
#[derive(Debug, Clone, Default)]
pub struct EquipmentContribution {
    /// The heat this equipment added to each zone, every path included.
    pub thermal: Vec<(ZoneId, ZoneHeat)>,
    pub electrical_load_w: f64,
    pub electrical_gen_w: f64,
    pub electrical_reactive_var: f64,
    pub fuel_consumption_w: Vec<(FuelType, f64)>,
    pub fluid: Vec<FluidContributionCapture>,
}

/// Per-equipment fluid contribution for a single loop, back-calculated from accumulator diffs.
#[derive(Debug, Clone)]
pub struct FluidContributionCapture {
    pub loop_id: LoopId,
    pub fluid_type: FluidType,
    pub delta_flow_kg_s: f64,
    pub supply_temp_c: f64,
    pub return_temp_c: f64,
    pub direction: Option<HeatTransferDirection>,
}

/// Snapshot of all port accumulators at a phase boundary.
#[derive(Debug, Clone, Default)]
pub struct PortsCapture {
    /// Each zone's accumulated heat, every path included.
    pub thermal: Vec<(ZoneId, ZoneHeat)>,
    pub electrical_load_w: f64,
    pub electrical_gen_w: f64,
    pub electrical_reactive_var: f64,
    pub fuel_consumption_w: Vec<(FuelType, f64)>,
    pub fluid: Vec<FluidPortCapture>,
}

/// Snapshot of a single fluid port accumulator.
#[derive(Debug, Clone)]
pub struct FluidPortCapture {
    pub loop_id: LoopId,
    pub fluid_type: FluidType,
    pub total_flow_kg_s: f64,
    pub mean_supply_temp_c: f64,
    pub mean_return_temp_c: f64,
    /// Sum of declared thermal_power_w values from all contributors to this loop.
    pub total_thermal_power_w: f64,
    /// Whether the equipment writing to this accumulator is a heat source or
    /// heat sink. `None` when no contribution has been recorded.
    pub direction: Option<HeatTransferDirection>,
}

/// Domain solver outputs + envelope component gains.
#[derive(Debug, Clone)]
pub struct SolverCapture {
    pub thermal_update: DomainUpdate,
    pub humidity_update: DomainUpdate,
    pub electrical_update: DomainUpdate,
    pub fluid_update: DomainUpdate,
    pub envelope_gains: EnvelopeComponentGains,
    /// ZIP load scale applied by the electrical solver: `Z·V² + I·V + P`.
    pub zip_load_scale: f64,
    /// Raw `load_power_w` from port accumulator (before ZIP adjustment), in W.
    pub port_load_raw_w: f64,
    /// `load_power_w * zip_load_scale` (ZIP-adjusted port load), in W.
    pub port_load_adjusted_w: f64,
    /// Corrected electrical balance residual after applying ZIP scaling
    /// to both solver and port sides: `|net_active_w() + port_net|`, in W.
    pub residual_w: f64,
}

/// Final zone state after thermal + humidity updates are applied.
#[derive(Debug, Clone)]
pub struct ZoneUpdateCapture {
    pub zone_temps_c: Vec<(ZoneId, f64)>,
    pub zone_humidity_ratios: Vec<(ZoneId, f64)>,
}

/// Per-custom-solver observation: domain identity and a state snapshot
/// from `DomainSolver::observation_state()`.
#[derive(Debug, Clone)]
pub struct CustomSolverObservation {
    pub domain_id: DomainId,
    pub state: Vec<f64>,
}

/// Capture of all custom domain solver outputs after `resolve()`.
#[derive(Debug, Clone)]
pub struct CustomSolverCapture {
    pub solvers: Vec<CustomSolverObservation>,
}

/// Capture of all dispatched control signals and their resolution.
#[derive(Debug, Clone, Default)]
pub struct DispatchCapture {
    /// All signals dispatched this timestep, in tier order (low → high).
    pub signals: Vec<DispatchedSignal>,
    /// Same-tier conflicts detected this timestep: two or more dispatch
    /// requests at the same priority tier targeting the same equipment.
    /// Captured before draining so that losing signals are recorded even
    /// though only the last-queued signal in each conflict pair is applied.
    pub same_tier_conflicts: Vec<SameTierConflict>,
}

/// One dispatched control signal with its resolution outcome.
#[derive(Debug, Clone)]
pub struct DispatchedSignal {
    pub target: DispatchTarget,
    pub signal: ControlSignal,
    pub priority: PriorityTier,
    /// Whether this signal overwrote an earlier lower-priority signal to the same target.
    pub overwrote_earlier: bool,
    /// Whether the signal reached a target: a named target was found, or at
    /// least one broadcast target applied it successfully.
    pub delivered: bool,
    /// Number of matched HVAC units skipped as structured expected
    /// non-delivery for a broadcast active demand-response signal because the
    /// unit is explicitly not remote demand-response addressable.
    pub non_addressable_count: u64,
}

/// A same-tier conflict: two dispatch requests at the same priority tier
/// target the same equipment, making the outcome dependent on FIFO order
/// (last-write-wins).
#[derive(Debug, Clone)]
pub struct SameTierConflict {
    pub tier: PriorityTier,
    pub target: DispatchTarget,
    /// All signals in the conflict, in FIFO order. The last signal is the
    /// winning signal (applied last via overwrite-safe `apply_control`).
    pub signals: Vec<ControlSignal>,
}

/// Ring buffer of step snapshots with configurable capacity.
#[derive(Debug, Clone)]
pub struct ObserverBuffer {
    snapshots: VecDeque<StepSnapshot>,
    capacity: usize,
}

impl ObserverBuffer {
    /// Creates a new buffer that retains up to `capacity` snapshots.
    ///
    /// # Panics
    /// Panics if `capacity` is zero.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0, "ObserverBuffer capacity must be > 0");
        Self {
            snapshots: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    /// Pushes a snapshot, evicting the oldest if at capacity.
    pub fn push(&mut self, snapshot: StepSnapshot) {
        if self.snapshots.len() == self.capacity {
            self.snapshots.pop_front();
        }
        self.snapshots.push_back(snapshot);
    }

    /// Takes the slot a push would evict (a fresh slot while the ring is
    /// still filling). The step's capture writes reuse the taken slot's
    /// buffers in place, and the snapshot built on them goes back through
    /// [`ObserverBuffer::push`], which then finds the ring below capacity
    /// and pushes without evicting. The pair keeps the ring's exact
    /// contents: the take evicts the oldest snapshot exactly when the
    /// push would have, one step earlier. A step that errors between the
    /// take and the push drops the slot's allocations, leaving the ring
    /// one slot short until the next successful push refills it: the
    /// failed run is over, and the ring's oldest snapshot is the only
    /// thing lost.
    pub(crate) fn take_slot(&mut self) -> StepSnapshot {
        if self.snapshots.len() == self.capacity {
            self.snapshots
                .pop_front()
                .expect("the ring is at its capacity")
        } else {
            StepSnapshot {
                step_index: 0,
                timestamp: DateTime::<FixedOffset>::default(),
                phases: PhaseSnapshots::default(),
                actor_skips: 0,
                actor_calls: 0,
                actor_error_count: 0,
                moisture_invariant: None,
                time_sin: 0.0,
                time_cos: 0.0,
                actor_telemetry_keys: Vec::new(),
            }
        }
    }

    /// Drains all snapshots out of the buffer.
    pub fn drain(&mut self) -> Vec<StepSnapshot> {
        self.snapshots.drain(..).collect()
    }

    /// Returns a reference to the most recent snapshot, if any.
    #[must_use]
    pub fn last(&self) -> Option<&StepSnapshot> {
        self.snapshots.back()
    }

    /// Returns a slice-like view of all buffered snapshots.
    #[must_use]
    pub fn snapshots(&self) -> &VecDeque<StepSnapshot> {
        &self.snapshots
    }

    /// Number of snapshots currently buffered.
    #[must_use]
    pub fn len(&self) -> usize {
        self.snapshots.len()
    }

    /// Whether the buffer is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.snapshots.is_empty()
    }
}

/// Per-zone moisture invariant capture from `check_moisture`.
///
/// Captured behind `#[cfg(feature = "observe")]` alongside the existing solver
/// and equipment phase captures. These values are the independent moisture
/// source/sink tallies used by the invariant checker at each step.
#[derive(Debug, Clone)]
pub struct MoistureInvariantCapture {
    /// Per-zone moisture invariant data.
    pub zones: Vec<MoistureZoneInvariant>,
}

/// Per-zone breakdown of the moisture invariant check inputs.
#[derive(Debug, Clone)]
pub struct MoistureZoneInvariant {
    pub zone_id: ZoneId,
    /// Sum of independently tracked moisture sources (kg).
    pub expected_sources_kg: f64,
    /// Sum of independently tracked moisture sinks (kg).
    pub expected_sinks_kg: f64,
    /// Solver's actual moisture mass change in the zone air (dW · ρ · V) (kg).
    pub solver_delta_kg: f64,
    /// Net material sorption/desorption: expected_sources_kg − expected_sinks_kg − solver_delta_kg (kg).
    pub sorption_residual_kg: f64,
    /// Mass of moisture removed from (positive) or added to (negative) the zone
    /// air by humidity-ratio clamp enforcement (condensation / frost deposition) (kg).
    pub condensation_kg: f64,
}
