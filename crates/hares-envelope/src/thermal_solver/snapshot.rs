//! Checkpoint snapshot and validated, atomic restore of the thermal solver's
//! mutable state.

use std::collections::HashMap;

use hares_physics::kiva_2d::{FoundationFace, GroundDomainState};
use hares_types::{EnvironmentState, ZoneId};
use serde::{Deserialize, Serialize};

use super::config::{Result, ThermalSolverError};
use super::{ThermalSolver, validate_direct_coupling_site};
use crate::state_space::{ColumnCoupling, MAX_STACK_COUPLINGS, ZERO_GAIN_EPSILON};

/// The schema version of the serialized [`ThermalSnapshot`], independent of
/// the dwelling checkpoint's `CHECKPOINT_VERSION`: this version tracks this
/// struct's own layout, and `hares_core::checkpoint::DwellingCheckpoint`
/// embeds it alongside its own format version.
///
/// v1: the ventilation recovery effectiveness the next step reads, the
/// ideal-capacity failure counts and last-good capacities its degraded
/// fallback reads, and this field itself joined the snapshot. A snapshot
/// without this field is from before the versioning and fails to
/// deserialize.
///
/// v2: the step's active ventilation-flow variant, which the next step's
/// ideal-capacity solve reads before the envelope re-selects it. The
/// schedule-driven selection is mutable solver state the first post-restore
/// solve depends on, so a snapshot without it handed that solve the
/// rebuilding solver's selection instead of the written run's.
///
/// v3: the mechanical ventilation forced flow the next step's coupling
/// reads, as last set by [`ThermalSolver::set_ventilation_flow`]. The
/// first post-restore ideal-capacity solve reads it for the same reason
/// the recovery efficiencies ride the snapshot: the propagation from the
/// equipment runs inside a step, and a restore lands between steps.
///
/// v4: the pre-projection input vector the next ideal-capacity solve reads
/// when nonlinear interior exchange is configured. The solve folds the
/// nonlinear interior convection transfer in against that raw vector, and the first post-restore solve
/// runs before the next prepare rebuilds it, so it must travel with the
/// snapshot rather than be reconstructed from the corrected `last_u`.
///
/// v5: the runtime operable-window opening-fraction override the next step
/// reads, as last set by
/// [`ThermalSolver::set_natural_ventilation_open_fraction_override`]. The
/// override is latched solver state that outlives a step, so a checkpoint or
/// building-state restore must hand the resumed solver the written run's
/// override rather than the rebuilding solver's default.
///
/// v6: `last_coupling` carries typed column couplings of the full-column
/// Woodbury operator; the legacy `last_diag_coupling` field is retained in
/// the wire layout and always serialized as `None`.
///
/// v7: the snapshot carried the prepare build's non-HVAC port share of the
/// zone sensible input column and the previous integrate's late-arrival
/// equipment share, the two step-scoped terms the ideal-capacity solve nets
/// so a checkpoint restored on a step boundary delivers the same HVAC share
/// as the continuous run. Schema v6 serialized only the previous integrate's
/// convective cycling share.
///
/// v8: the two port-share fields become the full non-HVAC port input vectors
/// across every input column: the prepare build's port-only vector and the
/// previous integrate's late-arrival delta, so late radiant and shortwave
/// surface injections also travel with the checkpoint and the restored solve
/// matches the continuous run bit for bit.
///
/// v9: the snapshot records the per-zone non-port environmental zone-column
/// injection and the step's [`ThermalInputPhase`] (unprepared, prepared, or
/// integrated) in place of two independent booleans, preventing a
/// post-integrate, standalone-integrate, or restored ideal solve from adding
/// gains twice and making the redundant fourth state unrepresentable.
///
/// v10: the snapshot carries each solver-owned 2D Kiva ground domain's soil
/// cell temperatures and pending interface temperatures in deterministic
/// construction order, tagged with the construction-order domain index and
/// face map so a same-shaped domain reordering cannot be restored into the
/// wrong HARES coupling. A restored run resumes the two-way soil coupling
/// bit-for-bit.
///
/// v11: the snapshot carries the step-start frozen doorway mixing records
/// (connection identity, endpoints, conductance, dry-air mass flow,
/// volumetric flow, and open fraction) sorted by connection id, and the
/// per-zone mechanical ventilation forced flows in ascending zone order
/// alongside the primary zone's scalar flow. The doorway factorization is
/// rebuilt deterministically on restore, so a direct post-restore
/// simultaneous ideal solve reproduces the continuous run, and a secondary
/// zone's scheduled or bypassed effective flow resumes the written run's
/// value instead of the construction-time rated flow. The shared balance and
/// direction also travel with the snapshot because live roster replacement
/// can change them after construction. The input-vector layout reserves one
/// dedicated glass-node column per conditioned exterior window before the
/// zone sensible columns; payloads written before that layout are migrated on
/// restore by zero-filling those slots and shifting later coupling indices.
pub const THERMAL_SNAPSHOT_SCHEMA_VERSION: u32 = 11;

/// The lifecycle phase of the solver's step inputs (`last_u`, the prepared
/// port baseline, and the late-arrival delta).
///
/// `Unprepared` covers a fresh solver or one whose prepare/integrate has never
/// committed. `Prepared` means `prepare_inputs` committed this step's build
/// and an ideal-capacity solve adds the previous integrate's late delta to
/// the prepared background. `Integrated` means `integrate` committed `last_u`
/// with the late gains already included, so a solve before the next prepare
/// must not add the delta again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThermalInputPhase {
    Unprepared,
    Prepared,
    Integrated,
}

/// One solver-owned Kiva ground domain entry in a [`ThermalSnapshot`].
///
/// The state vectors alone are not identity: two domains can share the same
/// cell and pending-interface lengths while mapping to different HARES
/// couplings. The construction-order `domain_index` and ordered `faces` tag
/// pin each state to the domain mapping it was written for, so swapped or
/// foreign entries fail closed before any solver mutation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GroundDomainSnapshot {
    /// Construction-order index of the domain in the solver configuration.
    pub domain_index: usize,
    /// Ordered face map of the domain (`Floor`, then `Wall` when present).
    pub faces: Vec<FoundationFace>,
    /// Soil cell temperatures and pending interface temperatures.
    pub state: GroundDomainState,
}

/// One step-start frozen doorway mixing record carried by a [`ThermalSnapshot`].
///
/// Records are serialized sorted by `connection_id`. The connection endpoints
/// and identifiers are validated against the solver's configured doorways
/// before any state is restored, so a snapshot cannot attach a textbook
/// conductance to a different pair of zones.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MixingSnapshotRecord {
    /// Stable connection identifier.
    pub connection_id: String,
    /// Zone on the from side of the connection.
    pub from_zone: ZoneId,
    /// Zone on the to side of the connection.
    pub to_zone: ZoneId,
    /// Frozen sensible mixing conductance [W/K].
    pub h_mix_w_k: f64,
    /// Dry-air mass flow [kg_da/s].
    pub mass_flow_kg_s: f64,
    /// One-way volumetric exchange flow [m^3/s].
    pub volume_flow_m3_s: f64,
    /// Opening fraction at the frozen step start, in [0, 1].
    pub open_fraction: f64,
}

/// Captured solver-owned thermal state for checkpoint save/restore. The
/// solver's remaining mutable state is per-step scratch rebuilt before it is
/// read, log throttling and per-solve degraded flags, which
/// [`ThermalSolver::restore_state`] resets, or the dynamic-window pressure
/// and zone-humidity inputs supplied out of band by
/// [`ThermalSolver::restore_state_with_environment`] when an immediate
/// ideal-capacity solve needs them.
///
/// Its serialized form is part of the dwelling checkpoint schema
/// (`hares_core::checkpoint::DwellingCheckpoint`): a layout change bumps
/// [`THERMAL_SNAPSHOT_SCHEMA_VERSION`] here and the next `CHECKPOINT_VERSION`
/// bump there, which a schema test in that crate enforces.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ThermalSnapshot {
    /// The [`THERMAL_SNAPSHOT_SCHEMA_VERSION`] the snapshot was written
    /// with, validated against this build's value before any restore.
    pub schema_version: u32,
    pub x: Vec<f64>,
    pub last_u: Vec<f64>,
    /// Pre-projection (raw) input vector of the last prepare or integrate
    /// phase, the background the next ideal-capacity solve folds the interior
    /// convection transfer against. Field name retained for wire compatibility
    /// with the earlier snapshot layout. Empty when no interior convection
    /// surface is configured, or in a legacy payload whose model had no
    /// floor-buoyancy surface; restore reads the legacy raw background from
    /// `last_u` in that case. Payloads from before dedicated window-glass
    /// columns are zero-filled at the old zone-input offset during restore.
    pub floor_buoyancy_pre_u: Vec<f64>,
    pub lwr_t_prev_c: Vec<f64>,
    pub interior_surface_temps: Vec<Vec<f64>>,
    pub interior_surface_prev_temps: Vec<Vec<f64>>,
    /// Typed column couplings of the last prepared or integrated step.
    pub last_coupling: Vec<ColumnCoupling>,
    /// Legacy diagonal coupling tuples `(state_idx, d_implicit, forcing)`
    /// retained for wire compatibility with the earlier snapshot layout. The
    /// explicit per-step TARP diagonal path is retired: this is always
    /// serialized as `None` and a restored `Some(_)` payload fails closed.
    pub last_diag_coupling: Option<Vec<(usize, f64, f64)>>,
    /// The last step's active ventilation-flow model variant (an index into
    /// the configured variants), or `None` when the base model governed.
    /// The next step's ideal-capacity solve runs before the envelope
    /// re-selects the variant, so this is the model that solve reads.
    pub active_flow_model: Option<usize>,
    /// Whether the live ventilation roster is balanced. The default lets a
    /// pre-v11 payload reach the schema-version check instead of failing on
    /// the new field first.
    #[serde(default)]
    pub ventilation_balanced: bool,
    /// Direction classification of the live ventilation roster. The default
    /// lets a pre-v11 payload reach the schema-version check instead of
    /// failing on the new field first.
    #[serde(default)]
    pub ventilation_direction: hares_physics::duct_model::MechanicalVentilationDirection,
    /// Mechanical ventilation sensible recovery effectiveness the next step
    /// reads, as last set by [`ThermalSolver::set_ventilation_recovery`].
    pub sensible_recovery_efficiency: f64,
    /// Latent counterpart of `sensible_recovery_efficiency`.
    pub latent_recovery_efficiency: f64,
    /// Mechanical ventilation forced flow (m³/s) the next step's coupling
    /// reads, as last set by [`ThermalSolver::set_ventilation_flow`].
    pub ventilation_flow_m3_s: f64,
    /// Per-zone mechanical ventilation forced flows (m^3/s) for every zone
    /// carrying an explicit per-zone flow, sorted by zone, as last set by
    /// [`ThermalSolver::set_ventilation_flow_for_zone`].
    #[serde(default)]
    pub zone_ventilation_flow_m3_s: Vec<(ZoneId, f64)>,
    /// Consecutive ideal-capacity solve failures per zone, sorted by zone.
    pub ideal_capacity_failure_counts: Vec<(ZoneId, usize)>,
    /// Last successfully solved ideal capacity (W) per zone, sorted by zone:
    /// the degraded fallback once failures reach the threshold.
    pub last_good_capacity_w: Vec<(ZoneId, f64)>,
    /// Per-zone non-HVAC convective port share of the zone sensible input
    /// column (W) from the last integrate, sorted by zone. Retained for
    /// legacy snapshot schema compatibility; built-in HVAC no longer
    /// consumes it.
    pub non_hvac_zone_input_w: Vec<(ZoneId, f64)>,
    /// Per-zone non-port environmental zone-column injection (W) from the
    /// last committed prepare or integrate, sorted by zone: window solar air
    /// share, window sky-longwave correction, opaque exterior-skin share, and
    /// interior ScriptF longwave air fraction. The ideal-capacity solve nets
    /// it out of the absolute zone-column delivery.
    pub non_port_zone_input_w: Vec<(ZoneId, f64)>,
    /// Non-HVAC port-only input vector from the most recent prepare build,
    /// or from a standalone integrate with no current prepare, one value per
    /// input column (W): convective, radiant, and shortwave port contributions
    /// less the HVAC categories. The ideal-capacity solve adds the late-arrival
    /// delta to a prepared background and nets the zone column's prepared plus
    /// late shares. A standalone integrated background carries its own vector
    /// with a zero late delta.
    pub non_hvac_port_input_w: Vec<f64>,
    /// Late-arrival non-HVAC port input delta for the next step, one value
    /// per input column (W): the last integrate's port-only vector less that
    /// step's prepare port-only vector, including late radiant and shortwave
    /// surface injections.
    pub late_non_hvac_port_input_delta: Vec<f64>,
    /// The input lifecycle phase: whether `last_u` is an unprepared,
    /// prepared, or integrated background. A prepared background needs the
    /// late delta added and a prepared port baseline differenced; an
    /// integrated background already contains it, and an unprepared solver
    /// carries no late delta at all.
    pub input_phase: ThermalInputPhase,
    /// Runtime operable-window opening-fraction override applied in place of
    /// the policy's configured fraction while `Some`, as last set by
    /// [`ThermalSolver::set_natural_ventilation_open_fraction_override`].
    /// `None` executes the policy's configured arithmetic.
    pub natural_ventilation_open_fraction_override: Option<f64>,
    /// Solver-owned 2D Kiva ground domains' identity and state in deterministic
    /// construction order. Empty when the solver has no Kiva ground domains.
    /// The default lets a pre-v10 payload reach the schema-version check instead
    /// of failing on the new field first.
    #[serde(default)]
    pub ground_domains: Vec<GroundDomainSnapshot>,
    /// Step-start frozen doorway mixing records sorted by `connection_id`.
    /// Empty when the solver has no configured doorways. The default lets a
    /// pre-v11 payload reach the schema-version check instead of failing on
    /// the new field first.
    #[serde(default)]
    pub last_mixing: Vec<MixingSnapshotRecord>,
}

/// Upper bound on the reference temperatures a restored coupling may carry
/// [°C]. A Woodbury column record's `driving_temp_c` is that reference and
/// must stay within this bound. Beyond it the reference cannot come from
/// envelope temperatures and the coupled solve trends toward overflow.
const MAX_COUPLING_REFERENCE_TEMPERATURE_C: f64 = 1.0e4;

/// Validate and canonicalize an operable-window open-fraction override: a
/// `Some` value must be finite and in `[0, 1]`, with `-0.0` canonicalized to
/// `+0.0` so the airflow cache and checkpoint bits never distinguish signed
/// zeros.
pub(super) fn validate_open_fraction_override(value: Option<f64>) -> Result<Option<f64>> {
    match value {
        None => Ok(None),
        Some(fraction) if fraction.is_finite() && (0.0..=1.0).contains(&fraction) => {
            Ok(Some(hares_types::canonicalize_signed_zero(fraction)))
        }
        Some(fraction) => Err(ThermalSolverError::InvalidOpenFractionOverride { value: fraction }),
    }
}

pub(super) fn validate_recovery_efficiencies(sensible: f64, latent: f64) -> Result<()> {
    for (kind, value) in [("sensible", sensible), ("latent", latent)] {
        if !(0.0..=1.0).contains(&value) {
            return Err(ThermalSolverError::InvalidVentilationRecovery { kind, value });
        }
    }
    Ok(())
}

/// Sorted `(zone, value)` pairs of a per-zone map.
fn sorted_zone_pairs<V: Copy>(map: &HashMap<ZoneId, V>) -> Vec<(ZoneId, V)> {
    let mut pairs: Vec<(ZoneId, V)> = map.iter().map(|(&zone, &v)| (zone, v)).collect();
    pairs.sort_unstable_by_key(|&(zone, _)| zone);
    pairs
}

fn invalid(detail: String) -> ThermalSolverError {
    ThermalSolverError::InvalidSnapshot(detail)
}

fn check_len(field: &str, got: usize, expected: usize) -> Result<()> {
    if got == expected {
        Ok(())
    } else {
        Err(invalid(format!(
            "{field} length: got {got}, expected {expected}"
        )))
    }
}

fn check_finite(field: &str, values: &[f64]) -> Result<()> {
    match values.iter().position(|v| !v.is_finite()) {
        None => Ok(()),
        Some(i) => Err(invalid(format!("non-finite {field}[{i}]: {}", values[i]))),
    }
}

fn check_nested(field: &str, got: &[Vec<f64>], expected: &[Vec<f64>]) -> Result<()> {
    check_len(field, got.len(), expected.len())?;
    for (i, (zone, live)) in got.iter().zip(expected).enumerate() {
        if zone.len() != live.len() {
            return Err(invalid(format!(
                "{field}[{i}] length: got {}, expected {}",
                zone.len(),
                live.len()
            )));
        }
        if let Some(j) = zone.iter().position(|v| !v.is_finite()) {
            return Err(invalid(format!(
                "non-finite {field}[{i}][{j}]: {}",
                zone[j]
            )));
        }
    }
    Ok(())
}

impl ThermalSolver {
    /// Captures the solver's checkpointable state.
    #[must_use]
    pub fn snapshot_state(&self) -> ThermalSnapshot {
        ThermalSnapshot {
            schema_version: THERMAL_SNAPSHOT_SCHEMA_VERSION,
            x: self.x.iter().copied().collect(),
            last_u: self.last_u.iter().copied().collect(),
            floor_buoyancy_pre_u: if !self.config.has_nonlinear_interior_exchange() {
                Vec::new()
            } else {
                self.interior_convection_pre_u.iter().copied().collect()
            },
            lwr_t_prev_c: self.exterior_surface_temps.clone(),
            interior_surface_temps: self.interior_surface_temps.clone(),
            interior_surface_prev_temps: self.interior_surface_prev_temps.clone(),
            last_coupling: self.last_coupling.clone(),
            last_diag_coupling: None,
            active_flow_model: self.active_flow_model,
            ventilation_balanced: self.config.ventilation.balanced,
            ventilation_direction: self.config.ventilation.mechanical_direction,
            sensible_recovery_efficiency: self.config.ventilation.sensible_recovery_efficiency,
            latent_recovery_efficiency: self.config.ventilation.latent_recovery_efficiency,
            ventilation_flow_m3_s: self.config.ventilation_flow_m3_s,
            zone_ventilation_flow_m3_s: sorted_zone_pairs(&self.config.ventilation.zone_flow_m3_s),
            ideal_capacity_failure_counts: sorted_zone_pairs(&self.ideal_capacity_failure_counts),
            last_good_capacity_w: sorted_zone_pairs(&self.last_good_capacity_w),
            non_hvac_zone_input_w: sorted_zone_pairs(&self.non_hvac_zone_input_w),
            non_port_zone_input_w: {
                let mut pairs = self.non_port_zone_input_w.clone();
                pairs.sort_unstable_by_key(|&(zone, _)| zone);
                pairs
            },
            non_hvac_port_input_w: self.non_hvac_port_input_w.iter().copied().collect(),
            late_non_hvac_port_input_delta: self
                .late_non_hvac_port_input_delta
                .iter()
                .copied()
                .collect(),
            input_phase: self.input_phase,
            natural_ventilation_open_fraction_override: self
                .natural_ventilation_open_fraction_override,
            ground_domains: self.ground_system.snapshot_states(),
            last_mixing: self.mixing_snapshot_records(),
        }
    }

    /// The step-start doorway mixing records in deterministic connection-id
    /// order, the snapshot's persisted form.
    fn mixing_snapshot_records(&self) -> Vec<MixingSnapshotRecord> {
        let mut records: Vec<MixingSnapshotRecord> = self
            .last_mixing
            .iter()
            .map(|record| MixingSnapshotRecord {
                connection_id: record.connection_id.clone(),
                from_zone: record.from_zone,
                to_zone: record.to_zone,
                h_mix_w_k: record.sensible_conductance_w_k,
                mass_flow_kg_s: record.mass_flow_kg_s,
                volume_flow_m3_s: record.volume_flow_m3_s,
                open_fraction: record.open_fraction,
            })
            .collect();
        records.sort_by(|a, b| a.connection_id.cmp(&b.connection_id));
        records
    }

    /// Migrates the input layout used before dedicated window-glass input
    /// columns, including snapshots written under the live schema version.
    /// Those columns were inserted immediately before the zone sensible
    /// inputs, so legacy vectors need zero-filled slots and legacy zone
    /// coupling indices need the corresponding shift. Returns `None` for the
    /// current layout and for malformed shapes that must fail validation
    /// rather than be mistaken for a legacy payload.
    ///
    /// Schema 11 carries no layout tag, so the helper decides purely from the
    /// solver's configured window-surface count and the snapshot vector
    /// lengths. Its policy is deliberately narrow and asymmetric:
    ///
    /// - A Fast raw snapshot (no dedicated window columns) restored directly
    ///   into an Accurate solver is indistinguishable from a pre-window
    ///   legacy payload: the window slots are zero-filled, zone coupling
    ///   indices shift, and the snapshot is accepted as legacy.
    /// - An Accurate raw snapshot (window columns present) restored directly
    ///   into a Fast solver does not migrate (`window_count == 0`) and fails
    ///   validation on the input-vector length.
    ///
    /// This is not bidirectional raw cross-profile rejection. Profile
    /// compatibility belongs to the dwelling-checkpoint boundary, where the
    /// persisted `physics_profile` gate rejects a cross-profile checkpoint
    /// before any thermal validation or mutation; raw snapshots carry no
    /// such identity, and checkpoints make no legacy compatibility claim
    /// across profile layouts.
    fn migrate_legacy_window_inputs(&self, snap: &ThermalSnapshot) -> Option<ThermalSnapshot> {
        let window_count = self.config.interior_exchange.window_surfaces.len();
        let zone_count = self.wiring.zone_sensible_input_indices.len();
        let current_inputs = self.last_u.len();
        let legacy_inputs = current_inputs.checked_sub(window_count)?;
        let legacy_zone_offset = legacy_inputs.checked_sub(zone_count)?;
        if window_count == 0
            || snap.last_u.len() != legacy_inputs
            || snap.non_hvac_port_input_w.len() != legacy_inputs
            || snap.late_non_hvac_port_input_delta.len() != legacy_inputs
            || !(snap.floor_buoyancy_pre_u.is_empty()
                || snap.floor_buoyancy_pre_u.len() == legacy_inputs)
        {
            return None;
        }
        let migrate_vector = |values: &[f64]| {
            let mut migrated = Vec::with_capacity(current_inputs);
            migrated.extend_from_slice(&values[..legacy_zone_offset]);
            migrated.resize(legacy_zone_offset + window_count, 0.0);
            migrated.extend_from_slice(&values[legacy_zone_offset..]);
            migrated
        };
        let mut last_coupling = snap.last_coupling.clone();
        for coupling in &mut last_coupling {
            if coupling.input_col >= legacy_zone_offset {
                coupling.input_col = coupling.input_col.saturating_add(window_count);
            }
        }
        Some(ThermalSnapshot {
            last_u: migrate_vector(&snap.last_u),
            floor_buoyancy_pre_u: if snap.floor_buoyancy_pre_u.is_empty() {
                Vec::new()
            } else {
                migrate_vector(&snap.floor_buoyancy_pre_u)
            },
            non_hvac_port_input_w: migrate_vector(&snap.non_hvac_port_input_w),
            late_non_hvac_port_input_delta: migrate_vector(&snap.late_non_hvac_port_input_delta),
            last_coupling,
            ..snap.clone()
        })
    }

    /// Checks that `snap` describes a state this solver can hold: its
    /// `schema_version` is this build's, every vector has this solver's
    /// dimensions and finite entries, every coupling keeps the coupled solve
    /// finite and leaves every zone's ideal-capacity gain as solvable as the
    /// uncoupled model makes it, retired diagonal records are rejected, a
    /// positive restored ventilation flow satisfies the same
    /// direct-column invariant as the runtime setter, the recovery efficiencies
    /// and optional open-fraction override are in `[0, 1]`, the active flow
    /// variant names one of this solver's configured variants, and the fallback
    /// state names only zones
    /// this solver solves, in zone order. Legacy pre-window-column payloads
    /// are migrated before the same checks. Reads the solver only.
    pub fn validate_snapshot(&self, snap: &ThermalSnapshot) -> Result<()> {
        if let Some(migrated) = self.migrate_legacy_window_inputs(snap) {
            return self.validate_snapshot(&migrated);
        }
        if snap.schema_version != THERMAL_SNAPSHOT_SCHEMA_VERSION {
            return Err(invalid(format!(
                "schema version: got {}, expected {}",
                snap.schema_version, THERMAL_SNAPSHOT_SCHEMA_VERSION
            )));
        }
        self.ground_system
            .validate_snapshot_states(&snap.ground_domains)
            .map_err(invalid)?;
        if let Some(idx) = snap.active_flow_model
            && idx >= self.config.ventilation.flow_models.len()
        {
            return Err(invalid(format!(
                "active flow model {idx} is not one of this solver's {} configured \
                 ventilation-flow variants",
                self.config.ventilation.flow_models.len()
            )));
        }
        check_len("x", snap.x.len(), self.x.len())?;
        check_finite("x", &snap.x)?;
        check_len("last_u", snap.last_u.len(), self.last_u.len())?;
        check_finite("last_u", &snap.last_u)?;
        // The pre-projection background is either absent (no nonlinear interior
        // exchange) or the full input vector. A legacy snapshot from before
        // the unified projection may carry an empty vector when the old model
        // had no floor-buoyancy surface; its `last_u` is already the raw
        // background because that model applied no projection. Any non-empty
        // vector must be full-length and finite so a mismatch fails before
        // mutation.
        let expected_pre_u = if !self.config.has_nonlinear_interior_exchange()
            || snap.floor_buoyancy_pre_u.is_empty()
        {
            0
        } else {
            self.last_u.len()
        };
        check_len(
            "floor_buoyancy_pre_u",
            snap.floor_buoyancy_pre_u.len(),
            expected_pre_u,
        )?;
        check_finite("floor_buoyancy_pre_u", &snap.floor_buoyancy_pre_u)?;
        check_len(
            "lwr_t_prev_c",
            snap.lwr_t_prev_c.len(),
            self.exterior_surface_temps.len(),
        )?;
        check_finite("lwr_t_prev_c", &snap.lwr_t_prev_c)?;
        check_nested(
            "interior_surface_temps",
            &snap.interior_surface_temps,
            &self.interior_surface_temps,
        )?;
        check_nested(
            "interior_surface_prev_temps",
            &snap.interior_surface_prev_temps,
            &self.interior_surface_prev_temps,
        )?;
        if snap.last_coupling.len() > self.max_column_couplings {
            return Err(invalid(format!(
                "last_coupling carries {} records, exceeding this solver's preallocated \
                 capacity {}",
                snap.last_coupling.len(),
                self.max_column_couplings
            )));
        }
        if snap.last_diag_coupling.is_some() {
            return Err(invalid(
                "last_diag_coupling must be None: the explicit per-step TARP diagonal path \
                 is retired and emits no diagonal records"
                    .to_string(),
            ));
        }
        self.validate_column_couplings(&snap.last_coupling, snap.active_flow_model)?;
        self.validate_mixing_snapshot(snap)?;
        validate_recovery_efficiencies(
            snap.sensible_recovery_efficiency,
            snap.latent_recovery_efficiency,
        )?;
        if !snap.ventilation_flow_m3_s.is_finite() || snap.ventilation_flow_m3_s < 0.0 {
            return Err(invalid(format!(
                "ventilation_flow_m3_s {} must be finite and >= 0",
                snap.ventilation_flow_m3_s
            )));
        }
        if snap.ventilation_flow_m3_s > 0.0 {
            let zone = self.config.indoor_zone_id;
            if let (Some(&state_idx), Some(&input_idx)) = (
                self.wiring.zone_state_indices.get(&zone),
                self.wiring.zone_sensible_input_indices.get(&zone),
            ) {
                validate_direct_coupling_site(&self.model, state_idx, input_idx, || {
                    format!("restored ventilation flow for zone {zone:?}")
                })
                .map_err(|err| invalid(err.to_string()))?;
            }
        }
        self.validate_zone_pairs(
            "zone_ventilation_flow_m3_s",
            &snap.zone_ventilation_flow_m3_s,
            |&flow| flow.is_finite() && flow >= 0.0,
        )?;
        for &(zone, flow) in &snap.zone_ventilation_flow_m3_s {
            let (Some(&state_idx), Some(&input_idx)) = (
                self.wiring.zone_state_indices.get(&zone),
                self.wiring.zone_sensible_input_indices.get(&zone),
            ) else {
                return Err(invalid(format!(
                    "zone_ventilation_flow_m3_s names zone {zone:?}, which is not wired into the thermal solver"
                )));
            };
            if flow > 0.0 {
                validate_direct_coupling_site(&self.model, state_idx, input_idx, || {
                    format!("restored ventilation flow for zone {zone:?}")
                })
                .map_err(|err| invalid(err.to_string()))?;
            }
        }
        validate_open_fraction_override(snap.natural_ventilation_open_fraction_override)
            .map_err(|err| invalid(err.to_string()))?;
        self.validate_zone_pairs(
            "ideal_capacity_failure_counts",
            &snap.ideal_capacity_failure_counts,
            |&count| count > 0,
        )?;
        self.validate_zone_pairs("last_good_capacity_w", &snap.last_good_capacity_w, |w| {
            w.is_finite()
        })?;
        self.validate_zone_pairs("non_hvac_zone_input_w", &snap.non_hvac_zone_input_w, |w| {
            w.is_finite()
        })?;
        self.validate_zone_pairs("non_port_zone_input_w", &snap.non_port_zone_input_w, |w| {
            w.is_finite()
        })?;
        check_len(
            "non_hvac_port_input_w",
            snap.non_hvac_port_input_w.len(),
            self.last_u.len(),
        )?;
        check_finite("non_hvac_port_input_w", &snap.non_hvac_port_input_w)?;
        check_len(
            "late_non_hvac_port_input_delta",
            snap.late_non_hvac_port_input_delta.len(),
            self.last_u.len(),
        )?;
        check_finite(
            "late_non_hvac_port_input_delta",
            &snap.late_non_hvac_port_input_delta,
        )?;
        if snap.input_phase == ThermalInputPhase::Unprepared {
            for (field, non_empty) in [
                (
                    "non_port_zone_input_w",
                    !snap.non_port_zone_input_w.is_empty(),
                ),
                (
                    "non_hvac_zone_input_w",
                    !snap.non_hvac_zone_input_w.is_empty(),
                ),
                ("last_coupling", !snap.last_coupling.is_empty()),
                (
                    "last_mixing",
                    snap.last_mixing.iter().any(|record| {
                        record.h_mix_w_k != 0.0
                            || record.mass_flow_kg_s != 0.0
                            || record.volume_flow_m3_s != 0.0
                            || record.open_fraction != 0.0
                    }),
                ),
            ] {
                if non_empty {
                    return Err(invalid(format!(
                        "{field} must be empty while the snapshot is Unprepared"
                    )));
                }
            }
            for (field, values) in [
                (
                    "non_hvac_port_input_w",
                    snap.non_hvac_port_input_w.as_slice(),
                ),
                (
                    "late_non_hvac_port_input_delta",
                    snap.late_non_hvac_port_input_delta.as_slice(),
                ),
                ("floor_buoyancy_pre_u", snap.floor_buoyancy_pre_u.as_slice()),
            ] {
                if values.iter().any(|&value| value != 0.0) {
                    return Err(invalid(format!(
                        "{field} must be zero while the snapshot is Unprepared"
                    )));
                }
            }
        }
        Ok(())
    }

    /// Validates the snapshot's persisted doorway mixing records against
    /// this solver's configured doorways before any state mutates: the set
    /// must match one-to-one by connection id, records must be strictly
    /// sorted by id, every endpoint must match the configured connection's
    /// zones, and every flow, conductance, and fraction must be finite and in
    /// its physical domain. Finally a clone of the solver proves the restored
    /// doorway operator factorizes and remains solvable, so a corrupt
    /// conductance cannot fail midway through a later step.
    fn validate_mixing_snapshot(&self, snap: &ThermalSnapshot) -> Result<()> {
        let configured = &self.doorway_connections;
        if snap.last_mixing.len() != configured.len() {
            return Err(invalid(format!(
                "last_mixing carries {} records, but this solver configures {} doorway connection(s)",
                snap.last_mixing.len(),
                configured.len()
            )));
        }
        let mut previous_id: Option<&str> = None;
        for (i, record) in snap.last_mixing.iter().enumerate() {
            let connection = configured
                .iter()
                .find(|connection| connection.connection_id == record.connection_id)
                .ok_or_else(|| {
                    invalid(format!(
                        "last_mixing[{i}] names unknown doorway connection '{}'",
                        record.connection_id
                    ))
                })?;
            if let Some(previous) = previous_id
                && previous >= record.connection_id.as_str()
            {
                return Err(invalid(format!(
                    "last_mixing is not in strictly increasing connection-id order at index {i}: '{previous}' then '{}'",
                    record.connection_id
                )));
            }
            previous_id = Some(record.connection_id.as_str());
            if record.from_zone == record.to_zone {
                return Err(invalid(format!(
                    "last_mixing[{i}] ('{}') connects zone {} to itself",
                    record.connection_id, record.from_zone.0
                )));
            }
            if record.from_zone != connection.zone_a || record.to_zone != connection.zone_b {
                return Err(invalid(format!(
                    "last_mixing[{i}] ('{}') connects zones {} -> {}, but the configured doorway connects {} -> {}",
                    record.connection_id,
                    record.from_zone.0,
                    record.to_zone.0,
                    connection.zone_a.0,
                    connection.zone_b.0
                )));
            }
            if !self
                .wiring
                .zone_state_indices
                .contains_key(&record.from_zone)
                || !self.wiring.zone_state_indices.contains_key(&record.to_zone)
            {
                return Err(invalid(format!(
                    "last_mixing[{i}] ('{}') names an endpoint zone this solver does not solve",
                    record.connection_id
                )));
            }
            if !record.h_mix_w_k.is_finite() || record.h_mix_w_k < 0.0 {
                return Err(invalid(format!(
                    "last_mixing[{i}] ('{}'): h_mix_w_k must be finite and non-negative, got {}",
                    record.connection_id, record.h_mix_w_k
                )));
            }
            if !record.mass_flow_kg_s.is_finite() || record.mass_flow_kg_s < 0.0 {
                return Err(invalid(format!(
                    "last_mixing[{i}] ('{}'): mass_flow_kg_s must be finite and non-negative, got {}",
                    record.connection_id, record.mass_flow_kg_s
                )));
            }
            if !record.volume_flow_m3_s.is_finite() || record.volume_flow_m3_s < 0.0 {
                return Err(invalid(format!(
                    "last_mixing[{i}] ('{}'): volume_flow_m3_s must be finite and non-negative, got {}",
                    record.connection_id, record.volume_flow_m3_s
                )));
            }
            if !record.open_fraction.is_finite() || !(0.0..=1.0).contains(&record.open_fraction) {
                return Err(invalid(format!(
                    "last_mixing[{i}] ('{}'): open_fraction must be finite and in [0, 1], got {}",
                    record.connection_id, record.open_fraction
                )));
            }
        }
        if configured.is_empty() {
            return Ok(());
        }
        // Prove the restored doorway operator factorizes without touching the
        // live solver state: restore the snapshot's numeric doorway fields on
        // a throwaway clone and build the cached operator there.
        let mut probe = self.clone();
        probe.x.copy_from_slice(&snap.x);
        probe.last_u.copy_from_slice(&snap.last_u);
        probe.active_flow_model = snap.active_flow_model;
        probe.last_coupling.clone_from(&snap.last_coupling);
        probe.coupling_buf.clone_from(&snap.last_coupling);
        probe.raw_coupling_buf.clear();
        probe.coupling_is_inert = false;
        probe.ensure_coupling_buffer_capacities();
        probe.apply_mixing_snapshot(&snap.last_mixing)?;
        probe.invalidate_woodbury_factorization();
        probe.invalidate_doorway_operator();
        probe
            .ensure_doorway_operator()
            .map_err(|err| invalid(format!("restored doorway operator is invalid: {err}")))?;
        // Prove the restored mixing operator still leaves every zone's ideal
        // capacity gain finite and solvable: a corrupt huge conductance must
        // fail here rather than inside the first post-restore solve.
        let n_states = probe.model.state_dim();
        let zone_solves = probe.zone_solve_indices.clone();
        for (zone, input_idx, output_idx) in zone_solves {
            let (raw, uncoupled) = {
                let active = probe.active_flow_model;
                let model = match active {
                    Some(idx) => &probe.config.ventilation.flow_models[idx].model,
                    None => &probe.model,
                };
                let b_eff = model.b_eff();
                let raw = nalgebra::DVector::from_fn(n_states, |row, _| b_eff[(row, input_idx)]);
                let zero_damping = nalgebra::DVector::zeros(n_states);
                let mut gain_scratch = nalgebra::DVector::zeros(n_states);
                let uncoupled = model.identity_coupled_effective_gain(
                    output_idx,
                    input_idx,
                    &zero_damping,
                    &mut gain_scratch,
                );
                (raw, uncoupled)
            };
            let mut response = nalgebra::DVector::zeros(n_states);
            probe
                .combined_linear_response_into(&raw, &mut response)
                .map_err(|err| invalid(format!("restored doorway mixing is unsolvable: {err}")))?;
            let gain = response[output_idx];
            if !gain.is_finite() {
                return Err(invalid(format!(
                    "restored doorway mixing damps zone {zone:?}'s ideal-capacity gain to a non-finite value"
                )));
            }
            if uncoupled.abs() > ZERO_GAIN_EPSILON && gain.abs() <= ZERO_GAIN_EPSILON {
                return Err(invalid(format!(
                    "restored doorway mixing damps zone {zone:?}'s ideal-capacity gain to {gain}"
                )));
            }
        }
        Ok(())
    }

    /// Installs validated snapshot mixing records onto this solver in the
    /// configured doorway order, seeding the transactional save buffer and
    /// recomputing the committed sensible flows from the restored state.
    fn apply_mixing_snapshot(&mut self, records: &[MixingSnapshotRecord]) -> Result<()> {
        for (index, connection) in self.doorway_connections.iter().enumerate() {
            let record = records
                .iter()
                .find(|record| record.connection_id == connection.connection_id)
                .ok_or_else(|| {
                    invalid(format!(
                        "last_mixing is missing configured doorway '{}'",
                        connection.connection_id
                    ))
                })?;
            self.last_mixing[index] = crate::interzone_mixing::InterzoneMixingRecord {
                connection_id: connection.connection_id.clone(),
                from_zone: connection.zone_a,
                to_zone: connection.zone_b,
                open_fraction: record.open_fraction,
                volume_flow_m3_s: record.volume_flow_m3_s,
                mass_flow_kg_s: record.mass_flow_kg_s,
                sensible_conductance_w_k: record.h_mix_w_k,
            };
        }
        self.doorway_mixing_save_buf.clone_from(&self.last_mixing);
        for index in 0..self.doorway_connections.len() {
            let connection = &self.doorway_connections[index];
            let h_mix = self.last_mixing[index].sensible_conductance_w_k;
            self.doorway_sensible_w_buf[index] =
                h_mix * (self.x[connection.state_a] - self.x[connection.state_b]);
        }
        Ok(())
    }

    fn validate_column_couplings(
        &self,
        couplings: &[ColumnCoupling],
        active_flow_model: Option<usize>,
    ) -> Result<()> {
        let active_model = match active_flow_model {
            Some(idx) => &self.config.ventilation.flow_models[idx].model,
            None => &self.model,
        };
        let n_states = active_model.state_dim();
        let n_inputs = active_model.input_dim();
        for (i, coupling) in couplings.iter().enumerate() {
            let valid = coupling.state_idx < n_states
                && coupling.input_col < n_inputs
                && coupling.conductance_w_k.is_finite()
                && coupling.driving_temp_c.is_finite()
                && coupling.driving_temp_c.abs() <= MAX_COUPLING_REFERENCE_TEMPERATURE_C;
            if !valid {
                return Err(invalid(format!(
                    "last_coupling[{i}] = ({}, {}, {}, {}): the state index must be below \
                     {n_states}, the input column below {n_inputs}, the conductance \
                     finite, and the driving temperature within \
                     +/-{MAX_COUPLING_REFERENCE_TEMPERATURE_C} C",
                    coupling.state_idx,
                    coupling.input_col,
                    coupling.conductance_w_k,
                    coupling.driving_temp_c
                )));
            }
            validate_direct_coupling_site(
                active_model,
                coupling.state_idx,
                coupling.input_col,
                || format!("last_coupling[{i}]"),
            )
            .map_err(|err| invalid(err.to_string()))?;
        }
        if couplings.is_empty() {
            return Ok(());
        }
        if couplings.len() <= MAX_STACK_COUPLINGS {
            // Stack-buffered validation: a restore must not construct a
            // Woodbury scratch on the heap just to reject a non-invertible or
            // zero-gain state.
            let factored = active_model
                .factor_column_couplings_stack(couplings)
                .map_err(|err| {
                    invalid(format!(
                        "last_coupling does not define an invertible Woodbury system: {err}"
                    ))
                })?;
            for (&zone, &input_idx) in &self.wiring.zone_sensible_input_indices {
                let Some(&output_idx) = self.wiring.zone_output_indices.get(&zone) else {
                    continue;
                };
                let uncoupled = active_model.uncoupled_effective_gain(output_idx, input_idx);
                let coupled = factored.effective_gain(output_idx, input_idx).map_err(|err| {
                    invalid(format!(
                        "last_coupling makes zone {zone:?}'s ideal-capacity gain unsolvable: {err}"
                    ))
                })?;
                if uncoupled.abs() > ZERO_GAIN_EPSILON && coupled.abs() <= ZERO_GAIN_EPSILON {
                    return Err(invalid(format!(
                        "last_coupling damps zone {zone:?}'s ideal-capacity gain to {coupled}, \
                         which no solve can divide by (uncoupled gain {uncoupled})"
                    )));
                }
            }
            return Ok(());
        }
        // Above the stack threshold, reuse the solver's preallocated
        // validation scratch so validation stays allocation-free up to the
        // configured coupling capacity and leaves the active Woodbury step
        // scratch and its committed products untouched.
        let mut scratch = self.validation_scratch.lock();
        active_model
            .factor_column_couplings(couplings, &mut scratch)
            .map_err(|err| {
                invalid(format!(
                    "last_coupling does not define an invertible Woodbury system: {err}"
                ))
            })?;

        for (&zone, &input_idx) in &self.wiring.zone_sensible_input_indices {
            let Some(&output_idx) = self.wiring.zone_output_indices.get(&zone) else {
                continue;
            };
            let uncoupled = active_model.uncoupled_effective_gain(output_idx, input_idx);
            let coupled = scratch
                .effective_gain(active_model, couplings, output_idx, input_idx)
                .map_err(|err| {
                    invalid(format!(
                        "last_coupling makes zone {zone:?}'s ideal-capacity gain unsolvable: {err}"
                    ))
                })?;
            if uncoupled.abs() > ZERO_GAIN_EPSILON && coupled.abs() <= ZERO_GAIN_EPSILON {
                return Err(invalid(format!(
                    "last_coupling damps zone {zone:?}'s ideal-capacity gain to {coupled}, \
                     which no solve can divide by (uncoupled gain {uncoupled})"
                )));
            }
        }
        Ok(())
    }

    fn validate_zone_pairs<V: std::fmt::Debug>(
        &self,
        field: &str,
        pairs: &[(ZoneId, V)],
        valid: impl Fn(&V) -> bool,
    ) -> Result<()> {
        for (i, (zone, value)) in pairs.iter().enumerate() {
            if !self.wiring.zone_sensible_input_indices.contains_key(zone) {
                return Err(invalid(format!(
                    "{field}[{i}] names zone {zone:?}, which this solver does not solve"
                )));
            }
            if !valid(value) {
                return Err(invalid(format!(
                    "{field}[{i}] = {value:?} for zone {zone:?}"
                )));
            }
            if i > 0 && pairs[i - 1].0 >= *zone {
                return Err(invalid(format!(
                    "{field} is not in strictly increasing zone order at index {i}"
                )));
            }
        }
        Ok(())
    }

    /// Restores the solver's snapshot together with the environment pressure
    /// and solved zone humidity ratios that the dynamic window interior
    /// convection correlation reads.
    ///
    /// The thermal snapshot schema carries no environment fields, so plain
    /// [`Self::restore_state`] leaves these two inputs at their
    /// construction-time values. A restore followed immediately by an
    /// ideal-capacity solve before the next prepare must use this method to
    /// reproduce the checkpoint's window film bit-identically. The environment
    /// and its positive pressure and non-negative window-zone humidity ratios
    /// are validated before any solver mutation, preserving restore atomicity.
    pub fn restore_state_with_environment(
        &mut self,
        snap: &ThermalSnapshot,
        env: &EnvironmentState,
    ) -> Result<()> {
        self.validate_interior_exchange_environment(env)
            .map_err(|err| ThermalSolverError::Configuration(err.to_string()))?;
        self.restore_state(snap)?;
        self.capture_interior_exchange_environment(env)
            .map_err(|err| ThermalSolverError::Configuration(err.to_string()))?;
        Ok(())
    }

    /// Restores the solver's checkpointable state from `snap`.
    ///
    /// [`Self::validate_snapshot`] runs before any mutation, so the solver
    /// is left unchanged when the snapshot is invalid (atomic restore). The
    /// log-throttling sets and the per-solve degraded flags are cleared:
    /// they gate repeated log lines and describe the most recent solve, and
    /// a restored solver has not solved yet, so its first failing solve
    /// logs at warn level again.
    ///
    /// The non-port environmental zone-column injection, the prepare non-HVAC
    /// port input vector, the late-arrival delta, and the input phase are all
    /// restored from the snapshot. A pre-window-column payload is migrated by
    /// zero-filling those new input slots and shifting later zone coupling
    /// indices before validation; that migration is one-way into a solver
    /// with configured window surfaces, so a windowed snapshot offered to a
    /// windowless solver fails on the input-vector length instead. The
    /// pressure and zone-humidity inputs of the dynamic window correlation are
    /// not part of the snapshot and reset to their construction-time values;
    /// callers that solve ideal capacity before the next prepare restore through
    /// [`Self::restore_state_with_environment`] instead.
    pub fn restore_state(&mut self, snap: &ThermalSnapshot) -> Result<()> {
        validate_recovery_efficiencies(
            snap.sensible_recovery_efficiency,
            snap.latent_recovery_efficiency,
        )?;
        let migrated = self.migrate_legacy_window_inputs(snap);
        let snap = migrated.as_ref().unwrap_or(snap);
        self.validate_snapshot(snap)?;
        // Restore the Kiva domains before mutating any other solver field:
        // `validate_snapshot` has already validated every domain/state vector
        // and mapping, and this keeps an unexpected restore error from
        // leaving a partially restored solver behind.
        self.ground_system
            .restore_snapshot_states(&snap.ground_domains)
            .map_err(invalid)?;

        self.invalidate_shared_prefix();
        // The restored x, last_u and exterior warm start are not what the
        // capture evaluated: the next build re-evaluates the environment
        // half fresh.
        self.env_cache_valid = false;
        // A restored solver recomputes its first airflow solve rather than
        // trust a capture from the pre-restore run. The ground-temperature
        // cache is keyed on the weather parameters alone and needs no
        // invalidation: a restore does not change them, and a later step's
        // refresh recomputes when they do.
        self.airflow_cache.invalidate();
        for prep in &mut self.prepared_exterior_surfaces {
            prep.clear_memo();
        }
        self.window_live_delta_ua_buf.clear();
        self.window_diagnostic_residual_w.fill(0.0);
        self.active_flow_model = snap.active_flow_model;
        self.x.copy_from_slice(&snap.x);
        self.last_u.copy_from_slice(&snap.last_u);
        if !snap.floor_buoyancy_pre_u.is_empty() {
            self.interior_convection_pre_u
                .copy_from_slice(&snap.floor_buoyancy_pre_u);
        } else if self.config.has_nonlinear_interior_exchange() {
            // Legacy payloads with no floor-buoyancy surface stored no
            // separate background and applied no projection, so `last_u` is
            // the raw input the unified fold needs before the next prepare.
            self.interior_convection_pre_u.copy_from_slice(&snap.last_u);
        }
        self.last_coupling.clone_from(&snap.last_coupling);
        // The interior convection projection aggregates the coupled operator
        // from `coupling_buf`, so a solve before the next prepare must see the
        // restored coupling there; `last_coupling` alone is not enough.
        self.coupling_buf.clone_from(&snap.last_coupling);
        self.raw_coupling_buf.clear();
        self.coupling_is_inert = false;
        self.coupling_inputs_reusable = false;
        self.apply_mixing_snapshot(&snap.last_mixing)?;
        // Restore runs on a clone of the live solver, whose vectors carry
        // only their live-length capacities; reserve here, outside the timed
        // step, so the restored solver's first build never allocates.
        self.ensure_coupling_buffer_capacities();
        self.invalidate_woodbury_factorization();
        self.invalidate_doorway_operator();
        if !self.doorway_connections.is_empty() {
            self.ensure_doorway_operator()
                .map_err(|err| invalid(err.to_string()))?;
        }
        // Capacity replay and fixed-point memos are valid only for the thermal
        // state that produced them. The snapshot carries that state, not the
        // target's pre-restore cache history.
        self.interior_exchange_state.reset();
        self.exterior_surface_temps
            .copy_from_slice(&snap.lwr_t_prev_c);
        for (live, saved) in self
            .interior_surface_temps
            .iter_mut()
            .zip(&snap.interior_surface_temps)
        {
            live.copy_from_slice(saved);
        }
        for (live, saved) in self
            .interior_surface_prev_temps
            .iter_mut()
            .zip(&snap.interior_surface_prev_temps)
        {
            live.copy_from_slice(saved);
        }
        self.config.ventilation.balanced = snap.ventilation_balanced;
        self.config.ventilation.mechanical_direction = snap.ventilation_direction;
        self.config.ventilation.sensible_recovery_efficiency = snap.sensible_recovery_efficiency;
        self.config.ventilation.latent_recovery_efficiency = snap.latent_recovery_efficiency;
        self.last_prepared_air_density_kg_m3 = None;
        self.config.ventilation_flow_m3_s = snap.ventilation_flow_m3_s;
        self.config.ventilation.zone_flow_m3_s.clear();
        self.config
            .ventilation
            .zone_flow_m3_s
            .extend(snap.zone_ventilation_flow_m3_s.iter().copied());
        self.natural_ventilation_open_fraction_override = snap
            .natural_ventilation_open_fraction_override
            .map(hares_types::canonicalize_signed_zero);
        self.ideal_capacity_failure_counts.clear();
        self.ideal_capacity_failure_counts
            .extend(snap.ideal_capacity_failure_counts.iter().copied());
        self.last_good_capacity_w.clear();
        self.last_good_capacity_w
            .extend(snap.last_good_capacity_w.iter().copied());
        self.non_hvac_zone_input_w.clear();
        self.non_hvac_zone_input_w
            .extend(snap.non_hvac_zone_input_w.iter().copied());
        self.non_port_zone_input_w.clear();
        self.non_port_zone_input_w
            .extend_from_slice(&snap.non_port_zone_input_w);
        self.non_port_zone_input_buf.clear();
        self.non_hvac_port_input_w
            .copy_from_slice(&snap.non_hvac_port_input_w);
        self.prepared_non_hvac_port_sources.clear();
        self.non_hvac_port_input_buf.fill(0.0);
        self.late_non_hvac_port_input_delta
            .copy_from_slice(&snap.late_non_hvac_port_input_delta);
        self.input_phase = snap.input_phase;
        self.ideal_capacity_degraded_zones.clear();
        self.ideal_capacity_warned_zones.clear();
        self.ideal_capacity_degraded_warned_zones.clear();
        // Restore runs on a clone of the live solver, whose vectors carry
        // only their live-length capacities; reserve here, outside the timed
        // step, so the restored solver's first build never allocates. Runs
        // after the roster/config fields are restored so the airflow cache is
        // sized for the restored per-zone flow count.
        self.ensure_restore_scratch_capacities();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use hares_types::ZoneId;
    use nalgebra::DMatrix;

    use crate::ThermalInputPhase;
    use crate::state_space::{ColumnCoupling, StateSpaceModel};
    use crate::thermal_solver::tests::env_for_temp;
    use crate::thermal_solver::{
        InteriorExchangeConfig, InteriorRadiationEnclosure, InteriorRadiationSurface,
        StateSpaceWiring, ThermalSolverConfig, WindowInteriorConvectionSurface,
    };

    use super::{THERMAL_SNAPSHOT_SCHEMA_VERSION, ThermalSnapshot, ThermalSolver};

    const ZONE: ZoneId = ZoneId(1);

    /// Builds a minimal one-zone solver in one of the two schema-11 input
    /// layouts: with one dedicated window-glass column (`windowed = true`,
    /// the Accurate layout) or without it (`windowed = false`, the Fast
    /// layout).
    fn solver_with_layout(windowed: bool) -> ThermalSolver {
        let input_dim = if windowed { 3 } else { 2 };
        let zone_input_col = input_dim - 1;
        let mut b_d = DMatrix::<f64>::zeros(1, input_dim);
        b_d[(0, 0)] = 1.0e-4;
        if windowed {
            b_d[(0, 1)] = 1.0e-5;
        }
        b_d[(0, zone_input_col)] = 1.0e-3;
        let model = StateSpaceModel::from_discrete(
            DMatrix::from_row_slice(1, 1, &[0.99]),
            b_d,
            DMatrix::from_row_slice(1, 1, &[1.0]),
            DMatrix::zeros(1, input_dim),
        )
        .expect("the minimal state-space model builds");
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZONE, 0)]),
            zone_output_indices: HashMap::from([(ZONE, 0)]),
            zone_sensible_input_indices: HashMap::from([(ZONE, zone_input_col)]),
            outdoor_temp_input_indices: vec![0],
            ..Default::default()
        };
        let mut config = ThermalSolverConfig::new(ZONE);
        if windowed {
            config.interior_exchange = InteriorExchangeConfig {
                radiation_surfaces: vec![InteriorRadiationSurface {
                    input_col: 1,
                    area_m2: 1.0,
                    emissivity: 0.9,
                    r_th_k_w: 0.5,
                    temp_from_state: vec![(0, 1.0)],
                    temp_from_ext: vec![],
                    cross_surface_inputs: vec![],
                }],
                radiation_enclosures: vec![InteriorRadiationEnclosure {
                    surface_start: 0,
                    surface_len: 1,
                }],
                window_surfaces: vec![WindowInteriorConvectionSurface {
                    zone_id: ZONE,
                    zone_state_row: 0,
                    zone_input_col: 2,
                    surface_input_col: 1,
                    radiation_surface_index: 0,
                    diagnostic_index: None,
                    area_m2: 1.0,
                    tilt_deg: 90.0,
                    height_m: 1.5,
                    h_static_w_m2_k: 2.0,
                }],
            };
        }
        ThermalSolver::new(model, wiring, config, 60.0, &env_for_temp(20.0, 0.0), 20.0)
            .expect("the minimal one-zone solver builds")
    }

    /// Schema-11 raw migration is asymmetric between layouts: a Fast snapshot
    /// restored directly into an Accurate solver is zero-filled and accepted
    /// as legacy, while an Accurate snapshot restored directly into a Fast
    /// solver fails on the input-vector length.
    #[test]
    fn raw_snapshot_window_layout_migration_is_asymmetric() {
        let mut fast = solver_with_layout(false);
        let mut accurate = solver_with_layout(true);

        // Fast raw snapshot (no window columns) into the Accurate solver:
        // zero-filled at the window column and zone-coupling indices shifted.
        let mut fast_snapshot = fast.snapshot_state();
        assert_eq!(
            fast_snapshot.schema_version,
            THERMAL_SNAPSHOT_SCHEMA_VERSION
        );
        fast_snapshot.input_phase = ThermalInputPhase::Integrated;
        fast_snapshot.last_u = vec![11.0, 22.0];
        fast_snapshot.non_hvac_port_input_w = vec![3.0, 4.0];
        fast_snapshot.late_non_hvac_port_input_delta = vec![5.0, 6.0];
        fast_snapshot.last_coupling = vec![ColumnCoupling {
            state_idx: 0,
            input_col: 1,
            conductance_w_k: 0.25,
            driving_temp_c: 5.0,
        }];
        accurate
            .validate_snapshot(&fast_snapshot)
            .expect("a Fast raw snapshot is accepted as legacy by an Accurate solver");
        accurate
            .restore_state(&fast_snapshot)
            .expect("a Fast raw snapshot restores into an Accurate solver as legacy");
        let restored = accurate.snapshot_state();
        assert_eq!(
            restored.last_u,
            vec![11.0, 0.0, 22.0],
            "the window column is zero-filled between the exterior and zone columns"
        );
        assert_eq!(restored.non_hvac_port_input_w, vec![3.0, 0.0, 4.0]);
        assert_eq!(restored.late_non_hvac_port_input_delta, vec![5.0, 0.0, 6.0]);
        assert_eq!(restored.last_coupling.len(), 1);
        assert_eq!(
            restored.last_coupling[0].input_col, 2,
            "the legacy zone-column coupling shifts past the inserted window column"
        );

        // Accurate raw snapshot (window column present) into the Fast solver:
        // no migration is attempted and validation reports the length mismatch.
        let accurate_snapshot: ThermalSnapshot = solver_with_layout(true).snapshot_state();
        assert_eq!(
            accurate_snapshot.schema_version,
            THERMAL_SNAPSHOT_SCHEMA_VERSION
        );
        let before = fast.snapshot_state();
        let err = fast
            .validate_snapshot(&accurate_snapshot)
            .expect_err("an Accurate raw snapshot must fail on a Fast solver");
        assert!(
            err.to_string().contains("last_u length: got 3, expected 2"),
            "the refusal names the input-vector length mismatch, got: {err}"
        );
        let err = fast
            .restore_state(&accurate_snapshot)
            .expect_err("an Accurate raw snapshot must not restore onto a Fast solver");
        assert!(
            err.to_string().contains("last_u length: got 3, expected 2"),
            "the restore refusal names the input-vector length mismatch, got: {err}"
        );
        assert_eq!(
            fast.snapshot_state(),
            before,
            "the rejected restore leaves the Fast solver unchanged"
        );
    }
}
