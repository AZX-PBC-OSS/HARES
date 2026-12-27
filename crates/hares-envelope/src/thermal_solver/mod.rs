//! Thermal domain solver for the building envelope.
//!
//! ## Ground temperature boundary conditions
//!
//! Ground-connected envelope boundaries are driven by a deterministic
//! [`crate::boundary_rc::GroundDriver`]: either the legacy Kusuda-Achenbach
//! undisturbed ground temperature at a foundation depth (Kusuda & Achenbach
//! 1965, ASHRAE Trans. 71(1):61-74; EnergyPlus Engineering Reference,
//! "Undisturbed Ground Temperature Model"), or a solver-owned 2D Kiva ground
//! domain face's coupled interface temperature. Each unique ground driver gets
//! its own B-matrix driving column. Legacy drivers evaluate the
//! depth-attenuated, phase-shifted temperature via
//! [`hares_physics::ground::kusuda_achenbach_temp`] using the site-specific
//! annual mean, amplitude, and phase parameters on
//! [`EnvironmentState::weather`]; Kiva interfaces advance their soil domains
//! with their two-way equal-and-opposite interface flux on committed steps.
//!
//! The DOE-2 surface ground temperature model (`env.weather.ground_temp_c`)
//! is a sinusoidal fit to monthly mean ambient temperatures at the ground
//! surface (depth ≈ 0 m). It is retained as a legacy field and is **not** used
//! by the thermal solver to set below-grade boundary conditions.
//!
//! ## Boundary type distinction
//!
//! - **Below-grade boundaries** (basement walls, slab-on-grade floors,
//!   crawlspace floors): receive either the legacy Kusuda-Achenbach
//!   depth-corrected ground temperature at their foundation depth
//!   (programmatic `Floor` / non-Kiva boundaries), or the coupled interface
//!   temperature of their configured Kiva domain face.
//! - **Grade-surface boundaries** (ground-facing windows): receive
//!   Kusuda-Achenbach temperature at depth 0.0 m, which includes the
//!   correct phase lag but no depth attenuation.
//! - **Above-grade boundaries** (walls, roofs, windows facing outdoor):
//!   driven by `outdoor_temp_c`, unaffected by ground temperature.

mod config;
mod doorway;
mod ground;
mod ideal_multi_zone;
mod infiltration;
mod initialization;
mod input_cache;
mod longwave;
mod natural_ventilation_control;
mod ports;
mod refresh;
mod snapshot;
mod solar;
mod stepping;

pub use ideal_multi_zone::{IdealCapacityRequest, IdealCapacityTarget};
pub use snapshot::{
    GroundDomainSnapshot, MixingSnapshotRecord, THERMAL_SNAPSHOT_SCHEMA_VERSION, ThermalInputPhase,
    ThermalSnapshot,
};
pub use stepping::SiteLocation;

pub(crate) use config::Result;
pub use config::{
    AirflowControl, BoundaryCategory, BoundaryDiagnosticInfo, DoorwayConfig, DoorwayOpenFraction,
    DrivingTemp, EnvelopeComponentGains, ExteriorSurfaceInfo, FilmCoefficientModel,
    FloorBuoyancySurface, GroundDomainInitialization, GroundInterface,
    GroundInterfaceReconstruction, InfiltrationMethod, InteriorConvectionInjection,
    InteriorLwrZoneConfig, InteriorSolarSurfaceInfo, InteriorSolarZoneConfig, InteriorSurfaceInfo,
    KivaGroundDomainConfig, MechanicalVentilationParams, NaturalVentilationConfig,
    NaturalVentilationPolicy, ScheduledVentilationCombination, StateSpaceWiring,
    ThermalSolverConfig, ThermalSolverError, WindowDiffuseShare, WindowSolarProperties,
    ZoneEnvelopeGains,
};
use hares_physics::natural_ventilation::NaturalVentilationModel;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Datelike as _;
use hares_physics::constants::{KJ_TO_J, LATENT_HEAT_VAPORISATION_0C_KJ_KG};
use hares_types::{
    DomainId, DomainSolver, DomainUpdate, EnvironmentState, HaresError, PortSlots, THERMAL,
    ThermalCategory, ZoneId,
};
use nalgebra::DVector;

use crate::interzone_mixing::{InterzoneMixingRecord, PivotedLu};
use crate::state_space::{
    ColumnCoupling, MAX_STACK_COUPLINGS, SolveScratch, StateSpaceModel, VentilationFlowModel,
    WoodburyScratch,
};

use ground::{GroundSystem, build_ground_domains, resolve_ground_driver_temperature};
use infiltration::{
    InfiltrationCoupling, apply_infiltration_and_ventilation,
    apply_infiltration_and_ventilation_with_zone_flows, forced_ventilation_flow_m3_s,
    raw_infiltration_m3_s, selected_scheduled_flow_m3_s, selected_zone_scheduled_flows_m3_s,
};
use initialization::initialize_steady_state;
use input_cache::{
    AirflowCache, GroundTemperatureCache, dvector_bits_eq, f64_cache_eq, irradiance_bits_eq,
    slice_bits_eq,
};
use longwave::{PreparedExteriorSurface, PreparedWindowSurface};
use solar::{PreparedSolarZone, ResolvedSolarWindow, build_prepared_solar_zones, resnet_is_winter};

const H_FG_J_PER_KG: f64 = LATENT_HEAT_VAPORISATION_0C_KJ_KG * KJ_TO_J;

/// Names the flow-model variant a cached `N·x` product was computed against.
/// Step selection reads `active_flow_model` by this same index, so a product
/// cached under one variant can never be consumed under another: a model
/// switch that leaves `x` unchanged still invalidates the reuse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ActiveModelToken(Option<usize>);

/// Work counters for the ideal-capacity solves, compiled only for unit tests
/// and the `profiling` feature so the default release layout is unchanged.
#[cfg(any(test, feature = "profiling"))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct IdealCapacityCounters {
    /// Free-tail projections actually computed (cache misses), not cache hits.
    pub free_float_projections: usize,
    /// Scalar roots resolved through the full tail.
    pub roots_solved: usize,
    /// Directed scalar targets proven non-delivering and skipped.
    pub roots_skipped: usize,
    /// Scalar floor-buoyancy capacity folds evaluated.
    pub floor_folds: usize,
    /// Joint multi-zone sensitivity responses computed.
    pub joint_sensitivity_responses: usize,
    /// Joint multi-zone solves returned by the all-inactive early return.
    pub joint_early_returns: usize,
}

/// Port- and control-derived airflow state shared by the full prepare build
/// and the lightweight duct-context preview.
#[derive(Clone, Copy)]
struct AirflowBuildState {
    /// Whether an indoor HVAC coil is delivering enough sensible heat to
    /// count as a running duct fan.
    hvac_active: bool,
    /// Whether the natural-ventilation interlock closes the operable windows
    /// for this build.
    close_windows: bool,
    /// Whether the observe-only delivery telemetry bit is set.
    #[cfg(feature = "observe")]
    hvac_delivery_call: bool,
}

/// Checks the divisor of the combined legacy diagonal operator used by the
/// experimental PerStepTarp path, sharing one fail-closed contract between
/// runtime coupling construction and snapshot validation.
fn validate_legacy_divisor(d_agg: &[f64]) -> std::result::Result<(), String> {
    if let Some(i) = d_agg
        .iter()
        .position(|&d| !d.is_finite() || (1.0 + d).abs() <= crate::state_space::ZERO_GAIN_EPSILON)
    {
        return Err(format!(
            "combined legacy coupling has a singular or non-finite divisor at state {i}"
        ));
    }
    Ok(())
}

/// Checks that a coupling observes the same state its heat input directly
/// drives. A continuous column that injects anywhere must inject directly
/// through `B_c[state, input]`; ZOH mixing through another node does not make
/// an indirect column valid. An all-zero column is an inert placeholder and
/// keeps its existing no-op behavior. A discrete-only model has no continuous
/// matrix, so its direct `B_eff` entry is the available evidence.
fn validate_direct_coupling_site(
    model: &StateSpaceModel,
    state_idx: usize,
    input_idx: usize,
    site: impl FnOnce() -> String,
) -> Result<()> {
    let b_eff = model.b_eff()[(state_idx, input_idx)];
    let b_direct = model.b_c().map(|b| b[(state_idx, input_idx)]);
    let coefficient = b_direct.unwrap_or(b_eff);
    let direct_valid = match model.b_c() {
        Some(b) => {
            let column_has_injection = (0..model.state_dim()).any(|row| b[(row, input_idx)] != 0.0);
            !column_has_injection
                || b_direct.is_some_and(|direct| direct.is_finite() && direct > 0.0)
        }
        None => {
            let column_has_injection =
                (0..model.state_dim()).any(|row| model.b_eff()[(row, input_idx)] != 0.0);
            !column_has_injection || b_eff > 0.0
        }
    };
    let valid = b_eff.is_finite() && b_eff >= 0.0 && direct_valid;
    if !valid {
        return Err(ThermalSolverError::CouplingCoefficientInvalid {
            site: site(),
            state_index: state_idx,
            coefficient,
        });
    }
    Ok(())
}

/// The indoor zone air node's exact discrete matrix exchange for one model
/// variant.
///
/// `row_w = C_zone/dt · (A_d - I)[zone_row, :]` is the zone air's RC exchange
/// per unit of the previous state; `env_col_coeffs` holds
/// `C_zone/dt · B_eff[zone_row, col]` for every input column that drives the
/// zone air row except the zone's own sensible column (covering driving
/// temperatures and direct zone-air Norton surface columns from StarMesh Schur
/// reduction). The step's balance dots the row with `x_prev` and the
/// coefficients with `u` to recover the operator's own account of the exchange
/// into the zone air, independent of the reported physical gains.
#[derive(Debug, Clone)]
struct ZoneExchangeRow {
    row_w: Vec<f64>,
    env_col_coeffs: Vec<(usize, f64)>,
}

/// Builds the [`ZoneExchangeRow`] for one model and wiring at construction.
/// Empty when the indoor zone's state row or capacitance is unresolvable: the
/// residual then reads 0.0 (its absence is caught by the no-silent-zeros guard
/// on the conditioned fixtures).
fn precompute_zone_exchange_row(
    model: &StateSpaceModel,
    wiring: &StateSpaceWiring,
    indoor_zone_id: ZoneId,
    dt_s: f64,
) -> ZoneExchangeRow {
    match (
        wiring.zone_state_indices.get(&indoor_zone_id).copied(),
        wiring.c_zone_j_k.get(&indoor_zone_id).copied(),
    ) {
        (Some(z_row), Some(c_zone)) if z_row < model.state_dim() => {
            let scale = c_zone / dt_s;
            let n = model.n_mat();
            let row_w: Vec<f64> = (0..model.state_dim())
                .map(|j| {
                    let a = n[(z_row, j)] - if j == z_row { 1.0 } else { 0.0 };
                    scale * a
                })
                .collect();
            let b = model.b_eff();
            // Every input column that drives the zone air row is part of the
            // matrix-borne exchange except the zone's own sensible column,
            // which `terms_w` already reads directly as `u[zone_input_idx]`.
            // This includes the direct zone-air Norton surface columns the
            // StarMesh Schur reduction introduces, whose omission would show
            // up as a spurious O(100 W) zone-air balance residual.
            let zone_sensible_col = wiring
                .zone_sensible_input_indices
                .get(&indoor_zone_id)
                .copied();
            let env_col_coeffs = (0..model.input_dim())
                .filter(|&c| Some(c) != zone_sensible_col && b[(z_row, c)] != 0.0)
                .map(|c| (c, scale * b[(z_row, c)]))
                .collect();
            ZoneExchangeRow {
                row_w,
                env_col_coeffs,
            }
        }
        _ => ZoneExchangeRow {
            row_w: Vec::new(),
            env_col_coeffs: Vec::new(),
        },
    }
}

/// Precomputed per-surface response vectors for the upward floor buoyancy
/// projection: `d_i = B_d[i, zone_col] - B_d[i, surface_col]`, the next-state
/// response of every state to a unit equal-and-opposite surface-to-air input
/// transfer, for the base model and each ventilation flow-model variant.
///
/// Stored once at construction so the per-step projection allocates nothing
/// and reads the response matching the step's active model variant.
#[derive(Debug, Clone)]
struct FloorBuoyancyResponse {
    /// Base-model response vector.
    d_base: DVector<f64>,
    /// Per-variant response vectors, parallel to
    /// `config.ventilation.flow_models`.
    d_variants: Vec<DVector<f64>>,
}

/// Normalizes every configured scheduled-flow variant to the
/// recovery-independent `unrecovered_conductance_w_k` once at construction.
fn normalize_ventilation_flow_models(
    model: &StateSpaceModel,
    wiring: &StateSpaceWiring,
    config: &mut ThermalSolverConfig,
    dt_s: f64,
) -> Result<()> {
    for (i, variant) in config.ventilation.flow_models.iter().enumerate() {
        if !variant.forced_conductance_w_k.is_finite() || variant.forced_conductance_w_k < 0.0 {
            return Err(ThermalSolverError::Configuration(format!(
                "ventilation flow model variant {i}: forced conductance must be finite and non-negative, got {}",
                variant.forced_conductance_w_k
            )));
        }
        if variant.model.state_dim() != model.state_dim()
            || variant.model.input_dim() != model.input_dim()
            || variant.model.output_dim() != model.output_dim()
        {
            return Err(ThermalSolverError::Configuration(format!(
                "ventilation flow model variant {i}: model dimensions (state {}, input {}, output {}) do not match the base model's (state {}, input {}, output {})",
                variant.model.state_dim(),
                variant.model.input_dim(),
                variant.model.output_dim(),
                model.state_dim(),
                model.input_dim(),
                model.output_dim()
            )));
        }
    }
    let needs_normalization = config.ventilation.flow_models.iter().any(|variant| {
        variant.unrecovered_conductance_w_k.is_finite()
            && variant.unrecovered_conductance_w_k > 0.0
            && (variant.forced_conductance_w_k - variant.unrecovered_conductance_w_k).abs()
                > 1e-12 * variant.unrecovered_conductance_w_k
    });
    if !needs_normalization {
        return Ok(());
    }
    let base_a = model.a_c().ok_or_else(|| {
        ThermalSolverError::Configuration(
            "ventilation flow model normalization requires a continuous-time base model"
                .to_string(),
        )
    })?;
    let base_b = model.b_c().ok_or_else(|| {
        ThermalSolverError::Configuration(
            "ventilation flow model normalization requires a continuous-time base input matrix"
                .to_string(),
        )
    })?;
    let indoor_zone = config.indoor_zone_id;
    let zone_row = *wiring.zone_state_indices.get(&indoor_zone).ok_or_else(|| {
        ThermalSolverError::Configuration(format!(
            "ventilation flow model normalization: indoor zone {indoor_zone:?} has no state row"
        ))
    })?;
    let c_zone = *wiring.c_zone_j_k.get(&indoor_zone).ok_or_else(|| {
        ThermalSolverError::Configuration(format!(
            "ventilation flow model normalization: indoor zone {indoor_zone:?} has no air-node capacitance"
        ))
    })?;
    let outdoor_col = *wiring.outdoor_temp_input_indices.first().ok_or_else(|| {
        ThermalSolverError::Configuration(
            "ventilation flow model normalization: the configuration has no outdoor \
                 driving input column"
                .to_string(),
        )
    })?;
    for variant in &mut config.ventilation.flow_models {
        let unrecovered = variant.unrecovered_conductance_w_k;
        if !unrecovered.is_finite() || unrecovered <= 0.0 {
            continue;
        }
        if (variant.forced_conductance_w_k - unrecovered).abs() <= 1e-12 * unrecovered {
            variant.forced_conductance_w_k = unrecovered;
            continue;
        }
        let mut a_c = base_a.clone();
        let mut b_c = base_b.clone();
        a_c[(zone_row, zone_row)] -= unrecovered / c_zone;
        b_c[(zone_row, outdoor_col)] += unrecovered / c_zone;
        variant.model = model.rederive_continuous(&a_c, &b_c, dt_s).map_err(|err| {
            ThermalSolverError::Configuration(format!(
                "ventilation flow variant {} m3/s normalization failed: {err}",
                variant.flow_m3_s
            ))
        })?;
        variant.forced_conductance_w_k = unrecovered;
    }
    Ok(())
}

fn floor_buoyancy_response_vector(
    surface: &FloorBuoyancySurface,
    model: &StateSpaceModel,
) -> DVector<f64> {
    let b = model.b_eff();
    DVector::from_fn(model.state_dim(), |row, _| {
        b[(row, surface.zone_input_col)] - b[(row, surface.surface_input_col)]
    })
}

fn zone_exchange_rows_for(
    base_model: &StateSpaceModel,
    variants: &[VentilationFlowModel],
    zone_ids: &[ZoneId],
    wiring: &StateSpaceWiring,
    dt_s: f64,
) -> Vec<Vec<(ZoneId, ZoneExchangeRow)>> {
    let mut rows = Vec::with_capacity(1 + variants.len());
    rows.push(
        zone_ids
            .iter()
            .map(|&zone| {
                (
                    zone,
                    precompute_zone_exchange_row(base_model, wiring, zone, dt_s),
                )
            })
            .collect(),
    );
    for variant in variants {
        rows.push(
            zone_ids
                .iter()
                .map(|&zone| {
                    (
                        zone,
                        precompute_zone_exchange_row(&variant.model, wiring, zone, dt_s),
                    )
                })
                .collect(),
        );
    }
    rows
}

/// Per-zone latent load pairs `(zone, q_latent_w)` accumulated during one
/// infiltration pass without hashing.
type ZoneLatentLoads = Vec<(ZoneId, f64)>;

/// Committed state captured before [`ThermalSolver::resolve_internal`] runs
/// its prepare and integrate phases. A failure in either phase restores this
/// backup so the public `DomainSolver::resolve` contract leaves the simulation
/// state untouched. Every field is sized to the solver's dimensions at
/// construction so capture allocates nothing.
#[derive(Debug, Clone)]
struct ThermalResolveBackup {
    last_u: DVector<f64>,
    floor_buoyancy_pre_u: DVector<f64>,
    interior_surface_temps: Vec<Vec<f64>>,
    interior_surface_prev_temps: Vec<Vec<f64>>,
    last_coupling: Vec<ColumnCoupling>,
    last_diag_coupling: Vec<(usize, f64, f64)>,
    last_diag_coupling_present: bool,
    active_flow_model: Option<usize>,
    input_phase: ThermalInputPhase,
    non_hvac_port_input_w: DVector<f64>,
    non_port_zone_input_w: Vec<(ZoneId, f64)>,
    ideal_capacity_degraded_zones: HashSet<ZoneId>,
    last_prepared_natural_vent_flow_m3_s: f64,
    doorway_mixing: Vec<InterzoneMixingRecord>,
}

/// Construction-time geometry and connectivity of one configured doorway.
/// Its step-start flow state lives in `ThermalSolver::last_mixing`, in the
/// same order.
#[derive(Debug, Clone)]
struct DoorwayConnection {
    connection_id: String,
    zone_a: ZoneId,
    zone_b: ZoneId,
    state_a: usize,
    state_b: usize,
    input_col_a: usize,
    input_col_b: usize,
    width_m: f64,
    height_m: f64,
    discharge_coefficient: f64,
}

/// Solver-owned snapshot-validation scratch. `ThermalSolver` is `Sync` through
/// [`DomainSolver`], so the scratch uses a mutex for interior mutability; its
/// preallocated buffers stay allocation-free on the uncontended validation
/// path. Cloning creates a fresh scratch with the same reserved capacity:
/// validation always factors before use, so copying transient factors would
/// only risk losing spare `Vec` capacity and allocating on the cloned solver.
#[derive(Debug)]
struct ValidationScratch {
    scratch: Option<Mutex<WoodburyScratch>>,
    state_dim: usize,
    max_couplings: usize,
}

impl ValidationScratch {
    fn new(state_dim: usize, max_couplings: usize) -> Self {
        let scratch = (max_couplings > MAX_STACK_COUPLINGS)
            .then(|| Mutex::new(WoodburyScratch::new(state_dim, max_couplings)));
        Self {
            scratch,
            state_dim,
            max_couplings,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, WoodburyScratch> {
        self.scratch
            .as_ref()
            .expect("validation scratch exists above the stack coupling capacity")
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Clone for ValidationScratch {
    fn clone(&self) -> Self {
        Self::new(self.state_dim, self.max_couplings)
    }
}

/// Mutable scratch storage whose clone starts empty so a cloned solver does
/// not allocate transient buffers it may never use. Methods that index these
/// buffers restore their dimensions lazily before first use.
#[derive(Debug)]
struct CloneScratch<T>(T);

impl<T: Default> Default for CloneScratch<T> {
    fn default() -> Self {
        Self(T::default())
    }
}

impl<T: Default> Clone for CloneScratch<T> {
    fn clone(&self) -> Self {
        Self(T::default())
    }
}

impl<T> From<T> for CloneScratch<T> {
    fn from(value: T) -> Self {
        Self(value)
    }
}

impl<T> Deref for CloneScratch<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> DerefMut for CloneScratch<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<'a, T> IntoIterator for &'a CloneScratch<T>
where
    &'a T: IntoIterator,
{
    type Item = <&'a T as IntoIterator>::Item;
    type IntoIter = <&'a T as IntoIterator>::IntoIter;

    fn into_iter(self) -> Self::IntoIter {
        (&self.0).into_iter()
    }
}

impl<'a, T> IntoIterator for &'a mut CloneScratch<T>
where
    &'a mut T: IntoIterator,
{
    type Item = <&'a mut T as IntoIterator>::Item;
    type IntoIter = <&'a mut T as IntoIterator>::IntoIter;

    fn into_iter(self) -> Self::IntoIter {
        (&mut self.0).into_iter()
    }
}

/// The roster-owned ventilation state a live fan roster (or a restored
/// segment's fresh roster) installs on the solver in one deferred update.
#[derive(Debug, Clone, PartialEq)]
pub struct VentilationRosterUpdate {
    pub balanced: bool,
    pub direction: hares_physics::duct_model::MechanicalVentilationDirection,
    pub sensible_recovery_efficiency: f64,
    pub latent_recovery_efficiency: f64,
    pub primary_flow_m3_s: f64,
    pub zone_flows_m3_s: BTreeMap<ZoneId, f64>,
}

impl VentilationRosterUpdate {
    /// Capture the roster-owned ventilation fields a solver configuration
    /// currently carries.
    #[must_use]
    pub fn from_solver_config(config: &ThermalSolverConfig) -> Self {
        Self {
            balanced: config.ventilation.balanced,
            direction: config.ventilation.mechanical_direction,
            sensible_recovery_efficiency: config.ventilation.sensible_recovery_efficiency,
            latent_recovery_efficiency: config.ventilation.latent_recovery_efficiency,
            primary_flow_m3_s: config.ventilation_flow_m3_s,
            zone_flows_m3_s: config
                .ventilation
                .zone_flow_m3_s
                .iter()
                .map(|(&zone, &flow)| (zone, flow))
                .collect(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ThermalSolver {
    model: StateSpaceModel,
    wiring: StateSpaceWiring,
    config: ThermalSolverConfig,
    /// Timestep in seconds that the model was discretized for; runtime dt must match.
    dt_s: f64,
    x: DVector<f64>,
    last_u: DVector<f64>,
    /// Reusable input buffer: swapped during build_input_vector to avoid per-step allocation.
    u_buf: DVector<f64>,
    /// Reusable latent-load accumulator: cleared at the start of each infiltration pass.
    latent_buf: ZoneLatentLoads,
    /// Reusable state-step buffer: receives N·x + B_eff·u (coupling-scaled
    /// when couplings are active).
    rhs_buf: DVector<f64>,
    /// Reusable output buffer: receives C·x + D·u in `integrate_inner` via
    /// `StateSpaceModel::output_into` (was an owned per-step `model.output`).
    /// Swapped out during the step and given back afterwards, `u_buf`-style.
    y_buf: DVector<f64>,
    /// Reusable scratch for the D·u half of `StateSpaceModel::output_into`.
    du_buf: DVector<f64>,
    /// Reusable scratch for the per-zone ideal-capacity scalar solves
    /// (full-column Woodbury, legacy diagonal, or uncoupled), sized to the
    /// state dimension at construction. Its `n_x`/`b_u`/`rhs` half is the
    /// step-shared prefix (filled once per step by the first
    /// `solve_ideal_capacity_for_target` call); `tail_rhs`/`gain`/`d_agg`
    /// are the per-call tail region.
    solve_scratch: SolveScratch,
    /// Whether `solve_scratch`'s prefix half (`n_x`, `b_u`, `rhs`) holds the
    /// shared terms of the step's ideal-capacity solves. Set when a
    /// `solve_ideal_capacity_for_target` call fills them from the step's `x`
    /// and `last_u`; cleared by every path that mutates either
    /// (`prepare_inputs_inner`, `integrate_inner`, `restore_state`), so the
    /// validity window is exactly "same x and u as when the prefix was
    /// filled".
    shared_prefix_valid: bool,
    /// Whether `solve_scratch.n_x` holds `N·x` for the current `x` and the
    /// model named by `n_x_model`. Unlike the full solve prefix, `N·x` does
    /// not depend on `u`, so the ideal solve's fill survives into the same
    /// step's integrate phase when neither `x` nor the model changed; the
    /// post-step swap and `restore_state` clear it. The step and balance
    /// decomposition share one fill through it.
    n_x_valid: bool,
    /// The model variant `solve_scratch.n_x` was computed against. Only a
    /// matching [`ActiveModelToken`] may consume the cached product.
    n_x_model: ActiveModelToken,
    /// Test-visible instrumentation for `shared_terms_computed_once_per_step`:
    /// number of shared-prefix fills in `solve_ideal_capacity_for_target`.
    #[cfg(test)]
    shared_prefix_fills: usize,
    /// Test-visible instrumentation: number of `N·x` fills in the step, i.e.
    /// reuses missed because the ideal solve did not run, the model token
    /// changed, or `x` was restored. Read by
    /// `production_step_matches_dense_path_bit_for_bit` and
    /// `step_refills_n_x_when_the_flow_model_switches`.
    #[cfg(test)]
    step_n_x_fills: usize,
    /// Test-visible instrumentation: number of target-dependent tails run by
    /// `solve_ideal_capacity_for_target` (one per call that reaches the solve).
    #[cfg(test)]
    solve_tail_calls: usize,
    /// Test-visible instrumentation: number of times the Woodbury coupling
    /// system was actually factored (`factor_column_couplings` called on a
    /// cache miss). An unchanged coupled step reuses its factorization across
    /// `prepare_inputs`, every ideal-capacity solve, and `integrate`, and a
    /// forcing-only change reuses it because the driving temperatures enter
    /// only the RHS.
    #[cfg(test)]
    woodbury_factorizations: usize,
    /// Ideal-capacity work counters, compiled only for unit tests and the
    /// `profiling` feature so the default release layout is unchanged.
    #[cfg(any(test, feature = "profiling"))]
    ideal_capacity_counters: IdealCapacityCounters,
    /// Instrumentation: number of times the infiltration/ventilation solve
    /// actually computed (an `AirflowCache` miss). Read by the cache
    /// hit-rate witnesses and the pipeline preview counts; the count stays
    /// flat while the cache hits.
    airflow_computations: u64,
    /// Maximum raw column couplings the solver can emit per step and the
    /// capacity the coupling buffers are preallocated to.
    max_column_couplings: usize,
    /// Maximum legacy diagonal `PerStepTarp` coupling entries per step.
    max_diag_couplings: usize,
    /// Raw per-step column couplings emitted by `build_coupling` before
    /// coalescing. Preallocated to the maximum raw emission count.
    raw_coupling_buf: Vec<ColumnCoupling>,
    /// Coalesced active column couplings for the step, in factorization order.
    coupling_buf: Vec<ColumnCoupling>,
    /// Legacy diagonal coupling tuples `(state_idx, d_implicit, forcing)`
    /// retained strictly for the experimental `PerStepTarp` correction.
    diag_coupling_buf: Vec<(usize, f64, f64)>,
    /// Combined legacy diagonal tuples built when `PerStepTarp` adds diagonal
    /// entries to column couplings, so the legacy fallback sees the step's
    /// complete operator.
    legacy_coupling_buf: Vec<(usize, f64, f64)>,
    /// Persistent zero-allocation Woodbury scratch for the active coupling
    /// factorization and its committed step products.
    woodbury_scratch: WoodburyScratch,
    /// Persistent scratch reserved for snapshot validation above the stack
    /// coupling threshold. Kept separate from `woodbury_scratch` so read-only
    /// validation never disturbs the active step factorization or committed
    /// products, and preallocated so it never allocates on validation.
    validation_scratch: ValidationScratch,
    /// Model variant the Woodbury scratch was factored against; `None` when
    /// the scratch carries no valid factorization.
    woodbury_factorized_model: Option<ActiveModelToken>,
    /// Whether the last `build_coupling` observed validated candidate
    /// couplings on zero-transfer input columns of the active model and
    /// omitted all of them, leaving `coupling_buf` empty. Such a step runs the
    /// uncoupled operator while keeping the two-term `[external_w, 0.0]`
    /// balance gain layout. Reset to `false` on restore, rollback, uncoupled
    /// resets, and whenever any active coupling survives.
    coupling_is_inert: bool,
    /// Whether the most recent input build reused both the environment half
    /// and the airflow solve, so its coupling source buffers match the previous
    /// build and the integrate phase may reuse the prepared coupling records.
    coupling_inputs_reusable: bool,
    /// Preallocated pre-resolve committed state used to make
    /// [`Self::resolve_internal`] transactional across its prepare and
    /// integrate phases.
    resolve_backup: ThermalResolveBackup,
    /// The step's active ventilation-flow model variant: `Some` when the
    /// step's scheduled flow value matches one of the config's variants (the
    /// discretization whose continuous matrices carry that flow's
    /// conductance on the zone air node), `None` when the base model governs
    /// (no declared schedule, a zero flow, or the constants' path).
    active_flow_model: Option<usize>,
    /// Column couplings of the last prepared or integrated step, read by
    /// `solve_ideal_capacity_for_target` and persisted in the snapshot.
    last_coupling: Vec<ColumnCoupling>,
    /// Legacy diagonal `PerStepTarp` couplings of the last prepared or
    /// integrated step, persisted alongside the column couplings when the
    /// experimental model is configured.
    last_diag_coupling: Option<Vec<(usize, f64, f64)>>,
    /// Configured doorway connections, parallel to `last_mixing`.
    doorway_connections: Vec<DoorwayConnection>,
    /// Step-start frozen doorway mixing state, parallel to
    /// `doorway_connections`.
    last_mixing: Vec<InterzoneMixingRecord>,
    /// Backup of `last_mixing`'s numeric fields for transactional prepare and
    /// integrate rollback.
    doorway_mixing_save_buf: Vec<InterzoneMixingRecord>,
    /// Committed sensible doorway heat flow from `from_zone` to `to_zone`
    /// [W], parallel to `doorway_connections`, published on the thermal
    /// `InterzoneExchange` records.
    doorway_sensible_w_buf: Vec<f64>,
    /// Flat linear-response vectors `g_e = Lin(B[:, c_a] - B[:, c_b])`
    /// for every doorway, row-major `E x N`, allocated once.
    doorway_g_buf: Vec<f64>,
    /// Flat `E x E` doorway coupling matrix scratch, allocated once.
    doorway_k_buf: Vec<f64>,
    /// Doorway flow unknowns/rhs scratch, length `E`.
    doorway_rhs_buf: Vec<f64>,
    /// Reusable state-vector scratch for doorway operator assembly and
    /// response evaluation.
    doorway_raw_buf: CloneScratch<DVector<f64>>,
    doorway_response_buf: CloneScratch<DVector<f64>>,
    /// Scratch vectors for the combined affine balance decomposition when
    /// doorway mixing is active.
    combined_balance_ext: CloneScratch<DVector<f64>>,
    combined_balance_int: CloneScratch<DVector<f64>>,
    combined_balance_aff: CloneScratch<DVector<f64>>,
    combined_balance_tmp: CloneScratch<DVector<f64>>,
    /// Pivoted general solver over the `E x E` doorway coupling system.
    doorway_lu: PivotedLu,
    /// Whether the cached doorway Green's vectors and factorization match the
    /// current step operator.
    doorway_operator_valid: bool,
    /// Whether any configured doorway has a positive step-start conductance.
    doorway_operator_active: bool,
    /// Flat `K x K` ideal-capacity sensitivity matrix scratch for the coupled
    /// multi-zone target solve, sized to the zone solve count.
    ideal_gain_matrix: CloneScratch<Vec<f64>>,
    /// Compact active-set system matrix scratch for the band back-solve.
    ideal_system_matrix: CloneScratch<Vec<f64>>,
    /// Pivoted general solver over the `K x K` ideal-capacity system.
    ideal_gain_lu: CloneScratch<PivotedLu>,
    /// Unique target zones in first-seen request order and their solver
    /// zone-solve-index positions.
    ideal_request_zones: CloneScratch<Vec<ZoneId>>,
    ideal_order: CloneScratch<Vec<usize>>,
    ideal_active_order: CloneScratch<Vec<usize>>,
    /// Per-request target arrays, in first-seen order.
    ideal_base_temps: CloneScratch<Vec<f64>>,
    ideal_final_temps: CloneScratch<Vec<f64>>,
    ideal_capacities: CloneScratch<Vec<f64>>,
    ideal_neutral_buf: CloneScratch<Vec<f64>>,
    ideal_targets: CloneScratch<Vec<f64>>,
    ideal_heat_bounds: CloneScratch<Vec<f64>>,
    ideal_cool_bounds: CloneScratch<Vec<f64>>,
    ideal_target_kind: CloneScratch<Vec<u8>>,
    ideal_active: CloneScratch<Vec<bool>>,
    ideal_rhs_buf: CloneScratch<Vec<f64>>,
    ideal_single_out_buf: CloneScratch<Vec<(ZoneId, f64)>>,
    ideal_base_state: CloneScratch<DVector<f64>>,
    ideal_raw_buf: CloneScratch<DVector<f64>>,
    ideal_response_buf: CloneScratch<DVector<f64>>,
    ideal_floor_trial_u: CloneScratch<DVector<f64>>,
    ideal_floor_coeff: Vec<f64>,
    ideal_floor_flux: Vec<f64>,
    ideal_floor_flux_next: Vec<f64>,
    /// Per-exterior-surface converged surface temperatures [°C] for LWR continuity.
    /// Indexed parallel to `config.exterior_surfaces`.
    exterior_surface_temps: Vec<f64>,
    /// Construction-time exterior-surface warm starts [°C], parallel to
    /// `exterior_surface_temps`. Captured once at `new` so
    /// `clone_with_state` restores the assembly reference's warm starts
    /// rather than a live run's (not serialized; checkpoint schema unchanged).
    initial_exterior_surface_temps: Vec<f64>,
    /// Construction-time interior-surface warm starts [°C], parallel to
    /// `interior_surface_temps`, restored by `clone_with_state`.
    initial_interior_surface_temps: Vec<Vec<f64>>,
    /// Construction-time interior-surface previous-iteration warm starts
    /// [°C], parallel to `interior_surface_prev_temps`.
    initial_interior_surface_prev_temps: Vec<Vec<f64>>,
    /// Construction-time per-zone prior temperatures [°C] for LWR telemetry,
    /// restored by `clone_with_state`.
    initial_prev_zone_temps_c: HashMap<ZoneId, f64>,
    /// Persistent save buffer for `exterior_surface_temps`: input builds copy
    /// the temperatures in before mutation; prepare restores them after its
    /// environment capture, and either phase restores them after a failure
    /// (was a per-step `Vec` clone).
    ext_temps_save_buf: Vec<f64>,
    /// Last-step component gains for output/diagnostics.
    /// Sorted conditioned-zone ids whose per-zone gains roll up into the
    /// legacy aggregate envelope totals. `None` means every modelled zone;
    /// `Some([])` is an explicitly empty conditioned set.
    aggregate_conditioned_zones: Option<Vec<ZoneId>>,
    component_gains: EnvelopeComponentGains,
    /// Reusable buffer for interior surface temperatures in LWR calculation.
    /// Avoids per-zone per-timestep allocation in apply_interior_longwave_inputs.
    interior_surf_temps_buf: Vec<f64>,
    /// Base interior surface temperatures before iterative LWR correction.
    interior_surf_base_buf: Vec<f64>,
    /// Previous-iteration interior surface temperatures for damping.
    interior_surf_prev_buf: Vec<f64>,
    /// Persistent interior surface temperatures [°C] for interior LWR continuity.
    /// Indexed parallel to `config.interior_lwr_zones`, then per-zone surface order.
    interior_surface_temps: Vec<Vec<f64>>,
    /// Persistent previous-iteration interior surface temperatures [°C] used by
    /// heavy-ball damping, indexed parallel to `interior_surface_temps`.
    interior_surface_prev_temps: Vec<Vec<f64>>,
    /// Pre-allocated warm-start backups for failed prepare/integrate rollback.
    interior_surface_temps_save_buf: Vec<Vec<f64>>,
    interior_surface_prev_temps_save_buf: Vec<Vec<f64>>,
    /// Pre-allocated buffer for infiltration couplings returned by build_input_vector.
    infiltration_buf: Vec<InfiltrationCoupling>,
    /// Air density (kg_da/m3) of the most recent airflow solve, retained so a
    /// live ventilation recovery update can recompute the sensible
    /// conductances in place without re-running the airflow solve.
    last_prepared_air_density_kg_m3: Option<f64>,
    /// Reused per-zone scheduled ventilation flows, shared by the cache
    /// identity and the solve so a step neither reallocates nor rereads them.
    zone_scheduled_flows_buf: CloneScratch<Vec<(ZoneId, f64)>>,
    /// Bitwise-keyed cache of the infiltration/ventilation solve: its
    /// per-zone latent loads and validated air density, reused across builds
    /// when every runtime-mutable input is unchanged. It owns a copy of the
    /// couplings so a hit can restore `infiltration_buf` after an intervening
    /// failed solve cleared it. The recovery/flow setters deliberately do not
    /// invalidate it (the identity catches a real change); `restore_state` does.
    airflow_cache: AirflowCache,
    /// Construction-time AFN natural-ventilation model, built and validated once
    /// from `config.natural_ventilation`. `apply_airflow` passes it into the
    /// infiltration solve so the hot loop performs no `pow`, `sin` or `cos` and
    /// no heap allocation.
    natural_ventilation_model: Option<NaturalVentilationModel>,
    /// Runtime operable-window opening-fraction override applied in place of
    /// the policy's configured fraction while `Some`, or `None` when the
    /// policy's configured arithmetic governs. Latched solver state persisted
    /// in [`ThermalSnapshot`].
    natural_ventilation_open_fraction_override: Option<f64>,
    /// Pre-allocated scratch buffer for per-zone infiltration gains; swapped into component_gains.
    infiltration_by_zone_buf: Vec<(ZoneId, f64)>,
    /// Per-zone envelope-gain scratch populated with the window/roster buffers
    /// for clone-restored solvers; `build_input_vector` updates
    /// `component_gains.by_zone` in place every step.
    by_zone_gains_buf: CloneScratch<Vec<(ZoneId, ZoneEnvelopeGains)>>,
    /// Pre-allocated buffer for solar distribution absorbed values.
    solar_absorbed_buf: Vec<f64>,
    /// Pre-allocated buffer for interior LWR per-zone results.
    lwr_by_zone_buf: Vec<(ZoneId, f64)>,
    /// Pre-allocated per-zone window solar injected power, parallel to the
    /// sorted environment zones; refreshed by `apply_solar_inputs`.
    window_solar_by_zone_buf: CloneScratch<Vec<(ZoneId, f64)>>,
    /// Pre-allocated per-zone through-glass solar, excluding the glass's
    /// inward absorbed share, in the same sorted zone order.
    window_through_glass_by_zone_buf: CloneScratch<Vec<(ZoneId, f64)>>,
    /// Accumulator for window exterior LWR beyond U-factor assumption [W].
    /// Set during `apply_exterior_longwave_inputs_iterative`.
    window_exterior_lwr_w: f64,
    /// Total exterior-skin safeguarded-Newton iterations this step
    /// (observe-gated): summed over iterative-path surfaces in
    /// `apply_exterior_longwave_inputs_iterative`, reported through
    /// `component_gains`. Exact memo hits add zero.
    #[cfg(feature = "observe")]
    skin_solver_iterations: u64,
    /// Eliminated-skin surfaces served from the exact per-surface point memo
    /// this step (observe-gated), reported through `component_gains`.
    #[cfg(feature = "observe")]
    skin_solver_memo_hits: u64,
    /// Eliminated-skin surfaces that fell back from the local certified fast
    /// path to the full-bracket safeguarded-Newton solver this step
    /// (observe-gated), reported through `component_gains`.
    #[cfg(feature = "observe")]
    skin_solver_full_bracket_fallbacks: u64,
    /// Largest certified exterior-skin bracket width this step [K]
    /// (observe-gated), reported through `component_gains`.
    #[cfg(feature = "observe")]
    max_skin_bracket_k: f64,
    /// Largest exterior-skin residual this step [K] (observe-gated),
    /// reported through `component_gains`.
    #[cfg(feature = "observe")]
    max_skin_residual_k: f64,
    /// Exact outdoor-air-temperature bits and signed-cube-root skin bracket
    /// endpoints [cube-root °C] the endpoints were derived from. The bracket
    /// cube roots depend only on `T_air`, so they are recomputed only when its
    /// bits change (zero `libm::cbrt` calls on unchanged weather).
    skin_bracket_air_bits: u64,
    skin_y_lo: f64,
    skin_y_hi: f64,
    skin_max_slope: f64,
    skin_x_tol_y: f64,
    /// Net exterior LWR at opaque exterior skins [W], both application
    /// paths: the non-iterative path (rad_frac == 0, flux routed through the
    /// full-column Woodbury coupling, not `u`) and the iterative path
    /// (rad_frac > 0, accumulated per surface at the converged skin
    /// temperature). Tracked separately for diagnostic reporting because
    /// neither path's `u` delta isolates the LWR component.
    opaque_exterior_lwr_w: f64,
    /// Interior-convection injections whose per-step TARP coefficient did
    /// not exceed the frozen static film this step (the documented PerStepTarp
    /// limitation's reach: the correction is withheld, the A-matrix's
    /// frozen value stands). Counted in `apply_convection_forcing` in
    /// every build profile; the count is zero whenever the film model is
    /// not `PerStepTarp`, which is the production default's own state.
    tarp_negative_delta_skips: u64,
    /// The indoor zone air node's exact discrete matrix exchange, one row per
    /// model variant: index 0 is the base model, index `i + 1` is
    /// `config.ventilation.flow_models[i]`. Computed once at construction; the
    /// per-step balance reads the active variant's row so a scheduled
    /// forced-flow step closes against the operator that actually moved the
    /// state, including direct zone-air Norton surface columns from StarMesh
    /// Schur reduction. See [`ZoneExchangeRow`].
    /// Per-model-variant per-zone exchange rows, sorted by zone id:
    /// variant 0 is the base model, variant i+1 its flow-model variant.
    zone_exchange_rows: Arc<Vec<Vec<(ZoneId, ZoneExchangeRow)>>>,
    /// `surface_id` → slot in `env.weather.solar_irradiance`, first-wins on
    /// duplicate ids. Rebuilt by [`Self::refresh_solar_slot_map`] only when
    /// the incoming surface-id sequence changes; capacity is retained across
    /// steps. [`Self::refresh_solar_slot_map`] resolves the per-step
    /// `resolved_windows` and each exterior surface's `irr_slot` from it, so
    /// the solar and exterior-LWR apply passes index directly instead of
    /// rescanning the irradiance vec per surface: O(S) per step total, not
    /// O(S²). Direct callers of the apply functions (tests, debug paths) must
    /// call `refresh_solar_slot_map` first.
    solar_irr_slot_buf: HashMap<u32, usize>,
    /// Surface-id sequence the slot map was last built from, parallel to
    /// `env.weather.solar_irradiance`. `refresh_solar_slot_map` compares the
    /// incoming sequence id by id (no hashing) and rebuilds the map only when
    /// it differs, so a fixed environment rebuilds nothing per step.
    solar_slot_map_keys: Vec<u32>,
    /// Construction-time weather-slot count the solar slot map, resolved
    /// windows, and environment identity irradiance vector were sized to.
    /// Kept outside the serialized snapshot because it is fixed by the
    /// solver's construction-time environment and is needed to rehydrate a
    /// cloned solver's Vec capacities after restore.
    solar_irradiance_capacity: usize,
    /// Absorbed opaque exterior solar [W] on iterative-path (rad_frac > 0)
    /// surfaces — the full skin-absorbed flux `α·A·POA`, not the
    /// rad_frac-scaled fraction injected into the RC node. Accumulated per
    /// surface during the iterative LWR solve; the non-iterative path's
    /// solar is measured directly by the `u` delta around
    /// `apply_exterior_solar_inputs` (it injects the full absorbed flux).
    opaque_exterior_solar_w: f64,
    /// Pre-allocated buffer for interior LWR net flux results per surface.
    lwr_net_flux_buf: Vec<f64>,
    /// Pre-allocated buffer for previous-iteration interior LWR net flux values.
    /// Used for relative flux-residual convergence checking.
    lwr_net_flux_prev_buf: Vec<f64>,
    /// Per-boundary A-matrix film resistance [m²·K/W] paralleling the
    /// `convection_injection` vec for computing per-step correction.
    /// Cached at init to avoid repeated HashMap lookups.
    per_boundary_static_r_film: Vec<f64>,
    /// Per-boundary precomputed `|cos(tilt)|`, parallel to
    /// `config.boundary_diagnostics` (0.0 for `SteadyState` boundaries,
    /// which never evaluate TARP). Surface tilts are static for the
    /// solver's lifetime, so the per-step TARP diagnostic reads the
    /// precomputed trig instead of recomputing `libm::cos` every step.
    abs_cos_tilt: Vec<f64>,
    /// Signed `cos(tilt)` per interior convection injection, parallel to
    /// `config.interior_convection_injections`, precomputed for the same
    /// reason as `abs_cos_tilt`. The sign selects the TARP branch the way
    /// EnergyPlus does: `(T_zone − T_surface)·cos(tilt_outward) > 0` is the
    /// enhanced upward-flow branch. Only read by the disabled `PerStepTarp`
    /// path.
    per_injection_cos_tilt: Vec<f64>,
    /// Precomputed response vectors for the upward floor buoyancy projection,
    /// parallel to `config.floor_buoyancy_surfaces`.
    floor_buoyancy_responses: Vec<FloorBuoyancyResponse>,
    /// Boundary-diagnostic index to optional buoyancy-surface index. A marked
    /// slab's inside-face diagnostic reads the same corrected Schur surface
    /// reconstruction as the projection.
    floor_buoyancy_by_diagnostic: Vec<Option<usize>>,
    /// Pre-allocated per-state coupling-diagonal scratch for the buoyancy
    /// projection, so the per-step aggregation allocates nothing.
    floor_buoyancy_d_agg: Vec<f64>,
    /// Per-surface upward buoyancy flux [W] from the most recent projection,
    /// parallel to `config.floor_buoyancy_surfaces`. Read by the port-receipt
    /// instrument so the ports' response reflects the corrected inputs.
    floor_buoyancy_flux_buf: Vec<f64>,
    /// Scratch holding the base (pre-transfer) next-step state the buoyancy
    /// projection evaluates its surface-air balance against, including the
    /// active coupling operator. Advanced by each sequential
    /// contraction so the following surface sees the same inputs the step
    /// will.
    floor_buoyancy_base_next: DVector<f64>,
    /// The most recent prepare or integrate phase's pre-buoyancy input vector.
    /// The ideal-capacity solve reads it as its background (instead of the
    /// buoyancy-corrected `last_u`) so its absolute zone-column result is the
    /// pre-transfer value the integration then projects, keeping the nonlinear
    /// transfer from being counted twice. It travels in the checkpoint so a
    /// solve before the next prepare sees the written run's background.
    floor_buoyancy_pre_u: DVector<f64>,
    /// Pre-allocated backup of `floor_buoyancy_pre_u` for failed-integrate
    /// rollback, so restoring the committed background allocates nothing.
    floor_buoyancy_pre_u_save_buf: DVector<f64>,
    /// Reusable trial input vector for the ideal-capacity solve's buoyancy
    /// fixed point: the pre-buoyancy background with the zone's sensible
    /// column overridden, so the projection can be evaluated without a second
    /// allocation. During prepare it also backs up the previous raw vector so
    /// a failed build can restore the committed capacity inputs.
    floor_buoyancy_trial_u: DVector<f64>,
    /// Working copy of the pre-transfer input vector the projection contracts
    /// sequentially, so a later surface's cross-surface reconstruction reads
    /// the earlier surfaces' corrected sources exactly as the step will.
    floor_buoyancy_work_u: DVector<f64>,
    /// The base next-step state at a zero zone-column input, saved by the
    /// ideal-capacity fixed point. The base state is affine in the zone input
    /// (`base_next(z) = ref + gain*z`), so each trial adjusts `O(n)` rows
    /// instead of re-running the step.
    floor_buoyancy_base_next_ref: DVector<f64>,
    /// Per-state response of the base next-step state to the zone column
    /// (`b_eff[:, zone_col] / (1 + d_agg)`), the gain in the affine relation
    /// above.
    floor_buoyancy_zone_gain: Vec<f64>,
    /// Reusable coupled response of an equal-and-opposite surface-to-zone
    /// transfer under the active coupling factorization.
    floor_buoyancy_response_buf: DVector<f64>,
    /// Whether `floor_buoyancy_response_buf` holds the single surface's
    /// response for the current prepare/integrate step's model and coupling.
    floor_buoyancy_single_response_valid: bool,
    /// Whether the single-surface fixed-point coefficients below are cached
    /// for the current step and gain target key.
    floor_buoyancy_single_fold_valid: bool,
    /// Zone state row / sensible input column and gain key the cached
    /// single-surface fold coefficients were computed for.
    floor_buoyancy_single_fold_zone_row: usize,
    floor_buoyancy_single_fold_zone_col: usize,
    floor_buoyancy_single_fold_gain_key: Option<crate::state_space::TailGainKey>,
    /// Cached single-surface fold coefficients `beta` and `r_eff_fold`.
    floor_buoyancy_single_fold_beta: f64,
    floor_buoyancy_single_fold_r_eff: f64,
    /// Test-visible counts of single-surface buoyancy response and fold
    /// coefficient recomputations (cache misses).
    #[cfg(test)]
    floor_buoyancy_single_response_misses: usize,
    #[cfg(test)]
    floor_buoyancy_single_fold_misses: usize,
    /// Prior-step zone-air temperatures [°C] used to emit telemetry about the
    /// LWR zone temperature lag (the last committed value from a completed step).
    prev_zone_temps_c: HashMap<ZoneId, f64>,
    /// Pre-allocated buffer for radiant distribution weight vectors.
    /// Reused across `distribute_radiant_lwr_surfaces` and
    /// `distribute_radiant_solar_surfaces` to avoid per-timestep allocation.
    radiant_weights_buf: Vec<f64>,
    /// Solver-owned construction-time solar preparation: one entry per zone
    /// with interior distribution surfaces, holding precomputed tilt trig,
    /// the zone's seasonal window diffuse shares, and a reusable per-step
    /// beam-weight buffer stamped once per zone per step.
    prepared_solar_zones: Vec<PreparedSolarZone>,
    /// `zone_id` -> slot in `prepared_solar_zones`, resolving the port
    /// short-wave path without scanning the zone list. The per-step solar
    /// pass carries its slot directly on `resolved_windows`.
    prepared_solar_zone_index: HashMap<ZoneId, usize>,
    /// Per-weather-slot resolution of the window solar inputs, parallel to
    /// `env.weather.solar_irradiance`; rebuilt by
    /// [`Self::refresh_solar_slot_map`] only when the surface-id sequence
    /// changes, so the per-step solar pass performs no `HashMap` lookups.
    /// `None` for a slot that is not a configured window with a solar input.
    resolved_windows: Vec<Option<ResolvedSolarWindow>>,
    /// Wrapping stamp incremented once per `apply_solar_inputs` call: a
    /// zone's cached beam weights are valid only for the matching stamp.
    solar_beam_stamp: u64,
    /// Static per-exterior-surface LWR preparation, parallel to
    /// `config.exterior_surfaces`: precomputed unshaded sky view factor,
    /// `β`, `ε·σ·A`, and the window sky-correction coefficient. `irr_slot` is
    /// refreshed with the solar slot map.
    prepared_exterior_surfaces: Vec<longwave::PreparedExteriorSurface>,
    /// Construction-time live-window constants, parallel to
    /// `config.exterior_surfaces`; `None` for non-window and degenerate
    /// surfaces. Kept beside `PreparedExteriorSurface` so that per-surface
    /// memoized evaluation state stays within its 256-byte cache-line budget.
    prepared_window_surfaces: Vec<Option<longwave::PreparedWindowSurface>>,
    /// Per-model input-column zero-transfer flags, indexed by model variant
    /// (`0` = base model, `i + 1` = `config.ventilation.flow_models[i]`). A
    /// `true` column has an all-zero `B_eff` column so its column coupling has
    /// exactly zero state transfer and is omitted from the active Woodbury
    /// system.
    zero_transfer_columns: Arc<Vec<Vec<bool>>>,
    /// Pre-sorted zone temperature buffer for format_domain_update; indexed parallel to sorted zone_output_indices.
    zone_temps_buf: Vec<(ZoneId, f64)>,
    latent_pairs_buf: Vec<(ZoneId, f64)>,
    custom_payload_buf: Vec<f64>,
    /// Per-surface linearised exterior LWR coupling data for full-column
    /// integration: `(state_idx, input_idx, h_rad_w_k, t_eff_c)`.
    ///
    /// Populated by `apply_exterior_longwave_inputs_iterative` for surfaces
    /// with `rad_frac == 0` (no exterior film resistance in the RC network).
    /// Consumed by `build_coupling`, which emits typed column couplings into
    /// `coupling_buf`.
    ///
    /// The linearised LWR splits the T⁴ radiative flux into:
    /// - **Forcing** `h_rad · T_eff` (external, sky/air temperature) →
    ///   handled through the coupling forcing term.
    /// - **Conductance** `h_rad · T_surf` (state-dependent) ->
    ///   handled through the full-column coupling.
    ///
    /// This prevents the nonlinear T⁴ feedback that occurs when the full
    /// radiative flux is injected as a B·u input, making the scheme
    /// unconditionally stable regardless of timestep.
    ///
    /// References:
    /// - EnergyPlus `ConvectionCoefficients.cc:661-678` (linearised `HRad`)
    /// - EnergyPlus `HeatBalanceSurfaceManager.cc:9575-9592` (combined film)
    /// - ASHRAE HoF 2021 Ch.4 §4.2 (linearised radiation coefficient)
    lwr_coupling_buf: Vec<(usize, usize, f64, f64)>,
    /// Per-step live-window conductance deltas
    /// `(surface_id, state_idx, delta_ua_w_k)` parallel to the live window
    /// coupling entries, consumed by the boundary diagnostics to report
    /// `U_live * A * (T_out - T_zone)`.
    window_live_delta_ua_buf: Vec<(u32, usize, f64)>,
    /// Construction-time association from outdoor-window `surface_id` to its
    /// steady-state boundary diagnostic index, so each live residual lands
    /// only on the diagnostic that owns it.
    window_diagnostic_by_surface: HashMap<u32, usize>,
    /// Per-step live conductance residuals [W] parallel to
    /// `config.boundary_diagnostics`, folded into the owning window's
    /// steady-state diagnostic.
    window_diagnostic_residual_w: Vec<f64>,
    /// Pre-allocated buffer for eliminated-skin (`rad_frac > 0`) semi-implicit
    /// damping candidates: `(state_idx, input_idx, damping_w_k, t_node_c)`.
    /// Populated by `apply_exterior_longwave_inputs_iterative` only for surfaces
    /// that can cross `SKIN_DAMPING_COUPLING_THRESHOLD`, and materialized by
    /// `build_coupling` against the step's active flow model `B_eff`.
    skin_damping_buf: Vec<(usize, usize, f64, f64)>,
    /// Per-zone energy balance residuals [W] from the current timestep's closure check.
    /// Populated by `integrate_inner`, consumed by `format_domain_update` for telemetry.
    energy_balance_residuals: HashMap<ZoneId, f64>,
    /// Per-zone signed stored-energy rate [W] = C_zone × (T_next − T_prev) / dt
    /// for each zone's air node. Populated by `integrate_inner` alongside
    /// `energy_balance_residuals`, consumed by the dwelling's run-level
    /// energy-closure accumulation.
    zone_air_stored_w: HashMap<ZoneId, f64>,
    /// Pre-resolved `(zone, output_idx)` parallel to `zone_temps_buf` so
    /// `format_domain_update` updates temperatures without per-step HashMap
    /// lookups.
    zone_temps_output_indices: Vec<usize>,
    /// Pre-resolved `(zone, state_idx, c_zone, input_idx)` tuples for
    /// `integrate_inner`'s per-zone energy-balance closure pass (eliminates
    /// per-step `HashMap` lookups on static wiring maps).
    zone_energy_balance_specs: Vec<(ZoneId, usize, f64, usize)>,
    /// Pre-allocated per-zone `(zone, residual_w, delta_stored_w)` tuples
    /// parallel to `zone_energy_balance_specs` for `format_domain_update` and
    /// in-place `energy_balance_residuals`/`zone_air_stored_w` updates.
    zone_energy_residuals_buf: Vec<(ZoneId, f64, f64)>,
    /// Pre-resolved `(zone, state_idx, input_idx)` pairs for `build_coupling`,
    /// `recompute_airflow_diagnostics`, and port injection (avoids per-step
    /// HashMap lookups across zones).
    zone_coupling_indices: Vec<(ZoneId, usize, usize)>,
    /// Pre-resolved `(zone, sensible input column)` pairs sorted by zone,
    /// used to stage the non-port environmental injection without hashing.
    zone_sensible_columns: Vec<(ZoneId, usize)>,
    /// Pre-resolved `(zone, input_idx, output_idx)` pairs for
    /// `solve_ideal_capacity_for_target` (avoids per-call HashMap lookups).
    zone_solve_indices: Vec<(ZoneId, usize, usize)>,
    /// Full-system stored energy rate [W] = Σ C_i × (T_next_i − T_prev_i) / dt
    /// across ALL thermal state nodes.  Populated by `integrate_inner`, consumed
    /// by the dwelling invariant check for thermal energy conservation.
    full_system_stored_energy_w: f64,
    /// Per-node external energy injection [W] from B_c × u weighted by capacitance.
    /// Single-element vec: each entry = Σ_i C_i × (B_c × u)[i] for one zone.
    /// Populated by `integrate_inner`, consumed by check_thermal in check_step_invariants.
    thermal_balance_q_gains: Vec<f64>,
    /// Total envelope conduction to outdoor [W] = − Σ_i C_i × (A_c × x_prev)[i].
    /// Positive = heat leaving the system.  Populated by `integrate_inner`.
    thermal_balance_q_loss: f64,
    /// The balance sums' node list, NodeId-sorted: (state index, capacitance)
    /// per internal node, so the capacitance-weighted sums below accumulate
    /// in one deterministic order. The HashMap's own iteration order is
    /// seeded per instance, which the threshold-based invariant tolerated
    /// but a recorded run total cannot (two identical dwellings would
    /// report ulp-different closures).
    balance_node_terms: Vec<(usize, f64)>,
    /// Pre-allocated working buffers for the affine-coupled balance
    /// decomposition (populated by `integrate_inner` in every build profile:
    /// the dwelling's thermal-balance invariant runs unconditionally).
    balance_buf_a: DVector<f64>,
    balance_buf_b: DVector<f64>,
    balance_buf_c: DVector<f64>,
    /// Pre-allocated per-state diagonal-damping aggregation buffer for the
    /// legacy diagonal balance decomposition used under `PerStepTarp`. Holds
    /// `Σ d_j` for all coupling entries sharing a state index, so the legacy
    /// solve applies `rhs[i] / (1 + Σ d_j)` rather than the buggy sequential
    /// `rhs[i] / Π(1 + d_j)`. The legacy path fills it from the step's
    /// combined coupling list; the balance decomposition and the port receipt
    /// reuse the same per-state damping.
    balance_d_agg: Vec<f64>,
    /// The network solve's receipt of the thermal ports' delivery, in W,
    /// from the most recent `integrate`: the port-only input vector's
    /// capacitance-weighted account through the operator the step actually
    /// applies (`B_d` when uncoupled, the full-column Woodbury response on a
    /// coupled step, or the legacy diagonal response under `PerStepTarp`).
    /// The meter-versus-network reconciliation's read side: the ports'
    /// meters compare against this receipt directly. Test and debug builds
    /// only: the release step runs the identical integration without the
    /// instrument.
    #[cfg(any(test, debug_assertions))]
    port_receipt_w: f64,
    /// The receipt's uncoupled account, in W, from the most recent `integrate`:
    /// the port-only input vector's capacitance-weighted `B_d` response before
    /// any coupling damping. The meter reconciliation's uncoupled conduction
    /// gate compares the meters against this account so a coupled step's
    /// physically real within-step coupling loss does not widen the bound that
    /// detects dropped or mis-scaled input columns. Test and debug builds only.
    #[cfg(any(test, debug_assertions))]
    port_receipt_uncoupled_w: f64,
    /// The receipt's explained gap, in W, from the most recent
    /// `integrate`: the port input total minus the receipt, the within-step
    /// conduction the applied input response carries (the boundary
    /// temperatures are input columns, so the state matrix's columns do
    /// not sum to zero through the capacitances), plus the short-wave
    /// pass's glazing back-out (the visible gain's re-transmitted share
    /// that never enters `u`). A dropped injection is deliberately not
    /// part of either term. The gap is the exact difference between the
    /// meters and the receipt, and the reconciliation pins the residual
    /// against it. Test and debug builds only.
    #[cfg(any(test, debug_assertions))]
    port_receipt_gap_w: f64,
    /// The receipt instrument's port-only input scratch, sized to the
    /// input dimension at construction and zeroed in place per step, so
    /// the instrument allocates nothing in steady state (the observe
    /// build's step census pins that). Test and debug builds only.
    #[cfg(any(test, debug_assertions))]
    port_receipt_u_buf: DVector<f64>,
    /// Full-step floor transfers saved while the receipt computes the
    /// environment-only baseline. The port share is their difference.
    #[cfg(any(test, debug_assertions))]
    port_receipt_buoyancy_flux_buf: Vec<f64>,
    /// The receipt instrument's coupled response scratch, sized to the state
    /// dimension at construction. Test and debug builds only.
    #[cfg(any(test, debug_assertions))]
    port_receipt_bd_buf: DVector<f64>,
    /// Per-zone consecutive failure counts for `solve_ideal_capacity_for_target`.
    /// Incremented on each solve failure, reset to 0 on success. Used to throttle
    /// warn-level diagnostic logs — only the first failure in a run emits `warn!`;
    /// subsequent consecutive failures emit `debug!` to avoid log flood.
    ideal_capacity_failure_counts: HashMap<ZoneId, usize>,
    /// Per-zone last successfully computed capacity [W]. On solver convergence
    /// the computed capacity is stored here. On failure when
    /// `consecutive failures >= ideal_capacity_degraded_threshold`, this value
    /// is returned as a degraded fallback instead of 0.0.
    last_good_capacity_w: HashMap<ZoneId, f64>,
    /// Per-zone non-HVAC convective share of the zone sensible input column
    /// [W], read from the most recent full-step port accumulation (the
    /// integrate phase): the convective total minus its HVAC heating,
    /// cooling, dehumidification, and residual-ideal categories. Retained
    /// for legacy `ThermalSnapshot` schema compatibility and round-tripped
    /// through checkpoints; built-in HVAC no longer consumes it. The
    /// ideal-capacity solve reads the current build's `non_hvac_port_input_w`
    /// and `late_non_hvac_port_input_delta` instead. The prepare phase's
    /// partial accumulation (occupancy gains only, before the equipment
    /// steps) must not clobber this estimate.
    non_hvac_zone_input_w: HashMap<ZoneId, f64>,
    /// Per-zone non-port environmental injection onto the zone sensible input
    /// column [W] (window solar, exterior longwave skins, interior ScriptF
    /// longwave), staged by the current step's [`Self::build_input_vector`].
    /// Committed into `non_port_zone_input_w` only after every fallible step
    /// of the build succeeds.
    non_port_zone_input_buf: Vec<(ZoneId, f64)>,
    /// Per-zone non-port environmental injection onto the zone sensible input
    /// column [W] from the most recent committed input build. Zero lag:
    /// `solve_ideal_capacity_for_target` nets this step's solar and interior
    /// longwave alongside the current build's non-HVAC port share.
    non_port_zone_input_w: Vec<(ZoneId, f64)>,
    /// Non-HVAC port-only input vector staged by
    /// [`Self::build_input_vector`]: convective, radiant, and shortwave port
    /// contributions across every input column, less the HVAC categories.
    /// Committed into `non_hvac_port_input_w` at prepare, or differenced
    /// against it at integrate to derive the late-arrival input vector.
    non_hvac_port_input_buf: DVector<f64>,
    /// Non-HVAC port-only input vector of the most recent committed prepare
    /// build, or of a standalone integrate that had no current prepare.
    /// `solve_ideal_capacity_for_target` adds the previous integrate's
    /// late-arrival delta to this step's background and subtracts the zone
    /// column's prepared plus late shares, so current pre-prepare gains and
    /// the previous step's post-prepare equipment gains both reach the target.
    /// A standalone integrate publishes its integrated vector with a zero late
    /// delta, keeping an immediate solve's netting aligned with its background.
    /// Serialized in the thermal snapshot for bitwise restore.
    non_hvac_port_input_w: DVector<f64>,
    /// Exact derived non-HVAC port sources `(zone, sensible bits, radiant bits,
    /// shortwave bits)` at the most recent prepare build or refresh, so a
    /// refreshed step whose raw ports are unchanged can reuse the prepared
    /// vector without re-running the port distribution. Transient, not
    /// serialized: restore clears it and recomputes on the first refresh.
    prepared_non_hvac_port_sources: Vec<(ZoneId, u64, u64, u64)>,
    /// Late-arrival non-HVAC port input vector for the current step [per
    /// column, W]: the last integrate's port-only vector minus that step's
    /// prepare port-only vector. Equipment gains deposited after prepare (plug
    /// loads, appliances, generators, batteries) are unavailable when the
    /// ideal-capacity solve runs, so the current step carries the previous
    /// step's late delta across all columns, including late radiant and
    /// shortwave surface injections. Serialized in the thermal snapshot for
    /// bitwise restore.
    late_non_hvac_port_input_delta: DVector<f64>,
    /// The input lifecycle phase: whether `last_u` and the prepared port
    /// baseline describe an unprepared, prepared, or integrated step. A
    /// prepared background needs the late delta added and the prepared
    /// baseline differenced; an integrated background already contains it,
    /// and a standalone integrate before any prepare has no baseline. Serialized
    /// so a solve immediately after restore uses the same phase as the source.
    input_phase: ThermalInputPhase,
    /// Solver-owned copy of the ideal-capacity solve background, with the late
    /// non-HVAC port delta added only after prepare; sized to the input
    /// dimension at construction so the solve stays allocation-free.
    ideal_background_buf: DVector<f64>,
    /// Zones that received a degraded (last-good) capacity value during the
    /// most recent call to `solve_ideal_capacity_for_target`. Cleared at the
    /// start of each step via `begin_step_degradation_tracking`.
    ideal_capacity_degraded_zones: HashSet<ZoneId>,
    /// Zones for which an `error!` log has already been emitted during the
    /// current degradation run. Guards against per-timestep log flood when a
    /// zone remains stuck in the degraded fallback path across many consecutive
    /// steps. Cleared on recovery, mirroring `ideal_capacity_warned_zones`.
    ideal_capacity_degraded_warned_zones: HashSet<ZoneId>,
    /// Zones for which an ideal-capacity solve-failure warn has already been emitted
    /// during the current failure run. Guards against per-timestep log spam in
    /// pathological runs where the target is unreachable every step.
    ideal_capacity_warned_zones: HashSet<ZoneId>,
    /// Pre-allocated fallback buffer for InteriorSurface structs in non-ScriptF path.
    lwr_surfaces_buf: Vec<crate::longwave_radiation::InteriorSurface>,
    /// Zones for which the linearised interior LWR fallback has already emitted
    /// a one-time warning. Guards against per-timestep log spam.
    lwr_linearised_warned_zones: HashSet<ZoneId>,
    /// Cached outdoor temperature [°C] from the most recent input vector.
    /// Read by the per-boundary net convection accumulation (SteadyState
    /// diagnostics) in every build configuration.
    cached_outdoor_temp_c: f64,
    /// Cached per-driver ground temperatures [deg C] parallel to
    /// `wiring.ground_drivers`. Index `i` holds the start-of-step driving
    /// temperature for `wiring.ground_drivers[i]` (legacy Kusuda depth or Kiva
    /// interface temperature). Read by the per-boundary net convection
    /// accumulation in every build configuration.
    cached_ground_temps_c: Vec<f64>,
    /// Preallocated coupled Kiva driver temperatures, rebuilt once per input
    /// build so a multi-driver radiation star does not solve once per driver.
    kiva_temperatures_buf: Vec<f64>,
    /// Flat construction-time registry of every legacy ground depth the
    /// solver evaluates (wiring columns, interior-LWR ground surfaces, the
    /// diagnostic surface depth), deduplicated by bits and refreshed only
    /// when a Kusuda weather parameter changes. Eliminates the repeated
    /// per-step Kusuda evaluations at shared depths.
    ground_temp_cache: GroundTemperatureCache,
    /// Solver-owned 2D Kiva ground domains and their two-way interface
    /// couplings, in deterministic construction order.
    ground_system: GroundSystem,
    /// Per-exterior-surface diagnostic buffer (compiled out in release).
    #[cfg(any(debug_assertions, feature = "observe_detailed"))]
    ext_surface_diag_buf: Vec<config::ExtSurfaceDiag>,
    /// Per-interior-surface diagnostic buffer (compiled out in release).
    #[cfg(any(debug_assertions, feature = "observe_detailed"))]
    int_surface_diag_buf: Vec<config::IntSurfaceDiag>,
    /// Per-window solar diagnostic buffer (compiled out in release).
    #[cfg(any(debug_assertions, feature = "observe_detailed"))]
    window_solar_diag_buf: Vec<config::WindowSolarDiag>,
    /// The environment half's captured evaluation: the input vector after
    /// the environment passes, the converged exterior skin fixed point, and
    /// the half's diagnostics. Staged by the prepare phase's build; adopted
    /// by the same step's integrate build when the reuse check passes (see
    /// `env_cache_valid`).
    env_cache: EnvInputSnapshot,
    /// Whether `env_cache` holds a usable capture. The window is exactly one
    /// step and one unchanged evaluation state: the prepare phase's build
    /// sets it after the environment half completes, the integrate build
    /// consumes it (hit or miss), and `restore_state` clears it. The reuse
    /// check re-verifies the three inputs the half reads before adopting:
    /// the environment identity, the state vector, and the exterior warm
    /// start the capture's fixed point ran from. A solar override, an
    /// exterior-surface fixed-point update, a restore, a timestep change, or
    /// any schedule/environment identity change between the phases therefore
    /// rebuilds, never reuses.
    env_cache_valid: bool,
    /// The instrument for the environment-half reuse: the number of times
    /// the build's environment half has evaluated (the outdoor, solar,
    /// exterior-solar and exterior-longwave passes). An ordinary
    /// prepare-then-integrate step evaluates it once at the prepare capture
    /// and reuses the capture at integrate; the count witnesses the
    /// deduplication. Read through
    /// [`ThermalSolver::environment_evaluations`].
    environment_evaluations: u64,
    /// The instrument for the lightweight duct-context preview: the number of
    /// successful full prepares (`prepare_inputs_inner` commits) since
    /// construction, counting the dwelling pipeline's committing prepare and
    /// every reconciliation re-prepare. Read through
    /// [`ThermalSolver::full_prepare_calls`].
    full_prepare_calls: u64,
    /// The instrument for the lightweight duct-context preview: the number of
    /// successful [`ThermalSolver::preview_duct_step_context`] calls since
    /// construction. Read through
    /// [`ThermalSolver::preview_duct_context_calls`].
    preview_duct_context_calls: u64,
    /// The natural-ventilation flow [m3/s] the most recent prepare build
    /// solved for the indoor zone, after gating and cap. The dwelling
    /// pipeline reads it after its open-window prepare to decide whether that
    /// solve produced flow worth closing the windows for. Zero until the
    /// first build.
    last_prepared_natural_vent_flow_m3_s: f64,
    /// The live duct airflow context the most recent prepare build produced
    /// for the indoor zone: fan-off infiltration plus the directional
    /// mechanical supply/exhaust baseline. Read by the dwelling pipeline
    /// after every prepare and re-prepare, including idle steps, then pushed
    /// to ducted HVAC equipment. The lightweight preview computes a separate
    /// copy of the same context without a full prepare and delivers it before
    /// the HVAC call decision. Never checkpointed.
    last_prepared_duct_step_context: hares_physics::duct_model::DuctStepContext,
    /// Non-air RC thermal mass nodes with positive capacitance, sorted
    /// ascending by stable [`crate::NodeId`], paired with their immutable
    /// state-vector index. Precomputed once at construction so telemetry
    /// snapshots and observation plans avoid rebuilding sets, hashing, or
    /// sorting per call.
    mass_nodes: Vec<(crate::NodeId, usize)>,
}

/// The environment identity the input-build reuse check re-verifies: every
/// weather scalar, the solar irradiance vec (a solar override changes it),
/// the current time, the schedule row, and the timestep. Exact equality on
/// every field (no hashing, no tolerance): a changed field rebuilds.
///
/// The identity covers what the environment half reads. The half reads no
/// zone state (the interior longwave and the airflow passes read
/// `env.zones`, and those passes re-run every build), so zone state is not
/// part of the identity. Extend it with any weather field the environment
/// half grows a read of.
#[derive(Debug, Clone)]
struct EnvIdentity {
    current_time: chrono::DateTime<chrono::FixedOffset>,
    schedule_row: Option<usize>,
    time_step_secs: f64,
    outdoor_temp_c: f64,
    outdoor_humidity_ratio: f64,
    outdoor_wet_bulb_c: f64,
    outdoor_enthalpy_j_kg: f64,
    wind_speed_m_s: f64,
    wind_dir_deg: f64,
    ground_temp_c: f64,
    sky_temp_c: f64,
    pressure_kpa: f64,
    ghi_w_m2: f64,
    dni_w_m2: f64,
    dhi_w_m2: f64,
    solar_altitude_deg: f64,
    solar_azimuth_deg: f64,
    mains_temp_c: f64,
    rainfall_m: f64,
    ground_albedo: f64,
    ground_t_mean_c: f64,
    ground_t_amplitude_c: f64,
    ground_phase_day: f64,
    day_of_year: f64,
    solar_irradiance: Vec<hares_types::SurfaceIrradiance>,
}

impl EnvIdentity {
    /// Overwrites the identity from `env` in place. The irradiance vec's
    /// allocation is reused (`Vec::clone_from`): no per-step allocation.
    fn capture(&mut self, env: &EnvironmentState) {
        self.current_time = env.current_time;
        self.schedule_row = env.schedule_row;
        self.time_step_secs = env.time_step_secs();
        self.outdoor_temp_c = env.weather.outdoor_temp_c;
        self.outdoor_humidity_ratio = env.weather.outdoor_humidity_ratio;
        self.outdoor_wet_bulb_c = env.weather.outdoor_wet_bulb_c;
        self.outdoor_enthalpy_j_kg = env.weather.outdoor_enthalpy_j_kg;
        self.wind_speed_m_s = env.weather.wind_speed_m_s;
        self.wind_dir_deg = env.weather.wind_dir_deg;
        self.ground_temp_c = env.weather.ground_temp_c;
        self.sky_temp_c = env.weather.sky_temp_c;
        self.pressure_kpa = env.weather.pressure_kpa;
        self.ghi_w_m2 = env.weather.ghi_w_m2;
        self.dni_w_m2 = env.weather.dni_w_m2;
        self.dhi_w_m2 = env.weather.dhi_w_m2;
        self.solar_altitude_deg = env.weather.solar_altitude_deg;
        self.solar_azimuth_deg = env.weather.solar_azimuth_deg;
        self.mains_temp_c = env.weather.mains_temp_c;
        self.rainfall_m = env.weather.rainfall_m;
        self.ground_albedo = env.weather.ground_albedo;
        self.ground_t_mean_c = env.weather.ground_t_mean_c;
        self.ground_t_amplitude_c = env.weather.ground_t_amplitude_c;
        self.ground_phase_day = env.weather.ground_phase_day;
        self.day_of_year = env.weather.day_of_year;
        self.solar_irradiance
            .clone_from(&env.weather.solar_irradiance);
    }

    /// Exact identity match against `env`. Every `f64` field is compared
    /// bitwise through [`f64_cache_eq`] (`-0.0` and `+0.0` never alias; a
    /// `NaN` always misses) and the irradiance vec componentwise through
    /// [`irradiance_bits_eq`].
    fn matches(&self, env: &EnvironmentState) -> bool {
        self.current_time == env.current_time
            && self.schedule_row == env.schedule_row
            && f64_cache_eq(self.time_step_secs, env.time_step_secs())
            && f64_cache_eq(self.outdoor_temp_c, env.weather.outdoor_temp_c)
            && f64_cache_eq(
                self.outdoor_humidity_ratio,
                env.weather.outdoor_humidity_ratio,
            )
            && f64_cache_eq(self.outdoor_wet_bulb_c, env.weather.outdoor_wet_bulb_c)
            && f64_cache_eq(
                self.outdoor_enthalpy_j_kg,
                env.weather.outdoor_enthalpy_j_kg,
            )
            && f64_cache_eq(self.wind_speed_m_s, env.weather.wind_speed_m_s)
            && f64_cache_eq(self.wind_dir_deg, env.weather.wind_dir_deg)
            && f64_cache_eq(self.ground_temp_c, env.weather.ground_temp_c)
            && f64_cache_eq(self.sky_temp_c, env.weather.sky_temp_c)
            && f64_cache_eq(self.pressure_kpa, env.weather.pressure_kpa)
            && f64_cache_eq(self.ghi_w_m2, env.weather.ghi_w_m2)
            && f64_cache_eq(self.dni_w_m2, env.weather.dni_w_m2)
            && f64_cache_eq(self.dhi_w_m2, env.weather.dhi_w_m2)
            && f64_cache_eq(self.solar_altitude_deg, env.weather.solar_altitude_deg)
            && f64_cache_eq(self.solar_azimuth_deg, env.weather.solar_azimuth_deg)
            && f64_cache_eq(self.mains_temp_c, env.weather.mains_temp_c)
            && f64_cache_eq(self.rainfall_m, env.weather.rainfall_m)
            && f64_cache_eq(self.ground_albedo, env.weather.ground_albedo)
            && f64_cache_eq(self.ground_t_mean_c, env.weather.ground_t_mean_c)
            && f64_cache_eq(self.ground_t_amplitude_c, env.weather.ground_t_amplitude_c)
            && f64_cache_eq(self.ground_phase_day, env.weather.ground_phase_day)
            && f64_cache_eq(self.day_of_year, env.weather.day_of_year)
            && irradiance_bits_eq(
                self.solar_irradiance.as_slice(),
                env.weather.solar_irradiance.as_slice(),
            )
    }
}

/// The environment half's captured evaluation (see `ThermalSolver::env_cache`).
/// Every buffer is sized at construction (or on the first capture) and reused
/// in place: no steady-state allocation.
#[derive(Debug, Clone)]
struct EnvInputSnapshot {
    /// The environment identity the capture was built from.
    identity: EnvIdentity,
    /// The state vector at capture time: the exterior fixed point reads it,
    /// so a changed state voids the reuse.
    x: DVector<f64>,
    /// The exterior warm start the capture's fixed-point iteration ran from:
    /// the reuse check requires it unchanged, so an exterior fixed-point
    /// update between the phases rebuilds.
    ext_temps_warm_start: Vec<f64>,
    /// The input vector after the environment half, before the interior
    /// longwave (ScriptF) and port passes.
    env_u: DVector<f64>,
    /// The converged exterior skin temperatures the capture produced: the
    /// adopt path installs them instead of re-running the iteration, so the
    /// warm start the next step reads is the fresh path's exactly.
    ext_temps_fixed_point: Vec<f64>,
    window_solar_injected_w: f64,
    window_through_glass_w: f64,
    opaque_solar_w: f64,
    exterior_lwr_w: f64,
    #[cfg(feature = "observe")]
    skin_solver_iterations: u64,
    #[cfg(feature = "observe")]
    skin_solver_memo_hits: u64,
    #[cfg(feature = "observe")]
    skin_solver_full_bracket_fallbacks: u64,
    #[cfg(feature = "observe")]
    max_skin_bracket_k: f64,
    #[cfg(feature = "observe")]
    max_skin_residual_k: f64,
    #[cfg(any(debug_assertions, feature = "observe_detailed"))]
    ext_surface_diag: Vec<config::ExtSurfaceDiag>,
    #[cfg(any(debug_assertions, feature = "observe_detailed"))]
    window_solar_diag: Vec<config::WindowSolarDiag>,
}

/// Per-component breakdown of zone air sensible contributions.
///
/// Captures both the production path stages (outdoor, solar, LWR, and live
/// exterior convection) and the port contributions split by routing path so
/// the convective, radiant and short-wave attribution is explicit. The
/// zone-air port total equals
/// `convective_direct_w + radiant_to_air_residual_w + shortwave_to_air_w`.
///
/// Energy balance invariant (within floating-point rounding):
/// `after_int_lwr_w + convective_direct_w + radiant_to_air_residual_w +
/// shortwave_to_air_w` equals the total zone air input at the end of the
/// port application sequence.
#[derive(Debug, Clone, Copy)]
pub struct ZoneSensibleBreakdown {
    /// `u[zone_air]` after outdoor temperature inputs (W).
    pub after_outdoor_w: f64,
    /// `u[zone_air]` after window solar inputs (W).
    pub after_window_solar_w: f64,
    /// `u[zone_air]` after exterior solar inputs (W).
    pub after_ext_solar_w: f64,
    /// `u[zone_air]` after exterior LWR and live-convection inputs (W).
    pub after_ext_lwr_w: f64,
    /// `u[zone_air]` after interior LWR inputs (ScriptF) (W).
    pub after_int_lwr_w: f64,
    /// Direct convective gain from equipment sensible ports (W).
    pub convective_direct_w: f64,
    /// Radiant-to-air convective residual after TMULT surface distribution (W).
    ///
    /// Radiant gain × (1 − radiation_frac) for each surface, weighted
    /// by area×emissivity per the EnergyPlus TMULT method.
    pub radiant_to_air_residual_w: f64,
    /// Radiant gain delivered to interior surface RC nodes (W).
    ///
    /// Radiant gain × radiation_frac for each surface.
    pub radiant_to_surfaces_w: f64,
    /// Short-wave gain reaching zone air (W): the part each surface passes
    /// on to the air, plus any the surfaces do not absorb.
    pub shortwave_to_air_w: f64,
    /// Short-wave gain delivered to interior surface RC nodes (W).
    pub shortwave_to_surfaces_w: f64,
}

impl ZoneSensibleBreakdown {
    /// All-zero breakdown (zone index not found).
    fn zeros() -> Self {
        Self {
            after_outdoor_w: 0.0,
            after_window_solar_w: 0.0,
            after_ext_solar_w: 0.0,
            after_ext_lwr_w: 0.0,
            after_int_lwr_w: 0.0,
            convective_direct_w: 0.0,
            radiant_to_air_residual_w: 0.0,
            radiant_to_surfaces_w: 0.0,
            shortwave_to_air_w: 0.0,
            shortwave_to_surfaces_w: 0.0,
        }
    }
}

/// Diagnostic noise floor for the active heating/cooling delivery direction,
/// matching the public loss magnitude floor.
const DUCT_LOSS_DIRECTION_EPSILON_W: f64 = 1.0e-6;

/// The signed `Duct Loss Heat Gain - Indoor (W)` value for the active
/// delivery direction: positive while heating, negative while cooling, and
/// zero when the duct zone adds heat against that direction or no delivery
/// is active. Non-finite inputs propagate unchanged so the diagnostic never
/// masks them as a plausible zero. The physical duct-zone deposit stays in
/// the ports.
fn directional_duct_loss_diagnostic_w(
    duct_zone_deposit_w: f64,
    hvac_heating_w: f64,
    hvac_cooling_w: f64,
) -> f64 {
    if !duct_zone_deposit_w.is_finite()
        || !hvac_heating_w.is_finite()
        || !hvac_cooling_w.is_finite()
    {
        return duct_zone_deposit_w + hvac_heating_w + hvac_cooling_w;
    }
    let heating_active = hvac_heating_w > DUCT_LOSS_DIRECTION_EPSILON_W;
    let cooling_active = (-hvac_cooling_w) > DUCT_LOSS_DIRECTION_EPSILON_W;
    if heating_active && !cooling_active {
        if duct_zone_deposit_w > DUCT_LOSS_DIRECTION_EPSILON_W {
            duct_zone_deposit_w
        } else {
            0.0
        }
    } else if cooling_active && !heating_active {
        if duct_zone_deposit_w < -DUCT_LOSS_DIRECTION_EPSILON_W {
            duct_zone_deposit_w
        } else {
            0.0
        }
    } else {
        0.0
    }
}

impl ThermalSolver {
    pub fn state_vector(&self) -> &[f64] {
        self.x.as_slice()
    }

    /// Clones the solver as an assembly-time reference with `state` in `x`.
    ///
    /// Validates the vector length and every entry before mutating the
    /// clone, so a malformed reference state is rejected without touching
    /// the live solver. Runtime-derived warm starts (exterior-skin and
    /// interior-surface temperatures, previous-zone telemetry), per-step
    /// buffers, coupling lists, Woodbury factorization, airflow/environment
    /// caches, and ideal-capacity tracking reset to their construction-time
    /// values, so design-day autosizing on the clone matches a freshly
    /// assembled solver bitwise regardless of the live run's history.
    pub fn clone_with_state(&self, state: &[f64]) -> Result<Self> {
        if state.len() != self.x.len() {
            return Err(ThermalSolverError::InvalidStateVector(format!(
                "length {} does not match the solver state dimension {}",
                state.len(),
                self.x.len()
            )));
        }
        if let Some((index, value)) = state
            .iter()
            .enumerate()
            .find(|(_, value)| !value.is_finite())
        {
            return Err(ThermalSolverError::InvalidStateVector(format!(
                "entry {index} is not finite ({value})"
            )));
        }
        let mut clone = self.clone();
        clone.x.copy_from_slice(state);
        clone.reset_to_initial_reference();
        Ok(clone)
    }

    /// Resets every runtime-derived warm start, per-step buffer, coupling
    /// cache, and solve-tracking field to its construction-time value. The
    /// state vector `x` is left to the caller.
    fn reset_to_initial_reference(&mut self) {
        self.exterior_surface_temps
            .clone_from(&self.initial_exterior_surface_temps);
        for (live, initial) in self
            .interior_surface_temps
            .iter_mut()
            .zip(&self.initial_interior_surface_temps)
        {
            live.clone_from(initial);
        }
        for (live, initial) in self
            .interior_surface_prev_temps
            .iter_mut()
            .zip(&self.initial_interior_surface_prev_temps)
        {
            live.clone_from(initial);
        }
        self.prev_zone_temps_c
            .clone_from(&self.initial_prev_zone_temps_c);
        self.last_u.fill(0.0);
        self.floor_buoyancy_pre_u.fill(0.0);
        self.raw_coupling_buf.clear();
        self.coupling_buf.clear();
        self.last_coupling.clear();
        self.diag_coupling_buf.clear();
        self.legacy_coupling_buf.clear();
        if let Some(diag) = &mut self.last_diag_coupling {
            diag.clear();
        }
        self.lwr_coupling_buf.clear();
        self.window_live_delta_ua_buf.clear();
        self.window_diagnostic_residual_w.fill(0.0);
        self.skin_damping_buf.clear();
        self.infiltration_buf.clear();
        self.last_prepared_air_density_kg_m3 = None;
        self.active_flow_model = None;
        self.coupling_is_inert = false;
        self.coupling_inputs_reusable = false;
        self.invalidate_woodbury_factorization();
        self.invalidate_shared_prefix();
        self.env_cache_valid = false;
        self.airflow_cache.invalidate();
        for prep in &mut self.prepared_exterior_surfaces {
            prep.clear_memo();
        }
        self.input_phase = ThermalInputPhase::Unprepared;
        self.non_hvac_zone_input_w.clear();
        self.non_port_zone_input_w.clear();
        self.non_port_zone_input_buf.clear();
        self.non_hvac_port_input_w.fill(0.0);
        self.non_hvac_port_input_buf.fill(0.0);
        self.prepared_non_hvac_port_sources.clear();
        self.late_non_hvac_port_input_delta.fill(0.0);
        self.ideal_background_buf.fill(0.0);
        self.ideal_capacity_failure_counts.clear();
        self.last_good_capacity_w.clear();
        self.ideal_capacity_degraded_zones.clear();
        self.ideal_capacity_degraded_warned_zones.clear();
        self.ideal_capacity_warned_zones.clear();
        self.lwr_linearised_warned_zones.clear();
        #[cfg(any(test, feature = "profiling"))]
        {
            self.ideal_capacity_counters = IdealCapacityCounters::default();
        }
        self.last_prepared_natural_vent_flow_m3_s = 0.0;
        self.last_prepared_duct_step_context =
            hares_physics::duct_model::DuctStepContext::default();
        self.reset_doorway_mixing_state();
    }

    /// The non-air RC thermal mass node ids this solver's state vector
    /// carries, sorted ascending: the wall, floor, roof and interior-mass
    /// nodes with positive capacitance, keyed by the solver's stable
    /// [`crate::NodeId`]. Zone air nodes and zero-capacitance surface
    /// nodes are excluded, so the observation vocabulary's
    /// `mass_node_temp[...]` channels read genuine thermal mass rather than
    /// the air state the zone channels already expose.
    #[must_use]
    pub fn mass_node_ids(&self) -> Vec<crate::NodeId> {
        self.mass_nodes.iter().map(|&(id, _)| id).collect()
    }

    /// The precomputed non-air RC thermal mass nodes as `(NodeId, state_idx)`
    /// pairs sorted ascending by [`crate::NodeId`].
    #[must_use]
    pub fn mass_nodes(&self) -> &[(crate::NodeId, usize)] {
        &self.mass_nodes
    }

    /// Current temperatures (C) of every non-air RC thermal mass node in
    /// ascending [`crate::NodeId`] order, reading the precomputed state
    /// indices directly without hashing or sorting.
    #[must_use]
    pub fn mass_node_temperatures(&self) -> Vec<(crate::NodeId, f64)> {
        let state = self.x.as_slice();
        let mut out = Vec::with_capacity(self.mass_nodes.len());
        for &(id, idx) in &self.mass_nodes {
            if let Some(&temp_c) = state.get(idx) {
                out.push((id, temp_c));
            }
        }
        out
    }

    /// The temperature of one RC thermal mass node by its stable
    /// [`crate::NodeId`], or `None` when the id names no node of this
    /// solver's state vector. Reads the state row the wiring precomputed,
    /// so the live observation executor resolves a planned node without
    /// sorting or allocating.
    #[must_use]
    pub fn node_temperature(&self, id: crate::NodeId) -> Option<f64> {
        self.wiring
            .node_index
            .get(&id)
            .and_then(|&idx| self.x.get(idx))
            .copied()
    }

    /// Returns current zone temperatures [°C] derived from the state vector,
    /// using the `zone_state_indices` wiring (zone air is a state node).
    pub fn zone_temperatures_c(&self) -> Vec<(ZoneId, f64)> {
        self.wiring
            .zone_state_indices
            .iter()
            .map(|(&zone_id, &state_idx)| {
                let temp = if state_idx < self.x.len() {
                    self.x[state_idx]
                } else {
                    f64::NAN
                };
                (zone_id, temp)
            })
            .collect()
    }

    pub fn config(&self) -> &ThermalSolverConfig {
        &self.config
    }

    /// The step's active model: the scheduled flow's variant when the step's
    /// schedule read matched one, the base model otherwise. Every path that
    /// steps the state or solves the ideal capacity against the step must use
    /// this model, so the operator the ideal solve predicts is the operator
    /// the step applies.
    ///
    /// Usable only where the borrow ends before a `&mut self` field access;
    /// the step and solve sites bind the match locally instead so the field
    /// borrows stay disjoint from the scratch buffers.
    #[cfg(test)]
    fn model_for_step(&self) -> &StateSpaceModel {
        match self.active_flow_model {
            Some(idx) => {
                let v = &self.config.ventilation.flow_models;
                &v[idx].model
            }
            None => &self.model,
        }
    }

    /// The active model variant's precomputed [`ZoneExchangeRow`]: the base
    /// model's row when no variant is active, else the selected variant's.
    #[cfg(test)]
    fn active_zone_exchange_row(&self) -> &ZoneExchangeRow {
        let rows = match self.active_flow_model {
            Some(idx) => &self.zone_exchange_rows[idx + 1],
            None => &self.zone_exchange_rows[0],
        };
        rows.iter()
            .find(|(zone, _)| *zone == self.config.indoor_zone_id)
            .map(|(_, row)| row)
            .expect("the indoor zone exchange row is precomputed at construction")
    }

    /// The active variant's nominal forced conductance [W/K], `None` when the
    /// base model governs (the whole airflow conductance rides the coupling).
    fn active_forced_conductance_w_k(&self) -> Option<f64> {
        self.active_flow_model
            .map(|idx| self.config.ventilation.flow_models[idx].forced_conductance_w_k)
    }

    /// Selects the step's model variant from the indoor zone's scheduled flow.
    /// The schedule read is the same one the coupling consumed, so a declared
    /// column's non-zero value always names a variant the builder built;
    /// a value without one is a typed error, never a silent base-model step.
    fn select_flow_model(
        &mut self,
        scheduled_flow_m3_s: Option<f64>,
    ) -> std::result::Result<(), HaresError> {
        self.active_flow_model = match scheduled_flow_m3_s {
            Some(flow) if flow != 0.0 => {
                let idx = self
                    .config
                    .ventilation
                    .flow_models
                    .iter()
                    .position(|v| v.flow_m3_s.to_bits() == flow.to_bits());
                match idx {
                    Some(idx) => Some(idx),
                    None => {
                        // Name the read and the built keys: the operator sees
                        // which schedule value has no model and what the
                        // solver actually discretized, not just that the step
                        // failed.
                        let built = if self.config.ventilation.flow_models.is_empty() {
                            "none".to_string()
                        } else {
                            self.config
                                .ventilation
                                .flow_models
                                .iter()
                                .map(|variant| format!("{}", variant.flow_m3_s))
                                .collect::<Vec<_>>()
                                .join(", ")
                        };
                        return Err(HaresError::Envelope(format!(
                            "scheduled ventilation flow {flow} m3/s has no discretized \
                             model variant: the variants the solver was built with are \
                             [{built}] m3/s (the flow schedule's distinct values must be \
                             exactly those)"
                        )));
                    }
                }
            }
            _ => None,
        };
        Ok(())
    }

    /// Atomically installs a candidate ventilation physics tuple. The
    /// scheduled-flow variants stay on their recovery-independent
    /// discretization; the affected couplings are rebuilt in place from the
    /// retained airflow density with zero steady-state allocation.
    fn set_ventilation_physics(
        &mut self,
        balanced: bool,
        direction: hares_physics::duct_model::MechanicalVentilationDirection,
        sensible: f64,
        latent: f64,
    ) -> Result<()> {
        snapshot::validate_recovery_efficiencies(sensible, latent)?;
        let unchanged = self.config.ventilation.balanced == balanced
            && self.config.ventilation.mechanical_direction == direction
            && self
                .config
                .ventilation
                .sensible_recovery_efficiency
                .to_bits()
                == sensible.to_bits()
            && self.config.ventilation.latent_recovery_efficiency.to_bits() == latent.to_bits();
        if unchanged {
            return Ok(());
        }
        let old_balanced = self.config.ventilation.balanced;
        let old_direction = self.config.ventilation.mechanical_direction;
        let old_sensible = self.config.ventilation.sensible_recovery_efficiency;
        let old_latent = self.config.ventilation.latent_recovery_efficiency;
        self.config.ventilation.balanced = balanced;
        self.config.ventilation.mechanical_direction = direction;
        self.config.ventilation.sensible_recovery_efficiency = sensible;
        self.config.ventilation.latent_recovery_efficiency = latent;
        if !self.infiltration_buf.is_empty()
            && let Some(rho) = self.last_prepared_air_density_kg_m3
        {
            for inf in &mut self.infiltration_buf {
                infiltration::recompute_sensible_airflow_conductances(
                    inf,
                    rho,
                    balanced,
                    sensible,
                    self.config.ventilation.scheduled_combination,
                );
            }
            if let Err(err) = self.build_coupling() {
                self.config.ventilation.balanced = old_balanced;
                self.config.ventilation.mechanical_direction = old_direction;
                self.config.ventilation.sensible_recovery_efficiency = old_sensible;
                self.config.ventilation.latent_recovery_efficiency = old_latent;
                for inf in &mut self.infiltration_buf {
                    infiltration::recompute_sensible_airflow_conductances(
                        inf,
                        rho,
                        old_balanced,
                        old_sensible,
                        self.config.ventilation.scheduled_combination,
                    );
                }
                self.coupling_buf.clone_from(&self.last_coupling);
                return Err(ThermalSolverError::Configuration(format!(
                    "ventilation recovery update coupling rebuild failed: {err}"
                )));
            }
            self.last_coupling.clone_from(&self.coupling_buf);
        }
        self.invalidate_shared_prefix();
        self.invalidate_doorway_operator();
        self.airflow_cache.invalidate();
        Ok(())
    }

    /// Sets the mechanical ventilation recovery effectiveness the next step
    /// reads (the ventilation equipment's effective values after bypass and
    /// defrost). Scheduled-flow variants stay on their recovery-independent
    /// discretization and the recovery offset rides the full-column coupling;
    /// this is part of [`ThermalSnapshot`].
    pub fn set_ventilation_recovery(&mut self, sensible: f64, latent: f64) -> Result<()> {
        let balanced = self.config.ventilation.balanced;
        let direction = self.config.ventilation.mechanical_direction;
        self.set_ventilation_physics(balanced, direction, sensible, latent)
    }

    /// Validates a candidate ventilation roster update without mutating the
    /// solver. The validation order is the primary flow, then each zone flow
    /// in zone order, then the recovery efficiencies.
    ///
    /// # Errors
    ///
    /// The same flow, zone-wiring, direct-coupling, and recovery errors the
    /// individual setters return.
    pub fn validate_ventilation_roster(&self, update: &VentilationRosterUpdate) -> Result<()> {
        self.validate_ventilation_primary_flow(update.primary_flow_m3_s)?;
        for (&zone, &flow) in &update.zone_flows_m3_s {
            self.validate_ventilation_zone_flow(zone, flow)?;
        }
        snapshot::validate_recovery_efficiencies(
            update.sensible_recovery_efficiency,
            update.latent_recovery_efficiency,
        )
    }

    /// Installs a ventilation roster update in place, preserving retained
    /// scratch capacities and the last committed step coupling. Validation
    /// runs before any mutation, so a rejection leaves the solver unchanged.
    /// The next [`Self::prepare_inputs`] rebuilds the coupling operator from
    /// the new roster; callers must prepare before an ideal-capacity solve or
    /// integrate.
    ///
    /// # Errors
    ///
    /// [`ThermalSolverError`] from [`Self::validate_ventilation_roster`].
    pub fn apply_ventilation_roster(&mut self, update: VentilationRosterUpdate) -> Result<()> {
        self.apply_ventilation_roster_ref(&update)
    }

    /// Installs a borrowed ventilation roster update in place, preserving
    /// retained scratch capacities and the last committed step coupling.
    /// Validation runs before any mutation, so a rejection leaves the solver
    /// unchanged. Callers holding the roster elsewhere avoid cloning its map.
    ///
    /// # Errors
    ///
    /// [`ThermalSolverError`] from [`Self::validate_ventilation_roster`].
    pub fn apply_ventilation_roster_ref(&mut self, update: &VentilationRosterUpdate) -> Result<()> {
        self.validate_ventilation_roster(update)?;
        self.config.ventilation.balanced = update.balanced;
        self.config.ventilation.mechanical_direction = update.direction;
        self.config.ventilation.sensible_recovery_efficiency = update.sensible_recovery_efficiency;
        self.config.ventilation.latent_recovery_efficiency = update.latent_recovery_efficiency;
        self.config.ventilation_flow_m3_s = update.primary_flow_m3_s;
        self.config.ventilation.zone_flow_m3_s.clear();
        self.config.ventilation.zone_flow_m3_s.extend(
            update
                .zone_flows_m3_s
                .iter()
                .map(|(&zone, &flow)| (zone, flow)),
        );
        self.airflow_cache.ensure_capacities(
            self.zone_temps_buf.len(),
            self.config.ventilation.zone_flow_m3_s.len(),
            self.config.ventilation.zone_flow_schedule_cols.len(),
        );
        self.last_prepared_air_density_kg_m3 = None;
        self.infiltration_buf.clear();
        self.coupling_buf.clear();
        self.coupling_is_inert = false;
        self.coupling_inputs_reusable = false;
        self.invalidate_woodbury_factorization();
        self.invalidate_shared_prefix();
        self.invalidate_doorway_operator();
        self.airflow_cache.invalidate();
        Ok(())
    }

    /// Validates the primary-zone forced flow against the flow domain and,
    /// when positive, the direct-coupling site.
    fn validate_ventilation_primary_flow(&self, flow_m3_s: f64) -> Result<()> {
        if !flow_m3_s.is_finite() || flow_m3_s < 0.0 {
            return Err(ThermalSolverError::InvalidVentilationFlow { value: flow_m3_s });
        }
        if flow_m3_s > 0.0 {
            let zone = self.config.indoor_zone_id;
            if let (Some(&state_idx), Some(&input_idx)) = (
                self.wiring.zone_state_indices.get(&zone),
                self.wiring.zone_sensible_input_indices.get(&zone),
            ) {
                validate_direct_coupling_site(&self.model, state_idx, input_idx, || {
                    format!("zone {zone:?}")
                })?;
            }
        }
        Ok(())
    }

    /// Validates one non-primary zone's forced flow: the flow domain, the
    /// zone's wiring, and (when positive) its direct-coupling site.
    fn validate_ventilation_zone_flow(&self, zone: ZoneId, flow_m3_s: f64) -> Result<()> {
        if !flow_m3_s.is_finite() || flow_m3_s < 0.0 {
            return Err(ThermalSolverError::InvalidVentilationFlow { value: flow_m3_s });
        }
        let (Some(&state_idx), Some(&input_idx)) = (
            self.wiring.zone_state_indices.get(&zone),
            self.wiring.zone_sensible_input_indices.get(&zone),
        ) else {
            return Err(ThermalSolverError::Configuration(format!(
                "ventilation flow names zone {zone:?}, which is not wired into the thermal solver"
            )));
        };
        if flow_m3_s > 0.0 {
            validate_direct_coupling_site(&self.model, state_idx, input_idx, || {
                format!("zone {zone:?}")
            })?;
        }
        Ok(())
    }

    /// Sets the mechanical ventilation forced flow (m^3/s) the next step's
    /// infiltration/ventilation coupling reads: the ventilation equipment's
    /// effective flow (the rated flow times the schedule fraction, zero
    /// when the fan is stopped), so the envelope's ventilation load, the
    /// fan energy and the equipment's reported flow move together. Alongside
    /// [`ThermalSolver::set_ventilation_recovery`] and
    /// [`ThermalSolver::replace_ventilation_roster`] (which atomically updates
    /// shared balance, direction, recovery, and per-zone flows), this is one
    /// of the runtime configuration hooks; the forced flow is part of
    /// [`ThermalSnapshot`]. A flow the equipment's own schedule column
    /// governs (the config's `flow_schedule_col`) still takes the column's
    /// value per step: the hook feeds the constant-flow path.
    ///
    /// # Errors
    ///
    /// A flow that is not finite and non-negative, or a positive flow whose
    /// zone-sensible column is not a direct injection into the zone air node.
    pub fn set_ventilation_flow(&mut self, flow_m3_s: f64) -> Result<()> {
        self.validate_ventilation_primary_flow(flow_m3_s)?;
        self.config.ventilation_flow_m3_s = flow_m3_s;
        Ok(())
    }

    /// Sets the mechanical ventilation forced flow (m3/s) for one non-primary
    /// zone, the per-zone companion to [`Self::set_ventilation_flow`]. The
    /// next step's infiltration coupling reads this zone's entry instead of
    /// the zero fallback, while the primary zone keeps the scalar path.
    ///
    /// # Errors
    ///
    /// A flow that is not finite and non-negative, a zone that is not wired
    /// into the solver, or a positive flow whose zone-sensible column is not a
    /// direct injection into that zone's air node.
    pub fn set_ventilation_flow_for_zone(&mut self, zone: ZoneId, flow_m3_s: f64) -> Result<()> {
        self.validate_ventilation_zone_flow(zone, flow_m3_s)?;
        self.config
            .ventilation
            .zone_flow_m3_s
            .insert(zone, flow_m3_s);
        Ok(())
    }

    /// Atomically replaces the equipment-driven ventilation roster state.
    /// This is the live add/remove/replace companion to construction-time
    /// assembly: shared balance/direction/recovery, primary flow, and every
    /// secondary-zone flow change together, so a departed fan cannot leave
    /// stale flow behind. Scheduled flow columns remain authoritative.
    ///
    /// The update is deferred in place: validation runs first against the
    /// unchanged solver, and the next [`Self::prepare_inputs`] rebuilds the
    /// coupling operator.
    ///
    /// # Errors
    ///
    /// Applies the same flow, recovery, zone-wiring, and direct-coupling
    /// validation as the individual setters. Rejection leaves `self`
    /// unchanged.
    pub fn replace_ventilation_roster(
        &mut self,
        balanced: bool,
        direction: hares_physics::duct_model::MechanicalVentilationDirection,
        sensible: f64,
        latent: f64,
        primary_flow_m3_s: f64,
        zone_flows_m3_s: &BTreeMap<ZoneId, f64>,
    ) -> Result<()> {
        let update = VentilationRosterUpdate {
            balanced,
            direction,
            sensible_recovery_efficiency: sensible,
            latent_recovery_efficiency: latent,
            primary_flow_m3_s,
            zone_flows_m3_s: zone_flows_m3_s.clone(),
        };
        self.apply_ventilation_roster(update)
    }

    /// The runtime operable-window opening-fraction override, or `None` when
    /// the configured policy governs.
    #[must_use]
    pub fn natural_ventilation_open_fraction_override(&self) -> Option<f64> {
        self.natural_ventilation_open_fraction_override
    }

    /// Sets (or clears, with `None`) the runtime operable-window
    /// opening-fraction override. A value must be finite and in `[0, 1]`;
    /// `-0.0` canonicalizes to `+0.0`.
    ///
    /// While set, the override replaces the policy's configured opening
    /// fraction and skips the stateless schedule read; `NoVent`, an
    /// always-unavailable period, the outdoor cutoffs, the `AutomaticComfort`
    /// gate and adjustment, the HVAC interlock, and `max_ach` remain
    /// authoritative. It is latched persistent state, part of
    /// [`ThermalSnapshot`].
    ///
    /// # Errors
    ///
    /// [`ThermalSolverError::InvalidOpenFractionOverride`] when `Some(f)` is
    /// not finite or lies outside `[0, 1]`.
    pub fn set_natural_ventilation_open_fraction_override(
        &mut self,
        override_fraction: Option<f64>,
    ) -> Result<()> {
        self.natural_ventilation_open_fraction_override =
            snapshot::validate_open_fraction_override(override_fraction)?;
        Ok(())
    }

    /// Accumulated ideal-capacity work counters. Available only to unit tests
    /// and `profiling` builds; the default release layout carries no counters.
    #[cfg(any(test, feature = "profiling"))]
    #[must_use]
    pub fn ideal_capacity_counters(&self) -> IdealCapacityCounters {
        self.ideal_capacity_counters
    }

    /// Returns true when the zone's most recent `solve_ideal_capacity_for_target`
    /// call returned a degraded fallback (last-good capacity after consecutive
    /// solver failures exceeded the threshold). False otherwise.
    ///
    /// This is a step-local flag — it is cleared at the start of each
    /// `prepare_inputs` call.
    pub fn zone_capacity_degraded(&self, zone: ZoneId) -> bool {
        self.ideal_capacity_degraded_zones.contains(&zone)
    }

    /// Returns true when an `error!` log has already been emitted for this
    /// zone's current degradation run. Used to guard against log flood when
    /// a zone remains stuck in the degraded fallback path.
    pub fn zone_capacity_degraded_warned(&self, zone: ZoneId) -> bool {
        self.ideal_capacity_degraded_warned_zones.contains(&zone)
    }

    /// Per-component envelope gains from the most recent `resolve()` call.
    pub fn component_gains(&self) -> &EnvelopeComponentGains {
        &self.component_gains
    }

    /// The most recent committed non-HVAC convective share of the sensible
    /// input column (W) per zone: the port accumulation's total less the HVAC
    /// categories. Retained for legacy `ThermalSnapshot` schema compatibility
    /// and round-tripped through snapshots; built-in HVAC no longer consumes
    /// it. The ideal-capacity solve uses the prepare build's non-HVAC port
    /// input vector plus the previous integrate's full-column late-arrival
    /// delta, before handing the HVAC share to the dispatcher.
    #[must_use]
    pub fn non_hvac_zone_inputs(&self) -> &HashMap<ZoneId, f64> {
        &self.non_hvac_zone_input_w
    }

    /// Full-system stored energy rate from the most recent `resolve()` call (W).
    ///
    /// Computes Σ C_i × (T_next_i − T_prev_i) / dt across ALL thermal state nodes
    /// (zone air + wall-mass nodes).  This accounts for energy stored in every
    /// thermal capacitance in the RC network, unlike the per-zone residual which
    /// is zone-air-only and excludes wall-mass redistribution.
    ///
    /// At steady state this approaches zero; positive values indicate net energy
    /// storage (heating up), negative values indicate net energy release (cooling).
    pub fn full_system_stored_energy_w(&self) -> f64 {
        self.full_system_stored_energy_w
    }

    /// Per-zone energy balance residuals from the most recent `resolve()` call (W).
    ///
    /// Returns a map from zone ID to the zone-air-only residual:
    /// `|C_zone × ΔT_zone / dt − q_port_sensible|` where q_port_sensible is the
    /// total sensible heat injected into the zone air node.
    ///
    /// For single-node models (no wall-mass nodes) the residual is near-zero
    /// (within floating-point tolerance).  For multi-node RC models, wall-mass
    /// energy redistribution can produce residuals of several kW during
    /// transient conditions — this is expected physical behaviour, not a solver
    /// defect.
    pub fn energy_balance_residuals(&self) -> &HashMap<ZoneId, f64> {
        &self.energy_balance_residuals
    }

    /// Per-zone signed stored-energy rate of each zone's AIR node (W) from the
    /// most recent `resolve()` call: `C_zone × (T_next − T_prev) / dt`, positive
    /// when the zone air stores heat. Wall and mass nodes are not part of any
    /// zone's entry: they are shared across zones through the A-matrix, so the
    /// full-system storage stays the domain of `thermal_balance_terms`. Consumed
    /// by the dwelling's run-level energy-closure accumulation.
    pub fn zone_air_stored_w(&self) -> &HashMap<ZoneId, f64> {
        &self.zone_air_stored_w
    }

    /// Thermal balance terms for the invariant check, populated by the most
    /// recent `resolve()` call.
    ///
    /// Returns `(q_gains_slice, delta_e_storage_w, q_loss_w)` where:
    /// - `q_gains_slice`: external energy injections computed from B_c × u
    ///   weighted by node capacitance (W),
    /// - `delta_e_storage_w`: full-system stored energy rate
    ///   Σ C_i × (T_next_i − T_prev_i) / dt (W),
    /// - `q_loss_w`: total envelope conduction to outdoor/ground derived from
    ///   A_c × x weighted by capacitance (W), positive when heat leaves.
    ///
    /// These are computed independently inside `integrate_inner` using the
    /// continuous-time state-space matrices, the input vector `u`, and the
    /// state vectors before and after the ZOH integration.
    pub fn thermal_balance_terms(&self) -> (&[f64], f64, f64) {
        (
            &self.thermal_balance_q_gains,
            self.full_system_stored_energy_w,
            self.thermal_balance_q_loss,
        )
    }

    /// The network solve's receipt of the thermal ports' delivery, in W,
    /// from the most recent `integrate`: the port-only input vector's
    /// capacitance-weighted account through the same operator the balance
    /// block applies to the full input vector (the discrete `B_d` when the
    /// step is uncoupled, the full-column Woodbury response when it carries
    /// column couplings, or the legacy diagonal response under
    /// `PerStepTarp`). With floor buoyancy, the port vector is the full corrected
    /// input minus an independently projected environment-only input, so the
    /// operator's linearity still splits the production gains term into the
    /// ports' receipt and the boundary and weather columns' share. This is the network's own
    /// account of the joules the ports metered: the meter-versus-network
    /// reconciliation compares the ports' meters against it directly. Test
    /// and debug builds only (the field does not exist in release).
    #[cfg(any(test, debug_assertions))]
    #[must_use]
    pub fn port_receipt_w(&self) -> f64 {
        self.port_receipt_w
    }

    /// The receipt's uncoupled `B_d` account, in W, from the most recent
    /// `integrate`: the port-only input vector's capacitance-weighted response
    /// without coupling damping. Test and debug builds only.
    #[cfg(any(test, debug_assertions))]
    #[must_use]
    pub fn port_receipt_uncoupled_w(&self) -> f64 {
        self.port_receipt_uncoupled_w
    }

    /// The receipt's explained gap, in W, from the most recent
    /// `integrate`: the port input total minus the receipt, the within-step
    /// conduction the applied input response carries, plus the short-wave
    /// pass's glazing back-out (the visible gain's re-transmitted share
    /// that never enters `u`). A port joule's response is its stored share
    /// plus the conduction it drives to the boundary within the step (the
    /// boundary temperatures are input columns, so the state matrix's
    /// columns do not sum to zero through the capacitances, which makes an
    /// uncoupled column's storage share the `(1 - e^{-x})/x` shape below
    /// unity; a coupled step damps it further through its coupling response);
    /// the two
    /// parts together are the exact difference between the meters and the
    /// receipt. A dropped injection is not a glazing loss
    /// and stays in the residual the reconciliation pins to zero, leaving
    /// no room for it to hide inside a tolerance. Test and debug builds
    /// only.
    #[cfg(any(test, debug_assertions))]
    #[must_use]
    pub fn port_receipt_gap_w(&self) -> f64 {
        self.port_receipt_gap_w
    }

    /// Number of configured boundary diagnostic entries.
    pub fn boundary_diagnostics_count(&self) -> usize {
        self.config.boundary_diagnostics.len()
    }

    pub fn model_dims(&self) -> (usize, usize, usize) {
        (
            self.model.state_dim(),
            self.model.input_dim(),
            self.model.output_dim(),
        )
    }

    /// Returns diagnostic information about the B_d (discrete input matrix) for the
    /// zone air state row and sensible input column. Used for physics debugging only.
    pub fn b_d_zone_sensible_debug(&self) -> Option<(usize, usize, f64, &[f64])> {
        let zone_id = self.config.indoor_zone_id;
        let state_row = *self.wiring.zone_state_indices.get(&zone_id)?;
        let input_col = *self.wiring.zone_sensible_input_indices.get(&zone_id)?;
        let b_d_entry = self.model.b_eff()[(state_row, input_col)];
        Some((state_row, input_col, b_d_entry, self.x.as_slice()))
    }

    /// Returns the full B_d row for the zone air state for debugging.
    pub fn b_d_zone_row_debug(&self) -> Option<Vec<f64>> {
        let zone_id = self.config.indoor_zone_id;
        let state_row = *self.wiring.zone_state_indices.get(&zone_id)?;
        Some(self.model.b_eff().row(state_row).iter().copied().collect())
    }

    /// Returns the continuous B_c row for the zone air state for debugging.
    /// Unlike B_d, this excludes within-step conduction between input sites,
    /// so a nonzero surface entry means direct zone-air injection.
    pub fn b_c_zone_row_debug(&self) -> Option<Vec<f64>> {
        let zone_id = self.config.indoor_zone_id;
        let state_row = *self.wiring.zone_state_indices.get(&zone_id)?;
        Some(self.model.b_c()?.row(state_row).iter().copied().collect())
    }

    /// Returns the full A_d row for the zone air state for debugging.
    pub fn a_d_zone_row_debug(&self) -> Option<Vec<f64>> {
        let zone_id = self.config.indoor_zone_id;
        let state_row = *self.wiring.zone_state_indices.get(&zone_id)?;
        Some(self.model.n_mat().row(state_row).iter().copied().collect())
    }

    /// Returns wiring indices for zone air for debugging.
    pub fn zone_wiring_debug(&self) -> (usize, usize, usize) {
        let zone_id = self.config.indoor_zone_id;
        let state_row = self
            .wiring
            .zone_state_indices
            .get(&zone_id)
            .copied()
            .unwrap_or(0);
        let sensible_col = self
            .wiring
            .zone_sensible_input_indices
            .get(&zone_id)
            .copied()
            .unwrap_or(0);
        let outdoor_col = self
            .wiring
            .outdoor_temp_input_indices
            .first()
            .copied()
            .unwrap_or(0);
        (state_row, sensible_col, outdoor_col)
    }

    /// Returns the last_u vector (input vector from the most recently completed step).
    pub fn last_u_debug(&self) -> &[f64] {
        self.last_u.as_slice()
    }

    /// Returns interior LWR zone surface info for debugging solar/LWR distribution.
    /// Returns (area_m2, solar_absorptance, radiation_frac, is_floor, input_index, driving_temp_is_some) per surface.
    pub fn interior_surface_info_debug(&self) -> Vec<(f64, f64, f64, bool, usize, bool)> {
        self.config
            .interior_lwr_zones
            .first()
            .map(|z| {
                z.surfaces
                    .iter()
                    .map(|s| {
                        (
                            s.area_m2,
                            s.solar_absorptance,
                            s.radiation_frac,
                            s.is_floor,
                            s.input_index,
                            s.driving_temp.is_some(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Returns the per-component breakdown of `u[zone_sensible]` for debugging.
    ///
    /// Applies both sensible and radiant port inputs in the same sequence as
    /// the production path (`build_input_vector`), so the reported zone-air
    /// contribution includes the convective residual from radiant distribution.
    ///
    /// Radiant gains are distributed to interior surfaces using TMULT
    /// area×emissivity weighting; the fraction not absorbed by surfaces
    /// (`1 − radiation_frac`) returns to the zone air as a convective
    /// residual.
    pub fn zone_sensible_breakdown_debug(
        &mut self,
        ports: &hares_types::PortSlots,
        env: &hares_types::EnvironmentState,
    ) -> std::result::Result<ZoneSensibleBreakdown, HaresError> {
        let n = self.model.input_dim();
        let mut u = DVector::zeros(n);
        let zone_id = self.config.indoor_zone_id;
        let Some(&z_idx) = self.wiring.zone_sensible_input_indices.get(&zone_id) else {
            return Ok(ZoneSensibleBreakdown::zeros());
        };
        self.apply_outdoor_inputs(&mut u, env)?;
        self.refresh_solar_slot_map(env);
        let after_outdoor = u[z_idx];
        self.apply_solar_inputs(&mut u, env);
        let after_window_solar = u[z_idx];
        self.apply_exterior_solar_inputs(&mut u, env);
        let after_ext_solar = u[z_idx];
        self.apply_exterior_longwave_inputs_iterative(&mut u, env)?;
        let after_ext_lwr = u[z_idx];
        // Interior LWR: ScriptF iterative injection only when not using
        // StarMesh (star-mesh bakes radiation conductances into the A-matrix
        // at construction time, so no per-timestep injection is needed).
        if self.config.interior_lwr_method == crate::boundary_rc::InteriorLwrMethod::ScriptF {
            self.apply_interior_longwave_inputs(&mut u, env)?;
        }
        let after_int_lwr = u[z_idx];

        // Port inputs in production sequence: sensible first, then radiant.
        // Track the delta at the zone air index to split convective direct
        // from the radiant-to-air convective residual.
        self.apply_port_convective_inputs(&mut u, ports);
        let after_convective = u[z_idx];
        let convective_direct_w = after_convective - after_int_lwr;

        self.apply_port_radiant_inputs(&mut u, ports);
        let after_radiant = u[z_idx];
        let radiant_to_air_residual_w = after_radiant - after_convective;

        let total_radiant_w: f64 = ports.thermal.iter().map(|t| t.radiant_gain_w).sum();
        let radiant_to_surfaces_w = (total_radiant_w - radiant_to_air_residual_w).max(0.0);

        let shortwave_is_winter = resnet_is_winter(env.current_time.month());
        self.apply_port_shortwave_inputs(&mut u, ports, shortwave_is_winter);
        let shortwave_to_air_w = u[z_idx] - after_radiant;
        let total_shortwave_w: f64 = ports.thermal.iter().map(|t| t.shortwave_gain_w).sum();
        let shortwave_to_surfaces_w = (total_shortwave_w - shortwave_to_air_w).max(0.0);

        Ok(ZoneSensibleBreakdown {
            after_outdoor_w: after_outdoor,
            after_window_solar_w: after_window_solar,
            after_ext_solar_w: after_ext_solar,
            after_ext_lwr_w: after_ext_lwr,
            after_int_lwr_w: after_int_lwr,
            convective_direct_w,
            radiant_to_air_residual_w,
            radiant_to_surfaces_w,
            shortwave_to_air_w,
            shortwave_to_surfaces_w,
        })
    }

    pub fn new(
        model: StateSpaceModel,
        wiring: StateSpaceWiring,
        config: ThermalSolverConfig,
        dt_s: f64,
        env: &EnvironmentState,
        indoor_temp_c: f64,
    ) -> Result<Self> {
        Self::new_with_conditioned_zone_filter(
            model,
            wiring,
            config,
            dt_s,
            env,
            indoor_temp_c,
            None,
        )
    }

    /// Constructs the solver while pinning every conditioned zone in
    /// `conditioned_zone_ids` to its own initial environment temperature in
    /// the steady-state initial solve, and restricting the legacy aggregate
    /// envelope sums to those conditioned zones. An empty slice excludes
    /// every zone from the legacy aggregate sums for an all-floating model.
    /// [`Self::new`] is the single-zone wrapper that pins only the legacy
    /// primary zone and keeps all-zone aggregate sums.
    pub fn new_with_conditioned_zones(
        model: StateSpaceModel,
        wiring: StateSpaceWiring,
        config: ThermalSolverConfig,
        dt_s: f64,
        env: &EnvironmentState,
        indoor_temp_c: f64,
        conditioned_zone_ids: &[ZoneId],
    ) -> Result<Self> {
        Self::new_with_conditioned_zone_filter(
            model,
            wiring,
            config,
            dt_s,
            env,
            indoor_temp_c,
            Some(conditioned_zone_ids),
        )
    }

    fn new_with_conditioned_zone_filter(
        model: StateSpaceModel,
        wiring: StateSpaceWiring,
        mut config: ThermalSolverConfig,
        dt_s: f64,
        env: &EnvironmentState,
        indoor_temp_c: f64,
        conditioned_zone_ids: Option<&[ZoneId]>,
    ) -> Result<Self> {
        let aggregate_conditioned_zones = match conditioned_zone_ids {
            Some(ids) => {
                let mut seen = HashSet::with_capacity(ids.len());
                for &zone_id in ids {
                    if !seen.insert(zone_id) {
                        return Err(ThermalSolverError::Configuration(format!(
                            "conditioned zone {} is listed more than once",
                            zone_id.0
                        )));
                    }
                    if !wiring.zone_state_indices.contains_key(&zone_id)
                        || !env.zones.iter().any(|zone| zone.id == zone_id)
                    {
                        return Err(ThermalSolverError::Configuration(format!(
                            "conditioned zone {} has no modelled zone state in the solver wiring or environment",
                            zone_id.0
                        )));
                    }
                }
                let mut sorted = ids.to_vec();
                sorted.sort_unstable();
                Some(sorted)
            }
            None => None,
        };
        // Structural wiring contract: fails fast with the offending surface
        // named (out-of-range indices, non-physical coupling parameters,
        // duplicate surface registration) instead of silently mis-wiring.
        config
            .validate(model.state_dim(), model.input_dim())
            .map_err(ThermalSolverError::Configuration)?;
        normalize_ventilation_flow_models(&model, &wiring, &mut config, dt_s)?;
        if config.multi_zone_active() {
            // Per-zone solar attribution and the aggregate sums both need an
            // owning zone input. Accepting an unmapped window would simulate
            // its flux but drop it from the recomputed multi-zone totals.
            let mut window_ids: Vec<u32> = config.window_properties.keys().copied().collect();
            window_ids.sort_unstable();
            for surface_id in window_ids {
                let Some(zone_id) = config.window_zone_ids.get(&surface_id) else {
                    return Err(ThermalSolverError::Configuration(format!(
                        "surface {surface_id}: multi-zone window has no owning zone in window_zone_ids"
                    )));
                };
                if !wiring.zone_sensible_input_indices.contains_key(zone_id)
                    || !env.zones.iter().any(|zone| zone.id == *zone_id)
                {
                    return Err(ThermalSolverError::Configuration(format!(
                        "surface {surface_id}: window_zone_ids names zone {} with no modelled sensible input column",
                        zone_id.0
                    )));
                }
            }
        }
        let n_zone_scheduled_flows = config.ventilation.zone_flow_schedule_cols.len();

        // Site soil diffusivity is threaded into every Kusuda-Achenbach
        // evaluation (the ground-temperature cache, the steady-state
        // initialization, and the interior-LWR ground warm start). A
        // non-finite or non-positive value silently degenerates Kusuda to the
        // annual mean, hiding a bad site-soil parse; reject it at construction
        // instead of falling back.
        if !(config.soil_diffusivity_m2_per_day.is_finite()
            && config.soil_diffusivity_m2_per_day > 0.0)
        {
            return Err(ThermalSolverError::Configuration(format!(
                "soil_diffusivity_m2_per_day must be finite and positive, got {}",
                config.soil_diffusivity_m2_per_day
            )));
        }

        // Build and initialize the solver-owned Kiva ground domains before
        // the steady-state solve, so that solve reads their initialized soil
        // interface temperatures.
        let (kiva_domains, kiva_initialization_modes) =
            build_ground_domains(&config.ground_domains, env, indoor_temp_c)?;
        let variant_models: Vec<&StateSpaceModel> = config
            .ventilation
            .flow_models
            .iter()
            .map(|variant| &variant.model)
            .collect();
        let mut ground_system = GroundSystem::new(
            &config,
            &wiring,
            kiva_domains,
            kiva_initialization_modes,
            &model,
            &variant_models,
            dt_s,
        )?;

        // The scheduled-flow variants' contract: every variant must match the
        // base model's dimensions, carry a positive finite flow and conductance,
        // and be distinct from every other variant (the per-step selection is an
        // exact bit match against the schedule's value, so a duplicate would make
        // the selection order-dependent). Variants without a declared schedule
        // column could never be selected.
        if !config.ventilation.flow_models.is_empty() {
            if config.ventilation.flow_schedule_col.is_none() {
                return Err(ThermalSolverError::Configuration(
                    "ventilation flow model variants are configured but the ventilation \
                     params declare no flow_schedule_col: a variant without the schedule \
                     column that selects it can never run"
                        .to_string(),
                ));
            }
            for (i, v) in config.ventilation.flow_models.iter().enumerate() {
                if !v.flow_m3_s.is_finite() || v.flow_m3_s <= 0.0 {
                    return Err(ThermalSolverError::Configuration(format!(
                        "ventilation flow model variant {i}: flow must be finite and \
                         positive, got {}",
                        v.flow_m3_s
                    )));
                }
                if !v.forced_conductance_w_k.is_finite() || v.forced_conductance_w_k < 0.0 {
                    return Err(ThermalSolverError::Configuration(format!(
                        "ventilation flow model variant {i}: forced conductance must be \
                         finite and non-negative, got {}",
                        v.forced_conductance_w_k
                    )));
                }
                if !v.unrecovered_conductance_w_k.is_finite()
                    || v.unrecovered_conductance_w_k <= 0.0
                {
                    return Err(ThermalSolverError::Configuration(format!(
                        "ventilation flow model variant {i}: unrecovered conductance must be \
                         finite and positive, got {}",
                        v.unrecovered_conductance_w_k
                    )));
                }
                if v.model.state_dim() != model.state_dim()
                    || v.model.input_dim() != model.input_dim()
                    || v.model.output_dim() != model.output_dim()
                {
                    return Err(ThermalSolverError::Configuration(format!(
                        "ventilation flow model variant {i}: model dimensions (state {}, \
                         input {}, output {}) do not match the base model's (state {}, \
                         input {}, output {})",
                        v.model.state_dim(),
                        v.model.input_dim(),
                        v.model.output_dim(),
                        model.state_dim(),
                        model.input_dim(),
                        model.output_dim()
                    )));
                }
                if let Some(j) = config
                    .ventilation
                    .flow_models
                    .iter()
                    .position(|other| other.flow_m3_s.to_bits() == v.flow_m3_s.to_bits())
                    .filter(|&j| j != i)
                {
                    return Err(ThermalSolverError::Configuration(format!(
                        "ventilation flow model variants {j} and {i} carry the same flow \
                         {} m3/s: the per-step selection cannot distinguish them",
                        v.flow_m3_s
                    )));
                }
            }
        }

        // Thermal port wiring: every env zone must own a sensible-heat input
        // column. Equipment may declare a thermal port on any env zone, and a
        // zone without a column would have its contributions silently
        // dropped, so the mapping is checked once here instead of per step.
        for zone in &env.zones {
            if !wiring.zone_sensible_input_indices.contains_key(&zone.id) {
                return Err(ThermalSolverError::MissingZoneMapping {
                    zone: zone.id,
                    field: "zone_sensible_input_indices",
                });
            }
        }

        // Silent plausible-value fallbacks become construction-time
        // errors. Zone-map completeness checks live in the scoped block
        // below; this block covers the ground-driver node invariant.
        // Ground-driving diagnostics must resolve to a registered ground node.
        for diag in &config.boundary_diagnostics {
            if let config::BoundaryDiagnosticInfo::SteadyState {
                driving_temp: config::DrivingTemp::Ground(driver),
                ..
            } = diag
            {
                let found = wiring
                    .ground_drivers
                    .iter()
                    .any(|candidate| candidate.key() == driver.key());
                if !found {
                    return Err(ThermalSolverError::Configuration(format!(
                        "ground-coupled boundary for driver {driver:?} has no matching ground \
                         node (available: {:?}); a miss would silently drive it with 0 C",
                        wiring.ground_drivers
                    )));
                }
            }
        }
        // Ground input wiring must be parallel and in range: the runtime
        // builds `cached_ground_temps_c` by writing only the in-range
        // columns, so an out-of-range index silently drops that driver from
        // the cache and the per-boundary accumulation later hits an expect
        // that claims construction validated it. Reject here, with the
        // driver named.
        if wiring.ground_temp_input_indices.len() != wiring.ground_drivers.len() {
            return Err(ThermalSolverError::Configuration(format!(
                "ground input wiring is not parallel: {} indices vs {} drivers",
                wiring.ground_temp_input_indices.len(),
                wiring.ground_drivers.len()
            )));
        }
        for (&idx, driver) in wiring
            .ground_temp_input_indices
            .iter()
            .zip(wiring.ground_drivers.iter())
        {
            if idx >= model.input_dim() {
                return Err(ThermalSolverError::Configuration(format!(
                    "ground input column {idx} for driver {driver:?} is out of range \
                     (model has {} inputs)",
                    model.input_dim()
                )));
            }
        }
        // ── Wiring range validation (one pass over the whole struct) ─────
        //
        // Every index-bearing map in `StateSpaceWiring` is checked against
        // the model dimensions. The failure modes this replaces, per map:
        //   • zone_output_indices (out-of-range value): deferred panic in
        //     the per-boundary accumulation (`y_next[zone_output_idx]`,
        //     unguarded).
        //   • outdoor_temp_input_indices: SILENT — every consumer
        //     guard-and-skips, the outdoor column is never written, and the
        //     building simulates against a phantom 0 °C outdoors.
        //   • zone_state_indices: deferred panic in the state update.
        //   • zone_sensible_input_indices: SILENT — all zone-air injections
        //     (internal gains, HVAC, window solar) are discarded.
        //   • indoor_temp_input_indices: SILENT — filtered from the
        //     zone-air-balance residual, corrupting the diagnostic.
        //   • solar_input_indices: SILENT — exterior solar never lands.
        // Presence-only checks (does the indoor zone HAVE an entry?) are
        // kept separately below; this pass is about VALUES.
        {
            let n_states = model.state_dim();
            let n_inputs = model.input_dim();
            let n_outputs = model.output_dim();
            for (&zone, &idx) in &wiring.zone_state_indices {
                if idx >= n_states {
                    return Err(ThermalSolverError::Configuration(format!(
                        "zone {:?}: state index {idx} is out of range \
                         (model has {n_states} states)",
                        zone.0
                    )));
                }
            }
            for (&zone, &idx) in &wiring.zone_output_indices {
                if idx >= n_outputs {
                    return Err(ThermalSolverError::Configuration(format!(
                        "zone {:?}: output index {idx} is out of range \
                         (model has {n_outputs} outputs)",
                        zone.0
                    )));
                }
            }
            for (&zone, &idx) in &wiring.zone_sensible_input_indices {
                if idx >= n_inputs {
                    return Err(ThermalSolverError::Configuration(format!(
                        "zone {:?}: sensible-heat input index {idx} is out of range \
                         (model has {n_inputs} inputs) — every zone-air injection \
                         (internal gains, HVAC, window solar) would be silently \
                         discarded",
                        zone.0
                    )));
                }
            }
            for &idx in &wiring.outdoor_temp_input_indices {
                if idx >= n_inputs {
                    return Err(ThermalSolverError::Configuration(format!(
                        "outdoor temperature input index {idx} is out of range \
                         (model has {n_inputs} inputs) — the outdoor driving \
                         column would never be written and the building would \
                         silently simulate against 0 °C outdoors",
                    )));
                }
            }
            for &idx in &wiring.indoor_temp_input_indices {
                if idx >= n_inputs {
                    return Err(ThermalSolverError::Configuration(format!(
                        "indoor temperature input index {idx} is out of range \
                         (model has {n_inputs} inputs) — it would be silently \
                         filtered from the zone-air-balance residual",
                    )));
                }
            }
            for (&surface_id, &idx) in &wiring.solar_input_indices {
                if idx >= n_inputs {
                    return Err(ThermalSolverError::Configuration(format!(
                        "exterior surface {surface_id}: solar input index {idx} is \
                         out of range (model has {n_inputs} inputs) — its solar \
                         gain would be silently discarded",
                    )));
                }
            }
        }
        // Direct-column coupling-site invariant, checked once here so nothing
        // is added to the step. A continuous input column that injects anywhere
        // must directly drive its observed state through B_c, and B_eff must be
        // finite and non-negative after discretization. All-zero placeholder
        // columns stay inert. This rejects indirect ZOH-mixed columns and
        // preserves the physical column orientation and legacy diagonal
        // divisor. The production Woodbury factorization adds the runtime
        // scale-aware singularity check. Convection injections also require
        // finite, non-negative divisor inputs whose capacitances are clamped
        // positive at the use site.
        for (variant_idx, coupling_model) in std::iter::once((None, &model)).chain(
            config
                .ventilation
                .flow_models
                .iter()
                .enumerate()
                .map(|(idx, variant)| (Some(idx), &variant.model)),
        ) {
            for zone in &env.zones {
                let zone_has_airflow = config
                    .infiltration
                    .iter()
                    .any(|(zone_id, _)| *zone_id == zone.id)
                    || config.ventilation.zone_flow_m3_s.contains_key(&zone.id)
                    || (zone.id == config.indoor_zone_id
                        && (config.ventilation_flow_m3_s != 0.0
                            || config.ventilation.flow_schedule_col.is_some()
                            || config.primary_natural_ventilation().is_some()
                            || config.supply_duct_leakage_m3_s != 0.0
                            || config.return_duct_leakage_m3_s != 0.0));
                if !zone_has_airflow {
                    continue;
                }
                let (Some(&state_idx), Some(&input_idx)) = (
                    wiring.zone_state_indices.get(&zone.id),
                    wiring.zone_sensible_input_indices.get(&zone.id),
                ) else {
                    continue;
                };
                let site = match variant_idx {
                    Some(idx) => {
                        format!("zone {:?} (ventilation flow model variant {idx})", zone.id)
                    }
                    None => format!("zone {:?}", zone.id),
                };
                validate_direct_coupling_site(coupling_model, state_idx, input_idx, || site)?;
            }
            // Exterior coupling sites: the direct-node longwave branch
            // (`rad_frac <= 0`), the eliminated-skin damping branch
            // (`rad_frac > 0`), and the live window conductance residual all
            // emit couplings at (state_index, input_index).
            for info in &config.exterior_surfaces {
                if info.area_m2 <= 0.0 {
                    continue;
                }
                let site = match variant_idx {
                    Some(idx) => format!(
                        "exterior surface {} (ventilation flow model variant {idx})",
                        info.surface_id
                    ),
                    None => format!("exterior surface {}", info.surface_id),
                };
                validate_direct_coupling_site(
                    coupling_model,
                    info.state_index,
                    info.input_index,
                    || site,
                )?;
            }
        }
        // Interior-convection (TARP) coupling sites: the diagonal
        // `dt·Δh·A/C` is finite and positive whenever applied (Δh > 0,
        // capacitances clamped positive) as long as the area, the static
        // film resistance and the tilt are finite and non-negative: a NaN
        // in any of them reaches `delta_h` as NaN (NaN comparisons are
        // false, so the `Δh > 0` gate passes it) and divides by NaN. The
        // film resistance is the fail-fast guard for the frozen A-matrix
        // too; the tilt is the one input `h` recomputes per step.
        if config.film_coefficient_model == FilmCoefficientModel::PerStepTarp {
            for inj in &config.interior_convection_injections {
                let detail = |value: f64, what: &str| {
                    format!("{what} {value} must be finite and non-negative")
                };
                if !inj.area_m2.is_finite() || inj.area_m2 < 0.0 {
                    return Err(ThermalSolverError::ConvectionInjectionInvalid {
                        surface_state_index: inj.surface_state_index,
                        zone_state_index: inj.zone_state_index,
                        detail: detail(inj.area_m2, "area"),
                    });
                }
                if !inj.static_r_film_int_m2_k_w.is_finite() || inj.static_r_film_int_m2_k_w < 0.0 {
                    return Err(ThermalSolverError::ConvectionInjectionInvalid {
                        surface_state_index: inj.surface_state_index,
                        zone_state_index: inj.zone_state_index,
                        detail: detail(inj.static_r_film_int_m2_k_w, "static film resistance"),
                    });
                }
                if !inj.tilt_deg.is_finite() || inj.tilt_deg < 0.0 {
                    return Err(ThermalSolverError::ConvectionInjectionInvalid {
                        surface_state_index: inj.surface_state_index,
                        zone_state_index: inj.zone_state_index,
                        detail: detail(inj.tilt_deg, "tilt"),
                    });
                }
            }
        }
        // True double-registration of a DEDICATED injection column: sharing
        // is legitimate only on a zone's sensible-heat column (windows and
        // fallback surfaces sum additively into it); any other shared
        // input column means one surface's flux lands in another's column.
        {
            let zone_columns: std::collections::HashSet<usize> = wiring
                .zone_sensible_input_indices
                .values()
                .copied()
                .collect();
            let mut seen_input_columns = std::collections::HashSet::new();
            for info in &config.exterior_surfaces {
                if zone_columns.contains(&info.input_index) {
                    continue;
                }
                if !seen_input_columns.insert(info.input_index) {
                    return Err(ThermalSolverError::Configuration(format!(
                        "exterior surface {}: duplicate dedicated input_index {} \
                         in exterior_surfaces (one surface's injection lands in \
                         another's column)",
                        info.surface_id, info.input_index
                    )));
                }
            }
        }
        // Zone wiring completeness, scoped to the runtime paths that would
        // otherwise silently substitute a plausible value: the boundary
        // diagnostics consult the indoor zone's OUTPUT index (index-0
        // fallback would attribute flux to the wrong zone), and interior-LWR
        // zones consult their env temperature (20 °C substitution). Other
        // zone maps (c_zone_j_k, state indices) are optional by design —
        // their consumers skip gracefully when absent.
        if !config.boundary_diagnostics.is_empty()
            && !wiring
                .zone_output_indices
                .contains_key(&config.indoor_zone_id)
        {
            return Err(ThermalSolverError::Configuration(format!(
                "indoor zone {}: boundary diagnostics are configured but the \
                 zone has no zone_output_indices entry — flux would be \
                 attributed to output 0 (the wrong zone)",
                config.indoor_zone_id.0
            )));
        }
        for diag in &config.boundary_diagnostics {
            match diag {
                config::BoundaryDiagnosticInfo::SteadyState {
                    zone_id,
                    driving_temp,
                    ..
                } => {
                    if !wiring.zone_output_indices.contains_key(zone_id) {
                        return Err(ThermalSolverError::Configuration(format!(
                            "zone {}: steady-state boundary diagnostics are configured but the \
                             zone has no zone_output_indices entry; flux would be attributed \
                             to the conditioned zone",
                            zone_id.0
                        )));
                    }
                    if let config::DrivingTemp::Zone(driving_zone) = driving_temp
                        && !wiring.zone_output_indices.contains_key(driving_zone)
                    {
                        return Err(ThermalSolverError::Configuration(format!(
                            "zone {}: steady-state boundary diagnostic is driven by zone {}, \
                             which has no zone_output_indices entry",
                            zone_id.0, driving_zone.0
                        )));
                    }
                }
                config::BoundaryDiagnosticInfo::RCNode { zone_id, .. } => {
                    if !wiring.zone_output_indices.contains_key(zone_id) {
                        return Err(ThermalSolverError::Configuration(format!(
                            "zone {}: interior boundary diagnostics are configured but the \
                             zone has no zone_output_indices entry; flux would be \
                             attributed to the wrong zone",
                            zone_id.0
                        )));
                    }
                }
            }
        }
        for zone_cfg in &config.interior_lwr_zones {
            if !env.zones.iter().any(|z| z.id == zone_cfg.zone_id) {
                return Err(ThermalSolverError::Configuration(format!(
                    "interior LWR zone {} is not present in the environment — \
                     its temperature would be silently substituted",
                    zone_cfg.zone_id.0
                )));
            }
            for surface in &zone_cfg.surfaces {
                if let Some(config::DrivingTemp::Zone(driving_zone)) = surface.driving_temp
                    && !env.zones.iter().any(|z| z.id == driving_zone)
                {
                    return Err(ThermalSolverError::Configuration(format!(
                        "interior LWR surface in zone {} is driven by zone {}, which is \
                         not present in the environment",
                        zone_cfg.zone_id.0, driving_zone.0
                    )));
                }
            }
        }
        for zone_cfg in &config.interior_lwr_zones {
            if zone_cfg.surfaces.len() >= 2 && zone_cfg.scriptf.is_none() {
                return Err(ThermalSolverError::Configuration(format!(
                    "zone {}: interior LWR requires ScriptF factors; \
                     call compute_scriptf() on InteriorLwrZoneConfig before constructing ThermalSolver \
                     — no linearised fallback is permitted",
                    zone_cfg.zone_id.0
                )));
            }
        }
        // Precompute the outdoor-window surface-to-diagnostic association.
        // Live exterior-film conductance residuals are attributed by surface
        // identity, never by zone, so partially configured diagnostics cannot
        // absorb a sibling window's residual. An outdoor-window diagnostic
        // for a zone with live windows must name its owning surface; `None`
        // remains valid for diagnostic-only configurations without a live
        // exterior surface. Inter-zone diagnostics use DrivingTemp::Zone and
        // do not enter this outdoor-attribution check.
        for (diag_idx, diag) in config.boundary_diagnostics.iter().enumerate() {
            if let config::BoundaryDiagnosticInfo::SteadyState {
                zone_id,
                driving_temp: config::DrivingTemp::Outdoor,
                category: BoundaryCategory::Window,
                surface_id: None,
                ..
            } = diag
            {
                let zone_state = wiring.zone_state_indices.get(zone_id);
                let live_windows: Vec<_> = config
                    .exterior_surfaces
                    .iter()
                    .filter(|info| {
                        info.boundary_category == Some(BoundaryCategory::Window)
                            && zone_state == Some(&info.state_index)
                    })
                    .collect();
                if !live_windows.is_empty()
                    && !live_windows.iter().all(|info| {
                        config.boundary_diagnostics.iter().any(|other| {
                            matches!(
                                other,
                                config::BoundaryDiagnosticInfo::SteadyState {
                                    zone_id: named_zone,
                                    driving_temp: config::DrivingTemp::Outdoor,
                                    category: BoundaryCategory::Window,
                                    surface_id: Some(surface_id),
                                    ..
                                } if named_zone == zone_id && *surface_id == info.surface_id
                            )
                        })
                    })
                {
                    return Err(ThermalSolverError::Configuration(format!(
                        "steady-state boundary diagnostic {diag_idx} for zone {} must name \
                         the outdoor window surface_id so its live residual can be attributed",
                        zone_id.0
                    )));
                }
            }
        }
        let mut window_diagnostic_by_surface = HashMap::new();
        for (diag_idx, diag) in config.boundary_diagnostics.iter().enumerate() {
            if let config::BoundaryDiagnosticInfo::SteadyState {
                zone_id,
                surface_id: Some(surface_id),
                ..
            } = diag
            {
                let matching = config.exterior_surfaces.iter().find(|info| {
                    info.surface_id == *surface_id
                        && info.boundary_category == Some(BoundaryCategory::Window)
                });
                if matching.is_none()
                    || !matches!(
                        diag,
                        config::BoundaryDiagnosticInfo::SteadyState {
                            driving_temp: config::DrivingTemp::Outdoor,
                            category: BoundaryCategory::Window,
                            ..
                        }
                    )
                {
                    return Err(ThermalSolverError::Configuration(format!(
                        "steady-state boundary diagnostic {diag_idx} names surface_id \
                         {surface_id}, which is not a matching outdoor Window exterior surface"
                    )));
                }
                if let Some(info) = matching
                    && wiring.zone_state_indices.get(zone_id) != Some(&info.state_index)
                {
                    return Err(ThermalSolverError::Configuration(format!(
                        "steady-state boundary diagnostic {diag_idx} names window surface \
                         {surface_id} in zone {}, but that surface is wired to zone state {}",
                        zone_id.0, info.state_index
                    )));
                }
                if window_diagnostic_by_surface
                    .insert(*surface_id, diag_idx)
                    .is_some()
                {
                    return Err(ThermalSolverError::Configuration(format!(
                        "duplicate steady-state boundary diagnostics for outdoor window \
                         surface {surface_id}"
                    )));
                }
            }
        }
        let window_diagnostic_residual_w = vec![0.0; config.boundary_diagnostics.len()];
        let pinned_zones: Vec<ZoneId> = match conditioned_zone_ids {
            Some(ids) if !ids.is_empty() => ids.to_vec(),
            _ => vec![config.indoor_zone_id],
        };
        let (x, initial_u) = initialize_steady_state(
            &model,
            &wiring,
            env,
            indoor_temp_c,
            &pinned_zones,
            config.soil_diffusivity_m2_per_day,
            &ground_system,
        )?;
        let n_inputs = model.input_dim();
        let n_states = model.state_dim();
        let last_u = DVector::<f64>::zeros(n_inputs);
        let u_buf = DVector::<f64>::zeros(n_inputs);
        let rhs_buf = DVector::<f64>::zeros(n_states);
        let y_buf = DVector::<f64>::zeros(model.output_dim());
        let du_buf = DVector::<f64>::zeros(model.output_dim());
        let solve_scratch = SolveScratch::new(n_states);
        let per_boundary_static_r_film = config
            .interior_convection_injections
            .iter()
            .map(|inj| inj.static_r_film_int_m2_k_w)
            .collect();
        let abs_cos_tilt = config
            .boundary_diagnostics
            .iter()
            .map(|diag| match diag {
                BoundaryDiagnosticInfo::RCNode { tilt_deg, .. } => {
                    libm::cos(tilt_deg.to_radians()).abs()
                }
                // SteadyState boundaries never evaluate TARP.
                BoundaryDiagnosticInfo::SteadyState { .. } => 0.0,
            })
            .collect();
        let per_injection_cos_tilt = config
            .interior_convection_injections
            .iter()
            .map(|inj| libm::cos(inj.tilt_deg.to_radians()))
            .collect();
        // The buoyancy projection's per-state response vectors: one pass per
        // model variant over the surface's own and the zone's input columns,
        // computed once so the hot loop reads a preallocated vector.
        let floor_buoyancy_responses: Vec<FloorBuoyancyResponse> = config
            .floor_buoyancy_surfaces
            .iter()
            .map(|surface| FloorBuoyancyResponse {
                d_base: floor_buoyancy_response_vector(surface, &model),
                d_variants: config
                    .ventilation
                    .flow_models
                    .iter()
                    .map(|variant| floor_buoyancy_response_vector(surface, &variant.model))
                    .collect(),
            })
            .collect();
        let n_floor_buoyancy_surfaces = floor_buoyancy_responses.len();
        let mut floor_buoyancy_by_diagnostic = vec![None; config.boundary_diagnostics.len()];
        for (surface_idx, surface) in config.floor_buoyancy_surfaces.iter().enumerate() {
            if let Some(diagnostic_index) = surface.diagnostic_index {
                floor_buoyancy_by_diagnostic[diagnostic_index] = Some(surface_idx);
            }
        }
        // Maximum raw column couplings emitted per step: at most one per
        // envelope zone (airflow) plus one per configured exterior surface
        // (linearised exterior LWR or eliminated-skin damping). Both buffers
        // and the Woodbury and validation scratches are sized once here so
        // steady-state coalescing, factorization, and snapshot validation never
        // allocate; exceeding this capacity fails closed with a typed error.
        let max_column_couplings = env.zones.len() + config.exterior_surfaces.len();
        let max_diag_couplings = config.interior_convection_injections.len() * 2;
        let raw_coupling_buf = Vec::with_capacity(max_column_couplings);
        let coupling_buf = Vec::with_capacity(max_column_couplings);
        let last_coupling = Vec::with_capacity(max_column_couplings);
        let diag_coupling_buf = Vec::with_capacity(max_diag_couplings);
        let legacy_coupling_buf = Vec::with_capacity(max_column_couplings + max_diag_couplings);
        let woodbury_scratch = WoodburyScratch::new(n_states, max_column_couplings);
        let validation_scratch = ValidationScratch::new(n_states, max_column_couplings);
        let last_diag_coupling =
            if config.film_coefficient_model == FilmCoefficientModel::PerStepTarp {
                Some(Vec::with_capacity(max_diag_couplings))
            } else {
                None
            };
        let latent_buf = Vec::with_capacity(wiring.zone_output_indices.len());
        let exterior_surface_temps =
            vec![env.weather.outdoor_temp_c; config.exterior_surfaces.len()];
        let initial_exterior_surface_temps = exterior_surface_temps.clone();
        let ext_temps_save_buf = vec![0.0; config.exterior_surfaces.len()];
        let n_lwr_zones = config.interior_lwr_zones.len();
        let max_interior_surfaces = config
            .interior_lwr_zones
            .iter()
            .map(|z| z.surfaces.len())
            .max()
            .unwrap_or(0);
        let max_radiant_surfaces = {
            let solar_max = config
                .interior_solar_zones
                .iter()
                .map(|z| z.surfaces.len())
                .max()
                .unwrap_or(0);
            max_interior_surfaces.max(solar_max)
        };
        let mut interior_surface_temps = Vec::with_capacity(n_lwr_zones);
        let mut interior_surface_prev_temps = Vec::with_capacity(n_lwr_zones);
        for zone_cfg in &config.interior_lwr_zones {
            let t_zone_c = env
                .zones
                .iter()
                .find(|z| z.id == zone_cfg.zone_id)
                .map(|z| z.temperature_c)
                .unwrap_or(indoor_temp_c);
            let mut zone_temps = Vec::with_capacity(zone_cfg.surfaces.len());
            for s in &zone_cfg.surfaces {
                let t_boundary = if let Some(dt) = s.driving_temp {
                    match dt {
                        DrivingTemp::Outdoor => env.weather.outdoor_temp_c,
                        DrivingTemp::Zone(driving_zone) => env
                            .zones
                            .iter()
                            .find(|zone| zone.id == driving_zone)
                            .map(|zone| zone.temperature_c)
                            .expect(
                                "interior LWR driving zone must be present in env.zones; \
                                 validated at ThermalSolver construction",
                            ),
                        DrivingTemp::Ground(driver) => match driver {
                            crate::boundary_rc::GroundDriver::LegacyKusuda { .. } => {
                                resolve_ground_driver_temperature(
                                    driver,
                                    env,
                                    config.soil_diffusivity_m2_per_day,
                                    ground_system.domains(),
                                )?
                            }
                            crate::boundary_rc::GroundDriver::KivaInterface { domain, face } => {
                                ground_system
                                    .coupled_interface_temperature(domain, face, &x, &initial_u)
                                    .map_err(ThermalSolverError::Configuration)?
                            }
                        },
                    }
                } else if s.state_index < x.len() {
                    x[s.state_index]
                } else {
                    t_zone_c
                };
                zone_temps
                    .push(s.radiation_frac * t_boundary + (1.0 - s.radiation_frac) * t_zone_c);
            }
            interior_surface_prev_temps.push(zone_temps.clone());
            interior_surface_temps.push(zone_temps);
        }
        let initial_interior_surface_temps = interior_surface_temps.clone();
        let initial_interior_surface_prev_temps = interior_surface_prev_temps.clone();
        let initial_prev_zone_temps_c: HashMap<ZoneId, f64> =
            env.zones.iter().map(|z| (z.id, z.temperature_c)).collect();

        let mut zone_temps_buf: Vec<(ZoneId, f64)> = wiring
            .zone_output_indices
            .keys()
            .map(|zone| (*zone, indoor_temp_c))
            .collect();
        zone_temps_buf.sort_by_key(|(zone, _)| *zone);
        let zone_temps_output_indices: Vec<usize> = zone_temps_buf
            .iter()
            .map(|(zone, _)| wiring.zone_output_indices[zone])
            .collect();
        let mut zone_energy_balance_specs: Vec<(ZoneId, usize, f64, usize)> = wiring
            .zone_state_indices
            .iter()
            .filter_map(|(&zone, &state_idx)| {
                let &c_zone = wiring.c_zone_j_k.get(&zone)?;
                let &input_idx = wiring.zone_sensible_input_indices.get(&zone)?;
                Some((zone, state_idx, c_zone, input_idx))
            })
            .collect();
        zone_energy_balance_specs.sort_by_key(|(zone, _, _, _)| *zone);
        let mut zone_coupling_indices: Vec<(ZoneId, usize, usize)> = wiring
            .zone_state_indices
            .iter()
            .filter_map(|(&zone, &state_idx)| {
                let &input_idx = wiring.zone_sensible_input_indices.get(&zone)?;
                Some((zone, state_idx, input_idx))
            })
            .collect();
        zone_coupling_indices.sort_by_key(|(zone, _, _)| *zone);
        let mut zone_solve_indices: Vec<(ZoneId, usize, usize)> = wiring
            .zone_sensible_input_indices
            .iter()
            .filter_map(|(&zone, &input_idx)| {
                let &output_idx = wiring.zone_output_indices.get(&zone)?;
                Some((zone, input_idx, output_idx))
            })
            .collect();
        zone_solve_indices.sort_by_key(|(zone, _, _)| *zone);
        let n_zones_for_latent = zone_temps_buf.len();
        let mut zone_sensible_columns: Vec<(ZoneId, usize)> = wiring
            .zone_sensible_input_indices
            .iter()
            .map(|(&zone, &col)| (zone, col))
            .collect();
        zone_sensible_columns.sort_by_key(|(zone, _)| *zone);

        if let Some((zone, _)) = config
            .natural_ventilation
            .iter()
            .find(|(zone, _)| *zone != config.indoor_zone_id)
        {
            return Err(ThermalSolverError::Configuration(format!(
                "natural ventilation is configured for zone {} but multi-zone natural \
                 ventilation is not supported yet; only the primary indoor zone {} may \
                 declare it",
                zone.0, config.indoor_zone_id.0
            )));
        }

        let doorway_connections: Vec<DoorwayConnection> = config
            .doorways
            .iter()
            .map(
                |doorway| -> std::result::Result<DoorwayConnection, ThermalSolverError> {
                    let context = format!("doorway '{}'", doorway.connection_id);
                    let state_a =
                        *wiring
                            .zone_state_indices
                            .get(&doorway.zone_a)
                            .ok_or_else(|| {
                                ThermalSolverError::Configuration(format!(
                                    "{context}: zone_a {} has no state index in zone_state_indices",
                                    doorway.zone_a.0
                                ))
                            })?;
                    let state_b =
                        *wiring
                            .zone_state_indices
                            .get(&doorway.zone_b)
                            .ok_or_else(|| {
                                ThermalSolverError::Configuration(format!(
                                    "{context}: zone_b {} has no state index in zone_state_indices",
                                    doorway.zone_b.0
                                ))
                            })?;
                    if !doorway.sizing_open_fraction.is_finite()
                        || !(0.0..=1.0).contains(&doorway.sizing_open_fraction)
                    {
                        return Err(ThermalSolverError::Configuration(format!(
                            "{context}: sizing_open_fraction must be finite and in [0, 1], got {}",
                            doorway.sizing_open_fraction
                        )));
                    }
                    if !env.zones.iter().any(|zone| zone.id == doorway.zone_a) {
                        return Err(ThermalSolverError::Configuration(format!(
                            "{context}: zone_a {} is absent from the environment zones",
                            doorway.zone_a.0
                        )));
                    }
                    if !env.zones.iter().any(|zone| zone.id == doorway.zone_b) {
                        return Err(ThermalSolverError::Configuration(format!(
                            "{context}: zone_b {} is absent from the environment zones",
                            doorway.zone_b.0
                        )));
                    }
                    let input_col_a = *wiring
                        .zone_sensible_input_indices
                        .get(&doorway.zone_a)
                        .ok_or_else(|| {
                            ThermalSolverError::Configuration(format!(
                                "{context}: zone_a {} has no sensible input column",
                                doorway.zone_a.0
                            ))
                        })?;
                    let input_col_b = *wiring
                        .zone_sensible_input_indices
                        .get(&doorway.zone_b)
                        .ok_or_else(|| {
                            ThermalSolverError::Configuration(format!(
                                "{context}: zone_b {} has no sensible input column",
                                doorway.zone_b.0
                            ))
                        })?;
                    let validate_sensible_injection = |side: &str,
                                                       zone: ZoneId,
                                                       state_idx: usize,
                                                       input_idx: usize|
                     -> std::result::Result<
                        (),
                        ThermalSolverError,
                    > {
                        for coupling_model in std::iter::once(&model).chain(
                            config
                                .ventilation
                                .flow_models
                                .iter()
                                .map(|variant| &variant.model),
                        ) {
                            let coefficient = coupling_model.b_eff()[(state_idx, input_idx)];
                            if !(coefficient.is_finite() && coefficient > 0.0) {
                                return Err(ThermalSolverError::Configuration(format!(
                                    "{context}: zone_{side} {} sensible input column {input_idx} \
                                         must inject positively into its zone air state; doorway \
                                         flow would otherwise be published without moving heat",
                                    zone.0
                                )));
                            }
                            validate_direct_coupling_site(
                                coupling_model,
                                state_idx,
                                input_idx,
                                || format!("{context}: zone_{side} {}", zone.0),
                            )?;
                        }
                        Ok(())
                    };
                    validate_sensible_injection("a", doorway.zone_a, state_a, input_col_a)?;
                    validate_sensible_injection("b", doorway.zone_b, state_b, input_col_b)?;
                    Ok(DoorwayConnection {
                        connection_id: doorway.connection_id.clone(),
                        zone_a: doorway.zone_a,
                        zone_b: doorway.zone_b,
                        state_a,
                        state_b,
                        input_col_a,
                        input_col_b,
                        width_m: doorway.width_m,
                        height_m: doorway.height_m,
                        discharge_coefficient: doorway.discharge_coefficient,
                    })
                },
            )
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let doorway_count = doorway_connections.len();
        let last_mixing: Vec<InterzoneMixingRecord> = doorway_connections
            .iter()
            .map(|connection| InterzoneMixingRecord {
                connection_id: connection.connection_id.clone(),
                from_zone: connection.zone_a,
                to_zone: connection.zone_b,
                open_fraction: 0.0,
                volume_flow_m3_s: 0.0,
                mass_flow_kg_s: 0.0,
                sensible_conductance_w_k: 0.0,
            })
            .collect();
        let doorway_mixing_save_buf = last_mixing.clone();
        let doorway_sensible_w_buf = vec![0.0_f64; doorway_count];
        let doorway_g_buf = vec![0.0_f64; doorway_count.saturating_mul(n_states)];
        let doorway_k_buf = vec![0.0_f64; doorway_count.saturating_mul(doorway_count)];
        let doorway_rhs_buf = vec![0.0_f64; doorway_count];
        let doorway_lu = PivotedLu::new(doorway_count);
        let ideal_zone_count = zone_solve_indices.len();
        let ideal_matrix_len = ideal_zone_count.saturating_mul(ideal_zone_count);
        let ideal_gain_matrix = vec![0.0_f64; ideal_matrix_len];
        let ideal_system_matrix = vec![0.0_f64; ideal_matrix_len];
        let ideal_gain_lu = PivotedLu::new(ideal_zone_count);
        let ideal_request_zones = Vec::with_capacity(ideal_zone_count);
        let ideal_order = Vec::with_capacity(ideal_zone_count);
        let ideal_active_order = Vec::with_capacity(ideal_zone_count);
        let ideal_base_temps = vec![0.0_f64; ideal_zone_count];
        let ideal_final_temps = vec![0.0_f64; ideal_zone_count];
        let ideal_capacities = vec![0.0_f64; ideal_zone_count];
        let ideal_neutral_buf = vec![0.0_f64; ideal_zone_count];
        let ideal_targets = vec![0.0_f64; ideal_zone_count];
        let ideal_heat_bounds = vec![0.0_f64; ideal_zone_count];
        let ideal_cool_bounds = vec![0.0_f64; ideal_zone_count];
        let ideal_target_kind = vec![0_u8; ideal_zone_count];
        let ideal_active = vec![false; ideal_zone_count];
        let ideal_rhs_buf = vec![0.0_f64; ideal_zone_count];
        let ideal_single_out_buf = Vec::with_capacity(1);
        let floor_count = config.floor_buoyancy_surfaces.len();
        let ideal_floor_coeff = vec![0.0_f64; ideal_zone_count.saturating_mul(floor_count)];
        let ideal_floor_flux = vec![0.0_f64; floor_count];
        let ideal_floor_flux_next = vec![0.0_f64; floor_count];

        // Used unconditionally by `lwr_coupling_buf` below (and additionally by
        // cfg-gated diagnostic buffers), so this binding must not be cfg-gated.
        let n_ext_surfaces = config.exterior_surfaces.len();
        #[cfg(any(debug_assertions, feature = "observe_detailed"))]
        let n_windows = config.window_properties.len();
        let n_ground_drivers = wiring.ground_drivers.len();

        // Precompute the exact discrete-time matrix exchange row for the
        // indoor zone air node, once per model variant: the base model at
        // index 0, then each scheduled forced-flow variant. The step reads the
        // active variant's row, so a forced-flow step's balance closes against
        // the operator that actually moved the state.
        let zone_exchange_rows = {
            let mut zone_ids: Vec<ZoneId> = zone_energy_balance_specs
                .iter()
                .map(|(zone, _, _, _)| *zone)
                .collect();
            zone_ids.sort_unstable();
            zone_ids.dedup();
            Arc::new(zone_exchange_rows_for(
                &model,
                &config.ventilation.flow_models,
                &zone_ids,
                &wiring,
                dt_s,
            ))
        };

        // The balance sums' node list, NodeId-sorted: (state index,
        // capacitance) per internal node. Computed before the wiring moves
        // into the struct; the sort gives the capacitance-weighted balance
        // sums one deterministic order (a HashMap's iteration order is
        // seeded per instance, which the threshold-based invariant
        // tolerated but a recorded run total cannot).
        let mut balance_node_terms: Vec<(usize, f64)> = wiring
            .node_capacitances
            .iter()
            .filter_map(|(node_id, &c_j_k)| {
                wiring
                    .node_index
                    .get(node_id)
                    .filter(|&&idx| idx < model.state_dim())
                    .map(|&idx| (idx, c_j_k))
            })
            .collect();
        balance_node_terms.sort_unstable_by_key(|&(idx, _)| idx);

        // Non-air RC thermal mass nodes with positive capacitance, sorted
        // ascending by stable NodeId. Computed once here so telemetry
        // snapshots and observation plans read them without rebuilding sets
        // or sorting on every call.
        let mass_nodes = {
            let zone_air: HashSet<usize> = wiring.zone_state_indices.values().copied().collect();
            let mut nodes: Vec<(crate::NodeId, usize)> = wiring
                .node_index
                .iter()
                .filter(|(id, idx)| {
                    !zone_air.contains(idx)
                        && wiring.node_capacitances.get(id).copied().unwrap_or(0.0) > 0.0
                })
                .map(|(&id, &idx)| (id, idx))
                .collect();
            nodes.sort_unstable_by_key(|(id, _)| id.0);
            nodes
        };

        // Solver-owned solar preparation: per-zone distribution surfaces with
        // precomputed tilt trig and seasonal window diffuse shares, plus the
        // per-exterior-surface LWR view factors. The per-weather-slot indices
        // (`resolved_windows`, `irr_slot`) are filled by the first
        // `refresh_solar_slot_map` call.
        let (prepared_solar_zones, prepared_solar_zone_index) =
            build_prepared_solar_zones(&config, &wiring.zone_sensible_input_indices);
        let prepared_window_surfaces: Vec<Option<PreparedWindowSurface>> = config
            .exterior_surfaces
            .iter()
            .map(PreparedWindowSurface::new)
            .collect();
        let zero_transfer_columns: Vec<Vec<bool>> = std::iter::once(&model)
            .chain(config.ventilation.flow_models.iter().map(|v| &v.model))
            .map(|candidate| {
                let b_eff = candidate.b_eff();
                (0..candidate.input_dim())
                    .map(|col| {
                        b_eff
                            .column(col)
                            .as_slice()
                            .iter()
                            .all(|&value| value == 0.0)
                    })
                    .collect()
            })
            .collect();
        let prepared_exterior_surfaces: Vec<PreparedExteriorSurface> = config
            .exterior_surfaces
            .iter()
            .map(
                |info| -> std::result::Result<PreparedExteriorSurface, config::ThermalSolverError> {
                    let max_b_eff = std::iter::once(&model)
                        .chain(config.ventilation.flow_models.iter().map(|v| &v.model))
                        .map(|m| m.b_eff()[(info.state_index, info.input_index)])
                        .fold(0.0_f64, f64::max);
                    let is_window = config.window_properties.contains_key(&info.surface_id);
                    let window_surface = is_window
                        || info.boundary_category == Some(config::BoundaryCategory::Window);
                    let window_zone_input_idx = if window_surface {
                        let required = is_window || config.multi_zone;
                        let window_zone = match config.window_zone_ids.get(&info.surface_id) {
                            Some(&zone) => zone,
                            None if required => {
                                return Err(ThermalSolverError::Configuration(format!(
                                    "surface {}: window has no owning zone in window_zone_ids",
                                    info.surface_id
                                )));
                            }
                            None => config.indoor_zone_id,
                        };
                        let input_idx = wiring
                            .zone_sensible_input_indices
                            .get(&window_zone)
                            .copied();
                        if required {
                            Some(input_idx.ok_or_else(|| {
                                ThermalSolverError::Configuration(format!(
                                    "surface {}: window zone {} has no sensible input column",
                                    info.surface_id, window_zone.0
                                ))
                            })?)
                        } else {
                            input_idx
                        }
                    } else {
                        None
                    };
                    Ok(PreparedExteriorSurface::new(
                        info,
                        is_window,
                        max_b_eff,
                        window_zone_input_idx,
                    ))
                },
            )
            .collect::<std::result::Result<Vec<_>, _>>()?;
        // The AFN natural-ventilation model: validated once here from the
        // config's apertures, so the per-step solve allocates nothing and
        // evaluates no transcendental. A malformed aperture is a
        // construction-time error, not a per-step one. An empty aperture set
        // (an explicit `NoVent` policy on a dwelling with no operable windows)
        // builds no model: there is nothing to solve, and the policy yields
        // zero flow regardless.
        let natural_ventilation_model = config
            .primary_natural_ventilation()
            .filter(|nv| !nv.openings.is_empty())
            .map(|nv| NaturalVentilationModel::new(nv.openings.clone(), nv.terrain))
            .transpose()
            .map_err(|err| {
                ThermalSolverError::Configuration(format!("natural ventilation apertures: {err}"))
            })?;
        // The ground-temperature registry: every depth the solver evaluates
        // (wiring columns, interior-LWR ground surfaces, and the 0.0 m
        // diagnostic surface), deduplicated by bit pattern. The per-step
        // Kusuda evaluation then runs once per unique depth and the lookups
        // read the cache.
        let ground_temp_cache = GroundTemperatureCache::new(
            wiring
                .ground_drivers
                .iter()
                .filter_map(|driver| driver.legacy_depth_m())
                .chain(config.interior_lwr_zones.iter().flat_map(|zone| {
                    zone.surfaces
                        .iter()
                        .filter_map(|surface| match surface.driving_temp {
                            Some(DrivingTemp::Ground(driver)) => driver.legacy_depth_m(),
                            _ => None,
                        })
                }))
                .chain(std::iter::once(0.0)),
            config.soil_diffusivity_m2_per_day,
        );

        let initial_by_zone: Vec<(ZoneId, ZoneEnvelopeGains)> = {
            let mut zones: Vec<ZoneId> = env.zones.iter().map(|z| z.id).collect();
            zones.sort_unstable();
            zones
                .into_iter()
                .map(|zone| (zone, ZoneEnvelopeGains::default()))
                .collect()
        };
        let resolve_backup = ThermalResolveBackup {
            last_u: DVector::zeros(n_inputs),
            floor_buoyancy_pre_u: DVector::zeros(n_inputs),
            interior_surface_temps: interior_surface_temps
                .iter()
                .map(|zone| vec![0.0; zone.len()])
                .collect(),
            interior_surface_prev_temps: interior_surface_prev_temps
                .iter()
                .map(|zone| vec![0.0; zone.len()])
                .collect(),
            last_coupling: Vec::with_capacity(max_column_couplings),
            last_diag_coupling: Vec::with_capacity(max_diag_couplings),
            last_diag_coupling_present: false,
            active_flow_model: None,
            input_phase: ThermalInputPhase::Unprepared,
            non_hvac_port_input_w: DVector::zeros(n_inputs),
            non_port_zone_input_w: Vec::with_capacity(n_zones_for_latent),
            ideal_capacity_degraded_zones: HashSet::with_capacity(n_zones_for_latent),
            last_prepared_natural_vent_flow_m3_s: 0.0,
            doorway_mixing: last_mixing.clone(),
        };
        Ok(Self {
            aggregate_conditioned_zones,
            model,
            wiring,
            config,
            dt_s,
            x,
            last_u,
            u_buf,
            rhs_buf,
            y_buf,
            du_buf,
            solve_scratch,
            shared_prefix_valid: false,
            n_x_valid: false,
            n_x_model: ActiveModelToken(None),
            #[cfg(test)]
            shared_prefix_fills: 0,
            #[cfg(test)]
            step_n_x_fills: 0,
            #[cfg(test)]
            solve_tail_calls: 0,
            #[cfg(test)]
            woodbury_factorizations: 0,
            #[cfg(any(test, feature = "profiling"))]
            ideal_capacity_counters: IdealCapacityCounters::default(),
            airflow_computations: 0,
            max_column_couplings,
            max_diag_couplings,
            raw_coupling_buf,
            coupling_buf,
            diag_coupling_buf,
            legacy_coupling_buf,
            woodbury_scratch,
            validation_scratch,
            woodbury_factorized_model: None,
            coupling_is_inert: false,
            coupling_inputs_reusable: false,
            resolve_backup,
            active_flow_model: None,
            last_coupling,
            last_diag_coupling,
            doorway_connections,
            last_mixing,
            doorway_mixing_save_buf,
            doorway_sensible_w_buf,
            doorway_g_buf,
            doorway_k_buf,
            doorway_rhs_buf,
            doorway_raw_buf: CloneScratch(DVector::zeros(n_states)),
            doorway_response_buf: CloneScratch(DVector::zeros(n_states)),
            combined_balance_ext: CloneScratch(DVector::zeros(n_states)),
            combined_balance_int: CloneScratch(DVector::zeros(n_states)),
            combined_balance_aff: CloneScratch(DVector::zeros(n_states)),
            combined_balance_tmp: CloneScratch(DVector::zeros(n_states)),
            doorway_lu,
            doorway_operator_valid: false,
            doorway_operator_active: false,
            ideal_gain_matrix: CloneScratch::from(ideal_gain_matrix),
            ideal_system_matrix: CloneScratch::from(ideal_system_matrix),
            ideal_gain_lu: CloneScratch::from(ideal_gain_lu),
            ideal_request_zones: CloneScratch::from(ideal_request_zones),
            ideal_order: CloneScratch::from(ideal_order),
            ideal_active_order: CloneScratch::from(ideal_active_order),
            ideal_base_temps: CloneScratch::from(ideal_base_temps),
            ideal_final_temps: CloneScratch::from(ideal_final_temps),
            ideal_capacities: CloneScratch::from(ideal_capacities),
            ideal_neutral_buf: CloneScratch::from(ideal_neutral_buf),
            ideal_targets: CloneScratch::from(ideal_targets),
            ideal_heat_bounds: CloneScratch::from(ideal_heat_bounds),
            ideal_cool_bounds: CloneScratch::from(ideal_cool_bounds),
            ideal_target_kind: CloneScratch::from(ideal_target_kind),
            ideal_active: CloneScratch::from(ideal_active),
            ideal_rhs_buf: CloneScratch::from(ideal_rhs_buf),
            ideal_single_out_buf: CloneScratch::from(ideal_single_out_buf),
            ideal_base_state: CloneScratch(DVector::zeros(n_states)),
            ideal_raw_buf: CloneScratch(DVector::zeros(n_states)),
            ideal_response_buf: CloneScratch(DVector::zeros(n_states)),
            ideal_floor_trial_u: CloneScratch(DVector::zeros(n_inputs)),
            ideal_floor_coeff,
            ideal_floor_flux,
            ideal_floor_flux_next,
            latent_buf,
            exterior_surface_temps,
            initial_exterior_surface_temps,
            initial_interior_surface_temps,
            initial_interior_surface_prev_temps,
            initial_prev_zone_temps_c,
            ext_temps_save_buf,
            env_cache: EnvInputSnapshot {
                identity: EnvIdentity {
                    current_time: env.current_time,
                    schedule_row: env.schedule_row,
                    time_step_secs: env.time_step_secs(),
                    outdoor_temp_c: env.weather.outdoor_temp_c,
                    outdoor_humidity_ratio: env.weather.outdoor_humidity_ratio,
                    outdoor_wet_bulb_c: env.weather.outdoor_wet_bulb_c,
                    outdoor_enthalpy_j_kg: env.weather.outdoor_enthalpy_j_kg,
                    wind_speed_m_s: env.weather.wind_speed_m_s,
                    wind_dir_deg: env.weather.wind_dir_deg,
                    ground_temp_c: env.weather.ground_temp_c,
                    sky_temp_c: env.weather.sky_temp_c,
                    pressure_kpa: env.weather.pressure_kpa,
                    ghi_w_m2: env.weather.ghi_w_m2,
                    dni_w_m2: env.weather.dni_w_m2,
                    dhi_w_m2: env.weather.dhi_w_m2,
                    solar_altitude_deg: env.weather.solar_altitude_deg,
                    solar_azimuth_deg: env.weather.solar_azimuth_deg,
                    mains_temp_c: env.weather.mains_temp_c,
                    rainfall_m: env.weather.rainfall_m,
                    ground_albedo: env.weather.ground_albedo,
                    ground_t_mean_c: env.weather.ground_t_mean_c,
                    ground_t_amplitude_c: env.weather.ground_t_amplitude_c,
                    ground_phase_day: env.weather.ground_phase_day,
                    day_of_year: env.weather.day_of_year,
                    solar_irradiance: Vec::new(),
                },
                x: DVector::zeros(n_states),
                ext_temps_warm_start: Vec::with_capacity(n_ext_surfaces),
                env_u: DVector::zeros(n_inputs),
                ext_temps_fixed_point: Vec::with_capacity(n_ext_surfaces),
                window_solar_injected_w: 0.0,
                window_through_glass_w: 0.0,
                opaque_solar_w: 0.0,
                exterior_lwr_w: 0.0,
                #[cfg(feature = "observe")]
                skin_solver_iterations: 0,
                #[cfg(feature = "observe")]
                skin_solver_memo_hits: 0,
                #[cfg(feature = "observe")]
                skin_solver_full_bracket_fallbacks: 0,
                #[cfg(feature = "observe")]
                max_skin_bracket_k: 0.0,
                #[cfg(feature = "observe")]
                max_skin_residual_k: 0.0,
                #[cfg(any(debug_assertions, feature = "observe_detailed"))]
                ext_surface_diag: Vec::new(),
                #[cfg(any(debug_assertions, feature = "observe_detailed"))]
                window_solar_diag: Vec::new(),
            },
            env_cache_valid: false,
            environment_evaluations: 0,
            full_prepare_calls: 0,
            preview_duct_context_calls: 0,
            last_prepared_natural_vent_flow_m3_s: 0.0,
            last_prepared_duct_step_context: hares_physics::duct_model::DuctStepContext::default(),
            mass_nodes,
            // Pre-allocate the observe-gated per-zone jacket-loss buffer at
            // init (hot-path discipline: no per-timestep heap allocation).
            // `prepare_inputs` refills it in place each step, reusing the
            // allocation via `std::mem::take` before the struct is replaced.
            component_gains: EnvelopeComponentGains {
                #[cfg(feature = "observe")]
                jacket_loss_by_zone: Vec::with_capacity(n_zones_for_latent),
                by_zone: initial_by_zone.clone(),
                ..EnvelopeComponentGains::default()
            },
            interior_surf_temps_buf: Vec::with_capacity(max_interior_surfaces),
            interior_surf_base_buf: Vec::with_capacity(max_interior_surfaces),
            interior_surf_prev_buf: Vec::with_capacity(max_interior_surfaces),
            interior_surface_temps_save_buf: interior_surface_temps.clone(),
            interior_surface_prev_temps_save_buf: interior_surface_prev_temps.clone(),
            interior_surface_temps,
            interior_surface_prev_temps,
            infiltration_buf: Vec::with_capacity(env.zones.len()),
            last_prepared_air_density_kg_m3: None,
            zone_scheduled_flows_buf: CloneScratch::from(Vec::with_capacity(
                n_zone_scheduled_flows,
            )),
            airflow_cache: AirflowCache::default(),
            natural_ventilation_model,
            natural_ventilation_open_fraction_override: None,
            infiltration_by_zone_buf: Vec::with_capacity(env.zones.len()),
            by_zone_gains_buf: CloneScratch::from(initial_by_zone),
            solar_absorbed_buf: Vec::with_capacity(max_interior_surfaces),
            lwr_by_zone_buf: Vec::with_capacity(n_lwr_zones),
            window_solar_by_zone_buf: CloneScratch::from({
                let mut zones: Vec<ZoneId> = env.zones.iter().map(|z| z.id).collect();
                zones.sort_unstable();
                zones
                    .into_iter()
                    .map(|zone| (zone, 0.0))
                    .collect::<Vec<_>>()
            }),
            window_through_glass_by_zone_buf: CloneScratch::from({
                let mut zones: Vec<ZoneId> = env.zones.iter().map(|z| z.id).collect();
                zones.sort_unstable();
                zones
                    .into_iter()
                    .map(|zone| (zone, 0.0))
                    .collect::<Vec<_>>()
            }),
            window_exterior_lwr_w: 0.0,
            skin_bracket_air_bits: u64::MAX,
            skin_y_lo: 0.0,
            skin_y_hi: 0.0,
            skin_max_slope: 0.0,
            skin_x_tol_y: 0.0,
            #[cfg(feature = "observe")]
            skin_solver_iterations: 0,
            #[cfg(feature = "observe")]
            skin_solver_memo_hits: 0,
            #[cfg(feature = "observe")]
            skin_solver_full_bracket_fallbacks: 0,
            #[cfg(feature = "observe")]
            max_skin_bracket_k: 0.0,
            #[cfg(feature = "observe")]
            max_skin_residual_k: 0.0,
            opaque_exterior_lwr_w: 0.0,
            tarp_negative_delta_skips: 0,
            solar_irr_slot_buf: HashMap::with_capacity(
                n_ext_surfaces.max(env.weather.solar_irradiance.len()),
            ),
            solar_slot_map_keys: Vec::with_capacity(env.weather.solar_irradiance.len()),
            solar_irradiance_capacity: env.weather.solar_irradiance.len(),
            zone_exchange_rows,
            opaque_exterior_solar_w: 0.0,
            lwr_net_flux_buf: Vec::with_capacity(max_interior_surfaces),
            lwr_net_flux_prev_buf: Vec::with_capacity(max_interior_surfaces),
            per_boundary_static_r_film,
            abs_cos_tilt,
            per_injection_cos_tilt,
            floor_buoyancy_flux_buf: vec![0.0f64; n_floor_buoyancy_surfaces],
            floor_buoyancy_responses,
            floor_buoyancy_by_diagnostic,
            floor_buoyancy_d_agg: vec![0.0f64; n_states],
            floor_buoyancy_base_next: DVector::zeros(n_states),
            floor_buoyancy_pre_u: DVector::zeros(n_inputs),
            floor_buoyancy_pre_u_save_buf: DVector::zeros(n_inputs),
            floor_buoyancy_trial_u: DVector::zeros(n_inputs),
            floor_buoyancy_work_u: DVector::zeros(n_inputs),
            floor_buoyancy_base_next_ref: DVector::zeros(n_states),
            floor_buoyancy_zone_gain: vec![0.0f64; n_states],
            floor_buoyancy_response_buf: DVector::zeros(n_states),
            floor_buoyancy_single_response_valid: false,
            floor_buoyancy_single_fold_valid: false,
            floor_buoyancy_single_fold_zone_row: 0,
            floor_buoyancy_single_fold_zone_col: 0,
            floor_buoyancy_single_fold_gain_key: None,
            floor_buoyancy_single_fold_beta: 0.0,
            floor_buoyancy_single_fold_r_eff: 0.0,
            #[cfg(test)]
            floor_buoyancy_single_response_misses: 0,
            #[cfg(test)]
            floor_buoyancy_single_fold_misses: 0,
            prev_zone_temps_c: env.zones.iter().map(|z| (z.id, z.temperature_c)).collect(),
            radiant_weights_buf: Vec::with_capacity(max_radiant_surfaces),
            prepared_solar_zones,
            prepared_solar_zone_index,
            resolved_windows: Vec::with_capacity(env.weather.solar_irradiance.len()),
            solar_beam_stamp: 0,
            prepared_exterior_surfaces,
            prepared_window_surfaces,
            zero_transfer_columns: Arc::new(zero_transfer_columns),
            lwr_surfaces_buf: Vec::with_capacity(max_interior_surfaces),
            lwr_linearised_warned_zones: HashSet::new(),
            // One spare slot beyond the zone count: these per-zone maps fill
            // lazily, and growing a map at its zone-count capacity on a first
            // insertion would allocate in the steady-state solve.
            energy_balance_residuals: HashMap::with_capacity(n_zones_for_latent + 1),
            zone_air_stored_w: HashMap::with_capacity(n_zones_for_latent + 1),
            zone_temps_output_indices,
            zone_energy_residuals_buf: Vec::with_capacity(zone_energy_balance_specs.len()),
            zone_energy_balance_specs,
            zone_coupling_indices,
            zone_sensible_columns,
            zone_solve_indices,
            balance_node_terms,
            ideal_capacity_failure_counts: HashMap::with_capacity(n_zones_for_latent + 1),
            last_good_capacity_w: HashMap::with_capacity(n_zones_for_latent + 1),
            non_hvac_zone_input_w: HashMap::with_capacity(n_zones_for_latent + 1),
            non_port_zone_input_buf: Vec::with_capacity(n_zones_for_latent),
            non_port_zone_input_w: Vec::with_capacity(n_zones_for_latent),
            non_hvac_port_input_buf: DVector::zeros(n_inputs),
            non_hvac_port_input_w: DVector::zeros(n_inputs),
            prepared_non_hvac_port_sources: Vec::with_capacity(n_inputs),
            late_non_hvac_port_input_delta: DVector::zeros(n_inputs),
            input_phase: ThermalInputPhase::Unprepared,
            ideal_background_buf: DVector::zeros(n_inputs),
            ideal_capacity_degraded_zones: HashSet::new(),
            ideal_capacity_degraded_warned_zones: HashSet::new(),
            ideal_capacity_warned_zones: HashSet::new(),
            zone_temps_buf,
            latent_pairs_buf: Vec::with_capacity(n_zones_for_latent),
            custom_payload_buf: Vec::with_capacity(n_zones_for_latent * 5),
            lwr_coupling_buf: Vec::with_capacity(n_ext_surfaces),
            window_live_delta_ua_buf: Vec::with_capacity(n_ext_surfaces),
            window_diagnostic_by_surface,
            window_diagnostic_residual_w,
            skin_damping_buf: Vec::with_capacity(n_ext_surfaces),
            full_system_stored_energy_w: 0.0,
            thermal_balance_q_gains: Vec::with_capacity(n_zones_for_latent.max(1)),
            thermal_balance_q_loss: 0.0,
            balance_buf_a: DVector::<f64>::zeros(n_states),
            balance_buf_b: DVector::<f64>::zeros(n_states),
            balance_buf_c: DVector::<f64>::zeros(n_states),
            balance_d_agg: vec![0.0f64; n_states],
            #[cfg(any(test, debug_assertions))]
            port_receipt_w: 0.0,
            #[cfg(any(test, debug_assertions))]
            port_receipt_uncoupled_w: 0.0,
            #[cfg(any(test, debug_assertions))]
            port_receipt_gap_w: 0.0,
            #[cfg(any(test, debug_assertions))]
            port_receipt_u_buf: DVector::<f64>::zeros(n_inputs),
            #[cfg(any(test, debug_assertions))]
            port_receipt_buoyancy_flux_buf: vec![0.0; n_floor_buoyancy_surfaces],
            #[cfg(any(test, debug_assertions))]
            port_receipt_bd_buf: DVector::<f64>::zeros(n_states),
            #[cfg(any(debug_assertions, feature = "observe_detailed"))]
            ext_surface_diag_buf: Vec::with_capacity(n_ext_surfaces),
            #[cfg(any(debug_assertions, feature = "observe_detailed"))]
            int_surface_diag_buf: Vec::with_capacity(max_interior_surfaces),
            #[cfg(any(debug_assertions, feature = "observe_detailed"))]
            window_solar_diag_buf: Vec::with_capacity(n_windows),
            cached_outdoor_temp_c: env.weather.outdoor_temp_c,
            cached_ground_temps_c: vec![0.0; n_ground_drivers],
            kiva_temperatures_buf: vec![0.0; ground_system.kiva_driver_count()],
            ground_temp_cache,
            ground_system,
        })
    }

    #[must_use]
    pub fn state(&self) -> &DVector<f64> {
        &self.x
    }

    /// The environment half's evaluation count since construction: how many
    /// times the input build has run the outdoor/solar/exterior-solar/
    /// exterior-longwave passes. The reuse instrument for the prepare-then-
    /// integrate sequence: an ordinary step evaluates the half once per
    /// `build_input_vector` call (two per step); a step whose integrate
    /// phase adopts the prepare phase's captured evaluation runs it once.
    #[must_use]
    pub fn environment_evaluations(&self) -> u64 {
        self.environment_evaluations
    }

    /// The number of successful full prepares since construction. The
    /// production StarMesh pipeline commits each step's solver inputs with
    /// one full prepare; preview fallbacks and latch or reconciliation
    /// re-prepares add to the count.
    #[must_use]
    pub fn full_prepare_calls(&self) -> u64 {
        self.full_prepare_calls
    }

    /// The number of successful lightweight duct-context previews since
    /// construction. A preview validates its duct-flow inputs and computes
    /// the context without committing any solver state.
    #[must_use]
    pub fn preview_duct_context_calls(&self) -> u64 {
        self.preview_duct_context_calls
    }

    /// The number of airflow solves that actually computed instead of
    /// restoring an `AirflowCache` hit. The instrument for asserting the
    /// lightweight preview does not add an airflow solve to a step.
    #[must_use]
    pub fn airflow_computations(&self) -> u64 {
        self.airflow_computations
    }

    /// Stages the reuse capture's validity inputs before the environment
    /// half runs: the environment identity, the state vector, and the
    /// exterior warm start the half's fixed-point iteration will start
    /// from. Called only from the prepare phase's build; a fresh
    /// evaluation on any other path never stages.
    fn stage_env_cache(&mut self, env: &EnvironmentState) {
        // Staging starts a new capture: until the environment half completes,
        // the previous payload must not be reusable under the new identity.
        self.env_cache_valid = false;
        self.env_cache.identity.capture(env);
        let cache = &mut self.env_cache;
        if cache.x.len() == self.x.len() {
            cache.x.copy_from_slice(self.x.as_slice());
        } else {
            cache.x = self.x.clone();
        }
        cache
            .ext_temps_warm_start
            .clone_from(&self.exterior_surface_temps);
    }

    /// Completes the reuse capture after the environment half ran: the
    /// half's contribution to `u`, the converged exterior fixed point, and
    /// the half's diagnostics. The `env_cache_valid` flag turns true only
    /// here: an error between staging and this point leaves no capture.
    fn complete_env_cache(
        &mut self,
        u: &DVector<f64>,
        window_solar: config::WindowSolarTotals,
        opaque_solar_w: f64,
        exterior_lwr_w: f64,
    ) {
        let cache = &mut self.env_cache;
        if cache.env_u.len() == u.len() {
            cache.env_u.copy_from_slice(u.as_slice());
        } else {
            cache.env_u = u.clone();
        }
        cache
            .ext_temps_fixed_point
            .clone_from(&self.exterior_surface_temps);
        cache.window_solar_injected_w = window_solar.injected_w;
        cache.window_through_glass_w = window_solar.through_glass_w;
        cache.opaque_solar_w = opaque_solar_w;
        cache.exterior_lwr_w = exterior_lwr_w;
        #[cfg(feature = "observe")]
        {
            cache.skin_solver_iterations = self.skin_solver_iterations;
            cache.skin_solver_memo_hits = self.skin_solver_memo_hits;
            cache.skin_solver_full_bracket_fallbacks = self.skin_solver_full_bracket_fallbacks;
            cache.max_skin_bracket_k = self.max_skin_bracket_k;
            cache.max_skin_residual_k = self.max_skin_residual_k;
        }
        #[cfg(any(debug_assertions, feature = "observe_detailed"))]
        {
            cache
                .ext_surface_diag
                .clone_from(&self.ext_surface_diag_buf);
            cache
                .window_solar_diag
                .clone_from(&self.window_solar_diag_buf);
        }
        self.env_cache_valid = true;
    }

    /// The reuse check: the three inputs the environment half reads must be
    /// exactly the capture's. Exact equality on every field: the half is a
    /// deterministic function of (env, x, warm start), so an identical input
    /// state reproduces the captured work bitwise, and any change rebuilds.
    fn env_cache_reusable(&self, env: &EnvironmentState) -> bool {
        let cache = &self.env_cache;
        dvector_bits_eq(&self.x, &cache.x)
            && slice_bits_eq(
                &self.exterior_surface_temps,
                cache.ext_temps_warm_start.as_slice(),
            )
            && cache.identity.matches(env)
    }

    /// Clears the shared ideal-capacity solve prefix: the caller is about to
    /// change (or has changed) the step's `x` or `last_u` that the prefix was
    /// computed from, so a cached prefix would be stale. The cached `N·x` is
    /// cleared with it because it depends on `x`; callers that only change
    /// `u` use [`Self::invalidate_solve_prefix`] to keep the `N·x` reuse.
    #[inline]
    fn invalidate_shared_prefix(&mut self) {
        self.shared_prefix_valid = false;
        self.n_x_valid = false;
        self.solve_scratch.invalidate_prefix();
        self.invalidate_floor_buoyancy_solve_cache();
    }

    /// Clears only the `u`-dependent ideal-capacity solve prefix, keeping the
    /// cached `N·x`. The `integrate` phase rebuilds `u` but not `x`, so its
    /// `N·x` survives into the step and balance; the token check in the step
    /// guards a model switch.
    #[inline]
    fn invalidate_solve_prefix(&mut self) {
        self.shared_prefix_valid = false;
        self.solve_scratch.invalidate_prefix();
        self.invalidate_floor_buoyancy_solve_cache();
    }

    /// Clears the cached `N·x` after the step's state swap: the next step's
    /// `x` differs, so the product is stale.
    #[inline]
    fn invalidate_n_x(&mut self) {
        self.n_x_valid = false;
    }

    /// Invalidates the Woodbury factorization and its model token together.
    fn invalidate_woodbury_factorization(&mut self) {
        self.woodbury_factorized_model = None;
        self.woodbury_scratch.invalidate_factorization();
        self.solve_scratch.invalidate_gain_cache();
        self.invalidate_floor_buoyancy_solve_cache();
    }

    /// Clears the same-step single-surface buoyancy response and fold
    /// coefficients whenever the active model, state, or coupling operator
    /// can change.
    fn invalidate_floor_buoyancy_solve_cache(&mut self) {
        self.floor_buoyancy_single_response_valid = false;
        self.floor_buoyancy_single_fold_valid = false;
        self.floor_buoyancy_single_fold_gain_key = None;
    }

    /// Factors `coupling_buf` or `last_coupling` into the Woodbury scratch
    /// when the cached factorization does not already match the active model
    /// variant and coupling operator. On an operator match with finite driving
    /// temperatures the cached factors are reused and the scratch's RHS driving
    /// temperatures are refreshed to the current couplings; a non-finite
    /// driving temperature fails the reuse check and falls through to validated
    /// factorization. Zero allocation, fail-closed: the cache token is cleared
    /// before every factor attempt so a failed factorization cannot leave stale
    /// validity behind.
    #[inline(always)]
    fn factor_woodbury_couplings(
        &mut self,
        use_last_coupling: bool,
        couplings_validated: bool,
        error_prefix: &str,
    ) -> std::result::Result<(), HaresError> {
        let token = ActiveModelToken(self.active_flow_model);
        {
            let couplings = if use_last_coupling {
                &self.last_coupling
            } else {
                &self.coupling_buf
            };
            if self.woodbury_factorized_model == Some(token)
                && self
                    .woodbury_scratch
                    .reuse_factorization_for_couplings(couplings)
            {
                return Ok(());
            }
        }
        self.woodbury_factorized_model = None;
        self.solve_scratch.invalidate_gain_cache();
        self.invalidate_floor_buoyancy_solve_cache();
        #[cfg(test)]
        {
            self.woodbury_factorizations += 1;
        }
        let result = {
            let couplings = if use_last_coupling {
                &self.last_coupling
            } else {
                &self.coupling_buf
            };
            let model = match self.active_flow_model {
                Some(idx) => &self.config.ventilation.flow_models[idx].model,
                None => &self.model,
            };
            if couplings_validated {
                model.factor_column_couplings_validated(couplings, &mut self.woodbury_scratch)
            } else {
                model.factor_column_couplings(couplings, &mut self.woodbury_scratch)
            }
        };
        result.map_err(|err| HaresError::Envelope(format!("{error_prefix}: {err}")))?;
        self.woodbury_factorized_model = Some(token);
        Ok(())
    }

    /// Factors `last_coupling` into the solver's Woodbury scratch when the
    /// current factorization is missing or stale. Zero allocation, fail-closed.
    fn ensure_woodbury_factorization(&mut self) -> std::result::Result<(), HaresError> {
        self.factor_woodbury_couplings(
            true,
            false,
            "woodbury coupling factorization failed for last_coupling",
        )
    }

    /// Ensures the coupling buffers carry their construction capacity. A
    /// solver cloned from another (for example a design-day scratch copy)
    /// clones empty Vecs with zero capacity; reserving here keeps the
    /// capacity invariant without allocating in a steady-state solver.
    fn ensure_coupling_buffer_capacities(&mut self) {
        let max_columns = self.max_column_couplings;
        let max_diag = self.max_diag_couplings;
        let reserve = |buf: &mut Vec<ColumnCoupling>| {
            if buf.capacity() < max_columns {
                let additional = max_columns.saturating_sub(buf.len());
                buf.reserve_exact(additional);
            }
        };
        reserve(&mut self.raw_coupling_buf);
        reserve(&mut self.coupling_buf);
        reserve(&mut self.last_coupling);
        if self.legacy_coupling_buf.capacity() < max_columns + max_diag {
            let additional =
                (max_columns + max_diag).saturating_sub(self.legacy_coupling_buf.len());
            self.legacy_coupling_buf.reserve_exact(additional);
        }
        if self.diag_coupling_buf.capacity() < max_diag {
            let additional = max_diag.saturating_sub(self.diag_coupling_buf.len());
            self.diag_coupling_buf.reserve_exact(additional);
        }
        if let Some(diag) = self.last_diag_coupling.as_mut()
            && diag.capacity() < max_diag
        {
            let additional = max_diag.saturating_sub(diag.len());
            diag.reserve_exact(additional);
        }

        // Exterior evaluation buffers have the same clone-of-an-empty-Vec
        // hazard as the coupling lists. Restore calls this routine before the
        // resumed step, so live LWR, window residuals, skin damping, and
        // debug diagnostics all reuse their construction-time capacity.
        let n_ext = self.config.exterior_surfaces.len();
        if self.lwr_coupling_buf.capacity() < n_ext {
            let additional = n_ext.saturating_sub(self.lwr_coupling_buf.len());
            self.lwr_coupling_buf.reserve_exact(additional);
        }
        if self.window_live_delta_ua_buf.capacity() < n_ext {
            let additional = n_ext.saturating_sub(self.window_live_delta_ua_buf.len());
            self.window_live_delta_ua_buf.reserve_exact(additional);
        }
        if self.skin_damping_buf.capacity() < n_ext {
            let additional = n_ext.saturating_sub(self.skin_damping_buf.len());
            self.skin_damping_buf.reserve_exact(additional);
        }
        #[cfg(any(debug_assertions, feature = "observe_detailed"))]
        if self.ext_surface_diag_buf.capacity() < n_ext {
            let additional = n_ext.saturating_sub(self.ext_surface_diag_buf.len());
            self.ext_surface_diag_buf.reserve_exact(additional);
        }
    }

    /// Rehydrates every scratch capacity a cloned solver resets to empty or
    /// truncates to its live length, including coupling/exterior buffers and
    /// clone-reset scratch storage, so the first step after a checkpoint
    /// restore allocates nothing.
    fn ensure_restore_scratch_capacities(&mut self) {
        fn reserve<T>(buf: &mut Vec<T>, capacity: usize) {
            if buf.capacity() < capacity {
                buf.reserve_exact(capacity.saturating_sub(buf.len()));
            }
        }
        fn reserve_map<K: Eq + std::hash::Hash, V>(map: &mut HashMap<K, V>, capacity: usize) {
            if map.capacity() < capacity {
                map.reserve(capacity.saturating_sub(map.len()));
            }
        }
        fn reserve_set<T: Eq + std::hash::Hash>(set: &mut HashSet<T>, capacity: usize) {
            if set.capacity() < capacity {
                set.reserve(capacity.saturating_sub(set.len()));
            }
        }
        self.ensure_coupling_buffer_capacities();
        let n_states = self.x.len();
        let n_inputs = self.last_u.len();
        let ideal_zone_count = self.zone_solve_indices.len();
        let ideal_matrix_len = ideal_zone_count.saturating_mul(ideal_zone_count);
        let max_interior_surfaces = self
            .config
            .interior_lwr_zones
            .iter()
            .map(|zone| zone.surfaces.len())
            .max()
            .unwrap_or(0);
        let solar_max = self
            .config
            .interior_solar_zones
            .iter()
            .map(|zone| zone.surfaces.len())
            .max()
            .unwrap_or(0);
        let max_radiant_surfaces = max_interior_surfaces.max(solar_max);
        let zone_count = self.zone_temps_buf.len();
        let n_lwr_zones = self.config.interior_lwr_zones.len();
        let n_ext = self.config.exterior_surfaces.len();
        let solar_capacity = self.solar_irradiance_capacity;
        #[cfg(any(debug_assertions, feature = "observe_detailed"))]
        let n_windows = self.config.window_properties.len();
        reserve(&mut self.latent_buf, zone_count);
        reserve(
            &mut self.resolve_backup.last_coupling,
            self.max_column_couplings,
        );
        reserve(
            &mut self.resolve_backup.last_diag_coupling,
            self.max_diag_couplings,
        );
        reserve(&mut self.resolve_backup.non_port_zone_input_w, zone_count);
        reserve_set(
            &mut self.resolve_backup.ideal_capacity_degraded_zones,
            zone_count,
        );
        reserve(&mut self.env_cache.ext_temps_warm_start, n_ext);
        reserve(&mut self.env_cache.ext_temps_fixed_point, n_ext);
        reserve(
            &mut self.env_cache.identity.solar_irradiance,
            solar_capacity,
        );
        #[cfg(any(debug_assertions, feature = "observe_detailed"))]
        {
            reserve(&mut self.env_cache.ext_surface_diag, n_ext);
            reserve(&mut self.env_cache.window_solar_diag, n_windows);
        }
        reserve(&mut self.interior_surf_temps_buf, max_interior_surfaces);
        reserve(&mut self.interior_surf_base_buf, max_interior_surfaces);
        reserve(&mut self.interior_surf_prev_buf, max_interior_surfaces);
        reserve(&mut self.infiltration_buf, zone_count);
        reserve(&mut self.infiltration_by_zone_buf, zone_count);
        reserve(&mut self.component_gains.infiltration_by_zone, zone_count);
        reserve(&mut self.solar_absorbed_buf, max_radiant_surfaces);
        reserve(&mut self.lwr_by_zone_buf, n_lwr_zones);
        reserve(&mut self.component_gains.interior_lwr_by_zone, n_lwr_zones);
        #[cfg(feature = "observe")]
        reserve(&mut self.component_gains.jacket_loss_by_zone, zone_count);
        reserve(&mut self.lwr_net_flux_buf, max_interior_surfaces);
        reserve(&mut self.lwr_net_flux_prev_buf, max_interior_surfaces);
        reserve(&mut self.lwr_surfaces_buf, max_interior_surfaces);
        reserve(
            &mut self.zone_energy_residuals_buf,
            self.zone_energy_balance_specs.len(),
        );
        reserve(&mut self.non_port_zone_input_buf, zone_count);
        reserve(&mut self.non_port_zone_input_w, zone_count);
        reserve(&mut self.prepared_non_hvac_port_sources, n_inputs);
        reserve(&mut self.latent_pairs_buf, zone_count);
        reserve(&mut self.custom_payload_buf, zone_count * 5);
        reserve(&mut self.thermal_balance_q_gains, zone_count.max(1));
        reserve(&mut self.radiant_weights_buf, max_radiant_surfaces);
        #[cfg(any(debug_assertions, feature = "observe_detailed"))]
        {
            reserve(&mut self.int_surface_diag_buf, max_interior_surfaces);
            reserve(&mut self.window_solar_diag_buf, n_windows);
            reserve(&mut self.component_gains.ext_surface_diag, n_ext);
            reserve(
                &mut self.component_gains.int_surface_diag,
                max_interior_surfaces,
            );
            reserve(&mut self.component_gains.window_solar_diag, n_windows);
        }
        reserve_map(&mut self.solar_irr_slot_buf, n_ext.max(solar_capacity));
        reserve(&mut self.solar_slot_map_keys, solar_capacity);
        reserve(&mut self.resolved_windows, solar_capacity);
        reserve_map(&mut self.energy_balance_residuals, zone_count + 1);
        reserve_map(&mut self.zone_air_stored_w, zone_count + 1);
        reserve_map(&mut self.ideal_capacity_failure_counts, zone_count + 1);
        // Keep one spare slot so lazily inserted per-zone entries cannot
        // trigger hot-path growth after restore.
        reserve_map(&mut self.last_good_capacity_w, zone_count + 1);
        reserve_map(&mut self.non_hvac_zone_input_w, zone_count + 1);
        reserve_set(&mut self.ideal_capacity_degraded_zones, zone_count);
        reserve_set(&mut self.ideal_capacity_degraded_warned_zones, zone_count);
        reserve_set(&mut self.ideal_capacity_warned_zones, zone_count);
        reserve_set(&mut self.lwr_linearised_warned_zones, zone_count);
        self.woodbury_scratch.ensure_restore_capacities();
        self.airflow_cache.ensure_capacities(
            zone_count,
            self.config.ventilation.zone_flow_m3_s.len(),
            self.config.ventilation.zone_flow_schedule_cols.len(),
        );
        self.doorway_raw_buf = nalgebra::DVector::zeros(n_states).into();
        self.doorway_response_buf = nalgebra::DVector::zeros(n_states).into();
        self.combined_balance_ext = nalgebra::DVector::zeros(n_states).into();
        self.combined_balance_int = nalgebra::DVector::zeros(n_states).into();
        self.combined_balance_aff = nalgebra::DVector::zeros(n_states).into();
        self.combined_balance_tmp = nalgebra::DVector::zeros(n_states).into();
        self.ideal_gain_matrix = CloneScratch::from(vec![0.0_f64; ideal_matrix_len]);
        self.ideal_system_matrix = CloneScratch::from(vec![0.0_f64; ideal_matrix_len]);
        self.ideal_gain_lu.ensure_capacity(ideal_zone_count);
        self.ideal_request_zones = CloneScratch::from(Vec::with_capacity(ideal_zone_count));
        self.ideal_order = CloneScratch::from(Vec::with_capacity(ideal_zone_count));
        self.ideal_active_order = CloneScratch::from(Vec::with_capacity(ideal_zone_count));
        self.ideal_base_temps = CloneScratch::from(vec![0.0_f64; ideal_zone_count]);
        self.ideal_final_temps = CloneScratch::from(vec![0.0_f64; ideal_zone_count]);
        self.ideal_capacities = CloneScratch::from(vec![0.0_f64; ideal_zone_count]);
        self.ideal_neutral_buf = CloneScratch::from(vec![0.0_f64; ideal_zone_count]);
        self.ideal_targets = CloneScratch::from(vec![0.0_f64; ideal_zone_count]);
        self.ideal_heat_bounds = CloneScratch::from(vec![0.0_f64; ideal_zone_count]);
        self.ideal_cool_bounds = CloneScratch::from(vec![0.0_f64; ideal_zone_count]);
        self.ideal_target_kind = CloneScratch::from(vec![0_u8; ideal_zone_count]);
        self.ideal_active = CloneScratch::from(vec![false; ideal_zone_count]);
        self.ideal_rhs_buf = CloneScratch::from(vec![0.0_f64; ideal_zone_count]);
        self.ideal_single_out_buf = CloneScratch::from(Vec::with_capacity(1));
        self.ideal_base_state = nalgebra::DVector::zeros(n_states).into();
        self.ideal_raw_buf = nalgebra::DVector::zeros(n_states).into();
        self.ideal_response_buf = nalgebra::DVector::zeros(n_states).into();
        self.ideal_floor_trial_u = nalgebra::DVector::zeros(n_inputs).into();
        self.zone_scheduled_flows_buf = CloneScratch::from(Vec::with_capacity(
            self.config.ventilation.zone_flow_schedule_cols.len(),
        ));
        let mut zone_ids: Vec<ZoneId> = self.wiring.zone_state_indices.keys().copied().collect();
        zone_ids.sort_unstable();
        self.by_zone_gains_buf = CloneScratch::from(
            zone_ids
                .iter()
                .map(|&zone| (zone, ZoneEnvelopeGains::default()))
                .collect::<Vec<_>>(),
        );
        self.window_solar_by_zone_buf =
            CloneScratch::from(zone_ids.iter().map(|&zone| (zone, 0.0)).collect::<Vec<_>>());
        self.window_through_glass_by_zone_buf =
            CloneScratch::from(zone_ids.iter().map(|&zone| (zone, 0.0)).collect::<Vec<_>>());
    }

    /// Builds the legacy diagonal tuple list combining the column couplings
    /// and the `PerStepTarp` diagonal entries. Retained only so the
    /// experimental per-step TARP path keeps its historical diagonal operator
    /// alongside the full-column production operator. Every divisor is
    /// validated before the operator can reach a step or ideal-input solve.
    fn build_legacy_couplings(&mut self) -> std::result::Result<(), HaresError> {
        self.legacy_coupling_buf.clear();
        self.balance_d_agg.fill(0.0);
        let model = match self.active_flow_model {
            Some(idx) => &self.config.ventilation.flow_models[idx].model,
            None => &self.model,
        };
        let b_eff = model.b_eff();
        for cc in &self.coupling_buf {
            let b_coeff = b_eff[(cc.state_idx, cc.input_col)];
            let d = cc.conductance_w_k * b_coeff;
            let forcing =
                cc.conductance_w_k * cc.driving_temp_c * b_coeff + d * self.x[cc.state_idx];
            if !d.is_finite() || !forcing.is_finite() {
                return Err(HaresError::Envelope(format!(
                    "combined legacy coupling has a non-finite coefficient or forcing at state {}",
                    cc.state_idx
                )));
            }
            self.balance_d_agg[cc.state_idx] += d;
            self.legacy_coupling_buf.push((cc.state_idx, d, forcing));
        }
        for &(state_idx, d, forcing) in &self.diag_coupling_buf {
            if !d.is_finite() || !forcing.is_finite() {
                return Err(HaresError::Envelope(format!(
                    "combined legacy coupling has a non-finite coefficient or forcing at state {state_idx}"
                )));
            }
            self.balance_d_agg[state_idx] += d;
        }
        self.legacy_coupling_buf
            .extend_from_slice(&self.diag_coupling_buf);
        validate_legacy_divisor(&self.balance_d_agg).map_err(HaresError::Envelope)
    }

    /// Assembles the full input vector from outdoor, solar, LWR, and port
    /// contributions. Updates `self.component_gains` for diagnostics.
    /// Populates `self.infiltration_buf` with per-zone coupling terms.
    ///
    /// `capture_env` marks the prepare phase's call: that call always
    /// evaluates the environment half and stages the capture for the same
    /// step's integrate build (which passes `false` and adopts the capture
    /// when the reuse check passes). See `env_cache_valid` for the capture's
    /// validity window and its invalidation events.
    ///
    /// Returns `(u, latent_by_zone)` where the infiltration couplings are
    /// stored in `self.infiltration_buf` for the active integration operator.
    /// Run-path checks surfaced here (air density screen) are unconditional
    /// typed errors.
    /// Restores zone-indexed scratch buffers cloned without their allocations.
    /// Construction and snapshot restore always populate all three buffers
    /// together, so one check is the sentinel for the whole set.
    #[inline(always)]
    fn ensure_zone_scratch(&mut self, env: &EnvironmentState) {
        if !self.by_zone_gains_buf.is_empty() {
            return;
        }
        let mut zones: Vec<ZoneId> = env.zones.iter().map(|zone| zone.id).collect();
        zones.sort_unstable();
        self.by_zone_gains_buf.extend(
            zones
                .iter()
                .map(|&zone| (zone, ZoneEnvelopeGains::default())),
        );
        self.window_solar_by_zone_buf
            .extend(zones.iter().map(|&zone| (zone, 0.0)));
        self.window_through_glass_by_zone_buf
            .extend(zones.iter().map(|&zone| (zone, 0.0)));
    }

    fn build_input_vector(
        &mut self,
        ports: &PortSlots,
        env: &EnvironmentState,
        capture_env: bool,
        control: AirflowControl,
    ) -> std::result::Result<(DVector<f64>, ZoneLatentLoads), HaresError> {
        self.ensure_zone_scratch(env);
        let mut u = std::mem::replace(&mut self.u_buf, DVector::zeros(0));
        let n = self.model.input_dim();
        if u.len() == n {
            u.fill(0.0);
        } else {
            u = DVector::zeros(n);
        }

        // ── Environment half ─────────────────────────────────────────────
        //
        // Outdoor columns, solar distribution, exterior solar, exterior
        // longwave with the skin fixed point. Port-independent, and, with
        // the exterior warm start restored, a deterministic function of (env,
        // x): the prepare phase evaluates it once, captures it, and the same
        // step's integrate phase adopts the capture instead of re-evaluating
        // identical work from an identical warm start. The adoption installs
        // the capture's converged skin fixed point, so the warm start the
        // next step reads is the fresh path's exactly.
        //
        // The interior-longwave pass (ScriptF) and every port- and
        // airflow-dependent pass below are NOT part of this capture: the
        // interior fixed point legitimately advances on each pass (the warm
        // start the next pass reads), and the ports change between the
        // phases. They re-run on every build; the airflow solve has its own
        // bitwise cache (`apply_airflow`), which serves the integrate build
        // when every input it reads is unchanged.
        let reuse = self.env_cache_valid && self.env_cache_reusable(env);
        let window_solar;
        let opaque_solar_w;
        let exterior_lwr_w;
        if reuse {
            // Adopt the capture: the environment contribution to `u`, the
            // converged skin fixed point, and the half's diagnostics. The
            // half's persistent caches (the outdoor/ground temperatures,
            // the solar slot map, the linearised exterior-LWR coupling)
            // still hold the capture's values: nothing between the two
            // builds disturbs them, and a miss refills them.
            u.copy_from_slice(self.env_cache.env_u.as_slice());
            self.exterior_surface_temps
                .copy_from_slice(&self.env_cache.ext_temps_fixed_point);
            window_solar = config::WindowSolarTotals {
                injected_w: self.env_cache.window_solar_injected_w,
                through_glass_w: self.env_cache.window_through_glass_w,
            };
            opaque_solar_w = self.env_cache.opaque_solar_w;
            exterior_lwr_w = self.env_cache.exterior_lwr_w;
            #[cfg(feature = "observe")]
            {
                self.skin_solver_iterations = self.env_cache.skin_solver_iterations;
                self.skin_solver_memo_hits = self.env_cache.skin_solver_memo_hits;
                self.skin_solver_full_bracket_fallbacks =
                    self.env_cache.skin_solver_full_bracket_fallbacks;
                self.max_skin_bracket_k = self.env_cache.max_skin_bracket_k;
                self.max_skin_residual_k = self.env_cache.max_skin_residual_k;
            }
            #[cfg(any(debug_assertions, feature = "observe_detailed"))]
            {
                self.ext_surface_diag_buf
                    .clone_from(&self.env_cache.ext_surface_diag);
                self.window_solar_diag_buf
                    .clone_from(&self.env_cache.window_solar_diag);
            }
            self.env_cache_valid = capture_env;
        } else {
            // A miss starts a fresh evaluation. The previous capture's input
            // vector is not enough on a later retry: this pass clears and
            // rebuilds the exterior coupling buffer, and a failure can leave
            // that buffer cleared while x and the warm start are unchanged.
            self.env_cache_valid = false;
            // Counted once per evaluation: an ordinary step evaluates the
            // half once (the prepare capture) and the integrate build
            // reuses it; the count is the deduplication's instrument. The
            // debug breakdown path re-derives the same passes by hand and
            // deliberately does not count: it is not a step's evaluation.
            self.environment_evaluations += 1;
            if capture_env {
                self.stage_env_cache(env);
            }
            self.apply_outdoor_inputs(&mut u, env)?;
            self.refresh_solar_slot_map(env);

            #[cfg(any(debug_assertions, feature = "observe_detailed"))]
            self.window_solar_diag_buf.clear();
            window_solar = self.apply_solar_inputs(&mut u, env);

            // Absorbed opaque exterior solar [W], both application paths. The
            // non-iterative path injects the full absorbed flux (returned
            // directly); the iterative path (rad_frac > 0) injects only the
            // rad_frac-scaled share, so its full absorbed flux is accumulated
            // per surface during the iterative solve below.
            let opaque_solar_noniter_w = self.apply_exterior_solar_inputs(&mut u, env);
            #[cfg(any(debug_assertions, feature = "observe_detailed"))]
            self.ext_surface_diag_buf.clear();
            // Also accumulates `opaque_exterior_solar_w` (iterative-path absorbed
            // solar) and `opaque_exterior_lwr_w` (net skin LWR, both paths).
            self.apply_exterior_longwave_inputs_iterative(&mut u, env)?;
            opaque_solar_w = opaque_solar_noniter_w + self.opaque_exterior_solar_w;
            // Net exterior LWR at the opaque skins [W], both paths. Neither `u`
            // delta isolates it: the iterative injection mixes solar and LWR at
            // the rad_frac scale, and the non-iterative flux bypasses `u`
            // entirely (full-column Woodbury coupling).
            exterior_lwr_w = self.opaque_exterior_lwr_w;
            if capture_env {
                self.complete_env_cache(&u, window_solar, opaque_solar_w, exterior_lwr_w);
            }
        }
        // Combined absorbed gross at the opaque exterior skins — OCHRE's
        // "{boundary} Ext. Solar Gain (W)" + "{boundary} Ext. LWR Gain (W)"
        // semantics (skin-absorbed flux, not the injected fraction). Windows
        // are excluded: their solar is the window solar pass's and their
        // exterior LWR `window_exterior_lwr_w`.
        let opaque_solar_lwr_w = opaque_solar_w + exterior_lwr_w;
        let window_solar_w = window_solar.injected_w;

        #[cfg(any(debug_assertions, feature = "observe_detailed"))]
        self.int_surface_diag_buf.clear();
        // Interior LWR: ScriptF iterative injection only when not using
        // StarMesh (star-mesh bakes radiation conductances into the A-matrix
        // at construction time, so no per-timestep injection is needed).
        if self.config.interior_lwr_method == crate::boundary_rc::InteriorLwrMethod::ScriptF {
            self.apply_interior_longwave_inputs(&mut u, env)?;
        }
        // Interior LWR: per-zone total LWR exchange activity Σ|q_i|/2 [W].
        // For StarMesh mode this is always 0 (radiation is in the A-matrix).
        // For ScriptF mode this indicates how much radiation exchange is active.
        let interior_lwr_w = self
            .lwr_by_zone_buf
            .iter()
            .find(|(z, _)| *z == self.config.indoor_zone_id)
            .map(|(_, w)| *w)
            .unwrap_or(0.0);

        // Capture the non-port environmental injection already written onto
        // each zone sensible column (window solar, exterior longwave skins,
        // interior ScriptF longwave). The ideal-capacity solve nets this
        // zero-lag term so the HVAC share it returns lands the zone on target.
        self.non_port_zone_input_buf.clear();
        for &(zone, col) in &self.zone_sensible_columns {
            if col < u.len() {
                self.non_port_zone_input_buf.push((zone, u[col]));
            }
        }

        if ports.thermal.is_empty() {
            self.non_hvac_port_input_buf.fill(0.0);
        } else {
            let mut non_hvac_port_input = std::mem::take(&mut self.non_hvac_port_input_buf);
            non_hvac_port_input.fill(0.0);
            let shortwave_is_winter = resnet_is_winter(env.current_time.month());
            self.apply_port_inputs_and_non_hvac(
                &mut u,
                &mut non_hvac_port_input,
                ports,
                shortwave_is_winter,
            );
            self.non_hvac_port_input_buf = non_hvac_port_input;
        }

        // A massless StarMesh ground interface also depends on its siblings'
        // solar/radiant source columns, which are written after the outdoor
        // pass. When those terms exist, refresh the coupled drivers with the
        // complete source vector so the HARES step and exact soil-energy
        // integral use the same floating-surface temperature.
        if self.ground_system.has_cross_surface_sources() {
            self.refresh_kiva_ground_temperatures(&mut u)?;
        }

        let indoor_zone = self.config.indoor_zone_id;
        let multi_zone = self.is_multi_zone();
        let airflow_state = self.airflow_build_state(ports, control);
        let indoor_heat = if multi_zone {
            ports.thermal.iter().fold(
                hares_types::ZoneHeat::default(),
                |mut total, accumulator| {
                    if !self.is_legacy_aggregate_zone(accumulator.zone) {
                        return total;
                    }
                    let heat = accumulator.heat();
                    total.convective_w += heat.convective_w;
                    total.radiant_w += heat.radiant_w;
                    total.shortwave_w += heat.shortwave_w;
                    total.latent_w += heat.latent_w;
                    total
                },
            )
        } else {
            ports
                .thermal
                .iter()
                .find(|t| t.zone == indoor_zone)
                .map(hares_types::ThermalAccumulator::heat)
                .unwrap_or_default()
        };

        let mut latent_by_zone = std::mem::take(&mut self.latent_buf);
        latent_by_zone.clear();

        // The airflow solve, or its cached result when every runtime-mutable
        // input is bitwise unchanged. `rho` is the validated air density the solve
        // already computed, so the diagnostic below never recomputes it.
        let (rho, airflow_reused) = self.apply_airflow(
            env,
            airflow_state.hvac_active,
            airflow_state.close_windows,
            &mut latent_by_zone,
        )?;
        self.coupling_inputs_reusable = reuse && airflow_reused;
        if capture_env {
            // The prepare build's natural-ventilation flow, read by the
            // dwelling pipeline after its open-window prepare to decide
            // whether that solve produced flow worth closing the windows for.
            let indoor_coupling = self.infiltration_buf.iter().find(|c| c.zone == indoor_zone);
            self.last_prepared_natural_vent_flow_m3_s =
                indoor_coupling.map(|c| c.nat_flow_m3_s).unwrap_or(0.0);
            // The same prepare's live duct airflow context, read by the
            // dwelling pipeline before ideal evaluation. The direction is
            // configuration state; the infiltration and mechanical flow are
            // the step's own solved values.
            let raw_infiltration_m3_s = indoor_coupling.map(|c| c.raw_inf_m3_s).unwrap_or(0.0);
            let forced_flow_m3_s = indoor_coupling.map(|c| c.forced_flow_m3_s).unwrap_or(0.0);
            self.last_prepared_duct_step_context =
                self.duct_context_from_flows(raw_infiltration_m3_s, forced_flow_m3_s);
        }

        // The step's model variant: the scheduled flow's read selects the
        // discretization the surfaces' within-step dynamics discharge through
        // (the conductance folded into the continuous matrices). The read is
        // the coupling's own, so the selection and the load share one value.
        let scheduled_flow_m3_s = if self.config.ventilation.flow_schedule_col.is_some() {
            self.infiltration_buf
                .iter()
                .find(|c| c.zone == indoor_zone)
                .map(|c| c.forced_flow_m3_s)
        } else {
            None
        };
        self.select_flow_model(scheduled_flow_m3_s)?;

        let indoor_inf = self.infiltration_buf.iter().find(|c| c.zone == indoor_zone);
        let infiltration_indoor_w = indoor_inf.map(|c| c.q_infiltration_w).unwrap_or(0.0);
        let ventilation_w = indoor_inf.map(|c| c.q_forced_vent_w).unwrap_or(0.0);
        let natural_ventilation_w = indoor_inf.map(|c| c.q_natural_vent_w).unwrap_or(0.0);
        let combined_airflow_sensible_w =
            indoor_inf.map(|c| c.q_sensible_diagnostic_w).unwrap_or(0.0);

        let indoor_acc = ports.thermal.iter().find(|t| t.zone == indoor_zone);
        let hvac_heating_w = indoor_acc
            .map(|a| a.sensible_for_category(ThermalCategory::HvacHeating))
            .unwrap_or(0.0);
        let hvac_cooling_w = indoor_acc
            .map(|a| a.sensible_for_category(ThermalCategory::HvacCooling))
            .unwrap_or(0.0);
        let internal_gain_cat_w = indoor_acc
            .map(|a| {
                a.sensible_for_category(ThermalCategory::InternalGain)
                    + a.radiant_for_category(ThermalCategory::InternalGain)
                    + a.shortwave_gain_w
            })
            .unwrap_or(0.0);
        // Jacket losses (water heater skin loss, boiler shell loss) are
        // deposited into the host equipment zone's accumulator, which may be
        // a non-indoor zone (e.g. garage, basement). Preserve both the
        // all-zone diagnostic and the indoor-only zone-balance term.
        let indoor_jacket_loss_w = if multi_zone {
            ports
                .thermal
                .iter()
                .filter(|a| self.is_legacy_aggregate_zone(a.zone))
                .map(|a| a.sensible_for_category(ThermalCategory::JacketLoss))
                .sum()
        } else {
            indoor_acc
                .map(|a| a.sensible_for_category(ThermalCategory::JacketLoss))
                .unwrap_or(0.0)
        };
        let jacket_loss_w: f64 = ports
            .thermal
            .iter()
            .map(|a| a.sensible_for_category(ThermalCategory::JacketLoss))
            .sum();

        // Duct losses are deposited into the duct zone accumulator (e.g. attic),
        // not the indoor zone. Filter each zone's DuctLoss in the active
        // delivery direction before summing: one zone's heat gain must not
        // cancel another zone's loss. The physical exchange remains in the
        // port accumulators and zone energy balance.
        let duct_loss_w = ports
            .thermal
            .iter()
            .map(|a| {
                directional_duct_loss_diagnostic_w(
                    a.sensible_for_category(ThermalCategory::DuctLoss),
                    hvac_heating_w,
                    hvac_cooling_w,
                )
            })
            .sum();

        let hvac_dehumidification_w = if multi_zone {
            ports
                .thermal
                .iter()
                .filter(|a| self.is_legacy_aggregate_zone(a.zone))
                .map(|a| a.sensible_for_category(ThermalCategory::HvacDehumidification))
                .sum()
        } else {
            indoor_acc
                .map(|a| a.sensible_for_category(ThermalCategory::HvacDehumidification))
                .unwrap_or(0.0)
        };
        let residual_ideal_hvac_w = if multi_zone {
            ports
                .thermal
                .iter()
                .filter(|a| self.is_legacy_aggregate_zone(a.zone))
                .map(|a| a.sensible_for_category(ThermalCategory::ResidualIdealHvac))
                .sum()
        } else {
            indoor_acc
                .map(|a| a.sensible_for_category(ThermalCategory::ResidualIdealHvac))
                .unwrap_or(0.0)
        };

        self.infiltration_by_zone_buf.clear();
        self.infiltration_by_zone_buf.extend(
            self.infiltration_buf
                .iter()
                .map(|c| (c.zone, c.q_infiltration_w)),
        );
        self.infiltration_by_zone_buf.sort_by_key(|(z, _)| *z);

        // Reuse the previous step's `jacket_loss_by_zone` allocation: take the
        // Vec out of the old `component_gains` before the struct is replaced,
        // refill it in place, and move it into the new struct. Constructing it
        // as `Vec::new()` and extending after assignment allocated a fresh
        // buffer every timestep (hot-path discipline: no per-timestep heap
        // allocation).
        #[cfg(feature = "observe")]
        let jacket_loss_by_zone = {
            let mut buf = std::mem::take(&mut self.component_gains.jacket_loss_by_zone);
            buf.clear();
            buf.extend(
                ports
                    .thermal
                    .iter()
                    .map(|a| (a.zone, a.sensible_for_category(ThermalCategory::JacketLoss))),
            );
            buf
        };

        // Round-trip the reusable Vecs through the struct replacement: move
        // this step's data into the new `component_gains` and the previous
        // struct's Vecs (capacity retained) back into the buffers. Swapping
        // against the freshly constructed struct's `Vec::new()`s (the
        // previous swap-and-reserve dance) handed the buffers a capacity-0
        // Vec and re-allocated both every timestep (hot-path discipline: no
        // per-timestep heap allocation). Same for the diagnostic buffers:
        // they move into the struct instead of being cloned.
        let infiltration_by_zone = std::mem::take(&mut self.infiltration_by_zone_buf);
        let interior_lwr_by_zone = std::mem::take(&mut self.lwr_by_zone_buf);
        let prev_infiltration_by_zone =
            std::mem::take(&mut self.component_gains.infiltration_by_zone);
        let prev_interior_lwr_by_zone =
            std::mem::take(&mut self.component_gains.interior_lwr_by_zone);
        let mut by_zone = std::mem::take(&mut self.component_gains.by_zone);
        if by_zone.len() == 1 {
            let zone = by_zone[0].0;
            let gains = &mut by_zone[0].1;
            *gains = ZoneEnvelopeGains::default();
            for coupling in &self.infiltration_buf {
                if coupling.zone == zone {
                    gains.infiltration_w = coupling.q_infiltration_w;
                    gains.ventilation_w = coupling.q_forced_vent_w;
                    gains.natural_ventilation_w = coupling.q_natural_vent_w;
                }
            }
            for &(source_zone, value) in &self.lwr_by_zone_buf {
                if source_zone == zone {
                    gains.interior_lwr_w = value;
                }
            }
            if !self.config.window_properties.is_empty() {
                for &(source_zone, value) in &self.window_solar_by_zone_buf {
                    if source_zone == zone {
                        gains.window_injected_w = value;
                    }
                }
                for &(source_zone, value) in &self.window_through_glass_by_zone_buf {
                    if source_zone == zone {
                        gains.window_solar_w = value;
                    }
                }
            }
            for acc in &ports.thermal {
                if acc.zone == zone {
                    gains.hvac_heating_w = acc.sensible_for_category(ThermalCategory::HvacHeating);
                    gains.hvac_cooling_w = acc.sensible_for_category(ThermalCategory::HvacCooling);
                    gains.internal_gain_w = acc
                        .sensible_for_category(ThermalCategory::InternalGain)
                        + acc.radiant_for_category(ThermalCategory::InternalGain)
                        + acc.shortwave_gain_w;
                }
            }
        } else {
            for (_, gains) in &mut by_zone {
                *gains = ZoneEnvelopeGains::default();
            }
            for coupling in &self.infiltration_buf {
                if let Ok(index) = by_zone.binary_search_by_key(&coupling.zone, |(zone, _)| *zone) {
                    let gains = &mut by_zone[index].1;
                    gains.infiltration_w = coupling.q_infiltration_w;
                    gains.ventilation_w = coupling.q_forced_vent_w;
                    gains.natural_ventilation_w = coupling.q_natural_vent_w;
                }
            }
            for &(zone, value) in &self.lwr_by_zone_buf {
                if let Ok(index) = by_zone.binary_search_by_key(&zone, |(zone, _)| *zone) {
                    by_zone[index].1.interior_lwr_w = value;
                }
            }
            for &(zone, value) in &self.window_solar_by_zone_buf {
                if let Ok(index) = by_zone.binary_search_by_key(&zone, |(zone, _)| *zone) {
                    by_zone[index].1.window_injected_w = value;
                }
            }
            for &(zone, value) in &self.window_through_glass_by_zone_buf {
                if let Ok(index) = by_zone.binary_search_by_key(&zone, |(zone, _)| *zone) {
                    by_zone[index].1.window_solar_w = value;
                }
            }
            for acc in &ports.thermal {
                if let Ok(index) = by_zone.binary_search_by_key(&acc.zone, |(zone, _)| *zone) {
                    let gains = &mut by_zone[index].1;
                    gains.hvac_heating_w = acc.sensible_for_category(ThermalCategory::HvacHeating);
                    gains.hvac_cooling_w = acc.sensible_for_category(ThermalCategory::HvacCooling);
                    gains.internal_gain_w = acc
                        .sensible_for_category(ThermalCategory::InternalGain)
                        + acc.radiant_for_category(ThermalCategory::InternalGain)
                        + acc.shortwave_gain_w;
                }
            }
        }
        #[cfg(any(debug_assertions, feature = "observe_detailed"))]
        let (ext_surface_diag, int_surface_diag, window_solar_diag) = {
            let ext = std::mem::take(&mut self.component_gains.ext_surface_diag);
            let int = std::mem::take(&mut self.component_gains.int_surface_diag);
            let win = std::mem::take(&mut self.component_gains.window_solar_diag);
            let ext_diag = std::mem::replace(&mut self.ext_surface_diag_buf, ext);
            let int_diag = std::mem::replace(&mut self.int_surface_diag_buf, int);
            let win_diag = std::mem::replace(&mut self.window_solar_diag_buf, win);
            (ext_diag, int_diag, win_diag)
        };

        self.component_gains = EnvelopeComponentGains {
            window_solar_w,
            window_through_glass_w: window_solar.through_glass_w,
            opaque_solar_lwr_w,
            interior_lwr_w,
            infiltration_w: infiltration_indoor_w,
            ventilation_w,
            natural_ventilation_w,
            combined_airflow_sensible_w,
            port_convective_w: indoor_heat.convective_w,
            port_radiant_w: indoor_heat.radiant_w,
            port_shortwave_w: indoor_heat.shortwave_w,
            hvac_heating_w,
            hvac_cooling_w,
            internal_gain_w: internal_gain_cat_w,
            jacket_loss_w,
            indoor_jacket_loss_w,
            duct_loss_w,
            hvac_dehumidification_w,
            residual_ideal_hvac_w,
            infiltration_by_zone,
            interior_lwr_by_zone,
            by_zone,
            wall_heat_gain_w: 0.0,
            floor_heat_gain_w: 0.0,
            roof_heat_gain_w: 0.0,
            window_heat_gain_w: 0.0,
            internal_mass_heat_gain_w: 0.0,
            // Recomputed at the end of every integrate step from the fresh
            // boundary gains and the zone state delta (stepping.rs); 0.0 here
            // is only the pre-step placeholder.
            zone_air_balance_residual_w: 0.0,
            driving_outdoor_temp_c: env.weather.outdoor_temp_c,
            driving_ground_temp_c: {
                // The last driver in deterministic ascending key order is the
                // deepest legacy depth or the last Kiva interface; with no
                // ground drivers the cache's 0.0 m Kusuda surface value stands
                // in for the diagnostics default.
                self.cached_ground_temps_c
                    .last()
                    .copied()
                    .unwrap_or_else(|| self.ground_temp_cache.temp_at(0.0))
            },
            opaque_solar_w,
            exterior_lwr_w,
            window_exterior_lwr_w: self.window_exterior_lwr_w,
            // Pre-step placeholder: the forcing that counts the skips runs
            // later in the step; integrate's end overwrites this with the
            // step's own count.
            tarp_negative_delta_skips: self.tarp_negative_delta_skips,
            total_airflow_m3_s: indoor_inf.map(|c| c.combined_flow_m3_s).unwrap_or(0.0),
            raw_infiltration_m3_s: indoor_inf.map(|c| c.raw_inf_m3_s).unwrap_or(0.0),
            forced_vent_m3_s: indoor_inf.map(|c| c.forced_flow_m3_s).unwrap_or(0.0),
            natural_vent_m3_s: indoor_inf.map(|c| c.nat_flow_m3_s).unwrap_or(0.0),
            #[cfg(feature = "observe")]
            natural_ventilation_afn_m3_s: indoor_inf
                .map(|c| c.natural_ventilation_afn_m3_s)
                .unwrap_or(0.0),
            #[cfg(feature = "observe")]
            natural_ventilation_single_sided_floor_m3_s: indoor_inf
                .map(|c| c.natural_ventilation_single_sided_floor_m3_s)
                .unwrap_or(0.0),
            #[cfg(feature = "observe")]
            natural_ventilation_floor_active: indoor_inf
                .map(|c| c.natural_ventilation_floor_active)
                .unwrap_or(false),
            #[cfg(feature = "observe")]
            natural_ventilation_zone_pressure_pa: indoor_inf
                .map(|c| c.natural_ventilation_zone_pressure_pa)
                .unwrap_or(0.0),
            #[cfg(feature = "observe")]
            natural_ventilation_mass_residual_kg_s: indoor_inf
                .map(|c| c.natural_ventilation_mass_residual_kg_s)
                .unwrap_or(0.0),
            #[cfg(feature = "observe")]
            natural_ventilation_iterations: indoor_inf
                .map(|c| c.natural_ventilation_iterations)
                .unwrap_or(0.0),
            #[cfg(feature = "observe")]
            natural_ventilation_scheduled_open_fraction: indoor_inf
                .map(|c| c.nv_requested_open_fraction)
                .unwrap_or(0.0),
            #[cfg(feature = "observe")]
            natural_ventilation_open_fraction_eff: indoor_inf
                .map(|c| c.nv_effective_open_fraction)
                .unwrap_or(0.0),
            #[cfg(feature = "observe")]
            natural_ventilation_hvac_interlocked: indoor_inf
                .map(|c| c.nv_hvac_interlocked)
                .unwrap_or(false),
            #[cfg(feature = "observe")]
            natural_ventilation_hvac_delivery_call: airflow_state.hvac_delivery_call,
            #[cfg(feature = "observe")]
            skin_solver_iterations: self.skin_solver_iterations,
            #[cfg(feature = "observe")]
            skin_solver_memo_hits: self.skin_solver_memo_hits,
            #[cfg(feature = "observe")]
            skin_solver_full_bracket_fallbacks: self.skin_solver_full_bracket_fallbacks,
            #[cfg(feature = "observe")]
            max_skin_bracket_k: self.max_skin_bracket_k,
            #[cfg(feature = "observe")]
            max_skin_residual_k: self.max_skin_residual_k,
            // The airflow solve's already-validated density: it screened the
            // same `moist_air_density_kg_m3` value through
            // `check_air_density_plausible`, so the diagnostic reads the
            // captured result instead of recomputing it.
            air_density_kg_m3: rho,
            #[cfg(any(debug_assertions, feature = "observe_detailed"))]
            ext_surface_diag,
            #[cfg(any(debug_assertions, feature = "observe_detailed"))]
            int_surface_diag,
            #[cfg(any(debug_assertions, feature = "observe_detailed"))]
            window_solar_diag,
            #[cfg(feature = "observe")]
            jacket_loss_by_zone,
        };

        self.infiltration_by_zone_buf = prev_infiltration_by_zone;
        self.lwr_by_zone_buf = prev_interior_lwr_by_zone;

        Ok((u, latent_by_zone))
    }

    /// Formats solver outputs into `out` in-place, reusing its allocations.
    fn format_domain_update(
        &mut self,
        y_next: &DVector<f64>,
        latent_by_zone: ZoneLatentLoads,
        out: &mut DomainUpdate,
    ) {
        // Update temperatures in pre-sorted zone_temps_buf (no allocation, no HashMap).
        for ((_, temp), &output_idx) in self
            .zone_temps_buf
            .iter_mut()
            .zip(&self.zone_temps_output_indices)
        {
            *temp = y_next[output_idx];
        }

        // Reuse latent_pairs_buf and custom_payload_buf.
        self.latent_pairs_buf.clear();
        self.latent_pairs_buf.extend_from_slice(&latent_by_zone);
        self.latent_pairs_buf.sort_by_key(|(zone, _)| *zone);

        self.custom_payload_buf.clear();
        for &(zone, latent) in &self.latent_pairs_buf {
            let (m_dot_inf_kg_s, w_outdoor) = self
                .infiltration_buf
                .iter()
                .find(|c| c.zone == zone)
                .map(|c| (c.m_dot_lat_kg_s, c.w_outdoor))
                .unwrap_or((0.0, 0.0));
            let energy_balance_residual = self
                .zone_energy_residuals_buf
                .iter()
                .find(|(z, _, _)| *z == zone)
                .map(|(_, r, _)| *r)
                .unwrap_or(0.0);
            // Thermal custom_payload format: [zone_id, q_latent_w, m_dot_inf_kg_s, w_outdoor,
            // energy_balance_residual_w] per zone, extending the original 2-float format to carry
            // moisture coupling data for semi-implicit humidity solver treatment and the per-step
            // energy balance residual for observability.
            self.custom_payload_buf.push(f64::from(zone.0));
            self.custom_payload_buf.push(latent);
            self.custom_payload_buf.push(m_dot_inf_kg_s);
            self.custom_payload_buf.push(w_outdoor);
            self.custom_payload_buf.push(energy_balance_residual);
        }

        self.latent_buf = latent_by_zone;

        // Fill output in-place: clear and extend zone_temperatures_c from internal buf.
        out.domain_id = THERMAL;
        out.zone_temperatures_c.clear();
        out.zone_temperatures_c
            .extend_from_slice(&self.zone_temps_buf);
        if self.custom_payload_buf.is_empty() {
            if let Some(ref mut p) = out.custom_payload {
                p.clear();
            }
            out.custom_payload = None;
        } else {
            match out.custom_payload {
                Some(ref mut p) => {
                    p.clear();
                    p.extend_from_slice(&self.custom_payload_buf);
                }
                None => {
                    out.custom_payload = Some(self.custom_payload_buf.clone());
                }
            }
        }
        if self.doorway_connections.is_empty() {
            if !out.interzone_exchanges.is_empty() {
                out.interzone_exchanges.clear();
            }
        } else {
            self.publish_interzone_exchanges(out);
        }
    }

    /// Rebuilds the `surface_id` → irradiance-slot lookup and re-resolves the
    /// per-slot window optics (`resolved_windows`) and each exterior surface's
    /// `irr_slot` for the solar and exterior-LWR apply passes. Called once per
    /// timestep from `build_input_vector` before any of those passes run. The
    /// rebuild happens only when the incoming surface-id sequence differs from
    /// the one the map was last built from (compared id by id, no hashing), so
    /// a fixed environment performs no rebuild and no allocation per call;
    /// capacity is retained across steps.
    ///
    /// Duplicate `surface_id`s in the weather vector resolve FIRST-WINS —
    /// the same resolution the pre-slot-map linear `.find()` gave, so this
    /// lookup is a pure performance refactor with no semantic change. (A
    /// plain `insert` loop would silently flip duplicates to last-wins.)
    /// Config-side `validate()` already rejects duplicate surface_ids in
    /// `exterior_surfaces`; a weather producer emitting duplicates is
    /// malformed input, and first-wins keeps its handling deterministic.
    fn refresh_solar_slot_map(&mut self, env: &EnvironmentState) {
        if self.solar_slot_map_keys.len() == env.weather.solar_irradiance.len()
            && self
                .solar_slot_map_keys
                .iter()
                .zip(env.weather.solar_irradiance.iter())
                .all(|(id, irr)| *id == irr.surface_id)
        {
            return;
        }
        self.solar_irr_slot_buf.clear();
        self.solar_slot_map_keys.clear();
        for (slot, irr) in env.weather.solar_irradiance.iter().enumerate() {
            // `or_insert` = first-wins: a key already mapped keeps its slot.
            self.solar_irr_slot_buf
                .entry(irr.surface_id)
                .or_insert(slot);
            self.solar_slot_map_keys.push(irr.surface_id);
        }
        // Re-resolve the per-slot window optics and the exterior surfaces'
        // irradiance slots from the freshly built map, so the per-step solar
        // and exterior-LWR passes index directly.
        self.resolve_solar_windows(env);
    }

    /// Recompute coupled Kiva drivers after every source vector is complete.
    /// Legacy columns are seeded by `apply_outdoor_inputs` before this helper
    /// runs; the preallocated cache keeps the same driver order as the wiring.
    /// `refresh_coupled_driver_columns` owns the driver-column writes, while
    /// this loop mirrors the resolved temperatures into `cached_ground_temps_c`.
    fn refresh_kiva_ground_temperatures(
        &mut self,
        u: &mut DVector<f64>,
    ) -> std::result::Result<(), HaresError> {
        self.ground_system.refresh_coupled_driver_columns(
            &self.x,
            u,
            &mut self.kiva_temperatures_buf,
        )?;
        for driver_idx in 0..self.wiring.ground_drivers.len() {
            let input_col = self.wiring.ground_temp_input_indices[driver_idx];
            if input_col < u.len()
                && let crate::boundary_rc::GroundDriver::KivaInterface { .. } =
                    self.wiring.ground_drivers[driver_idx]
            {
                let kiva_idx = self
                    .ground_system
                    .kiva_driver_index_for_input_col(input_col)
                    .ok_or_else(|| {
                        HaresError::Envelope(format!(
                            "Kiva ground driver input column {input_col} has no registered driver"
                        ))
                    })?;
                self.cached_ground_temps_c[driver_idx] = self.kiva_temperatures_buf[kiva_idx];
            }
        }
        Ok(())
    }

    fn apply_outdoor_inputs(
        &mut self,
        u: &mut DVector<f64>,
        env: &EnvironmentState,
    ) -> std::result::Result<(), HaresError> {
        for &idx in &self.wiring.outdoor_temp_input_indices {
            if idx < u.len() {
                u[idx] = env.weather.outdoor_temp_c;
            }
        }
        {
            self.cached_outdoor_temp_c = env.weather.outdoor_temp_c;
            self.cached_ground_temps_c.fill(0.0);
        }
        // Ground driving temperatures: one temperature per registered ground
        // driver, written to its B-matrix ground column. Legacy Kusuda drivers
        // evaluate the depth-corrected undisturbed temperature from the flat
        // construction-time registry; Kiva interface drivers use the
        // conductance-weighted massless interface temperature between the
        // current HARES state rows and the mapped Kiva soil face.
        //
        // Kusuda & Achenbach (1965) ASHRAE Trans. 71(1):61-74.
        // EnergyPlus Engineering Reference: Ground Heat Transfer chapter,
        // "Undisturbed Ground Temperature Model: Kusuda-Achenbach".
        self.ground_temp_cache.refresh(env);
        // Reconstructed Kiva interfaces may reference legacy ground columns
        // in the same radiation star. Seed those columns before solving the
        // coupled Kiva drivers; the zero-initialized vector is not a valid
        // legacy ground temperature.
        for driver_idx in 0..self.wiring.ground_drivers.len() {
            let idx = self.wiring.ground_temp_input_indices[driver_idx];
            if idx < u.len()
                && let crate::boundary_rc::GroundDriver::LegacyKusuda { depth_m } =
                    self.wiring.ground_drivers[driver_idx]
            {
                let temperature_c = self.ground_temp_cache.temp_at(depth_m);
                u[idx] = temperature_c;
                self.cached_ground_temps_c[driver_idx] = temperature_c;
            }
        }
        self.refresh_kiva_ground_temperatures(u)?;
        Ok(())
    }

    /// Runs the infiltration/ventilation solve, or restores its cached result
    /// when every runtime-mutable input is bitwise unchanged. Returns the
    /// validated air density `rho` the solve produced (or restored), so the caller never
    /// recomputes `moist_air_density_kg_m3`.
    ///
    /// A schedule read error is a miss, not an early return: the solve below
    /// re-reads the column and returns the error only after its air-density
    /// screen, preserving the original error order. The recovery/flow and
    /// open-fraction-override setters rely on the identity to catch real value
    /// changes; a changed recovery/balance tuple also invalidates eagerly so
    /// direct ideal solves cannot reuse a stale operator, while a per-step
    /// write of an unchanged value still hits.
    fn apply_airflow(
        &mut self,
        env: &EnvironmentState,
        hvac_active: bool,
        close_windows: bool,
        latent_by_zone: &mut ZoneLatentLoads,
    ) -> std::result::Result<(f64, bool), HaresError> {
        let scheduled_flow = selected_scheduled_flow_m3_s(&self.config, env);
        let zone_scheduled_flows_ok = if self.config.ventilation.zone_flow_schedule_cols.is_empty()
        {
            if !self.zone_scheduled_flows_buf.is_empty() {
                self.zone_scheduled_flows_buf.clear();
            }
            true
        } else {
            selected_zone_scheduled_flows_m3_s(
                &self.config,
                env,
                &mut self.zone_scheduled_flows_buf,
            )
            .is_ok()
        };
        let nv_override = self.natural_ventilation_open_fraction_override;
        let nv_schedule_fraction = natural_ventilation_control::selected_nv_schedule_fraction(
            &self.config,
            env,
            nv_override,
        );
        if let (Ok(flow), true, Ok(nv_fraction)) = (
            &scheduled_flow,
            zone_scheduled_flows_ok,
            &nv_schedule_fraction,
        ) && self.airflow_cache.matches_with_zone_flows(
            &self.config,
            env,
            hvac_active,
            *flow,
            &self.zone_scheduled_flows_buf,
            close_windows,
            *nv_fraction,
            nv_override,
        ) {
            self.infiltration_buf.clear();
            self.infiltration_buf
                .extend_from_slice(self.airflow_cache.couplings());
            latent_by_zone.clear();
            latent_by_zone.extend(self.airflow_cache.latent_by_zone().iter().copied());
            let rho = self.airflow_cache.rho();
            self.last_prepared_air_density_kg_m3 = Some(rho);
            return Ok((rho, true));
        }
        self.last_prepared_air_density_kg_m3 = None;
        let rho = if zone_scheduled_flows_ok {
            apply_infiltration_and_ventilation_with_zone_flows(
                &self.config,
                env,
                self.natural_ventilation_model.as_ref(),
                hvac_active,
                close_windows,
                nv_override,
                Some(&self.zone_scheduled_flows_buf),
                latent_by_zone,
                &mut self.infiltration_buf,
            )?
        } else {
            // Preserve the established density-before-schedule error order.
            apply_infiltration_and_ventilation(
                &self.config,
                env,
                self.natural_ventilation_model.as_ref(),
                hvac_active,
                close_windows,
                nv_override,
                latent_by_zone,
                &mut self.infiltration_buf,
            )?
        };
        self.last_prepared_air_density_kg_m3 = Some(rho);
        self.airflow_computations += 1;
        if let (Ok(flow), true, Ok(nv_fraction)) = (
            scheduled_flow,
            zone_scheduled_flows_ok,
            nv_schedule_fraction,
        ) {
            self.airflow_cache.store_with_zone_flows(
                &self.config,
                env,
                hvac_active,
                flow,
                &self.zone_scheduled_flows_buf,
                close_windows,
                nv_fraction,
                nv_override,
                rho,
                &self.infiltration_buf,
                latent_by_zone,
            );
        }
        Ok((rho, false))
    }

    pub fn prepare_inputs(
        &mut self,
        ports: &PortSlots,
        env: &EnvironmentState,
    ) -> std::result::Result<(), HaresError> {
        self.prepare_inputs_with_control(ports, env, AirflowControl::default())
    }

    /// Prepare the step's inputs with an explicit airflow control.
    ///
    /// The dwelling pipeline supplies the predictive HVAC interlock bit here
    /// (see [`AirflowControl`]); the legacy [`Self::prepare_inputs`] delegates
    /// with no predictive closure or dwelling equipment scope. The actual-port
    /// fail-safe still applies on that path.
    ///
    /// # Errors
    ///
    /// [`HaresError`] from the environment, airflow or coupling build.
    pub fn prepare_inputs_with_control(
        &mut self,
        ports: &PortSlots,
        env: &EnvironmentState,
        control: AirflowControl,
    ) -> std::result::Result<(), HaresError> {
        debug_assert!(
            (env.time_step_secs() - self.dt_s).abs() < 1e-6,
            "ThermalSolver: runtime dt ({:.3}s) != configured dt ({:.3}s); re-discretize or use constant timestep",
            env.time_step_secs(),
            self.dt_s
        );
        self.prepare_inputs_inner(ports, env, control)
    }

    /// Prepare the legacy envelope inputs, then align only the exposed duct
    /// mechanical baseline with the equipment's current-step flow preview.
    /// The optional flow never rewrites `ventilation_flow_m3_s`, the prepared
    /// input vector, or the selected flow model, so refreshing duct context
    /// cannot shift the legacy ideal-capacity calculation. `None` retains the
    /// mechanical flow solved from configuration by the prepare itself. A
    /// configured flow schedule remains authoritative over this constant-flow
    /// preview, matching [`Self::set_ventilation_flow`].
    ///
    /// # Errors
    ///
    /// [`HaresError`] from the environment, airflow or coupling build, or an
    /// optional duct flow that is not finite and non-negative.
    pub fn prepare_inputs_with_control_and_duct_flow(
        &mut self,
        ports: &PortSlots,
        env: &EnvironmentState,
        control: AirflowControl,
        duct_flow_m3_s: Option<f64>,
    ) -> std::result::Result<(), HaresError> {
        Self::validate_duct_flow_preview(duct_flow_m3_s)?;
        self.prepare_inputs_with_control(ports, env, control)?;
        if self.config.ventilation.flow_schedule_col.is_none()
            && let Some(flow) = duct_flow_m3_s
        {
            let raw_infiltration_m3_s = self.last_prepared_duct_step_context.raw_infiltration_m3_s;
            self.last_prepared_duct_step_context =
                self.duct_context_from_flows(raw_infiltration_m3_s, flow);
        }
        Ok(())
    }

    /// Computes the indoor zone's live duct airflow context without running a
    /// full prepare. The pipeline's open-window HVAC call preview reads only
    /// this context; every other piece of solver state belongs to the single
    /// committing prepare that follows. The returned context depends on the
    /// ports-derived indoor HVAC fan activity, not on the pipeline's airflow
    /// control flags.
    ///
    /// Validation follows the full airflow solve's order: the optional
    /// equipment ventilation flow first
    /// ([`ThermalSolverError::InvalidVentilationFlow`]), then the air-density
    /// screen, then the scheduled ventilation reads. Per-zone schedule scratch
    /// is refreshed in place. On success the returned context and preview
    /// counter are the only observable outputs; committed state, the
    /// environment capture, airflow cache, infiltration buffer, warm starts,
    /// couplings, and `last_u` stay untouched.
    ///
    /// # Errors
    ///
    /// [`HaresError`] from an invalid duct flow, an implausible air density,
    /// or a ventilation schedule read.
    pub fn preview_duct_step_context(
        &mut self,
        ports: &PortSlots,
        env: &EnvironmentState,
        duct_flow_m3_s: Option<f64>,
    ) -> std::result::Result<hares_physics::duct_model::DuctStepContext, HaresError> {
        Self::validate_duct_flow_preview(duct_flow_m3_s)?;
        let p_pa = env.weather.pressure_pa();
        let t_out = env.weather.outdoor_temp_c;
        let w_out = env.weather.outdoor_humidity_ratio;
        let rho = hares_physics::air_properties::moist_air_density_kg_m3(p_pa, t_out, w_out);
        hares_physics::air_properties::check_air_density_plausible(rho, "infiltration mass flow")?;
        let scheduled_flow_m3_s = selected_scheduled_flow_m3_s(&self.config, env)?;
        selected_zone_scheduled_flows_m3_s(&self.config, env, &mut self.zone_scheduled_flows_buf)?;
        let hvac_active = self.indoor_hvac_active(ports);
        let indoor_zone = self.config.indoor_zone_id;
        let (raw_infiltration_m3_s, forced_flow_m3_s) =
            match env.zones.iter().find(|zone| zone.id == indoor_zone) {
                Some(zone) => (
                    raw_infiltration_m3_s(
                        &self.config,
                        zone,
                        t_out,
                        env.weather.wind_speed_m_s,
                        hvac_active,
                    ),
                    forced_ventilation_flow_m3_s(
                        &self.config,
                        zone.id,
                        scheduled_flow_m3_s,
                        &self.zone_scheduled_flows_buf,
                    ),
                ),
                None => (0.0, 0.0),
            };
        let mechanical_baseline_m3_s = if self.config.ventilation.flow_schedule_col.is_none()
            && let Some(flow) = duct_flow_m3_s
        {
            flow
        } else {
            forced_flow_m3_s
        };
        self.preview_duct_context_calls += 1;
        Ok(self.duct_context_from_flows(raw_infiltration_m3_s, mechanical_baseline_m3_s))
    }

    /// Reports whether the pipeline can replace its open preview full prepare
    /// with [`Self::preview_duct_step_context`] and keep one committing
    /// prepare. StarMesh bakes interior longwave into the state matrix, so the
    /// open prepare leaves no state the committing prepare does not rebuild.
    /// ScriptF advances its checkpointed interior longwave warm starts on
    /// every prepare, so the pipeline keeps the exact two-prepare sequence
    /// there.
    #[must_use]
    pub fn can_drop_open_preview_prepare(&self) -> bool {
        self.config.interior_lwr_method == crate::boundary_rc::InteriorLwrMethod::StarMesh
    }

    fn validate_duct_flow_preview(
        duct_flow_m3_s: Option<f64>,
    ) -> std::result::Result<(), HaresError> {
        if let Some(flow) = duct_flow_m3_s
            && (!flow.is_finite() || flow < 0.0)
        {
            return Err(HaresError::Envelope(
                ThermalSolverError::InvalidVentilationFlow { value: flow }.to_string(),
            ));
        }
        Ok(())
    }

    /// Whether an indoor HVAC coil is running the duct fan: any non-zero
    /// heating or cooling contribution on the indoor zone's thermal port
    /// indicates the fan is running and duct leakage is active. Shared by the
    /// full prepare build and the lightweight duct-context preview.
    fn indoor_hvac_active(&self, ports: &PortSlots) -> bool {
        let indoor_zone = self.config.indoor_zone_id;
        ports
            .thermal
            .iter()
            .find(|t| t.zone == indoor_zone)
            .map(|a| {
                a.sensible_for_category(ThermalCategory::HvacHeating).abs() > 1.0
                    || a.sensible_for_category(ThermalCategory::HvacCooling).abs() > 1.0
            })
            .unwrap_or(false)
    }

    /// The port- and control-derived airflow state shared by the full prepare
    /// build: whether an indoor HVAC coil is running the duct fan, whether a
    /// standalone dehumidifier is conditioning the zone, and the
    /// natural-ventilation interlock bit.
    fn airflow_build_state(&self, ports: &PortSlots, control: AirflowControl) -> AirflowBuildState {
        let indoor_zone = self.config.indoor_zone_id;
        let hvac_active = self.indoor_hvac_active(ports);

        // A standalone dehumidifier is indoor space-conditioning equipment
        // (it conditions the zone air) but is not an ASHRAE 152 duct fan, so
        // it closes the windows without activating duct leakage.
        let dehumidification_w = ports
            .thermal
            .iter()
            .find(|t| t.zone == indoor_zone)
            .map(|a| a.sensible_for_category(ThermalCategory::HvacDehumidification))
            .unwrap_or(0.0);
        let dehumidifier_active =
            dehumidification_w.abs() > 1.0 && control.actual_dehumidifier_active.unwrap_or(true);
        let actual_space_cond_active = hvac_active || dehumidifier_active;

        // The natural-ventilation interlock: the caller's predictive decision
        // plus the actual-port fail-safe. The prepare build runs before any
        // equipment steps (the ports are zeroed at the prior step's end), so
        // the fail-safe is a no-op there and the pipeline's predictive bit
        // alone closes the windows for the ideal-capacity solve. The
        // integrate build runs after the equipment steps, so a fan that
        // actually delivered closes the windows even when the predictive bit
        // missed it. The legacy `prepare_inputs` / `integrate` entry points
        // pass the default control (no predictive closure and no dwelling
        // equipment scope); their actual-port fail-safe still applies.
        AirflowBuildState {
            hvac_active,
            close_windows: control.close_windows_for_hvac
                || (self.natural_ventilation_closes_on_hvac() && actual_space_cond_active),
            #[cfg(feature = "observe")]
            hvac_delivery_call: control.hvac_delivery_call || actual_space_cond_active,
        }
    }

    pub fn integrate(
        &mut self,
        ports: &PortSlots,
        env: &EnvironmentState,
        out: &mut DomainUpdate,
    ) -> std::result::Result<(), HaresError> {
        self.integrate_with_control(ports, env, out, AirflowControl::default())
    }

    /// Integrate the step with an explicit airflow control, mirroring
    /// [`Self::prepare_inputs_with_control`].
    ///
    /// # Errors
    ///
    /// [`HaresError`] from the input, coupling or integration build.
    pub fn integrate_with_control(
        &mut self,
        ports: &PortSlots,
        env: &EnvironmentState,
        out: &mut DomainUpdate,
        control: AirflowControl,
    ) -> std::result::Result<(), HaresError> {
        debug_assert!(
            (env.time_step_secs() - self.dt_s).abs() < 1e-6,
            "ThermalSolver: runtime dt ({:.3}s) != configured dt ({:.3}s); re-discretize or use constant timestep",
            env.time_step_secs(),
            self.dt_s
        );
        self.integrate_inner(ports, env, out, control)
    }

    /// True when operable natural ventilation closes on active indoor
    /// space-conditioning. False without apertures, for `NoVent`, without a
    /// natural-ventilation config, or with `close_on_hvac = false`.
    #[must_use]
    pub fn natural_ventilation_closes_on_hvac(&self) -> bool {
        self.config.primary_natural_ventilation().is_some_and(|nv| {
            nv.close_on_hvac
                && !nv.openings.is_empty()
                && !matches!(&nv.policy, NaturalVentilationPolicy::NoVent)
        })
    }

    /// The natural-ventilation flow [m3/s] the most recent prepare build
    /// solved for the indoor zone, after gating and cap. The dwelling
    /// pipeline reads it after its open-window prepare to decide whether that
    /// solve produced flow worth closing the windows for.
    #[must_use]
    pub fn last_prepared_natural_vent_flow_m3_s(&self) -> f64 {
        self.last_prepared_natural_vent_flow_m3_s
    }

    /// Builds the directional duct airflow context from the indoor zone's raw
    /// infiltration and mechanical baseline flows. The direction is
    /// configuration state; `Balanced` exposes the baseline on both supply and
    /// exhaust, `Supply`/`Exhaust` on one side, and `Unknown` on neither.
    fn duct_context_from_flows(
        &self,
        raw_infiltration_m3_s: f64,
        mechanical_baseline_m3_s: f64,
    ) -> hares_physics::duct_model::DuctStepContext {
        use hares_physics::duct_model::MechanicalVentilationDirection as Direction;
        let mechanical_direction = self.config.ventilation.mechanical_direction;
        let (mechanical_supply_m3_s, mechanical_exhaust_m3_s) = match mechanical_direction {
            Direction::Balanced => (mechanical_baseline_m3_s, mechanical_baseline_m3_s),
            Direction::Supply => (mechanical_baseline_m3_s, 0.0),
            Direction::Exhaust => (0.0, mechanical_baseline_m3_s),
            Direction::Unknown => (0.0, 0.0),
        };
        hares_physics::duct_model::DuctStepContext {
            raw_infiltration_m3_s,
            mechanical_supply_m3_s,
            mechanical_exhaust_m3_s,
            mechanical_direction,
        }
    }

    /// The live duct airflow context the most recent prepare build produced
    /// for the indoor zone: fan-off infiltration plus the directional
    /// mechanical supply/exhaust baseline. The dwelling pipeline delivers it
    /// to ducted HVAC equipment after every committing prepare or re-prepare,
    /// including idle steps. On the StarMesh lightweight path the pipeline
    /// also reads [`Self::preview_duct_step_context`] before the HVAC call
    /// decision; ScriptF and other non-StarMesh configurations keep the full
    /// open preview prepare and read this accessor for that preview.
    #[must_use]
    pub fn last_prepared_duct_step_context(&self) -> hares_physics::duct_model::DuctStepContext {
        self.last_prepared_duct_step_context
    }
}

impl DomainSolver for ThermalSolver {
    fn domain_id(&self) -> DomainId {
        THERMAL
    }

    #[inline(always)]
    fn resolve(
        &mut self,
        ports: &PortSlots,
        env: &EnvironmentState,
        dt: Duration,
        out: &mut DomainUpdate,
    ) -> std::result::Result<(), HaresError> {
        debug_assert!(
            (dt.as_secs_f64() - self.dt_s).abs() < 1e-6,
            "ThermalSolver: runtime dt ({:.3}s) != configured dt ({:.3}s); re-discretize or use constant timestep",
            dt.as_secs_f64(),
            self.dt_s
        );
        self.resolve_internal(ports, env, out)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};
    use std::time::Duration;

    use chrono::{Datelike as _, FixedOffset, TimeZone};
    use hares_types::{
        DomainSolver, DomainUpdate, EnvironmentState, GridState, PortSlots, SurfaceIrradiance,
        ThermalAccumulator, ThermalCategory, WeatherState, ZoneId, ZoneState,
    };
    use nalgebra::{DMatrix, DVector};

    use super::VentilationRosterUpdate;
    use crate::THERMAL_SNAPSHOT_SCHEMA_VERSION;
    use crate::ThermalSnapshot;
    use crate::longwave_radiation::{SOLAR_ABSORPTANCE_DEFAULT, beta_factor};
    use crate::state_space::{
        ColumnCoupling, OutputMapping, StateSpaceModel, VentilationFlowModel, WoodburyScratch,
    };
    use crate::thermal_solver::{
        AirflowControl, BoundaryCategory, DrivingTemp, ExteriorSurfaceInfo, FilmCoefficientModel,
        GroundDomainInitialization, GroundInterface, GroundInterfaceReconstruction,
        InfiltrationMethod, InteriorConvectionInjection, InteriorLwrZoneConfig,
        InteriorSolarSurfaceInfo, InteriorSolarZoneConfig, InteriorSurfaceInfo,
        KivaGroundDomainConfig, MechanicalVentilationParams, NaturalVentilationConfig,
        NaturalVentilationPolicy, StateSpaceWiring, ThermalSolver, ThermalSolverConfig,
        ThermalSolverError, WindowDiffuseShare, WindowSolarProperties,
    };

    fn component_duct_loss_after_step(
        cooling_w: f64,
        heating_w: f64,
        duct_zone_sensible_w: f64,
    ) -> f64 {
        component_duct_loss_with_zone_deposits(
            cooling_w,
            heating_w,
            &[(ZoneId(1), duct_zone_sensible_w)],
        )
    }

    fn component_duct_loss_with_zone_deposits(
        cooling_w: f64,
        heating_w: f64,
        duct_zone_deposits: &[(ZoneId, f64)],
    ) -> f64 {
        let env = env_for_temp(20.0, 10.0);
        let mut solver = one_zone_solver(&env);
        let mut ports = PortSlots {
            thermal: duct_zone_deposits
                .iter()
                .map(|&(zone, _)| ThermalAccumulator::new(zone))
                .collect(),
            ..PortSlots::default()
        };
        if cooling_w != 0.0 {
            ports.thermal[0].add(cooling_w, 0.0, 0.0, ThermalCategory::HvacCooling);
        }
        if heating_w != 0.0 {
            ports.thermal[0].add(heating_w, 0.0, 0.0, ThermalCategory::HvacHeating);
        }
        for (accumulator, &(_, deposit_w)) in ports.thermal.iter_mut().zip(duct_zone_deposits) {
            if deposit_w != 0.0 {
                accumulator.add(deposit_w, 0.0, 0.0, ThermalCategory::DuctLoss);
            }
        }
        let mut update = DomainUpdate::empty(hares_types::domain_solver::THERMAL);
        DomainSolver::resolve(
            &mut solver,
            &ports,
            &env,
            Duration::from_secs(60),
            &mut update,
        )
        .unwrap();
        solver.component_gains().duct_loss_w
    }

    #[test]
    fn duct_loss_component_diagnostic_follows_the_active_delivery_direction() {
        assert_eq!(component_duct_loss_after_step(0.0, 900.0, 150.0), 150.0);
        assert_eq!(component_duct_loss_after_step(-900.0, 0.0, -150.0), -150.0);
        assert_eq!(
            component_duct_loss_after_step(-900.0, 0.0, 150.0),
            0.0,
            "a duct zone adding heat during cooling is not a duct loss"
        );
        assert_eq!(
            component_duct_loss_after_step(0.0, 900.0, -150.0),
            0.0,
            "a duct zone losing heat during heating is not a duct loss"
        );
        assert_eq!(
            component_duct_loss_after_step(0.0, 0.0, 150.0),
            0.0,
            "no active delivery reports no duct loss"
        );
        assert_eq!(
            component_duct_loss_after_step(-900.0, 900.0, 150.0),
            0.0,
            "simultaneous heating and cooling cannot sign a duct loss"
        );
    }

    #[test]
    fn duct_loss_component_diagnostic_preserves_non_finite_inputs() {
        let heating_w = 900.0;
        let cooling_w = 0.0;
        assert!(super::directional_duct_loss_diagnostic_w(f64::NAN, heating_w, cooling_w).is_nan());
        assert!(
            super::directional_duct_loss_diagnostic_w(f64::INFINITY, heating_w, cooling_w)
                .is_infinite()
        );
        assert!(
            super::directional_duct_loss_diagnostic_w(f64::NEG_INFINITY, heating_w, cooling_w)
                .is_infinite()
        );
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(
                !super::directional_duct_loss_diagnostic_w(150.0, value, cooling_w).is_finite(),
                "non-finite heating input {value} must not publish zero"
            );
            assert!(
                !super::directional_duct_loss_diagnostic_w(-150.0, heating_w, value).is_finite(),
                "non-finite cooling input {value} must not publish zero"
            );
        }
    }

    #[test]
    fn duct_loss_component_diagnostic_does_not_cancel_losses_across_duct_zones() {
        assert_eq!(
            component_duct_loss_with_zone_deposits(
                -900.0,
                0.0,
                &[(ZoneId(1), -150.0), (ZoneId(2), 150.0)],
            ),
            -150.0,
            "a separate duct zone's heat gain must not erase another zone's cooling loss"
        );
        assert_eq!(
            component_duct_loss_with_zone_deposits(
                0.0,
                900.0,
                &[(ZoneId(1), 150.0), (ZoneId(2), -150.0)],
            ),
            150.0,
            "a separate duct zone's heat gain must not erase another zone's heating loss"
        );
    }

    fn env_for_temp(zone_temp: f64, outdoor_temp: f64) -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: zone_temp,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: outdoor_temp,
                outdoor_humidity_ratio: 0.004,
                wind_speed_m_s: 3.0,
                wind_dir_deg: 180.0,
                ground_temp_c: outdoor_temp,
                sky_temp_c: outdoor_temp - 5.0,
                pressure_kpa: 101.325,
                solar_irradiance: vec![SurfaceIrradiance {
                    surface_id: 1,
                    direct_w_m2: 0.0,
                    diffuse_w_m2: 0.0,
                    reflected_w_m2: 0.0,
                    angle_of_incidence_rad: 0.0,
                }],
                outdoor_wet_bulb_c: 0.0,
                outdoor_enthalpy_j_kg: 0.0,
                ghi_w_m2: 0.0,
                dni_w_m2: 0.0,
                dhi_w_m2: 0.0,
                solar_altitude_deg: 0.0,
                solar_azimuth_deg: 180.0,
                mains_temp_c: 15.0,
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
            unavailable_periods: hares_types::UnavailablePeriodState::default(),
            domains: hares_types::DomainSlots::default(),
            equipment_telemetry: std::collections::HashMap::new(),
            equipment_core: Default::default(),
            dst_offset_secs: 0,
            current_time: FixedOffset::east_opt(0)
                .unwrap()
                .with_ymd_and_hms(2026, 3, 18, 12, 0, 0)
                .single()
                .expect("valid time"),
            time_res: chrono::Duration::seconds(60),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    /// A two-state solver (zone air + mass node) with the scheduled flows'
    /// model variants and the schedule column declared, one variant per rate
    /// in `rates`, in that order. Each variant's conductance and the env's
    /// coupling are the same arithmetic (the env's operating density at the
    /// rate), so the coupling's residual is ~zero and the step runs on the
    /// selected variant's discretization.
    fn flow_variant_solver(env: &EnvironmentState, rates: &[f64]) -> ThermalSolver {
        flow_variant_solver_with_physics(env, rates, false, 0.0)
    }

    /// Builds the scheduled-flow solver with an explicit balance/recovery
    /// configuration so scheduled variants can be exercised under live HRV
    /// recovery changes.
    fn flow_variant_solver_with_physics(
        env: &EnvironmentState,
        rates: &[f64],
        balanced: bool,
        sensible_recovery_efficiency: f64,
    ) -> ThermalSolver {
        let c_air = 129_262.0;
        let c_mass = 1.0e6;
        let g_film = 300.0;
        let a_c = DMatrix::from_row_slice(
            2,
            2,
            &[
                -g_film / c_air,
                g_film / c_air,
                g_film / c_mass,
                -g_film / c_mass,
            ],
        );
        let b_c = DMatrix::from_row_slice(2, 2, &[0.0, 1.0 / c_air, 0.0, 0.0]);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();

        // Each variant's conductance: the env's own operating density at the
        // schedule's rate, the same arithmetic the coupling's h_inf uses, so
        // the residual the per-step coupling carries is ~zero and the step is
        // the selected variant's ZOH.
        let density = hares_physics::air_properties::moist_air_density_kg_m3(
            101_325.0,
            env.weather.outdoor_temp_c,
            env.weather.outdoor_humidity_ratio,
        );
        let forced_sensible_factor = MechanicalVentilationParams::forced_sensible_factor_for(
            balanced,
            sensible_recovery_efficiency,
        );
        let flow_models: Vec<VentilationFlowModel> = rates
            .iter()
            .map(|&flow_m3_s| {
                let unrecovered_conductance_w_k =
                    density * flow_m3_s * hares_physics::constants::CP_DRY_AIR_J_KG_K;
                let g_fan = unrecovered_conductance_w_k * forced_sensible_factor;
                let mut a_c_variant = a_c.clone();
                a_c_variant[(0, 0)] -= g_fan / c_air;
                let mut b_c_variant = b_c.clone();
                b_c_variant[(0, 0)] += g_fan / c_air;
                VentilationFlowModel {
                    flow_m3_s,
                    forced_conductance_w_k: g_fan,
                    unrecovered_conductance_w_k,
                    model: StateSpaceModel::from_continuous(
                        &a_c_variant,
                        &b_c_variant,
                        60.0,
                        &mapping,
                    )
                    .unwrap(),
                }
            })
            .collect();

        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::from([(ZoneId(1), c_air)]),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };
        let config = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            indoor_zone_id: ZoneId(1),
            window_properties: HashMap::new(),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),
            exterior_surfaces: vec![],
            interior_lwr_zones: vec![],
            infiltration: vec![(ZoneId(1), InfiltrationMethod::Ach { ach: 0.0 })],
            ventilation_flow_m3_s: 0.0,
            ventilation: MechanicalVentilationParams {
                flow_schedule_col: Some(0),
                flow_models,
                balanced,
                sensible_recovery_efficiency,
                ..MechanicalVentilationParams::default()
            },
            natural_ventilation: Vec::new(),
            doorways: Vec::new(),
            multi_zone: false,
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            interior_solar_zones: Vec::new(),
            boundary_diagnostics: Vec::new(),
            film_coefficient_model: FilmCoefficientModel::default(),
            interior_convection_injections: Vec::new(),
            floor_buoyancy_surfaces: Vec::new(),
            ideal_capacity_degraded_threshold: 3,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        };
        ThermalSolver::new(model, wiring, config, 60.0, env, env.zones[0].temperature_c).unwrap()
    }

    /// The step's variant selection follows the schedule's payload: a non-zero
    /// read selects the flow's variant, a zero read (the fan's OFF hour) drops
    /// to the base model. The variant's step discharges the mass node toward
    /// outdoor within the step; the base's step (the fan-free discretization)
    /// cannot move it.
    #[test]
    fn scheduled_flow_variant_selection_follows_the_schedule_payload() {
        let flow_m3_s = 0.4731_f64;
        let mut env = env_for_temp(30.0, 10.0);
        env.domains.schedule.payload_mut().push(flow_m3_s);
        let mut solver = flow_variant_solver(&env, &[flow_m3_s]);
        solver.x[0] = 30.0;
        solver.x[1] = 30.0;
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        let update = solver
            .resolve_new(&ports, &env, std::time::Duration::from_secs(60))
            .unwrap();
        assert_eq!(
            solver.active_flow_model,
            Some(0),
            "a non-zero schedule read must select the flow's variant"
        );
        // One 60 s step discharges ~1 percent of the mass node's excess over
        // the fan-pinned blend (tau = 5460 s); the base's step cannot move it
        // at all, so four orders of magnitude separate the two operators.
        assert!(
            solver.x[1] < 29.99,
            "the variant's step must discharge the mass node within the step: \
             the mass node landed at {}",
            solver.x[1]
        );
        assert!(
            update.zone_temperatures_c[0].1 < 30.0,
            "the fan-pinned zone air must pull toward outdoor: got {}",
            update.zone_temperatures_c[0].1
        );

        // The fan's OFF hour: the payload reads zero, the base model governs,
        // and the mass node's heat is conserved inside the discretization.
        let mut env_off = env_for_temp(30.0, 10.0);
        env_off.domains.schedule.payload_mut().push(0.0);
        let mut solver_off = flow_variant_solver(&env_off, &[flow_m3_s]);
        solver_off.x[0] = 30.0;
        solver_off.x[1] = 30.0;
        let _ = solver_off
            .resolve_new(&ports, &env_off, std::time::Duration::from_secs(60))
            .unwrap();
        assert_eq!(
            solver_off.active_flow_model, None,
            "a zero schedule read must drop to the base model"
        );
        assert!(
            (solver_off.x[1] - 30.0).abs() < 1e-6,
            "the fan-free discretization's mass node cannot discharge within \
             the step: got {}",
            solver_off.x[1]
        );
    }

    /// The snapshot carries the last step's active flow variant, the state
    /// the FIRST post-restore ideal-capacity solve reads (the solve runs
    /// before the envelope re-selects the variant for its own step). A
    /// snapshot without it hands that solve the rebuilding solver's base
    /// model, and the restored run's first capacity is not the written
    /// run's.
    #[test]
    fn snapshot_carries_the_variant_the_first_post_restore_ideal_solve_reads() {
        let flow_m3_s = 0.4731_f64;
        let mut env = env_for_temp(30.0, 10.0);
        env.domains.schedule.payload_mut().push(flow_m3_s);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut written = flow_variant_solver(&env, &[flow_m3_s]);
        written.x[0] = 30.0;
        written.x[1] = 30.0;
        written
            .resolve_new(&ports, &env, std::time::Duration::from_secs(60))
            .unwrap();
        let written_capacity = written.solve_ideal_capacity_for_target(ZoneId(1), 21.0);
        let snapshot = written.snapshot_state();

        // A freshly built solver has not selected a variant: without the
        // snapshot's field its ideal solve runs on the base model.
        let mut restored = flow_variant_solver(&env, &[flow_m3_s]);
        restored
            .restore_state(&snapshot)
            .expect("the snapshot restores");
        let restored_capacity = restored.solve_ideal_capacity_for_target(ZoneId(1), 21.0);

        assert_eq!(
            restored_capacity.to_bits(),
            written_capacity.to_bits(),
            "the first post-restore ideal capacity must be the written run's: the \
             restored solver's active flow variant is the last step's"
        );
    }

    /// The selection over a multi-rate schedule's assembled variants: each
    /// read names its variant by exact bit match, independent of the order the
    /// variants were assembled in, and the selected variant's own conductance
    /// drives the step's within-step discharge (the higher rate discharges
    /// the mass node further in the same step). The rates are assembled in
    /// descending order so the second read proves the search, not an index
    /// convention.
    #[test]
    fn multi_rate_schedule_selects_the_variant_named_by_its_read() {
        let rates = [0.4731_f64, 0.4_f64];
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        let step_with = |rate: f64| {
            let mut env = env_for_temp(30.0, 10.0);
            env.domains.schedule.payload_mut().push(rate);
            let mut solver = flow_variant_solver(&env, &rates);
            let keys: Vec<u64> = solver
                .config()
                .ventilation
                .flow_models
                .iter()
                .map(|model| model.flow_m3_s.to_bits())
                .collect();
            assert_eq!(
                keys,
                rates.iter().map(|rate| rate.to_bits()).collect::<Vec<_>>(),
                "the assembled variants must be the schedule's distinct rates in \
                 assembly order"
            );
            solver.x[0] = 30.0;
            solver.x[1] = 30.0;
            solver
                .resolve_new(&ports, &env, std::time::Duration::from_secs(60))
                .unwrap();
            solver
        };

        let high = step_with(rates[0]);
        let low = step_with(rates[1]);
        assert_eq!(
            high.active_flow_model,
            Some(0),
            "the 0.4731 m3/s read must select the first assembled variant"
        );
        assert_eq!(
            low.active_flow_model,
            Some(1),
            "the 0.4 m3/s read must select the second assembled variant"
        );
        assert!(
            low.x[1] > high.x[1],
            "the lower rate's variant must discharge the mass node less within \
             the step: 0.4731 m3/s landed at {}, 0.4 m3/s at {}",
            high.x[1],
            low.x[1]
        );
    }

    /// The zone air balance residual closes against the operator that actually
    /// stepped: the scheduled fan's variant row on a fan step, the base row on
    /// a fan-free step. A balance that read the base row while the variant
    /// stepped would show the variant's folded conductance as a spurious
    /// residual, and one that added the raw pre-step airflow gains would leave
    /// the pre-step-temperature error in place.
    #[test]
    fn zone_air_balance_residual_closes_on_the_active_flow_variant() {
        let flow_m3_s = 0.4731_f64;
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        let step = |fan_flow: f64| {
            let mut env = env_for_temp(30.0, 10.0);
            env.domains.schedule.payload_mut().push(fan_flow);
            let mut solver = flow_variant_solver(&env, &[flow_m3_s]);
            solver.x[0] = 30.0;
            solver.x[1] = 30.0;
            solver
                .resolve_new(&ports, &env, std::time::Duration::from_secs(60))
                .unwrap();
            (
                solver.active_flow_model,
                solver.component_gains().zone_air_balance_residual_w,
            )
        };

        let (active, residual) = step(flow_m3_s);
        assert_eq!(active, Some(0), "the fan step must run the variant");
        assert!(
            residual.abs() <= 1e-8,
            "the fan step's residual must close against the variant's operator: {residual} W"
        );

        let (base, residual_off) = step(0.0);
        assert_eq!(base, None, "the fan-off step must run the base model");
        assert!(
            residual_off.abs() <= 1e-8,
            "the fan-free step's residual must close against the base operator: {residual_off} W"
        );
    }

    /// A live recovery change updates the net sensible airflow conductance
    /// and coupling in place without re-discretizing the scheduled variants,
    /// matching a freshly built solver at each recovery.
    #[test]
    fn set_ventilation_recovery_updates_coupling_without_rederiving_variants() {
        let flow_m3_s = 0.4731_f64;
        let mut env = env_for_temp(30.0, 10.0);
        env.domains.schedule.payload_mut().push(flow_m3_s);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut solver = flow_variant_solver_with_physics(&env, &[flow_m3_s], true, 0.75);
        let initial_n = solver.config.ventilation.flow_models[0]
            .model
            .n_mat()
            .clone();
        solver.x[0] = 30.0;
        solver.x[1] = 30.0;
        solver
            .resolve_new(&ports, &env, std::time::Duration::from_secs(60))
            .unwrap();
        let conductance_at_075 = solver.infiltration_buf[0].h_inf_w_k;
        assert!(
            conductance_at_075 > 0.0,
            "the fixture must carry a nonzero net sensible ventilation conductance"
        );

        solver.set_ventilation_recovery(0.25, 0.0).unwrap();
        assert_eq!(
            solver.config.ventilation.flow_models[0].model.n_mat(),
            &initial_n,
            "a live recovery change must not re-discretize the scheduled variant"
        );
        let expected_025 = conductance_at_075 * 3.0;
        let actual_025 = solver.infiltration_buf[0].h_inf_w_k;
        assert!(
            (actual_025 - expected_025).abs() <= 1e-12 * expected_025,
            "recovery 0.75 -> 0.25 must triple the net sensible conductance: {actual_025} vs {expected_025}"
        );
        let mut fresh_025 = flow_variant_solver_with_physics(&env, &[flow_m3_s], true, 0.25);
        fresh_025
            .resolve_new(&ports, &env, std::time::Duration::from_secs(60))
            .unwrap();
        assert_eq!(
            actual_025.to_bits(),
            fresh_025.infiltration_buf[0].h_inf_w_k.to_bits(),
            "the live-updated conductance must match a freshly built solver at the same recovery"
        );

        solver
            .resolve_new(&ports, &env, std::time::Duration::from_secs(60))
            .unwrap();
        let residual = solver.component_gains().zone_air_balance_residual_w;
        assert!(
            residual.abs() <= 1e-8,
            "the updated coupling must close the zone air balance: {residual} W"
        );

        solver.set_ventilation_recovery(0.0, 0.0).unwrap();
        let expected_000 = conductance_at_075 * 4.0;
        let actual_000 = solver.infiltration_buf[0].h_inf_w_k;
        assert!(
            (actual_000 - expected_000).abs() <= 1e-12 * expected_000,
            "recovery 0.75 -> 0.0 must quadruple the net sensible conductance: {actual_000} vs {expected_000}"
        );
    }

    /// Full initial recovery keeps the recovery-independent variant
    /// discretization; later derating restores the unrecovered flow basis.
    #[test]
    fn full_initial_recovery_retains_the_basis_for_later_derating() {
        let flow_m3_s = 0.4731_f64;
        let mut env = env_for_temp(30.0, 10.0);
        env.domains.schedule.payload_mut().push(flow_m3_s);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut solver = flow_variant_solver_with_physics(&env, &[flow_m3_s], true, 1.0);
        let unrecovered = solver.config.ventilation.flow_models[0].unrecovered_conductance_w_k;
        assert_eq!(
            solver.config.ventilation.flow_models[0].forced_conductance_w_k, unrecovered,
            "the variant bakes the unrecovered conductance even at full recovery"
        );
        solver.prepare_inputs(&ports, &env).unwrap();
        assert_eq!(
            solver.infiltration_buf[0].h_inf_w_k, 0.0,
            "full recovery leaves zero net sensible ventilation conductance"
        );

        solver.set_ventilation_recovery(0.25, 0.0).unwrap();

        let expected = 0.75 * unrecovered;
        let actual = solver.infiltration_buf[0].h_inf_w_k;
        assert!(
            (actual - expected).abs() <= 1e-12 * expected,
            "derating full initial recovery must restore 75% of the flow conductance: {actual} vs {expected}"
        );
    }

    #[test]
    fn balanced_to_unbalanced_roster_update_matches_a_fresh_solver() {
        let flow_m3_s = 0.4731_f64;
        let mut env = env_for_temp(30.0, 10.0);
        env.domains.schedule.payload_mut().push(flow_m3_s);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut live = flow_variant_solver_with_physics(&env, &[flow_m3_s], true, 0.75);
        live.x[0] = 30.0;
        live.x[1] = 30.0;
        live.resolve_new(&ports, &env, std::time::Duration::from_secs(60))
            .unwrap();
        live.replace_ventilation_roster(
            false,
            hares_physics::duct_model::MechanicalVentilationDirection::Exhaust,
            0.75,
            0.0,
            0.0,
            &std::collections::BTreeMap::new(),
        )
        .expect("the balance change succeeds");

        live.x[0] = 30.0;
        live.x[1] = 30.0;
        live.invalidate_shared_prefix();
        let mut fresh = flow_variant_solver_with_physics(&env, &[flow_m3_s], false, 0.75);
        fresh.x[0] = 30.0;
        fresh.x[1] = 30.0;
        fresh.invalidate_shared_prefix();
        let expected = fresh
            .resolve_new(&ports, &env, std::time::Duration::from_secs(60))
            .unwrap();
        let actual = live
            .resolve_new(&ports, &env, std::time::Duration::from_secs(60))
            .unwrap();
        assert_eq!(
            actual.zone_temperatures_c[0].1.to_bits(),
            expected.zone_temperatures_c[0].1.to_bits(),
            "the live balanced-to-unbalanced update must match a fresh unbalanced solver: \
             live={} C, fresh={} C, live conductance={} W/K, fresh conductance={} W/K",
            actual.zone_temperatures_c[0].1,
            expected.zone_temperatures_c[0].1,
            live.infiltration_buf[0].h_inf_w_k,
            fresh.infiltration_buf[0].h_inf_w_k,
        );
    }

    #[test]
    fn validate_ventilation_roster_rejects_without_mutating_the_solver() {
        let flow_m3_s = 0.4731_f64;
        let mut env = env_for_temp(30.0, 10.0);
        env.domains.schedule.payload_mut().push(flow_m3_s);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut solver = flow_variant_solver_with_physics(&env, &[flow_m3_s], true, 0.75);
        solver.prepare_inputs(&ports, &env).unwrap();
        let before = solver.snapshot_state();
        let capacities_before = (
            solver.ideal_gain_matrix.capacity(),
            solver.ideal_request_zones.capacity(),
            solver.by_zone_gains_buf.capacity(),
            solver.window_solar_by_zone_buf.capacity(),
            solver.ideal_base_state.len(),
            solver.doorway_raw_buf.len(),
        );
        let invalid_update =
            |sensible: f64, primary: f64, zones: BTreeMap<ZoneId, f64>| VentilationRosterUpdate {
                balanced: true,
                direction: hares_physics::duct_model::MechanicalVentilationDirection::Balanced,
                sensible_recovery_efficiency: sensible,
                latent_recovery_efficiency: 0.0,
                primary_flow_m3_s: primary,
                zone_flows_m3_s: zones,
            };
        let invalid = [
            invalid_update(1.5, 0.0, BTreeMap::new()),
            invalid_update(0.75, -0.1, BTreeMap::new()),
            invalid_update(0.75, 0.0, BTreeMap::from([(ZoneId(2), 0.01)])),
        ];
        for update in invalid {
            assert!(solver.validate_ventilation_roster(&update).is_err());
            assert!(solver.apply_ventilation_roster(update).is_err());
            assert_eq!(solver.snapshot_state(), before);
            assert_eq!(
                (
                    solver.ideal_gain_matrix.capacity(),
                    solver.ideal_request_zones.capacity(),
                    solver.by_zone_gains_buf.capacity(),
                    solver.window_solar_by_zone_buf.capacity(),
                    solver.ideal_base_state.len(),
                    solver.doorway_raw_buf.len(),
                ),
                capacities_before
            );
        }
    }

    #[test]
    fn apply_ventilation_roster_ref_rejects_unchanged_and_preserves_scratch() {
        let flow_m3_s = 0.4731_f64;
        let mut env = env_for_temp(30.0, 10.0);
        env.domains.schedule.payload_mut().push(flow_m3_s);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut solver = flow_variant_solver_with_physics(&env, &[flow_m3_s], true, 0.75);
        solver.x[0] = 30.0;
        solver.x[1] = 30.0;
        solver
            .resolve_new(&ports, &env, std::time::Duration::from_secs(60))
            .unwrap();
        let before = solver.snapshot_state();
        let capacities_before = (
            solver.ideal_gain_matrix.capacity(),
            solver.ideal_request_zones.capacity(),
            solver.zone_scheduled_flows_buf.capacity(),
            solver.by_zone_gains_buf.capacity(),
            solver.window_solar_by_zone_buf.capacity(),
            solver.ideal_base_state.len(),
            solver.doorway_raw_buf.len(),
            solver.last_coupling.len(),
        );
        let last_coupling = solver.last_coupling.clone();

        let invalid = VentilationRosterUpdate {
            balanced: true,
            direction: hares_physics::duct_model::MechanicalVentilationDirection::Balanced,
            sensible_recovery_efficiency: 1.5,
            latent_recovery_efficiency: 0.0,
            primary_flow_m3_s: 0.0,
            zone_flows_m3_s: BTreeMap::new(),
        };
        assert!(solver.apply_ventilation_roster_ref(&invalid).is_err());
        assert_eq!(solver.snapshot_state(), before);

        let valid = VentilationRosterUpdate {
            balanced: false,
            direction: hares_physics::duct_model::MechanicalVentilationDirection::Exhaust,
            sensible_recovery_efficiency: 0.0,
            latent_recovery_efficiency: 0.0,
            primary_flow_m3_s: 0.0,
            zone_flows_m3_s: BTreeMap::new(),
        };
        solver
            .apply_ventilation_roster_ref(&valid)
            .expect("the borrowed roster update applies");
        assert!(!solver.config.ventilation.balanced);
        assert_eq!(solver.config.ventilation_flow_m3_s, 0.0);
        assert!(solver.coupling_buf.is_empty());
        assert!(solver.infiltration_buf.is_empty());
        assert_eq!(solver.last_coupling, last_coupling);
        assert_eq!(
            (
                solver.ideal_gain_matrix.capacity(),
                solver.ideal_request_zones.capacity(),
                solver.zone_scheduled_flows_buf.capacity(),
                solver.by_zone_gains_buf.capacity(),
                solver.window_solar_by_zone_buf.capacity(),
                solver.ideal_base_state.len(),
                solver.doorway_raw_buf.len(),
                solver.last_coupling.len(),
            ),
            capacities_before
        );
    }

    #[test]
    fn apply_and_replace_ventilation_roster_preserve_retained_scratch_capacities() {
        let flow_m3_s = 0.4731_f64;
        let mut env = env_for_temp(30.0, 10.0);
        env.domains.schedule.payload_mut().push(flow_m3_s);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut solver = flow_variant_solver_with_physics(&env, &[flow_m3_s], true, 0.75);
        solver.x[0] = 30.0;
        solver.x[1] = 30.0;
        solver
            .resolve_new(&ports, &env, std::time::Duration::from_secs(60))
            .unwrap();
        let capacities_before = (
            solver.ideal_gain_matrix.capacity(),
            solver.ideal_request_zones.capacity(),
            solver.zone_scheduled_flows_buf.capacity(),
            solver.by_zone_gains_buf.capacity(),
            solver.window_solar_by_zone_buf.capacity(),
            solver.ideal_base_state.len(),
            solver.doorway_raw_buf.len(),
            solver.last_coupling.len(),
        );
        let last_coupling = solver.last_coupling.clone();
        let captured = VentilationRosterUpdate::from_solver_config(&solver.config);
        assert!(captured.balanced);
        assert_eq!(
            captured.primary_flow_m3_s,
            solver.config.ventilation_flow_m3_s
        );
        assert_eq!(
            captured.sensible_recovery_efficiency,
            solver.config.ventilation.sensible_recovery_efficiency
        );
        assert_eq!(
            captured.zone_flows_m3_s.len(),
            solver.config.ventilation.zone_flow_m3_s.len()
        );

        solver
            .apply_ventilation_roster(VentilationRosterUpdate {
                balanced: false,
                direction: hares_physics::duct_model::MechanicalVentilationDirection::Exhaust,
                sensible_recovery_efficiency: 0.0,
                latent_recovery_efficiency: 0.0,
                primary_flow_m3_s: 0.0,
                zone_flows_m3_s: BTreeMap::new(),
            })
            .unwrap();
        assert!(solver.coupling_buf.is_empty());
        assert!(solver.infiltration_buf.is_empty());
        assert_eq!(solver.last_coupling, last_coupling);
        assert_eq!(
            (
                solver.ideal_gain_matrix.capacity(),
                solver.ideal_request_zones.capacity(),
                solver.zone_scheduled_flows_buf.capacity(),
                solver.by_zone_gains_buf.capacity(),
                solver.window_solar_by_zone_buf.capacity(),
                solver.ideal_base_state.len(),
                solver.doorway_raw_buf.len(),
                solver.last_coupling.len(),
            ),
            capacities_before
        );

        let mut zone_flows = BTreeMap::new();
        zone_flows.insert(ZoneId(1), 0.0);
        solver
            .replace_ventilation_roster(
                false,
                hares_physics::duct_model::MechanicalVentilationDirection::Balanced,
                0.0,
                0.0,
                0.0,
                &zone_flows,
            )
            .unwrap();
        assert_eq!(
            (
                solver.ideal_gain_matrix.capacity(),
                solver.ideal_request_zones.capacity(),
                solver.zone_scheduled_flows_buf.capacity(),
                solver.by_zone_gains_buf.capacity(),
                solver.window_solar_by_zone_buf.capacity(),
                solver.ideal_base_state.len(),
                solver.doorway_raw_buf.len(),
                solver.last_coupling.len(),
            ),
            capacities_before
        );
    }

    #[test]
    fn restore_state_restores_roster_balance_and_direction() {
        let flow_m3_s = 0.4731_f64;
        let mut env = env_for_temp(30.0, 10.0);
        env.domains.schedule.payload_mut().push(flow_m3_s);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let direction = hares_physics::duct_model::MechanicalVentilationDirection::Exhaust;
        let mut source = flow_variant_solver_with_physics(&env, &[flow_m3_s], true, 0.75);
        source.x[0] = 30.0;
        source.x[1] = 30.0;
        source
            .resolve_new(&ports, &env, std::time::Duration::from_secs(60))
            .unwrap();
        source
            .replace_ventilation_roster(
                false,
                direction,
                0.75,
                0.0,
                0.0,
                &std::collections::BTreeMap::new(),
            )
            .expect("the live roster becomes unbalanced exhaust ventilation");
        let snapshot = source.snapshot_state();

        let mut restored = flow_variant_solver_with_physics(&env, &[flow_m3_s], true, 0.75);
        restored.restore_state(&snapshot).unwrap();

        source.x[0] = 30.0;
        source.x[1] = 30.0;
        source.invalidate_shared_prefix();
        restored.x[0] = 30.0;
        restored.x[1] = 30.0;
        restored.invalidate_shared_prefix();
        let expected = source
            .resolve_new(&ports, &env, std::time::Duration::from_secs(60))
            .unwrap();
        let actual = restored
            .resolve_new(&ports, &env, std::time::Duration::from_secs(60))
            .unwrap();
        assert_eq!(
            actual.zone_temperatures_c[0].1.to_bits(),
            expected.zone_temperatures_c[0].1.to_bits(),
            "the restored roster physics must reproduce the source step"
        );
        assert!(!restored.config.ventilation.balanced);
        assert_eq!(restored.config.ventilation.mechanical_direction, direction);
    }

    /// Snapshot restore carries the snapshot's recovery and coupling while the
    /// recovery-independent scheduled variant discretization stays invariant.
    #[test]
    fn restore_state_restores_recovery_and_coupling_with_invariant_scheduled_variants() {
        let flow_m3_s = 0.4731_f64;
        let mut env = env_for_temp(30.0, 10.0);
        env.domains.schedule.payload_mut().push(flow_m3_s);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut source = flow_variant_solver_with_physics(&env, &[flow_m3_s], true, 0.75);
        source.x[0] = 30.0;
        source.x[1] = 30.0;
        source
            .resolve_new(&ports, &env, std::time::Duration::from_secs(60))
            .unwrap();
        let snapshot = source.snapshot_state();
        assert!(
            !snapshot.last_coupling.is_empty(),
            "the 0.75-recovery step must hold a non-trivial recovery-adjusted coupling"
        );

        let mut target = flow_variant_solver_with_physics(&env, &[flow_m3_s], true, 0.0);
        assert_ne!(
            target
                .config
                .ventilation
                .sensible_recovery_efficiency
                .to_bits(),
            0.75_f64.to_bits()
        );
        assert_ne!(target.last_coupling, source.last_coupling);
        let shared_n_mat = target.config.ventilation.flow_models[0]
            .model
            .n_mat()
            .clone();
        assert_eq!(
            &shared_n_mat,
            source.config.ventilation.flow_models[0].model.n_mat(),
            "both solvers share the recovery-independent variant discretization before restore"
        );

        target.restore_state(&snapshot).unwrap();
        assert_eq!(
            target
                .config
                .ventilation
                .sensible_recovery_efficiency
                .to_bits(),
            0.75_f64.to_bits(),
            "restore must restore the snapshot's sensible recovery"
        );
        assert_eq!(
            target.last_coupling, source.last_coupling,
            "restore must install the snapshot's recovery-adjusted coupling"
        );
        assert_eq!(
            target.config.ventilation.flow_models[0].model.n_mat(),
            &shared_n_mat,
            "restore must leave the recovery-independent variant discretization invariant"
        );

        let source_update = source
            .resolve_new(&ports, &env, std::time::Duration::from_secs(60))
            .unwrap();
        let target_update = target
            .resolve_new(&ports, &env, std::time::Duration::from_secs(60))
            .unwrap();
        assert_eq!(
            source_update.zone_temperatures_c[0].1.to_bits(),
            target_update.zone_temperatures_c[0].1.to_bits(),
            "the restored solver must step bit-identically to the source"
        );
    }

    /// A schedule read naming no variant: a typed error naming the flow, never
    /// a silent base-model step.
    #[test]
    fn scheduled_flow_without_a_matching_variant_is_a_typed_error() {
        let mut env = env_for_temp(30.0, 10.0);
        // The solver was built for 0.4731; the payload carries a different rate.
        env.domains.schedule.payload_mut().push(0.3);
        let mut solver = flow_variant_solver(&env, &[0.4731]);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let err = solver
            .resolve_new(&ports, &env, std::time::Duration::from_secs(60))
            .expect_err("a schedule read without a variant must fail the step");
        assert!(
            err.to_string().contains("no discretized model variant"),
            "the error must name the missing variant: {err}"
        );
        assert!(
            err.to_string().contains("0.4731"),
            "the error must list the variants the solver was built with (the read \
             0.3 m3/s names none of them): {err}"
        );
    }

    /// The construction's validation of the flow variants: variants without a
    /// declared schedule column, duplicate flows, and dimension mismatches are
    /// construction-time errors.
    #[test]
    fn flow_variant_validation_rejects_malformed_variants() {
        let env = env_for_temp(30.0, 10.0);
        let flow_m3_s = 0.4731_f64;
        let make_model = || {
            let a_c = DMatrix::<f64>::zeros(2, 2);
            let b_c = DMatrix::<f64>::zeros(2, 2);
            let mapping = OutputMapping {
                output_count: 1,
                node_to_output: vec![(0, 0, 1.0)],
                input_to_output: vec![],
            };
            StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap()
        };

        let build = |variants: Vec<VentilationFlowModel>, declare_col: bool| {
            let wiring = StateSpaceWiring {
                zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
                zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
                zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
                outdoor_temp_input_indices: vec![0],
                ground_temp_input_indices: vec![],
                ground_drivers: vec![],
                indoor_temp_input_indices: vec![],
                solar_input_indices: HashMap::new(),
                c_zone_j_k: HashMap::new(),
                node_capacitances: HashMap::new(),
                node_index: HashMap::new(),
            };
            let config = ThermalSolverConfig {
                indoor_zone_id: ZoneId(1),
                ventilation: MechanicalVentilationParams {
                    flow_schedule_col: declare_col.then_some(0),
                    flow_models: variants,
                    ..MechanicalVentilationParams::default()
                },
                ..ThermalSolverConfig::new(ZoneId(1))
            };
            ThermalSolver::new(make_model(), wiring, config, 60.0, &env, 20.0)
        };

        let variant = |flow_m3_s: f64| VentilationFlowModel {
            flow_m3_s,
            forced_conductance_w_k: 470.0,
            unrecovered_conductance_w_k: 470.0,
            model: make_model(),
        };

        // Variants without the column that selects them.
        let err = build(vec![variant(flow_m3_s)], false)
            .expect_err("variants without a declared schedule column cannot be selected");
        assert!(
            err.to_string().contains("flow_schedule_col"),
            "the error must name the missing schedule column: {err}"
        );

        // Duplicate flows: the per-step selection cannot distinguish them.
        let err = build(vec![variant(flow_m3_s), variant(flow_m3_s)], true)
            .expect_err("duplicate flow variants make the selection order-dependent");
        assert!(
            err.to_string().contains("same flow"),
            "the error must name the duplicate flow: {err}"
        );

        // A variant whose model does not match the base's dimensions.
        let a_c_big = DMatrix::<f64>::zeros(3, 3);
        let b_c_big = DMatrix::<f64>::zeros(3, 2);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let big_model =
            StateSpaceModel::from_continuous(&a_c_big, &b_c_big, 60.0, &mapping).unwrap();
        let err = build(
            vec![VentilationFlowModel {
                flow_m3_s,
                forced_conductance_w_k: 470.0,
                unrecovered_conductance_w_k: 470.0,
                model: big_model,
            }],
            true,
        )
        .expect_err("a variant's model must match the base model's dimensions");
        assert!(
            err.to_string().contains("dimensions"),
            "the error must name the dimension mismatch: {err}"
        );

        // A variant whose output dimension differs from the base's: the step
        // writes the model's output rows into the solver's base-sized output
        // buffer, so a different row count cannot be a valid variant.
        let mapping_wide = OutputMapping {
            output_count: 2,
            node_to_output: vec![(0, 0, 1.0), (1, 1, 1.0)],
            input_to_output: vec![],
        };
        let wide_model = StateSpaceModel::from_continuous(
            &DMatrix::<f64>::zeros(2, 2),
            &DMatrix::<f64>::zeros(2, 2),
            60.0,
            &mapping_wide,
        )
        .unwrap();
        let err = build(
            vec![VentilationFlowModel {
                flow_m3_s,
                forced_conductance_w_k: 470.0,
                unrecovered_conductance_w_k: 470.0,
                model: wide_model,
            }],
            true,
        )
        .expect_err("a variant's output dimension must match the base model's");
        assert!(
            err.to_string().contains("output"),
            "the error must name the output dimension: {err}"
        );

        // A well-formed variant constructs.
        build(vec![variant(flow_m3_s)], true).expect("a well-formed variant constructs");
    }

    /// The site soil diffusivity is threaded into every Kusuda evaluation, so a
    /// non-finite or non-positive value would silently collapse the ground
    /// temperature to the annual mean. Construction must reject it, naming the
    /// field, and the default must still assemble.
    #[test]
    fn non_positive_or_non_finite_soil_diffusivity_fails_construction() {
        let env = env_for_temp(30.0, 10.0);
        let make_model = || {
            let a_c = DMatrix::<f64>::zeros(2, 2);
            let b_c = DMatrix::<f64>::zeros(2, 2);
            let mapping = OutputMapping {
                output_count: 1,
                node_to_output: vec![(0, 0, 1.0)],
                input_to_output: vec![],
            };
            StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap()
        };
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };

        for bad in [0.0, -0.05, f64::NAN, f64::INFINITY] {
            let mut config = ThermalSolverConfig::new(ZoneId(1));
            config.soil_diffusivity_m2_per_day = bad;
            let err = ThermalSolver::new(make_model(), wiring.clone(), config, 60.0, &env, 20.0)
                .expect_err("a non-positive or non-finite soil diffusivity must fail construction");
            assert!(
                err.to_string().contains("soil_diffusivity_m2_per_day"),
                "the error must name the field: {err}"
            );
        }

        let config = ThermalSolverConfig::new(ZoneId(1));
        assert!(
            ThermalSolver::new(make_model(), wiring, config, 60.0, &env, 20.0).is_ok(),
            "the default soil diffusivity assembles"
        );
    }

    fn one_zone_solver(env: &EnvironmentState) -> ThermalSolver {
        let r = 2.0;
        let c = 50_000.0;
        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (r * c)]);
        let b_c = DMatrix::from_row_slice(1, 2, &[1.0 / (r * c), 1.0 / c]); // [T_out, H_zone]
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();

        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };
        let config = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            indoor_zone_id: ZoneId(1),
            window_properties: HashMap::new(),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),

            exterior_surfaces: vec![],
            interior_lwr_zones: vec![],
            infiltration: vec![],
            ventilation_flow_m3_s: 0.0,
            ventilation: MechanicalVentilationParams::default(),
            natural_ventilation: Vec::new(),
            doorways: Vec::new(),
            multi_zone: false,
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            interior_solar_zones: Vec::new(),
            boundary_diagnostics: Vec::new(),
            film_coefficient_model: FilmCoefficientModel::default(),
            interior_convection_injections: Vec::new(),
            floor_buoyancy_surfaces: Vec::new(),
            ideal_capacity_degraded_threshold: 3,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        };
        ThermalSolver::new(model, wiring, config, 60.0, env, env.zones[0].temperature_c).unwrap()
    }

    /// The three-state (zone air plus two surface nodes), three-input model
    /// and wiring shared by the interior-solar fixtures. All B columns are
    /// zero: the short-wave distribution tests read `u` directly.
    fn interior_lwr_model_and_wiring() -> (StateSpaceModel, StateSpaceWiring) {
        let a_c = DMatrix::from_row_slice(
            3,
            3,
            &[
                -1.0 / 50_000.0,
                0.0,
                0.0,
                0.0,
                -1.0 / 40_000.0,
                0.0,
                0.0,
                0.0,
                -1.0 / 30_000.0,
            ],
        );
        let b_c = DMatrix::zeros(3, 3);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();

        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 0)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };
        (model, wiring)
    }

    /// A ScriptF interior-LWR solver whose two surfaces carry `solar`
    /// (`(solar_absorptance, radiation_frac)` per surface). The config is
    /// fixed at construction: the prepared solar structures are built from it.
    fn interior_lwr_solver_with_solar(
        env: &EnvironmentState,
        solar: &[(f64, f64)],
    ) -> ThermalSolver {
        let (model, wiring) = interior_lwr_model_and_wiring();
        let mut interior_lwr_zone = InteriorLwrZoneConfig {
            zone_id: ZoneId(1),
            surfaces: vec![
                InteriorSurfaceInfo {
                    state_index: 1,
                    input_index: 1,
                    area_m2: 12.0,
                    azimuth_deg: 0.0,
                    tilt_deg: 90.0,
                    emissivity: 0.90,
                    radiation_frac: solar[0].1,
                    rad_res_k_w: 250.0,
                    solar_absorptance: solar[0].0,
                    is_floor: false,
                    driving_temp: None,
                },
                InteriorSurfaceInfo {
                    state_index: 2,
                    input_index: 2,
                    area_m2: 8.0,
                    azimuth_deg: 0.0,
                    tilt_deg: 90.0,
                    emissivity: 0.65,
                    radiation_frac: solar[1].1,
                    rad_res_k_w: 175.0,
                    solar_absorptance: solar[1].0,
                    is_floor: false,
                    driving_temp: None,
                },
            ],
            scriptf: None,
        };
        interior_lwr_zone.compute_scriptf();
        let config = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            indoor_zone_id: ZoneId(1),
            window_properties: HashMap::new(),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),
            exterior_surfaces: vec![],
            interior_lwr_zones: vec![interior_lwr_zone],
            infiltration: vec![],
            ventilation_flow_m3_s: 0.0,
            ventilation: MechanicalVentilationParams::default(),
            natural_ventilation: Vec::new(),
            doorways: Vec::new(),
            multi_zone: false,
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            interior_solar_zones: Vec::new(),
            boundary_diagnostics: Vec::new(),
            film_coefficient_model: FilmCoefficientModel::default(),
            interior_convection_injections: Vec::new(),
            floor_buoyancy_surfaces: Vec::new(),
            ideal_capacity_degraded_threshold: 3,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        };
        ThermalSolver::new(model, wiring, config, 60.0, env, env.zones[0].temperature_c).unwrap()
    }

    fn interior_lwr_solver(env: &EnvironmentState) -> ThermalSolver {
        interior_lwr_solver_with_solar(env, &[(0.0, 1.0), (0.0, 1.0)])
    }

    /// A StarMesh-mode interior-solar solver: `interior_solar_zones` carries
    /// the distribution surfaces and `interior_lwr_zones` is empty.
    fn star_mesh_solar_solver(env: &EnvironmentState, solar: &[(f64, f64)]) -> ThermalSolver {
        let (model, wiring) = interior_lwr_model_and_wiring();
        let surfaces = vec![
            InteriorSolarSurfaceInfo {
                input_index: Some(1),
                area_m2: 12.0,
                solar_absorptance: solar[0].0,
                radiation_frac: solar[0].1,
                is_floor: false,
                tilt_deg: 90.0,
                azimuth_deg: 0.0,
            },
            InteriorSolarSurfaceInfo {
                input_index: Some(2),
                area_m2: 8.0,
                solar_absorptance: solar[1].0,
                radiation_frac: solar[1].1,
                is_floor: false,
                tilt_deg: 90.0,
                azimuth_deg: 0.0,
            },
        ];
        let config = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            indoor_zone_id: ZoneId(1),
            window_properties: HashMap::new(),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),
            exterior_surfaces: vec![],
            interior_lwr_zones: Vec::new(),
            infiltration: vec![],
            ventilation_flow_m3_s: 0.0,
            ventilation: MechanicalVentilationParams::default(),
            natural_ventilation: Vec::new(),
            doorways: Vec::new(),
            multi_zone: false,
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            interior_solar_zones: vec![InteriorSolarZoneConfig {
                zone_id: ZoneId(1),
                surfaces,
            }],
            boundary_diagnostics: Vec::new(),
            film_coefficient_model: FilmCoefficientModel::default(),
            interior_convection_injections: Vec::new(),
            floor_buoyancy_surfaces: Vec::new(),
            ideal_capacity_degraded_threshold: 3,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        };
        ThermalSolver::new(model, wiring, config, 60.0, env, env.zones[0].temperature_c).unwrap()
    }

    #[test]
    fn free_float_zone_drifts_toward_outdoor() {
        let mut env = env_for_temp(20.0, 0.0);
        let mut solver = one_zone_solver(&env);
        solver.x[0] = 20.0;
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        let mut t_last = 20.0;
        for _ in 0..60 {
            let update = solver
                .resolve_new(&ports, &env, Duration::from_secs(60))
                .unwrap();
            t_last = update.zone_temperatures_c[0].1;
            env.zones[0].temperature_c = t_last;
        }
        assert!(t_last < 20.0);
        assert!(t_last > 0.0);
    }

    #[test]
    fn sinusoidal_outdoor_has_lag_and_attenuation() {
        let mut env = env_for_temp(15.0, 15.0);
        let mut solver = one_zone_solver(&env);
        solver.x[0] = 15.0;
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        let dt_s = 60.0;
        let period_s = 24.0 * 3600.0;
        let omega = 2.0 * std::f64::consts::PI / period_s;
        let mut outdoor = Vec::new();
        let mut indoor = Vec::new();
        for k in 0..(24 * 60) {
            let t = (k as f64) * dt_s;
            env.weather.outdoor_temp_c = 15.0 + 10.0 * (omega * t).sin();
            outdoor.push(env.weather.outdoor_temp_c);
            let update = solver
                .resolve_new(&ports, &env, Duration::from_secs(60))
                .unwrap();
            let t_zone = update.zone_temperatures_c[0].1;
            env.zones[0].temperature_c = t_zone;
            indoor.push(t_zone);
        }

        let amp_out = (outdoor.iter().copied().fold(f64::MIN, f64::max)
            - outdoor.iter().copied().fold(f64::MAX, f64::min))
            / 2.0;
        let amp_in = (indoor.iter().copied().fold(f64::MIN, f64::max)
            - indoor.iter().copied().fold(f64::MAX, f64::min))
            / 2.0;
        assert!(amp_in < amp_out);

        let idx_out_peak = outdoor
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.partial_cmp(b.1).unwrap())
            .unwrap()
            .0;
        let idx_in_peak = indoor
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.partial_cmp(b.1).unwrap())
            .unwrap()
            .0;
        assert!(idx_in_peak > idx_out_peak);
    }

    #[test]
    fn domain_solver_is_object_safe() {
        let env = env_for_temp(20.0, 0.0);
        let solver = one_zone_solver(&env);
        let mut boxed: Box<dyn DomainSolver> = Box::new(solver);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let update = boxed
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .unwrap();
        assert_eq!(update.domain_id, hares_types::THERMAL);
    }

    /// Steady-state initialization solves the true conditioned equilibrium:
    /// zone air stays at indoor_temp (fixed boundary), wall nodes sit at the
    /// correct gradient between indoor and outdoor temperatures.
    #[test]
    fn steady_state_initialization_produces_temperature_gradient() {
        let indoor = 20.0;
        let outdoor = 0.0;
        let env = env_for_temp(indoor, outdoor);
        // 2-state model: state 0 = zone air, state 1 = wall node.
        // Wall node couples to zone air (via a_c[1,0]) and outdoor temp (via b_c[1,0]).
        // a_c: zone air loses heat to wall and outdoor; wall gains from zone air.
        // b_c: zone air driven by outdoor (col 0); wall driven by outdoor (col 0)
        //      and indoor HVAC (col 1).
        let a_c = DMatrix::from_row_slice(2, 2, &[-0.75, 0.5, 0.25, -0.28125]);
        let b_c = DMatrix::from_row_slice(2, 2, &[0.25, 0.0, 0.03125, 0.0]);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![1],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };
        let config = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            indoor_zone_id: ZoneId(1),
            window_properties: HashMap::new(),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),
            exterior_surfaces: vec![],
            interior_lwr_zones: vec![],
            infiltration: vec![],
            ventilation_flow_m3_s: 0.0,
            ventilation: MechanicalVentilationParams::default(),
            natural_ventilation: Vec::new(),
            doorways: Vec::new(),
            multi_zone: false,
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            interior_solar_zones: Vec::new(),
            boundary_diagnostics: Vec::new(),
            film_coefficient_model: FilmCoefficientModel::default(),
            interior_convection_injections: Vec::new(),
            floor_buoyancy_surfaces: Vec::new(),
            ideal_capacity_degraded_threshold: 3,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        };
        let solver = ThermalSolver::new(model, wiring, config, 60.0, &env, indoor).unwrap();
        let state = solver.state();

        // Zone air (state 0) should be at indoor temp (fixed boundary).
        assert!(
            (state[0] - indoor).abs() < 1e-6,
            "zone air should be {indoor}°C, got {}",
            state[0]
        );
        // Wall node (state 1) should be strictly between indoor and outdoor
        // since it has coupling to both (a_c[1,0]*x_zone + b_c[1,0]*T_outdoor).
        assert!(
            state[1] > outdoor && state[1] < indoor,
            "wall node should be between {outdoor}°C and {indoor}°C, got {}",
            state[1]
        );
        // Verify the steady state is self-consistent: stepping the full model
        // (without zone pinning) will produce some drift since the partitioned
        // solve only satisfies the reduced system's steady state.
        // The key property is that the wall node is physically reasonable.
        let u = DVector::from_row_slice(&[outdoor, indoor]);
        let x_next = solver.model.step(state, &u);
        // Wall node should remain finite and in a reasonable temperature range.
        assert!(
            x_next[1].is_finite() && x_next[1] > -50.0 && x_next[1] < 100.0,
            "wall node after one step should be physically reasonable, got {}",
            x_next[1]
        );
    }

    /// Regression: latent heat constant was inconsistent across modules (2450 vs 2501 kJ/kg).
    /// Instead of pinning the constant value, verify the physical consequence:
    /// the infiltration latent load in the custom_payload must imply a physically
    /// correct h_fg when back-computed from the known air mass flow and humidity
    /// difference. With the old 2450 kJ/kg bug, the implied h_fg would fall ~2%
    /// outside the acceptable range.
    #[test]
    fn infiltration_latent_energy_consistent_with_moisture_mass_flow() {
        use hares_physics::air_properties::moist_air_density_kg_m3;
        use hares_physics::infiltration::ach_infiltration;

        let ach = 0.5;
        let w_zone = 0.008;
        let w_outdoor = 0.004;
        let t_outdoor = 5.0;
        let p_kpa = 101.325;
        let volume_m3 = 200.0;

        let mut env = env_for_temp(20.0, t_outdoor);
        env.zones[0].humidity_ratio = w_zone;
        env.weather.outdoor_humidity_ratio = w_outdoor;

        let r = 2.0;
        let c = 50_000.0;
        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (r * c)]);
        let b_c = DMatrix::from_row_slice(1, 2, &[1.0 / (r * c), 1.0 / c]);
        let mapping = crate::state_space::OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model =
            crate::state_space::StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping)
                .unwrap();

        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };
        let config = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            indoor_zone_id: ZoneId(1),
            window_properties: HashMap::new(),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),

            exterior_surfaces: vec![],
            interior_lwr_zones: vec![],
            infiltration: vec![(ZoneId(1), InfiltrationMethod::Ach { ach })],
            ventilation_flow_m3_s: 0.0,
            ventilation: MechanicalVentilationParams::default(),
            natural_ventilation: Vec::new(),
            doorways: Vec::new(),
            multi_zone: false,
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            interior_solar_zones: Vec::new(),
            boundary_diagnostics: Vec::new(),
            film_coefficient_model: FilmCoefficientModel::default(),
            interior_convection_injections: Vec::new(),
            floor_buoyancy_surfaces: Vec::new(),
            ideal_capacity_degraded_threshold: 3,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        };
        let mut solver = ThermalSolver::new(model, wiring, config, 60.0, &env, 20.0).unwrap();
        solver.x[0] = 20.0;

        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let update = solver
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .unwrap();

        // Extract latent load from custom_payload
        let payload = update
            .custom_payload
            .expect("infiltration with humidity diff must produce latent payload");
        assert!(payload.len() >= 2);
        let q_latent_w = payload[1];

        // Independently compute expected moisture mass flow from infiltration
        let rho_outdoor = moist_air_density_kg_m3(p_kpa * 1000.0, t_outdoor, w_outdoor);
        let q_inf_m3_s = ach_infiltration(ach, volume_m3);
        let m_dot_kg_s = rho_outdoor * q_inf_m3_s;
        let delta_w = w_outdoor - w_zone;

        // Back-compute the h_fg implied by the latent output
        let h_fg_implied = q_latent_w / (m_dot_kg_s * delta_w);

        // Must be within 0.4% of 2501 kJ/kg. The old 2450 value is ~2% off.
        assert!(
            (2_490_000.0..=2_510_000.0).contains(&h_fg_implied),
            "implied h_fg = {h_fg_implied:.0} J/kg outside [2490000, 2510000]; \
             latent heat constant is likely wrong"
        );
    }

    #[test]
    fn per_timestep_energy_balance_holds() {
        let mut env = env_for_temp(20.0, 0.0);
        let mut solver = one_zone_solver(&env);
        solver.x[0] = 20.0;
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        let r = 2.0;
        let c = 50_000.0;
        let dt = 60.0;
        for _ in 0..20 {
            let t_prev = solver.state()[0];
            let update = solver
                .resolve_new(&ports, &env, Duration::from_secs(60))
                .unwrap();
            let t_next = update.zone_temperatures_c[0].1;
            let q_gain = 0.0;
            let d_e_storage = c * (t_next - t_prev) / dt;
            let q_loss = (t_prev - env.weather.outdoor_temp_c) / r;
            let lhs = (q_gain - d_e_storage - q_loss).abs();
            let rhs = f64::max(1.0, 1e-6 * q_gain.abs());
            assert!(lhs < rhs, "lhs={lhs}, rhs={rhs}");
            env.zones[0].temperature_c = t_next;
        }
    }

    /// The interior surface diagnostic holds one (surface temperature, net
    /// long-wave flux) pair per surface, in the zone's surface order, each the
    /// converged value the injection used.
    #[cfg(any(debug_assertions, feature = "observe_detailed"))]
    #[test]
    fn interior_surface_diagnostic_pairs_follow_surface_order() {
        let env = env_for_temp(21.0, 10.0);
        let mut solver = interior_lwr_solver(&env);
        solver.x = DVector::from_row_slice(&[21.0, 35.0, 5.0]);

        let mut u = DVector::zeros(3);
        solver.apply_interior_longwave_inputs(&mut u, &env).unwrap();

        let pairs: Vec<(f64, f64)> = solver
            .int_surface_diag_buf
            .iter()
            .map(|d| (d.surface_temp_c, d.lwr_flux_w))
            .collect();
        let expected: Vec<(f64, f64)> = solver.interior_surface_temps[0]
            .iter()
            .copied()
            .zip(solver.lwr_net_flux_buf.iter().copied())
            .collect();
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs, expected);
        assert!(
            pairs[0].0 > pairs[1].0 && pairs[0].1 < 0.0 && pairs[1].1 > 0.0,
            "the warm surface (first) loses long-wave to the cold one: {pairs:?}"
        );
    }

    #[test]
    fn interior_longwave_surface_states_persist_with_clamp_and_damping() {
        let env = env_for_temp(21.0, 10.0);
        let mut solver = interior_lwr_solver(&env);
        solver.x = DVector::from_row_slice(&[21.0, 35.0, 5.0]);
        let initial_temps = vec![34.5, 5.5];
        let initial_prev_temps = vec![60.0, -10.0];
        solver.interior_surface_temps[0] = initial_temps.clone();
        solver.interior_surface_prev_temps[0] = initial_prev_temps.clone();

        let mut u = DVector::zeros(3);
        solver.apply_interior_longwave_inputs(&mut u, &env).unwrap();

        let surfaces = &solver.config.interior_lwr_zones[0].surfaces;
        let state_temps = [21.0, 35.0, 5.0];
        let zone_temp_c = env.zones[0].temperature_c;
        let mut expected_buf = initial_temps;
        let base_buf = [
            surfaces[0].radiation_frac * state_temps[surfaces[0].state_index]
                + (1.0 - surfaces[0].radiation_frac) * zone_temp_c,
            surfaces[1].radiation_frac * state_temps[surfaces[1].state_index]
                + (1.0 - surfaces[1].radiation_frac) * zone_temp_c,
        ];
        let mut expected_prev = initial_prev_temps;
        let t_surf_min = base_buf.iter().copied().fold(f64::INFINITY, f64::min);
        let t_surf_max = base_buf.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let scriptf = solver.config.interior_lwr_zones[0]
            .scriptf
            .as_ref()
            .expect("scriptf factors must be pre-computed");
        let mut expected_flux = vec![0.0; 2];
        let mut expected_flux_prev: Vec<f64> = Vec::with_capacity(2);
        for iter_idx in 0..3u32 {
            scriptf.net_flux_w_into(&expected_buf, &mut expected_flux);
            // Replicate flux-residual convergence check (skip first iteration)
            if iter_idx > 0 && !expected_flux_prev.is_empty() {
                let mut converged = true;
                for j in 0..expected_buf.len() {
                    let old_q = expected_flux_prev[j];
                    let new_q = expected_flux[j];
                    if (new_q - old_q).abs() / (old_q.abs() + 1e-6) >= 1e-4 {
                        converged = false;
                        break;
                    }
                }
                if converged {
                    break;
                }
            }
            expected_flux_prev.clear();
            expected_flux_prev.extend_from_slice(&expected_flux);
            for (j, info) in surfaces.iter().enumerate() {
                let t_new = base_buf[j] + expected_flux[j] * info.rad_res_k_w;
                let t_new = t_new.clamp(t_surf_min, t_surf_max);
                let t_next = expected_buf[j]
                    + 0.3 * (t_new - expected_buf[j])
                    + 0.2 * (expected_buf[j] - expected_prev[j]);
                expected_prev[j] = expected_buf[j];
                expected_buf[j] = t_next;
            }
        }
        scriptf.net_flux_w_into(&expected_buf, &mut expected_flux);

        for (actual, expected) in solver.interior_surface_temps[0]
            .iter()
            .zip(expected_buf.iter())
        {
            assert!(
                (actual - expected).abs() < 1e-9,
                "interior surface temp drift: actual={:?} expected={:?}",
                solver.interior_surface_temps[0],
                expected_buf
            );
        }
        for (actual, expected) in solver.interior_surface_prev_temps[0]
            .iter()
            .zip(expected_prev.iter())
        {
            assert!(
                (actual - expected).abs() < 1e-9,
                "interior surface prev-temp drift: actual={:?} expected={:?}",
                solver.interior_surface_prev_temps[0],
                expected_prev
            );
        }
        assert!(
            (u[1] - expected_flux[0]).abs() < 1e-9 && (u[2] - expected_flux[1]).abs() < 1e-9,
            "interior LWR input accumulation drift"
        );
        assert!(
            solver.interior_surface_temps[0]
                .iter()
                .all(|t| *t >= t_surf_min - 1e-9 && *t <= t_surf_max + 1e-9),
            "interior surface temps must stay within clamp range"
        );
    }

    // -----------------------------------------------------------------------
    // ANSI/ASHRAE Standard 140-2017 (BESTEST) Case 600 validation tests
    //
    // Reference: ANSI/ASHRAE Standard 140-2017, "Standard Method of Test
    // for the Evaluation of Building Energy Analysis Computer Programs",
    // Section 5.2.1 (Case 600: Base Case - Low Mass Building).
    //
    // These tests model the Case 600 lightweight building as a simplified
    // 2R1C RC network and verify that the thermal response matches
    // expected physics: correct time constants, bounded temperatures,
    // and steady-state energy balance.
    //
    // Case 600 parameters:
    //   - Single zone: 8m x 6m x 2.7m = 129.6 m^3
    //   - South-facing windows: 12 m^2, U = 3.0 W/(m^2-K)
    //   - Opaque walls UA ~= 40 W/K (walls + roof + floor combined)
    //   - Walls: U = 0.514 W/(m^2-K), area ~68 m^2 opaque
    //   - Roof:  U = 0.318 W/(m^2-K), area = 48 m^2
    //   - Floor: U = 0.039 W/(m^2-K), area = 48 m^2
    //   - Infiltration: 0.5 ACH
    //   - Internal gains: 200 W continuous sensible
    //   - Zone capacitance: ~1,094,000 J/K (with furniture multiplier)
    // -----------------------------------------------------------------------

    /// Build a BESTEST Case 600 simplified 2R1C model using the RC network.
    ///
    /// Returns (StateSpaceModel, capacitance, r_envelope, r_floor, ua_envelope, ua_floor).
    fn bestest_case_600_model() -> (StateSpaceModel, f64, f64, f64, f64, f64) {
        use crate::rc_network::{NodeId, RCNetwork};

        // BESTEST Case 600 building parameters
        let volume_m3 = 129.6; // 8m x 6m x 2.7m
        let rho_air = 1.2; // kg/m^3 (approximate)
        let cp_air = 1_006.0; // J/(kg-K)
        let furniture_multiplier = 7.0;
        let capacitance = volume_m3 * rho_air * cp_air * furniture_multiplier; // ~1,094,000 J/K

        // Envelope UA values (W/K)
        let ua_windows = 3.0 * 12.0; // 36 W/K
        let ua_walls = 0.514 * 68.0; // 34.95 W/K
        // 0.318 W/m²K is the BESTEST roof U-value, not an approximation of 1/π.
        #[allow(clippy::approx_constant)]
        let ua_roof = 0.318 * 48.0; // 15.26 W/K
        let ua_envelope = ua_windows + ua_walls + ua_roof; // ~86.2 W/K (walls+roof+windows to outdoor)
        let ua_floor = 0.039 * 48.0; // 1.872 W/K (floor to ground)

        let r_envelope = 1.0 / ua_envelope;
        let r_floor = 1.0 / ua_floor;

        // Build RC network: node 0 = zone air, node 1 = outdoor, node 2 = ground
        let caps = std::collections::HashMap::from([(NodeId(0), capacitance)]);
        let resistances = std::collections::HashMap::from([
            ((NodeId(0), NodeId(1)), r_envelope),
            ((NodeId(0), NodeId(2)), r_floor),
        ]);
        let network =
            RCNetwork::from_elements(caps, resistances, vec![NodeId(1), NodeId(2)]).unwrap();
        let (a_c, b_c_rc, _) = network.build_matrices().unwrap();

        let n_states = a_c.nrows();
        let n_ext = b_c_rc.ncols();
        let n_inputs = n_ext + 1; // +1 for sensible gains
        let mut b_c = DMatrix::zeros(n_states, n_inputs);
        for row in 0..n_states {
            for col in 0..n_ext {
                b_c[(row, col)] = b_c_rc[(row, col)];
            }
        }
        b_c[(0, n_ext)] = 1.0 / capacitance; // sensible gain input

        let dt = 300.0; // 5-minute timestep
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, dt, &mapping).unwrap();

        (
            model,
            capacitance,
            r_envelope,
            r_floor,
            ua_envelope,
            ua_floor,
        )
    }

    /// ANSI/ASHRAE Standard 140-2017 (BESTEST) Case 600: free-float step response.
    ///
    /// Verifies the transient thermal response of a simplified Case 600
    /// building model after a cold outdoor temperature step.
    #[test]
    fn bestest_case_600_simplified_free_float_step_response() {
        use hares_physics::constants::CP_DRY_AIR_J_KG_K;
        use nalgebra::DVector;

        let (model, capacitance, r_envelope, _r_floor, ua_envelope, ua_floor) =
            bestest_case_600_model();

        let volume_m3 = 129.6;
        let ach = 0.5;
        let q_internal = 200.0; // W
        let t_outdoor = -10.0; // cold step
        let t_ground = 10.0;
        let rho_air = 1.2;

        // Time constant: tau = C / UA_total (dominant path to outdoor)
        let tau = capacitance * r_envelope;

        // Initialize at 20 C everywhere
        let mut x = DVector::from_row_slice(&[20.0]);

        // Step for 24 hours (288 steps at dt=300s)
        let n_steps = 288;
        let mut t_zone = 20.0;
        for _ in 0..n_steps {
            // Infiltration sensible load: m_dot * cp * (T_out - T_zone)
            let q_inf_m3_s = ach * volume_m3 / 3600.0;
            let m_dot = rho_air * q_inf_m3_s;
            let q_infiltration = m_dot * CP_DRY_AIR_J_KG_K * (t_outdoor - t_zone);

            let q_total = q_internal + q_infiltration;

            // Input vector: [outdoor_temp, ground_temp, sensible_gain_w]
            let u = DVector::from_row_slice(&[t_outdoor, t_ground, q_total]);
            x = model.step(&x, &u);
            let y = model.output(&x, &u);
            t_zone = y[0];
        }

        // After 24 hours (86400s), which is ~6.8 time constants (tau ~12700s),
        // the zone should be near steady state.

        // Temperature must have dropped significantly from 20 C
        assert!(
            t_zone < 15.0,
            "zone temp {t_zone:.2} C should be well below initial 20 C after 24h cold step"
        );

        // Temperature must be bounded: above outdoor temp (we have internal gains)
        assert!(
            t_zone > t_outdoor,
            "zone temp {t_zone:.2} C should be above outdoor {t_outdoor} C due to internal gains"
        );

        // Verify time constant is physically reasonable.
        // tau = C * R_envelope ~= 1,094,000 * 0.0116 ~= 12,690 s ~= 3.5 hours
        assert!(
            (3.0..=5.0).contains(&(tau / 3600.0)),
            "time constant {:.1} hours outside expected 3-5 hour range",
            tau / 3600.0
        );

        // After 5+ time constants, zone should be near steady state.
        // Compute expected steady-state analytically (approximate, ignoring
        // infiltration temperature-dependence for the check):
        // At steady state: Q_internal + Q_inf = UA_env*(T_zone - T_out) + UA_floor*(T_zone - T_ground)
        // Q_inf = m_dot * cp * (T_out - T_zone) = -m_dot*cp*(T_zone - T_out)
        // So: Q_internal = (UA_env + UA_floor + m_dot*cp) * (T_zone - T_out) + UA_floor*(T_out - T_ground)
        // Solving: T_zone = T_out + (Q_internal - UA_floor*(T_out - T_ground)) / (UA_env + UA_floor + m_dot*cp)
        let q_inf_m3_s = ach * volume_m3 / 3600.0;
        let m_dot_cp = rho_air * q_inf_m3_s * CP_DRY_AIR_J_KG_K;
        let ua_total = ua_envelope + ua_floor + m_dot_cp;
        let t_ss = t_outdoor + (q_internal - ua_floor * (t_outdoor - t_ground)) / ua_total;

        // Zone temperature should be within 1 C of analytical steady state
        assert!(
            (t_zone - t_ss).abs() < 1.0,
            "zone temp {t_zone:.2} C should be near steady-state {t_ss:.2} C after 24h (~6 tau)"
        );
    }

    /// ANSI/ASHRAE Standard 140-2017 (BESTEST) Case 600: steady-state heat balance.
    ///
    /// Runs the simplified Case 600 model to thermal equilibrium and verifies
    /// that the energy balance is satisfied:
    ///   Q_internal = Q_envelope + Q_floor + Q_infiltration
    /// where each loss term is computed from the final zone temperature.
    #[test]
    fn bestest_case_600_steady_state_heat_balance() {
        use hares_physics::constants::CP_DRY_AIR_J_KG_K;
        use nalgebra::DVector;

        let (model, _capacitance, _r_envelope, _r_floor, ua_envelope, ua_floor) =
            bestest_case_600_model();

        let volume_m3 = 129.6;
        let ach = 0.5;
        let q_internal = 200.0;
        let t_outdoor = -10.0;
        let t_ground = 10.0;
        let rho_air = 1.2;

        let mut x = DVector::from_row_slice(&[20.0]);
        let mut t_zone = 20.0;

        // Run 1200 steps (100 hours) to ensure full convergence
        for _ in 0..1200 {
            let q_inf_m3_s = ach * volume_m3 / 3600.0;
            let m_dot = rho_air * q_inf_m3_s;
            let q_infiltration = m_dot * CP_DRY_AIR_J_KG_K * (t_outdoor - t_zone);
            let q_total = q_internal + q_infiltration;

            let u = DVector::from_row_slice(&[t_outdoor, t_ground, q_total]);
            x = model.step(&x, &u);
            let y = model.output(&x, &u);
            t_zone = y[0];
        }

        // Verify convergence: step one more time and check temperature is stable
        let q_inf_m3_s = ach * volume_m3 / 3600.0;
        let m_dot = rho_air * q_inf_m3_s;
        let q_infiltration_final = m_dot * CP_DRY_AIR_J_KG_K * (t_outdoor - t_zone);
        let q_total_final = q_internal + q_infiltration_final;
        let u_final = DVector::from_row_slice(&[t_outdoor, t_ground, q_total_final]);
        let x_check = model.step(&x, &u_final);
        let y_check = model.output(&x_check, &u_final);
        let t_zone_check = y_check[0];
        assert!(
            (t_zone_check - t_zone).abs() < 1e-6,
            "not converged: T_zone changed by {:.6} C on final step",
            (t_zone_check - t_zone).abs()
        );

        // Compute heat balance terms from the converged zone temperature
        let q_envelope_loss = ua_envelope * (t_zone - t_outdoor);
        let q_floor_loss = ua_floor * (t_zone - t_ground);
        let q_inf_loss = -q_infiltration_final; // flip sign: loss is positive when zone > outdoor

        let q_total_loss = q_envelope_loss + q_floor_loss + q_inf_loss;

        // Energy balance: Q_internal = Q_total_loss at steady state.
        // The discrete-time model introduces a small O(dt^2) error, so we allow
        // a tolerance proportional to the gain magnitude.
        let balance_error = (q_internal - q_total_loss).abs();
        let tolerance = 0.01 * q_internal; // 1% of internal gains
        assert!(
            balance_error < tolerance,
            "steady-state energy balance violated: Q_internal={q_internal:.1} W, \
             Q_loss={q_total_loss:.1} W (envelope={q_envelope_loss:.1}, \
             floor={q_floor_loss:.1}, infiltration={q_inf_loss:.1}), \
             error={balance_error:.3} W > tolerance={tolerance:.3} W"
        );

        // Sanity: zone temperature should be between outdoor and indoor start
        assert!(
            t_zone > t_outdoor && t_zone < 20.0,
            "steady-state zone temp {t_zone:.2} C is out of expected range"
        );
    }

    // -----------------------------------------------------------------------
    // Helper: build a one-zone ThermalSolver with a configurable infiltration
    // method but otherwise identical RC parameters (R=2, C=50_000).
    // -----------------------------------------------------------------------
    fn solver_with_infiltration(
        env: &EnvironmentState,
        method: InfiltrationMethod,
    ) -> ThermalSolver {
        let r = 2.0;
        let c = 50_000.0;
        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (r * c)]);
        let b_c = DMatrix::from_row_slice(1, 2, &[1.0 / (r * c), 1.0 / c]);
        let mapping = crate::state_space::OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };
        let config = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            indoor_zone_id: ZoneId(1),
            window_properties: HashMap::new(),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),

            exterior_surfaces: vec![],
            interior_lwr_zones: vec![],
            infiltration: vec![(ZoneId(1), method)],
            ventilation_flow_m3_s: 0.0,
            ventilation: MechanicalVentilationParams::default(),
            natural_ventilation: Vec::new(),
            doorways: Vec::new(),
            multi_zone: false,
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            interior_solar_zones: Vec::new(),
            boundary_diagnostics: Vec::new(),
            film_coefficient_model: FilmCoefficientModel::default(),
            interior_convection_injections: Vec::new(),
            floor_buoyancy_surfaces: Vec::new(),
            ideal_capacity_degraded_threshold: 3,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        };
        let mut solver =
            ThermalSolver::new(model, wiring, config, 60.0, env, env.zones[0].temperature_c)
                .unwrap();
        // Pin state to zone temp so the infiltration delta-T is deterministic.
        solver.x[0] = env.zones[0].temperature_c;
        solver
    }

    fn stiff_solver_with_infiltration(
        env: &EnvironmentState,
        method: InfiltrationMethod,
    ) -> ThermalSolver {
        let r = 0.01;
        let c = 100.0;
        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (r * c)]);
        let b_c = DMatrix::from_row_slice(1, 2, &[1.0 / (r * c), 1.0 / c]);
        let mapping = crate::state_space::OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };
        let config = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            indoor_zone_id: ZoneId(1),
            window_properties: HashMap::new(),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),
            exterior_surfaces: vec![],
            interior_lwr_zones: vec![],
            infiltration: vec![(ZoneId(1), method)],
            ventilation_flow_m3_s: 0.0,
            ventilation: MechanicalVentilationParams::default(),
            natural_ventilation: Vec::new(),
            doorways: Vec::new(),
            multi_zone: false,
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            interior_solar_zones: Vec::new(),
            boundary_diagnostics: Vec::new(),
            film_coefficient_model: FilmCoefficientModel::default(),
            interior_convection_injections: Vec::new(),
            floor_buoyancy_surfaces: Vec::new(),
            ideal_capacity_degraded_threshold: 3,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        };
        let mut solver =
            ThermalSolver::new(model, wiring, config, 60.0, env, env.zones[0].temperature_c)
                .unwrap();
        solver.x[0] = env.zones[0].temperature_c;
        solver
    }

    #[test]
    fn infiltration_coupling_uses_discrete_input_gain_scaling() {
        use hares_physics::constants::CP_DRY_AIR_J_KG_K;
        use hares_physics::infiltration::ach_infiltration;

        let zone_temp = 22.0;
        let outdoor_temp = 5.0;
        let env = env_for_temp(zone_temp, outdoor_temp);
        let ach = 0.1;
        let mut solver = stiff_solver_with_infiltration(&env, InfiltrationMethod::Ach { ach });
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        let update = solver
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .unwrap();
        let t_next = update.zone_temperatures_c[0].1;

        let h_inf = 1.2 * ach_infiltration(ach, env.zones[0].volume_m3) * CP_DRY_AIR_J_KG_K;
        let b_coeff = solver.model.b_eff()[(0, 1)];
        let d = h_inf * b_coeff;
        let a_d = solver.model.n_mat()[(0, 0)];
        let b_out = solver.model.b_eff()[(0, 0)];
        let expected =
            (a_d * zone_temp + b_out * outdoor_temp + h_inf * b_coeff * outdoor_temp) / (1.0 + d);

        assert!(
            (t_next - expected).abs() < 1e-9,
            "implicit infiltration mismatch: t_next={t_next:.12}, expected={expected:.12}"
        );
    }

    /// A multi-state infiltration step routes the heat transfer through the
    /// full zone-input response column as one column coupling on the zone row;
    /// the off-diagonal mass response comes from the input column itself, and
    /// a snapshot carrying that coupling restores.
    #[test]
    fn infiltration_coupling_uses_the_full_input_column_and_snapshots() {
        let env = env_for_temp(20.0, 5.0);
        let c_air = 129_262.0;
        let c_mass = 1.0e6;
        let g_film = 300.0;
        let a_c = DMatrix::from_row_slice(
            2,
            2,
            &[
                -g_film / c_air,
                g_film / c_air,
                g_film / c_mass,
                -g_film / c_mass,
            ],
        );
        let b_c = DMatrix::from_row_slice(2, 2, &[0.0, 1.0 / c_air, 0.0, 0.0]);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            c_zone_j_k: HashMap::from([(ZoneId(1), c_air)]),
            ..Default::default()
        };
        let config = ThermalSolverConfig {
            infiltration: vec![(ZoneId(1), InfiltrationMethod::Ach { ach: 0.5 })],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let mut solver =
            ThermalSolver::new(model, wiring, config, 60.0, &env, 20.0).expect("tests solver");
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        solver.prepare_inputs(&ports, &env).expect("prepare");

        let zone_couplings: Vec<_> = solver
            .coupling_buf
            .iter()
            .filter(|c| c.state_idx == 0 && c.input_col == 1 && c.conductance_w_k > 0.0)
            .collect();
        assert_eq!(
            zone_couplings.len(),
            1,
            "the zone-air row carries one column coupling on its sensible input column"
        );

        let snapshot = solver.snapshot_state();
        let mut restored = solver.clone();
        restored.x.fill(0.0);
        restored
            .restore_state(&snapshot)
            .expect("a snapshot with a column coupling entry restores");
        assert_eq!(restored.last_coupling, snapshot.last_coupling);
    }

    /// ASHRAE wind+stack infiltration with a warm zone and cold outdoor must
    /// cool the zone compared to a zero-infiltration baseline.
    #[test]
    fn ashrae_wind_stack_infiltration_changes_zone_temperature() {
        let zone_temp = 22.0;
        let outdoor_temp = 5.0;
        let env = env_for_temp(zone_temp, outdoor_temp);

        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        let mut solver_no_inf =
            solver_with_infiltration(&env, InfiltrationMethod::Ach { ach: 0.0 });
        let t_no_inf = solver_no_inf
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;

        // OCHRE residential defaults: Cs=0.000290, Cw=0.000231 (ASHRAE HOF Ch.16 1-story).
        let mut solver_inf = solver_with_infiltration(
            &env,
            InfiltrationMethod::AshraeWindStack {
                c_s: 0.000_290,
                c_w: 0.000_231,
                shielding_coeff: 0.7,
                n_i: 0.65,
            },
        );
        let t_with_inf = solver_inf
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;

        // Infiltration draws cold outdoor air in, so zone must be cooler.
        assert!(
            t_with_inf < t_no_inf,
            "ASHRAE wind+stack should cool zone: t_inf={t_with_inf:.4}, t_no_inf={t_no_inf:.4}"
        );
        let delta = t_no_inf - t_with_inf;
        assert!(
            delta > 1e-3,
            "infiltration effect too small: delta={delta:.6} C"
        );
    }

    /// ELA infiltration with non-zero drivers must also shift zone temperature
    /// toward the colder outdoor value vs a zero-infiltration baseline.
    #[test]
    fn ela_infiltration_changes_zone_temperature() {
        let zone_temp = 22.0;
        let outdoor_temp = 5.0;
        let env = env_for_temp(zone_temp, outdoor_temp);

        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        let mut solver_no_inf =
            solver_with_infiltration(&env, InfiltrationMethod::Ach { ach: 0.0 });
        let t_no_inf = solver_no_inf
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;

        // ELA ~0.01 m² is a moderately leaky 200 m³ residential zone.
        let mut solver_ela = solver_with_infiltration(
            &env,
            InfiltrationMethod::Ela {
                ela_m2: 0.01,
                stack_coeff: 0.000_145,
                wind_coeff: 0.000_087,
            },
        );
        let t_ela = solver_ela
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;

        assert!(
            t_ela < t_no_inf,
            "ELA infiltration should cool zone: t_ela={t_ela:.4}, t_no_inf={t_no_inf:.4}"
        );
        let delta = t_no_inf - t_ela;
        assert!(delta > 1e-3, "ELA effect too small: delta={delta:.6} C");
    }

    /// One-zone solver for the ideal-capacity contract tests: R = 2 K/W,
    /// C = 50 MJ/K (13.9 kWh/K), 1-hour steps. Large enough capacitance that
    /// a multi-kW input moves the zone less than a degree per step, the
    /// dwelling-like regime.
    fn ideal_contract_solver(dt_s: i64, zone_temp: f64, outdoor_temp: f64) -> ThermalSolver {
        let r = 2.0;
        let c = 5.0e7;
        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (r * c)]);
        let b_c = DMatrix::from_row_slice(1, 2, &[1.0 / (r * c), 1.0 / c]);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, dt_s as f64, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ..StateSpaceWiring::default()
        };
        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let env = env_for_temp(zone_temp, outdoor_temp);
        let mut solver =
            ThermalSolver::new(model, wiring, config, dt_s as f64, &env, zone_temp).unwrap();
        solver.x[0] = zone_temp;
        solver
    }

    /// Steps the solver once with `hvac_w` delivered as the HVAC heating
    /// category and `non_hvac_w` as an internal gain, returning the zone
    /// temperature after the step.
    fn step_with_gains(
        solver: &mut ThermalSolver,
        hvac_w: f64,
        non_hvac_w: f64,
        zone_temp: f64,
        outdoor_temp: f64,
        dt: i64,
    ) -> f64 {
        let env = env_for_temp(zone_temp, outdoor_temp);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        ports.thermal[0].add(hvac_w, 0.0, 0.0, hares_types::ThermalCategory::HvacHeating);
        ports.thermal[0].add(
            non_hvac_w,
            0.0,
            0.0,
            hares_types::ThermalCategory::InternalGain,
        );
        let mut update = DomainUpdate::empty(hares_types::domain_solver::THERMAL);
        DomainSolver::resolve(
            solver,
            &ports,
            &env,
            std::time::Duration::from_secs(dt as u64),
            &mut update,
        )
        .unwrap();
        update.zone_temperatures_c[0].1
    }

    /// The ideal-capacity contract across steps: after a step that already
    /// delivered a nonzero input, solving for a new target and delivering the
    /// returned value must land the zone on that target. The dispatcher
    /// (`SolverFeedbackActor`) hands the return to equipment that delivers
    /// exactly it, so a returned value short by the previous step's input
    /// leaves the zone permanently off its setpoint. The non-HVAC gains
    /// (appliances, plug loads) ride in the same zone sensible column: the
    /// solve's return is the HVAC's own share, the non-HVAC part estimated
    /// from the previous step's split.
    #[test]
    fn ideal_capacity_delivered_on_the_step_after_a_delivery_reaches_its_target() {
        let dt = 3600;
        let mut solver = ideal_contract_solver(dt, 18.0, -5.0);

        // A prior step that already delivered heat (a running boiler) plus a
        // steady internal gain.
        let t1 = step_with_gains(&mut solver, 6000.0, 500.0, 18.0, -5.0, dt);
        assert!(t1 > 18.0, "the prior delivery must have warmed the zone");

        let target = 21.0;
        let q = solver.solve_ideal_capacity_for_target(ZoneId(1), target);
        assert!(q > 0.0, "heating toward the target must be positive: {q}");
        let t2 = step_with_gains(&mut solver, q, 500.0, t1, -5.0, dt);
        assert!(
            (t2 - target).abs() < 0.05,
            "delivering the returned capacity must land the zone on the target: \
             t={t2:.4}, target={target}, q={q:.0} W"
        );

        // Holding at the same target the next step: the hold capacity, not a
        // delta over the previous delivery.
        let q_hold = solver.solve_ideal_capacity_for_target(ZoneId(1), target);
        let t3 = step_with_gains(&mut solver, q_hold, 500.0, t2, -5.0, dt);
        assert!(
            (t3 - target).abs() < 0.05,
            "holding the target step over step must hold: t={t3:.4}, target={target}"
        );
    }

    #[test]
    fn solve_ideal_capacity_for_target_returns_correct_load() {
        let zone_temp = 18.0;
        let outdoor_temp = -5.0;
        let target_c = 21.0;
        let env = env_for_temp(zone_temp, outdoor_temp);
        let r = 2.0;
        let c = 50_000.0;
        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (r * c)]);
        let b_c = DMatrix::from_row_slice(1, 2, &[1.0 / (r * c), 1.0 / c]);
        let mapping = crate::state_space::OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };
        let config = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            indoor_zone_id: ZoneId(1),
            window_properties: HashMap::new(),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),
            exterior_surfaces: vec![],
            interior_lwr_zones: vec![],
            infiltration: vec![],
            ventilation_flow_m3_s: 0.0,
            ventilation: MechanicalVentilationParams::default(),
            natural_ventilation: Vec::new(),
            doorways: Vec::new(),
            multi_zone: false,
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            interior_solar_zones: Vec::new(),
            boundary_diagnostics: Vec::new(),
            film_coefficient_model: FilmCoefficientModel::default(),
            interior_convection_injections: Vec::new(),
            floor_buoyancy_surfaces: Vec::new(),
            ideal_capacity_degraded_threshold: 3,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        };
        let mut solver = ThermalSolver::new(model, wiring, config, 60.0, &env, zone_temp).unwrap();
        solver.x[0] = zone_temp;

        let q_ideal = solver.solve_ideal_capacity_for_target(ZoneId(1), target_c);

        assert!(
            q_ideal > 0.0,
            "ideal capacity for heating must be positive: q={q_ideal:.1}"
        );

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        ports.thermal[0].sensible_gain_w = q_ideal;
        let update = solver
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .unwrap();
        let t_after = update.zone_temperatures_c[0].1;

        assert!(
            (t_after - target_c).abs() < 0.05,
            "zone should reach explicit target: t={t_after:.4}, target={target_c}"
        );
    }

    #[test]
    fn solve_ideal_capacity_for_target_returns_zero_for_unknown_zone() {
        let zone_temp = 20.0;
        let outdoor_temp = 10.0;
        let env = env_for_temp(zone_temp, outdoor_temp);

        let r = 2.0;
        let c = 50_000.0;
        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (r * c)]);
        let b_c = DMatrix::from_row_slice(1, 2, &[1.0 / (r * c), 1.0 / c]);
        let mapping = crate::state_space::OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };
        let config = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            indoor_zone_id: ZoneId(1),
            window_properties: HashMap::new(),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),
            exterior_surfaces: vec![],
            interior_lwr_zones: vec![],
            infiltration: vec![],
            ventilation_flow_m3_s: 0.0,
            ventilation: MechanicalVentilationParams::default(),
            natural_ventilation: Vec::new(),
            doorways: Vec::new(),
            multi_zone: false,
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            interior_solar_zones: Vec::new(),
            boundary_diagnostics: Vec::new(),
            film_coefficient_model: FilmCoefficientModel::default(),
            interior_convection_injections: Vec::new(),
            floor_buoyancy_surfaces: Vec::new(),
            ideal_capacity_degraded_threshold: 3,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        };
        let mut solver = ThermalSolver::new(model, wiring, config, 60.0, &env, zone_temp).unwrap();
        solver.x[0] = zone_temp;

        let q = solver.solve_ideal_capacity_for_target(ZoneId(99), 22.0);
        assert_eq!(q, 0.0, "unknown zone should return 0");
    }

    #[test]
    fn solve_ideal_capacity_for_target_works_without_setpoint_config() {
        let zone_temp = 18.0;
        let outdoor_temp = -5.0;
        let target_c = 23.0;
        let env = env_for_temp(zone_temp, outdoor_temp);

        let r = 2.0;
        let c = 50_000.0;
        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (r * c)]);
        let b_c = DMatrix::from_row_slice(1, 2, &[1.0 / (r * c), 1.0 / c]);
        let mapping = crate::state_space::OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };
        let config = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            indoor_zone_id: ZoneId(1),
            window_properties: HashMap::new(),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),
            exterior_surfaces: vec![],
            interior_lwr_zones: vec![],
            infiltration: vec![],
            ventilation_flow_m3_s: 0.0,
            ventilation: MechanicalVentilationParams::default(),
            natural_ventilation: Vec::new(),
            doorways: Vec::new(),
            multi_zone: false,
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            interior_solar_zones: Vec::new(),
            boundary_diagnostics: Vec::new(),
            film_coefficient_model: FilmCoefficientModel::default(),
            interior_convection_injections: Vec::new(),
            floor_buoyancy_surfaces: Vec::new(),
            ideal_capacity_degraded_threshold: 3,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        };
        let mut solver = ThermalSolver::new(model, wiring, config, 60.0, &env, zone_temp).unwrap();
        solver.x[0] = zone_temp;

        let q_ideal = solver.solve_ideal_capacity_for_target(ZoneId(1), target_c);

        assert!(
            q_ideal > 0.0,
            "should compute capacity without setpoint config: q={q_ideal:.1}"
        );
    }

    #[test]
    fn solve_ideal_capacity_for_target_returns_negative_for_cooling() {
        let zone_temp = 25.0;
        let outdoor_temp = 35.0;
        let target_c = 22.0;
        let env = env_for_temp(zone_temp, outdoor_temp);

        let r = 2.0;
        let c = 50_000.0;
        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (r * c)]);
        let b_c = DMatrix::from_row_slice(1, 2, &[1.0 / (r * c), 1.0 / c]);
        let mapping = crate::state_space::OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };
        let config = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            indoor_zone_id: ZoneId(1),
            window_properties: HashMap::new(),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),
            exterior_surfaces: vec![],
            interior_lwr_zones: vec![],
            infiltration: vec![],
            ventilation_flow_m3_s: 0.0,
            ventilation: MechanicalVentilationParams::default(),
            natural_ventilation: Vec::new(),
            doorways: Vec::new(),
            multi_zone: false,
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            interior_solar_zones: Vec::new(),
            boundary_diagnostics: Vec::new(),
            film_coefficient_model: FilmCoefficientModel::default(),
            interior_convection_injections: Vec::new(),
            floor_buoyancy_surfaces: Vec::new(),
            ideal_capacity_degraded_threshold: 3,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        };
        let mut solver = ThermalSolver::new(model, wiring, config, 60.0, &env, zone_temp).unwrap();
        solver.x[0] = zone_temp;

        let q_ideal = solver.solve_ideal_capacity_for_target(ZoneId(1), target_c);

        assert!(
            q_ideal < 0.0,
            "ideal capacity for cooling must be negative: q={q_ideal:.1}"
        );

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        ports.thermal[0].sensible_gain_w = q_ideal;
        let update = solver
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .unwrap();
        let t_after = update.zone_temperatures_c[0].1;

        assert!(
            (t_after - target_c).abs() < 0.05,
            "zone should reach explicit target: t={t_after:.4}, target={target_c}"
        );
    }

    /// When `solve_ideal_capacity_for_target` encounters a zero-gain condition
    /// (e.g. HVAC column of B_c is zero → `ZeroEffectiveGain`), the solver fails
    /// and returns 0.0 W. This test verifies that the failure path:
    ///   1. Returns 0.0 (no spurious non-zero capacity)
    ///   2. Records the zone in `ideal_capacity_warned_zones` (the behavioral contract)
    ///
    /// To trigger `ZeroEffectiveGain`: use a B matrix where the HVAC sensible-input column
    /// (column 1) has zero contribution to the zone output (C row × B_eff[:, 1] ≈ 0).
    /// We achieve this by setting the HVAC column of B_c to zero.
    #[test]
    fn solve_ideal_capacity_failure_returns_zero_and_warns() {
        let zone_temp = 20.0;
        let outdoor_temp = 10.0;
        let env = env_for_temp(zone_temp, outdoor_temp);

        // B_c: two inputs [T_out, H_hvac]. Column 1 (HVAC) is zero → zero effective gain.
        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (2.0 * 50_000.0)]);
        let b_c = DMatrix::from_row_slice(1, 2, &[1.0 / (2.0 * 50_000.0), 0.0]);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };
        let config = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            indoor_zone_id: ZoneId(1),
            window_properties: HashMap::new(),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),
            exterior_surfaces: vec![],
            interior_lwr_zones: vec![],
            infiltration: vec![],
            ventilation_flow_m3_s: 0.0,
            ventilation: MechanicalVentilationParams::default(),
            natural_ventilation: Vec::new(),
            doorways: Vec::new(),
            multi_zone: false,
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            interior_solar_zones: Vec::new(),
            boundary_diagnostics: Vec::new(),
            film_coefficient_model: FilmCoefficientModel::default(),
            interior_convection_injections: Vec::new(),
            floor_buoyancy_surfaces: Vec::new(),
            ideal_capacity_degraded_threshold: 3,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        };
        let mut solver = ThermalSolver::new(model, wiring, config, 60.0, &env, zone_temp).unwrap();
        solver.x[0] = zone_temp;

        // The HVAC input has zero gain → solve_for_scalar_input returns ZeroEffectiveGain.
        // After fix: returns 0.0 and records the zone in warned_zones.
        let q = solver.solve_ideal_capacity_for_target(ZoneId(1), 25.0);
        assert_eq!(q, 0.0, "failure path must return 0.0");
        assert!(
            solver.ideal_capacity_warned_zones.contains(&ZoneId(1)),
            "failure path must record zone in warned_zones"
        );
    }

    /// Two consecutive ideal-capacity solve failures must emit only one `warn!`;
    /// the second failure is suppressed to `debug!` by the per-zone throttle.
    /// This test verifies the throttle guard (`ideal_capacity_warned_zones`)
    /// prevents per-timestep warn flood in pathological runs.
    #[test]
    fn solve_ideal_capacity_throttles_repeat_failures() {
        let zone_temp = 20.0;
        let outdoor_temp = 10.0;
        let env = env_for_temp(zone_temp, outdoor_temp);

        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (2.0 * 50_000.0)]);
        let b_c = DMatrix::from_row_slice(1, 2, &[1.0 / (2.0 * 50_000.0), 0.0]);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };
        let config = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            indoor_zone_id: ZoneId(1),
            window_properties: HashMap::new(),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),
            exterior_surfaces: vec![],
            interior_lwr_zones: vec![],
            infiltration: vec![],
            ventilation_flow_m3_s: 0.0,
            ventilation: MechanicalVentilationParams::default(),
            natural_ventilation: Vec::new(),
            doorways: Vec::new(),
            multi_zone: false,
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            interior_solar_zones: Vec::new(),
            boundary_diagnostics: Vec::new(),
            film_coefficient_model: FilmCoefficientModel::default(),
            interior_convection_injections: Vec::new(),
            floor_buoyancy_surfaces: Vec::new(),
            ideal_capacity_degraded_threshold: 3,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        };
        let mut solver = ThermalSolver::new(model, wiring, config, 60.0, &env, zone_temp).unwrap();
        solver.x[0] = zone_temp;

        let q1 = solver.solve_ideal_capacity_for_target(ZoneId(1), 25.0);
        assert_eq!(q1, 0.0, "first failure must return 0.0");

        let q2 = solver.solve_ideal_capacity_for_target(ZoneId(1), 25.0);
        assert_eq!(q2, 0.0, "second failure must return 0.0");

        assert!(
            solver.ideal_capacity_warned_zones.contains(&ZoneId(1)),
            "warned zone must be set after failure(s)"
        );
        assert_eq!(
            solver.ideal_capacity_failure_counts.get(&ZoneId(1)),
            Some(&2),
            "failure count must increment to 2 after two consecutive failures"
        );
    }

    /// After one or more ideal-capacity solve failures, the first successful
    /// solve must emit an `info!` recovery log. This test verifies the recovery
    /// path clears `ideal_capacity_warned_zones` and logs the consecutive-failure
    /// count.
    #[test]
    fn solve_ideal_capacity_emits_recovery_log_after_success() {
        let zone_temp = 20.0;
        let outdoor_temp = 10.0;
        let env = env_for_temp(zone_temp, outdoor_temp);

        // Working model: HVAC column (index 1) has non-zero gain.
        let r = 2.0;
        let c = 50_000.0;
        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (r * c)]);
        let b_c = DMatrix::from_row_slice(1, 2, &[1.0 / (r * c), 1.0 / c]);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };
        let config = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            indoor_zone_id: ZoneId(1),
            window_properties: HashMap::new(),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),
            exterior_surfaces: vec![],
            interior_lwr_zones: vec![],
            infiltration: vec![],
            ventilation_flow_m3_s: 0.0,
            ventilation: MechanicalVentilationParams::default(),
            natural_ventilation: Vec::new(),
            doorways: Vec::new(),
            multi_zone: false,
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            interior_solar_zones: Vec::new(),
            boundary_diagnostics: Vec::new(),
            film_coefficient_model: FilmCoefficientModel::default(),
            interior_convection_injections: Vec::new(),
            floor_buoyancy_surfaces: Vec::new(),
            ideal_capacity_degraded_threshold: 3,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        };
        let mut solver = ThermalSolver::new(model, wiring, config, 60.0, &env, zone_temp).unwrap();
        solver.x[0] = zone_temp;

        // Simulate a prior failure run by injecting the zone into the warned set.
        solver.ideal_capacity_warned_zones.insert(ZoneId(1));
        solver.ideal_capacity_failure_counts.insert(ZoneId(1), 3);

        let q = solver.solve_ideal_capacity_for_target(ZoneId(1), 22.0);
        assert!(
            q != 0.0,
            "working solver must produce non-zero capacity: q={q:.1}"
        );
        assert!(
            !solver
                .ideal_capacity_failure_counts
                .contains_key(&ZoneId(1)),
            "failure counts must be cleared on recovery"
        );
        assert!(
            !solver.ideal_capacity_warned_zones.contains(&ZoneId(1)),
            "warned zone must be cleared on recovery"
        );
    }

    /// When the solver has previously converged and stored a last-good capacity,
    /// reaching the degraded threshold should return that last-good value instead
    /// of 0.0. This prevents the simulation from silently zeroing HVAC capacity
    /// during transient solver failures.
    #[test]
    fn solve_ideal_capacity_returns_last_good_after_threshold() {
        let zone_temp = 20.0;
        let outdoor_temp = 10.0;
        let env = env_for_temp(zone_temp, outdoor_temp);

        // Failing model: HVAC column (index 1) has zero gain →
        // solve_for_scalar_input returns ZeroEffectiveGain.
        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (2.0 * 50_000.0)]);
        let b_c = DMatrix::from_row_slice(1, 2, &[1.0 / (2.0 * 50_000.0), 0.0]);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };
        let config = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            indoor_zone_id: ZoneId(1),
            window_properties: HashMap::new(),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),
            exterior_surfaces: vec![],
            interior_lwr_zones: vec![],
            infiltration: vec![],
            ventilation_flow_m3_s: 0.0,
            ventilation: MechanicalVentilationParams::default(),
            natural_ventilation: Vec::new(),
            doorways: Vec::new(),
            multi_zone: false,
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            interior_solar_zones: Vec::new(),
            boundary_diagnostics: Vec::new(),
            film_coefficient_model: FilmCoefficientModel::default(),
            interior_convection_injections: Vec::new(),
            floor_buoyancy_surfaces: Vec::new(),
            ideal_capacity_degraded_threshold: 3,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        };
        let mut solver = ThermalSolver::new(model, wiring, config, 60.0, &env, zone_temp).unwrap();
        solver.x[0] = zone_temp;

        // Inject fake last-good capacity and 3 prior failures.
        solver.last_good_capacity_w.insert(ZoneId(1), 4500.0);
        solver.ideal_capacity_failure_counts.insert(ZoneId(1), 3);

        // This call should fail (zero effective gain), but because count (3)
        // meets the threshold (3) and last-good exists, it returns last-good.
        let q = solver.solve_ideal_capacity_for_target(ZoneId(1), 25.0);
        assert!(
            (q - 4500.0).abs() < 1e-9,
            "threshold failure should return last-good capacity: expected 4500, got {q:.1}"
        );

        // The degraded flag must be set.
        assert!(
            solver.zone_capacity_degraded(ZoneId(1)),
            "degraded flag must be set when last-good fallback is used"
        );

        // After prepare_inputs (new step), the degraded flag must be cleared.
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        solver.prepare_inputs(&ports, &env).unwrap();
        assert!(
            !solver.zone_capacity_degraded(ZoneId(1)),
            "degraded flag must be cleared at start of new step"
        );
    }

    /// The consecutive failure count is incremented on each solve failure.
    #[test]
    fn ideal_capacity_failure_count_incremented_on_failure() {
        let zone_temp = 20.0;
        let outdoor_temp = 10.0;
        let env = env_for_temp(zone_temp, outdoor_temp);

        // Failing model.
        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (2.0 * 50_000.0)]);
        let b_c = DMatrix::from_row_slice(1, 2, &[1.0 / (2.0 * 50_000.0), 0.0]);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };
        let config = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            indoor_zone_id: ZoneId(1),
            window_properties: HashMap::new(),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),
            exterior_surfaces: vec![],
            interior_lwr_zones: vec![],
            infiltration: vec![],
            ventilation_flow_m3_s: 0.0,
            ventilation: MechanicalVentilationParams::default(),
            natural_ventilation: Vec::new(),
            doorways: Vec::new(),
            multi_zone: false,
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            interior_solar_zones: Vec::new(),
            boundary_diagnostics: Vec::new(),
            film_coefficient_model: FilmCoefficientModel::default(),
            interior_convection_injections: Vec::new(),
            floor_buoyancy_surfaces: Vec::new(),
            ideal_capacity_degraded_threshold: 3,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        };
        let mut solver = ThermalSolver::new(model, wiring, config, 60.0, &env, zone_temp).unwrap();
        solver.x[0] = zone_temp;

        solver.solve_ideal_capacity_for_target(ZoneId(1), 25.0);
        assert_eq!(
            solver.ideal_capacity_failure_counts.get(&ZoneId(1)),
            Some(&1),
            "the failure count must increment to 1 after the first failure"
        );

        solver.solve_ideal_capacity_for_target(ZoneId(1), 25.0);
        assert_eq!(
            solver.ideal_capacity_failure_counts.get(&ZoneId(1)),
            Some(&2),
            "the failure count must increment to 2 after the second failure"
        );
    }

    /// Non-zero solar irradiance routed through solar_input_indices must raise
    /// zone temperature compared to an identical solver with zero irradiance.
    #[test]
    fn solar_input_raises_zone_temperature() {
        let zone_temp = 18.0;
        let outdoor_temp = 5.0;

        let r = 2.0;
        let c = 50_000.0;
        // B has 3 columns: [outdoor_temp, sensible_gain, solar_gain]
        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (r * c)]);
        let b_c = DMatrix::from_row_slice(1, 3, &[1.0 / (r * c), 1.0 / c, 1.0 / c]);
        let mapping = crate::state_space::OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();

        let make_env = |solar_w_m2: f64| -> EnvironmentState {
            EnvironmentState {
                ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
                zones: vec![ZoneState {
                    id: ZoneId(1),
                    temperature_c: zone_temp,
                    humidity_ratio: 0.008,
                    volume_m3: 200.0,
                }],
                weather: WeatherState {
                    outdoor_temp_c: outdoor_temp,
                    outdoor_humidity_ratio: 0.004,
                    wind_speed_m_s: 0.0,
                    wind_dir_deg: 0.0,
                    ground_temp_c: outdoor_temp,
                    sky_temp_c: outdoor_temp - 5.0,
                    pressure_kpa: 101.325,
                    solar_irradiance: vec![SurfaceIrradiance {
                        surface_id: 42,
                        direct_w_m2: solar_w_m2,
                        diffuse_w_m2: 0.0,
                        reflected_w_m2: 0.0,
                        angle_of_incidence_rad: 0.0,
                    }],
                    outdoor_wet_bulb_c: 0.0,
                    outdoor_enthalpy_j_kg: 0.0,
                    ghi_w_m2: 0.0,
                    dni_w_m2: 0.0,
                    dhi_w_m2: 0.0,
                    solar_altitude_deg: 0.0,
                    solar_azimuth_deg: 180.0,
                    mains_temp_c: 15.0,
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
                unavailable_periods: hares_types::UnavailablePeriodState::default(),
                domains: hares_types::DomainSlots::default(),
                equipment_telemetry: std::collections::HashMap::new(),
                dst_offset_secs: 0,
                current_time: FixedOffset::east_opt(0)
                    .unwrap()
                    .with_ymd_and_hms(2026, 6, 21, 12, 0, 0)
                    .single()
                    .unwrap(),
                time_res: chrono::Duration::seconds(60),
                price_signal: Default::default(),
                electrical: Default::default(),
                equipment_core: Default::default(),
            }
        };

        let make_solver = |env: &EnvironmentState| -> ThermalSolver {
            let wiring = StateSpaceWiring {
                zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
                zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
                zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
                outdoor_temp_input_indices: vec![0],
                ground_temp_input_indices: vec![],
                ground_drivers: vec![],
                indoor_temp_input_indices: vec![],
                solar_input_indices: HashMap::new(),
                c_zone_j_k: HashMap::new(),
                node_capacitances: HashMap::new(),
                node_index: HashMap::new(),
            };
            let cfg = ThermalSolverConfig {
                soil_diffusivity_m2_per_day:
                    hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
                indoor_zone_id: ZoneId(1),
                window_properties: HashMap::new(),
                window_zone_ids: HashMap::new(),
                window_ids_sorted: Vec::new(),
                exterior_surfaces: vec![ExteriorSurfaceInfo {
                    surface_id: 42,
                    state_index: 0,
                    input_index: 2,
                    area_m2: 1.0,
                    emissivity: 0.90,
                    tilt_deg: 90.0,
                    azimuth_deg: 180.0,
                    rad_frac: 0.0,
                    rad_res_k_w: 0.0,
                    local_wind_factor: 1.0,
                    roughness_factor: 1.67,
                    baseline_conductance_w_k: 0.0,
                    absorptance: 1.0,
                    boundary_category: None,
                    u_factor_w_m2_k: 0.0,
                    h_out_w_m2_k: 0.0,
                    sky_dome_factor: 1.0,
                }],
                interior_lwr_zones: vec![],
                infiltration: vec![],
                ventilation_flow_m3_s: 0.0,
                ventilation: MechanicalVentilationParams::default(),
                natural_ventilation: Vec::new(),
                doorways: Vec::new(),
                multi_zone: false,
                supply_duct_leakage_m3_s: 0.0,
                return_duct_leakage_m3_s: 0.0,
                interior_solar_zones: Vec::new(),
                boundary_diagnostics: Vec::new(),
                film_coefficient_model: FilmCoefficientModel::default(),
                interior_convection_injections: Vec::new(),
                floor_buoyancy_surfaces: Vec::new(),
                interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
                ideal_capacity_degraded_threshold: 3,
                ground_domains: Vec::new(),
                ground_interfaces: Vec::new(),
            };
            let mut s =
                ThermalSolver::new(model.clone(), wiring.clone(), cfg, 60.0, env, zone_temp)
                    .unwrap();
            s.x[0] = zone_temp;
            s
        };

        let env_no_solar = make_env(0.0);
        let env_solar = make_env(500.0);

        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        let mut solver_no = make_solver(&env_no_solar);
        let t_no_solar = solver_no
            .resolve_new(&ports, &env_no_solar, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;

        let mut solver_with = make_solver(&env_solar);
        let t_solar = solver_with
            .resolve_new(&ports, &env_solar, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;

        assert!(
            t_solar > t_no_solar,
            "solar input should warm zone: t_solar={t_solar:.4}, t_no_solar={t_no_solar:.4}"
        );
        let delta = t_solar - t_no_solar;
        assert!(
            delta > 1e-3,
            "solar warming effect too small: delta={delta:.6} C"
        );
    }

    /// Opaque surface solar gain must be scaled by absorptance.
    /// A surface with absorptance=0.60 should produce ~60% of the warming
    /// compared to absorptance=1.0.
    #[test]
    fn opaque_solar_gain_scales_by_absorptance() {
        let zone_temp = 18.0;
        let outdoor_temp = 18.0; // neutral outdoor so only solar matters

        let r = 2.0;
        let c = 50_000.0;
        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (r * c)]);
        let b_c = DMatrix::from_row_slice(1, 3, &[1.0 / (r * c), 1.0 / c, 1.0 / c]);
        let mapping = crate::state_space::OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();

        let env = EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: zone_temp,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: outdoor_temp,
                outdoor_humidity_ratio: 0.004,
                wind_speed_m_s: 0.0,
                wind_dir_deg: 0.0,
                ground_temp_c: outdoor_temp,
                sky_temp_c: outdoor_temp,
                pressure_kpa: 101.325,
                solar_irradiance: vec![SurfaceIrradiance {
                    surface_id: 1,
                    direct_w_m2: 500.0,
                    diffuse_w_m2: 100.0,
                    reflected_w_m2: 0.0,
                    angle_of_incidence_rad: 0.0,
                }],
                outdoor_wet_bulb_c: 0.0,
                outdoor_enthalpy_j_kg: 0.0,
                ghi_w_m2: 0.0,
                dni_w_m2: 0.0,
                dhi_w_m2: 0.0,
                solar_altitude_deg: 0.0,
                solar_azimuth_deg: 180.0,
                mains_temp_c: 15.0,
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
            unavailable_periods: hares_types::UnavailablePeriodState::default(),
            domains: hares_types::DomainSlots::default(),
            equipment_telemetry: std::collections::HashMap::new(),
            dst_offset_secs: 0,
            current_time: FixedOffset::east_opt(0)
                .unwrap()
                .with_ymd_and_hms(2026, 6, 21, 12, 0, 0)
                .single()
                .unwrap(),
            time_res: chrono::Duration::seconds(60),
            price_signal: Default::default(),
            electrical: Default::default(),
            equipment_core: Default::default(),
        };

        let make_solver = |absorptance: f64| -> ThermalSolver {
            let wiring = StateSpaceWiring {
                zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
                zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
                zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
                outdoor_temp_input_indices: vec![0],
                ground_temp_input_indices: vec![],
                ground_drivers: vec![],
                indoor_temp_input_indices: vec![],
                solar_input_indices: HashMap::new(),
                c_zone_j_k: HashMap::new(),
                node_capacitances: HashMap::new(),
                node_index: HashMap::new(),
            };
            let cfg = ThermalSolverConfig {
                soil_diffusivity_m2_per_day:
                    hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
                indoor_zone_id: ZoneId(1),
                window_properties: HashMap::new(),
                window_zone_ids: HashMap::new(),
                window_ids_sorted: Vec::new(),
                exterior_surfaces: vec![ExteriorSurfaceInfo {
                    surface_id: 1,
                    state_index: 0,
                    input_index: 2,
                    area_m2: 1.0,
                    emissivity: 0.90,
                    tilt_deg: 90.0,
                    azimuth_deg: 180.0,
                    rad_frac: 0.0,
                    rad_res_k_w: 0.0,
                    local_wind_factor: 1.0,
                    roughness_factor: 1.67,
                    baseline_conductance_w_k: 0.0,
                    absorptance,
                    boundary_category: None,
                    u_factor_w_m2_k: 0.0,
                    h_out_w_m2_k: 0.0,
                    sky_dome_factor: 1.0,
                }],
                interior_lwr_zones: vec![],
                infiltration: vec![],
                ventilation_flow_m3_s: 0.0,
                ventilation: MechanicalVentilationParams::default(),
                natural_ventilation: Vec::new(),
                doorways: Vec::new(),
                multi_zone: false,
                supply_duct_leakage_m3_s: 0.0,
                return_duct_leakage_m3_s: 0.0,
                interior_solar_zones: Vec::new(),
                boundary_diagnostics: Vec::new(),
                film_coefficient_model: FilmCoefficientModel::default(),
                interior_convection_injections: Vec::new(),
                floor_buoyancy_surfaces: Vec::new(),
                interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
                ideal_capacity_degraded_threshold: 3,
                ground_domains: Vec::new(),
                ground_interfaces: Vec::new(),
            };
            let mut s =
                ThermalSolver::new(model.clone(), wiring.clone(), cfg, 60.0, &env, zone_temp)
                    .unwrap();
            s.x[0] = zone_temp;
            s
        };

        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        let mut solver_full = make_solver(1.0);
        let t_full = solver_full
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;

        let mut solver_060 = make_solver(0.60);
        let t_060 = solver_060
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;

        let mut solver_005 = make_solver(0.05);
        let t_005 = solver_005
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;

        // Higher absorptance → more warming
        assert!(
            t_full > t_060,
            "absorptance=1.0 must warm more than 0.60: {t_full:.6} vs {t_060:.6}"
        );
        assert!(
            t_060 > t_005,
            "absorptance=0.60 must warm more than 0.05: {t_060:.6} vs {t_005:.6}"
        );

        // Warming should scale roughly proportionally to absorptance
        let gain_full = t_full - zone_temp;
        let gain_060 = t_060 - zone_temp;
        let ratio = gain_060 / gain_full;
        assert!(
            (ratio - 0.60).abs() < 0.05,
            "warming ratio should be ~0.60, got {ratio:.4}"
        );
    }

    /// Exterior solar gain via `apply_exterior_solar_inputs` scales proportionally
    /// with absorptance. Two surfaces sharing a zone input but differing in
    /// absorptance should produce proportional temperature rises.
    #[test]
    fn exterior_solar_via_surfaces_scales_by_absorptance() {
        let zone_temp = 18.0;
        let outdoor_temp = 18.0;

        let a_c = DMatrix::from_row_slice(1, 1, &[-0.01]);
        let b_c = DMatrix::from_row_slice(1, 2, &[0.01, 0.001]);
        let mapping = crate::state_space::OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();

        let make_env = || EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: zone_temp,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: outdoor_temp,
                outdoor_humidity_ratio: 0.004,
                wind_speed_m_s: 0.0,
                wind_dir_deg: 0.0,
                ground_temp_c: outdoor_temp,
                sky_temp_c: outdoor_temp,
                pressure_kpa: 101.325,
                solar_irradiance: vec![SurfaceIrradiance {
                    surface_id: 0,
                    direct_w_m2: 500.0,
                    diffuse_w_m2: 100.0,
                    reflected_w_m2: 50.0,
                    angle_of_incidence_rad: 0.0,
                }],
                outdoor_wet_bulb_c: 0.0,
                outdoor_enthalpy_j_kg: 0.0,
                ghi_w_m2: 0.0,
                dni_w_m2: 0.0,
                dhi_w_m2: 0.0,
                solar_altitude_deg: 0.0,
                solar_azimuth_deg: 180.0,
                mains_temp_c: 15.0,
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
            unavailable_periods: hares_types::UnavailablePeriodState::default(),
            domains: hares_types::DomainSlots::default(),
            equipment_telemetry: std::collections::HashMap::new(),
            dst_offset_secs: 0,
            current_time: FixedOffset::east_opt(0)
                .unwrap()
                .with_ymd_and_hms(2026, 6, 21, 12, 0, 0)
                .single()
                .unwrap(),
            time_res: chrono::Duration::seconds(60),
            price_signal: Default::default(),
            electrical: Default::default(),
            equipment_core: Default::default(),
        };

        let make_solver = |absorptance: f64| -> ThermalSolver {
            let wiring = StateSpaceWiring {
                zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
                zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
                zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
                outdoor_temp_input_indices: vec![0],
                ground_temp_input_indices: vec![],
                ground_drivers: vec![],
                indoor_temp_input_indices: vec![],
                solar_input_indices: HashMap::new(),
                c_zone_j_k: HashMap::new(),
                node_capacitances: HashMap::new(),
                node_index: HashMap::new(),
            };
            let cfg = ThermalSolverConfig {
                soil_diffusivity_m2_per_day:
                    hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
                indoor_zone_id: ZoneId(1),
                window_properties: HashMap::new(),
                window_zone_ids: HashMap::new(),
                window_ids_sorted: Vec::new(),

                exterior_surfaces: vec![ExteriorSurfaceInfo {
                    surface_id: 0,
                    state_index: 0,
                    input_index: 1,
                    area_m2: 10.0,
                    emissivity: 0.90,
                    tilt_deg: 90.0,
                    azimuth_deg: 180.0,
                    rad_frac: 0.0,
                    rad_res_k_w: 0.0,
                    local_wind_factor: 1.0,
                    roughness_factor: 1.67,
                    baseline_conductance_w_k: 0.0,
                    absorptance,
                    boundary_category: None,
                    u_factor_w_m2_k: 0.0,
                    h_out_w_m2_k: 0.0,
                    sky_dome_factor: 1.0,
                }],
                interior_lwr_zones: vec![],
                infiltration: vec![],
                ventilation_flow_m3_s: 0.0,
                ventilation: MechanicalVentilationParams::default(),
                natural_ventilation: Vec::new(),
                doorways: Vec::new(),
                multi_zone: false,
                supply_duct_leakage_m3_s: 0.0,
                return_duct_leakage_m3_s: 0.0,
                interior_solar_zones: Vec::new(),
                boundary_diagnostics: Vec::new(),
                film_coefficient_model: FilmCoefficientModel::default(),
                interior_convection_injections: Vec::new(),
                floor_buoyancy_surfaces: Vec::new(),
                interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
                ideal_capacity_degraded_threshold: 3,
                ground_domains: Vec::new(),
                ground_interfaces: Vec::new(),
            };
            let env = make_env();
            let mut s =
                ThermalSolver::new(model.clone(), wiring.clone(), cfg, 60.0, &env, zone_temp)
                    .unwrap();
            s.x[0] = zone_temp;
            s
        };

        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let env = make_env();

        let t_dark = make_solver(0.25)
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;
        let t_light = make_solver(0.60)
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;

        // Higher absorptance → more warming
        assert!(
            t_light > t_dark,
            "absorptance=0.60 must warm more than 0.25: {t_light:.6} vs {t_dark:.6}"
        );

        // Warming should be proportional: ratio of gains ≈ ratio of absorptances
        let gain_dark = t_dark - zone_temp;
        let gain_light = t_light - zone_temp;
        let ratio = gain_dark / gain_light;
        let expected_ratio = 0.25 / 0.60;
        assert!(
            (ratio - expected_ratio).abs() < 0.05,
            "gain ratio should be ~{expected_ratio:.3}, got {ratio:.4}"
        );
    }

    /// Higher wind speed must produce more infiltration-driven cooling for the
    /// AshraeWindStack method, because wind contributes quadratically to the
    /// volumetric flow: q_wind = c_w * shelter * v². A solver with v=8 m/s must
    /// end up cooler than the same solver with v=2 m/s after one step.
    #[test]
    fn ashrae_wind_stack_higher_wind_produces_more_cooling() {
        let zone_temp = 22.0;
        let outdoor_temp = 0.0;

        let method = InfiltrationMethod::AshraeWindStack {
            c_s: 0.000_290,
            c_w: 0.000_231,
            shielding_coeff: 0.7,
            n_i: 0.65,
        };

        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        let mut env_low_wind = env_for_temp(zone_temp, outdoor_temp);
        env_low_wind.weather.wind_speed_m_s = 2.0;
        let mut solver_low = solver_with_infiltration(&env_low_wind, method);
        let t_low_wind = solver_low
            .resolve_new(&ports, &env_low_wind, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;

        let mut env_high_wind = env_for_temp(zone_temp, outdoor_temp);
        env_high_wind.weather.wind_speed_m_s = 8.0;
        let mut solver_high = solver_with_infiltration(&env_high_wind, method);
        let t_high_wind = solver_high
            .resolve_new(&ports, &env_high_wind, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;

        assert!(
            t_high_wind < t_low_wind,
            "higher wind must cool zone more: t_high={t_high_wind:.5}, t_low={t_low_wind:.5}"
        );
        // Wind term scales as v², so going from 2 to 8 m/s (4×) raises q_wind by 16×;
        // the total flow increase will be meaningful -- require at least 1 mK more cooling.
        let extra_cooling = t_low_wind - t_high_wind;
        assert!(
            extra_cooling > 1e-3,
            "extra cooling from higher wind too small: {extra_cooling:.6} C"
        );
    }

    /// Higher wind speed must produce more infiltration-driven cooling for the
    /// Ela method, because wind enters the driver as wind_coeff * v² and
    /// increases the square-root flow rate monotonically.
    #[test]
    fn ela_higher_wind_produces_more_cooling() {
        let zone_temp = 22.0;
        let outdoor_temp = 0.0;

        let method = InfiltrationMethod::Ela {
            ela_m2: 0.01,
            stack_coeff: 0.000_145,
            wind_coeff: 0.000_087,
        };

        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        let mut env_low_wind = env_for_temp(zone_temp, outdoor_temp);
        env_low_wind.weather.wind_speed_m_s = 1.0;
        let mut solver_low = solver_with_infiltration(&env_low_wind, method);
        let t_low_wind = solver_low
            .resolve_new(&ports, &env_low_wind, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;

        let mut env_high_wind = env_for_temp(zone_temp, outdoor_temp);
        env_high_wind.weather.wind_speed_m_s = 6.0;
        let mut solver_high = solver_with_infiltration(&env_high_wind, method);
        let t_high_wind = solver_high
            .resolve_new(&ports, &env_high_wind, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;

        assert!(
            t_high_wind < t_low_wind,
            "higher wind must cool zone more via ELA: t_high={t_high_wind:.5}, t_low={t_low_wind:.5}"
        );
        let extra_cooling = t_low_wind - t_high_wind;
        assert!(
            extra_cooling > 1e-3,
            "extra ELA cooling from higher wind too small: {extra_cooling:.6} C"
        );
    }

    /// ANSI/ASHRAE Standard 140-2017, Case 900: heavyweight longer time constant.
    ///
    /// Same geometry as Case 600 but with heavy construction (10× capacitance).
    /// Verifies that after the same 24h cold step, the heavy-mass zone temperature
    /// is closer to initial than the lightweight Case 600 (slower response).
    #[test]
    fn bestest_case_900_heavyweight_longer_time_constant() {
        use hares_physics::constants::CP_DRY_AIR_J_KG_K;
        use nalgebra::DVector;

        let (model_600, capacitance_600, _, _, ua_envelope, ua_floor) = bestest_case_600_model();

        // Case 900: same geometry, 10× thermal mass
        let capacitance_900 = capacitance_600 * 10.0;

        // Build Case 900 model with higher capacitance
        use crate::rc_network::{NodeId, RCNetwork};

        let r_envelope = 1.0 / ua_envelope;
        let r_floor = 1.0 / ua_floor;

        let caps = std::collections::HashMap::from([(NodeId(0), capacitance_900)]);
        let resistances = std::collections::HashMap::from([
            ((NodeId(0), NodeId(1)), r_envelope),
            ((NodeId(0), NodeId(2)), r_floor),
        ]);
        let network =
            RCNetwork::from_elements(caps, resistances, vec![NodeId(1), NodeId(2)]).unwrap();
        let (a_c, b_c_rc, _) = network.build_matrices().unwrap();

        let n_states = a_c.nrows();
        let n_ext = b_c_rc.ncols();
        let n_inputs = n_ext + 1;
        let mut b_c = DMatrix::zeros(n_states, n_inputs);
        for row in 0..n_states {
            for col in 0..n_ext {
                b_c[(row, col)] = b_c_rc[(row, col)];
            }
        }
        b_c[(0, n_ext)] = 1.0 / capacitance_900;

        let dt = 300.0;
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model_900 = StateSpaceModel::from_continuous(&a_c, &b_c, dt, &mapping).unwrap();

        // Run both models through the same 24h cold step
        let volume_m3 = 129.6;
        let ach = 0.5;
        let q_internal = 200.0;
        let t_outdoor = -10.0;
        let t_ground = 10.0;
        let rho_air = 1.2;
        let n_steps = 288; // 24h at 5-min steps

        let run_model = |model: &StateSpaceModel| -> f64 {
            let mut x = DVector::from_row_slice(&[20.0]);
            let mut t_zone = 20.0;
            for _ in 0..n_steps {
                let q_inf_m3_s = ach * volume_m3 / 3600.0;
                let m_dot = rho_air * q_inf_m3_s;
                let q_infiltration = m_dot * CP_DRY_AIR_J_KG_K * (t_outdoor - t_zone);
                let q_total = q_internal + q_infiltration;
                let u = DVector::from_row_slice(&[t_outdoor, t_ground, q_total]);
                x = model.step(&x, &u);
                let y = model.output(&x, &u);
                t_zone = y[0];
            }
            t_zone
        };

        let t_zone_600 = run_model(&model_600);
        let t_zone_900 = run_model(&model_900);

        // Heavier mass = slower response = closer to initial 20°C after 24h
        assert!(
            t_zone_900 > t_zone_600,
            "Case 900 (heavy) should be warmer than Case 600 (light) after cold step: \
             t_900={t_zone_900:.2}, t_600={t_zone_600:.2}"
        );

        // Case 900 should still be noticeably closer to the initial 20°C
        let drift_600 = (20.0 - t_zone_600).abs();
        let drift_900 = (20.0 - t_zone_900).abs();
        assert!(
            drift_900 < drift_600,
            "Case 900 drift ({drift_900:.2}) should be less than Case 600 drift ({drift_600:.2})"
        );
    }

    /// The solar input path is linear: the state-space B matrix column for the
    /// solar input has a fixed gain (1/C), so doubling irradiance must produce
    /// exactly double the temperature rise above the no-solar baseline.
    /// Ratio must be within 0.1% to catch sign errors, gain miscalculations,
    /// or accidental quadratic scaling.
    #[test]
    fn solar_temperature_rise_is_proportional_to_irradiance() {
        let zone_temp = 18.0;
        let outdoor_temp = 5.0;

        let r = 2.0;
        let c = 50_000.0;
        // B: [outdoor_temp, sensible_gain, solar_gain]
        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (r * c)]);
        let b_c = DMatrix::from_row_slice(1, 3, &[1.0 / (r * c), 1.0 / c, 1.0 / c]);
        let mapping = crate::state_space::OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();

        let make_env = |solar_w_m2: f64| -> EnvironmentState {
            EnvironmentState {
                ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
                zones: vec![ZoneState {
                    id: ZoneId(1),
                    temperature_c: zone_temp,
                    humidity_ratio: 0.008,
                    volume_m3: 200.0,
                }],
                weather: WeatherState {
                    outdoor_temp_c: outdoor_temp,
                    outdoor_humidity_ratio: 0.004,
                    wind_speed_m_s: 0.0,
                    wind_dir_deg: 0.0,
                    ground_temp_c: outdoor_temp,
                    sky_temp_c: outdoor_temp - 5.0,
                    pressure_kpa: 101.325,
                    solar_irradiance: vec![SurfaceIrradiance {
                        surface_id: 7,
                        direct_w_m2: solar_w_m2,
                        diffuse_w_m2: 0.0,
                        reflected_w_m2: 0.0,
                        angle_of_incidence_rad: 0.0,
                    }],
                    outdoor_wet_bulb_c: 0.0,
                    outdoor_enthalpy_j_kg: 0.0,
                    ghi_w_m2: 0.0,
                    dni_w_m2: 0.0,
                    dhi_w_m2: 0.0,
                    solar_altitude_deg: 0.0,
                    solar_azimuth_deg: 180.0,
                    mains_temp_c: 15.0,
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
                unavailable_periods: hares_types::UnavailablePeriodState::default(),
                domains: hares_types::DomainSlots::default(),
                equipment_telemetry: std::collections::HashMap::new(),
                dst_offset_secs: 0,
                current_time: FixedOffset::east_opt(0)
                    .unwrap()
                    .with_ymd_and_hms(2026, 6, 21, 12, 0, 0)
                    .single()
                    .unwrap(),
                time_res: chrono::Duration::seconds(60),
                price_signal: Default::default(),
                electrical: Default::default(),
                equipment_core: Default::default(),
            }
        };

        let make_solver = |env: &EnvironmentState| -> ThermalSolver {
            let wiring = StateSpaceWiring {
                zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
                zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
                zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
                outdoor_temp_input_indices: vec![0],
                ground_temp_input_indices: vec![],
                ground_drivers: vec![],
                indoor_temp_input_indices: vec![],
                solar_input_indices: HashMap::new(),
                c_zone_j_k: HashMap::new(),
                node_capacitances: HashMap::new(),
                node_index: HashMap::new(),
            };
            let cfg = ThermalSolverConfig {
                soil_diffusivity_m2_per_day:
                    hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
                indoor_zone_id: ZoneId(1),
                window_properties: HashMap::new(),
                window_zone_ids: HashMap::new(),
                window_ids_sorted: Vec::new(),
                exterior_surfaces: vec![ExteriorSurfaceInfo {
                    surface_id: 7,
                    state_index: 0,
                    input_index: 2,
                    area_m2: 1.0,
                    emissivity: 0.90,
                    tilt_deg: 90.0,
                    azimuth_deg: 180.0,
                    rad_frac: 0.0,
                    rad_res_k_w: 0.0,
                    local_wind_factor: 1.0,
                    roughness_factor: 1.67,
                    baseline_conductance_w_k: 0.0,
                    absorptance: 1.0,
                    boundary_category: None,
                    u_factor_w_m2_k: 0.0,
                    h_out_w_m2_k: 0.0,
                    sky_dome_factor: 1.0,
                }],
                interior_lwr_zones: vec![],
                infiltration: vec![],
                ventilation_flow_m3_s: 0.0,
                ventilation: MechanicalVentilationParams::default(),
                natural_ventilation: Vec::new(),
                doorways: Vec::new(),
                multi_zone: false,
                supply_duct_leakage_m3_s: 0.0,
                return_duct_leakage_m3_s: 0.0,
                interior_solar_zones: Vec::new(),
                boundary_diagnostics: Vec::new(),
                film_coefficient_model: FilmCoefficientModel::default(),
                interior_convection_injections: Vec::new(),
                floor_buoyancy_surfaces: Vec::new(),
                interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
                ideal_capacity_degraded_threshold: 3,
                ground_domains: Vec::new(),
                ground_interfaces: Vec::new(),
            };
            let mut s =
                ThermalSolver::new(model.clone(), wiring.clone(), cfg, 60.0, env, zone_temp)
                    .unwrap();
            s.x[0] = zone_temp;
            s
        };

        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        let env_base = make_env(0.0);
        let t_base = make_solver(&env_base)
            .resolve_new(&ports, &env_base, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;

        let env_low = make_env(300.0);
        let t_low = make_solver(&env_low)
            .resolve_new(&ports, &env_low, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;

        let env_high = make_env(600.0);
        let t_high = make_solver(&env_high)
            .resolve_new(&ports, &env_high, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;

        let delta_low = t_low - t_base;
        let delta_high = t_high - t_base;

        assert!(
            delta_low > 1e-6,
            "300 W/m² must produce a measurable rise: {delta_low:.8}"
        );
        assert!(
            delta_high > 1e-6,
            "600 W/m² must produce a measurable rise: {delta_high:.8}"
        );

        // Linear system: 2× irradiance must produce 2× temperature rise.
        // Allow 0.1% tolerance for floating-point discretization round-off.
        let ratio = delta_high / delta_low;
        assert!(
            (ratio - 2.0).abs() < 0.001,
            "solar temperature rise must scale linearly with irradiance: ratio={ratio:.6}, expected 2.0"
        );
    }

    /// Natural ventilation with operable windows should cool a warm zone (above comfort base)
    /// relative to an identical solver without natural ventilation, when outdoor air is
    /// cool, dry, and below the zone temperature.
    #[test]
    fn natural_ventilation_cools_warm_zone_when_conditions_met() {
        // Zone well above comfort base, cool dry outdoor air -- nat vent should be active.
        let zone_temp = 27.0; // above t_base (22.778 °C)
        let outdoor_temp = 18.0; // cool outdoor, below zone
        let env = env_for_temp(zone_temp, outdoor_temp);

        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        let mut solver_no_nv = solver_with_infiltration(&env, InfiltrationMethod::Ach { ach: 0.0 });
        let t_no_nv = solver_no_nv
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;

        // Build solver with natural ventilation enabled; 6.7% of 12 m² total window area.
        let r = 2.0;
        let c = 50_000.0;
        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (r * c)]);
        let b_c = DMatrix::from_row_slice(1, 2, &[1.0 / (r * c), 1.0 / c]);
        let mapping = crate::state_space::OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };
        let config = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            indoor_zone_id: ZoneId(1),
            window_properties: HashMap::new(),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),

            exterior_surfaces: vec![],
            interior_lwr_zones: vec![],
            infiltration: vec![],
            ventilation_flow_m3_s: 0.0,
            ventilation: MechanicalVentilationParams::default(),
            natural_ventilation: vec![(
                ZoneId(1),
                NaturalVentilationConfig::from_window_area(12.0),
            )],
            doorways: Vec::new(),
            multi_zone: false,
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            interior_solar_zones: Vec::new(),
            boundary_diagnostics: Vec::new(),
            film_coefficient_model: FilmCoefficientModel::default(),
            interior_convection_injections: Vec::new(),
            floor_buoyancy_surfaces: Vec::new(),
            ideal_capacity_degraded_threshold: 3,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        };
        let mut solver_nv =
            ThermalSolver::new(model, wiring, config, 60.0, &env, zone_temp).unwrap();
        solver_nv.x[0] = zone_temp;

        let t_nv = solver_nv
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;

        assert!(
            t_nv < t_no_nv,
            "natural ventilation should cool the zone: t_nv={t_nv:.4}, t_no_nv={t_no_nv:.4}"
        );
        let delta = t_no_nv - t_nv;
        assert!(
            delta > 1e-4,
            "natural ventilation cooling effect too small: {delta:.6} °C"
        );
    }

    /// Natural ventilation must be inactive when outdoor temperature exceeds zone temperature
    /// (no stack buoyancy to drive flow outward). The zone temperature must be identical to
    /// the no-nat-vent baseline.
    #[test]
    fn natural_ventilation_inactive_when_outdoor_warmer_than_zone() {
        let zone_temp = 20.0;
        let outdoor_temp = 30.0; // outdoor > zone → gated off

        let env = env_for_temp(zone_temp, outdoor_temp);

        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        // Baseline (no nat vent, pure conduction through envelope)
        let mut solver_no_nv = solver_with_infiltration(&env, InfiltrationMethod::Ach { ach: 0.0 });
        let t_no_nv = solver_no_nv
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;

        // With nat vent configured but gated off by temperature condition
        let r = 2.0;
        let c = 50_000.0;
        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (r * c)]);
        let b_c = DMatrix::from_row_slice(1, 2, &[1.0 / (r * c), 1.0 / c]);
        let mapping = crate::state_space::OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };
        let config = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            indoor_zone_id: ZoneId(1),
            window_properties: HashMap::new(),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),

            exterior_surfaces: vec![],
            interior_lwr_zones: vec![],
            infiltration: vec![],
            ventilation_flow_m3_s: 0.0,
            ventilation: MechanicalVentilationParams::default(),
            natural_ventilation: vec![(
                ZoneId(1),
                NaturalVentilationConfig::from_window_area(12.0),
            )],
            doorways: Vec::new(),
            multi_zone: false,
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            interior_solar_zones: Vec::new(),
            boundary_diagnostics: Vec::new(),
            film_coefficient_model: FilmCoefficientModel::default(),
            interior_convection_injections: Vec::new(),
            floor_buoyancy_surfaces: Vec::new(),
            ideal_capacity_degraded_threshold: 3,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        };
        let mut solver_nv =
            ThermalSolver::new(model, wiring, config, 60.0, &env, zone_temp).unwrap();
        solver_nv.x[0] = zone_temp;

        let t_nv = solver_nv
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;

        // Zone temperatures must be identical (nat vent gated off)
        let diff = (t_nv - t_no_nv).abs();
        assert!(
            diff < 1e-10,
            "nat vent should be inactive (outdoor > zone): t_nv={t_nv:.8}, t_no_nv={t_no_nv:.8}, diff={diff:.2e}"
        );
    }

    /// Exterior LW radiation to a cold night sky must lower zone temperature.
    ///
    /// A warm surface (20 °C) radiating to a sky at −20 °C loses heat via the
    /// Stefan-Boltzmann LW exchange; the zone fed by that surface should end one
    /// step cooler than an identical zone without LW radiation configured.
    #[test]
    fn exterior_lw_cold_sky_cools_zone_vs_no_lw() {
        let zone_temp = 20.0_f64;
        let outdoor_temp = 5.0_f64;

        // 1R1C with 3 inputs: [outdoor_temp, lw_flux, zone_heat]
        // The LW flux (W) is accumulated at input index 1 and drives the zone
        // via a 1/C term, just like the zone heat input.
        let r = 2.0_f64;
        let c = 50_000.0_f64;
        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (r * c)]);
        let b_c = DMatrix::from_row_slice(1, 3, &[1.0 / (r * c), 1.0 / c, 1.0 / c]);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();

        let env = {
            let mut e = env_for_temp(zone_temp, outdoor_temp);
            e.weather.sky_temp_c = -20.0;
            e.weather.ground_temp_c = 5.0;
            e
        };

        let make_solver = |with_lw: bool, env: &EnvironmentState| -> ThermalSolver {
            let exterior_surfaces = if with_lw {
                vec![ExteriorSurfaceInfo {
                    surface_id: 0,
                    state_index: 0, // zone state used as surface temperature proxy
                    input_index: 1, // LW flux accumulated here
                    area_m2: 20.0,
                    emissivity: 0.90,
                    tilt_deg: 90.0, // vertical wall
                    azimuth_deg: 180.0,
                    rad_frac: 0.0, // no film resistance → use node temp directly
                    rad_res_k_w: 0.0,
                    local_wind_factor: 1.0,
                    roughness_factor: 1.67,
                    baseline_conductance_w_k: 0.0,
                    absorptance: SOLAR_ABSORPTANCE_DEFAULT,
                    boundary_category: None,
                    u_factor_w_m2_k: 0.0,
                    h_out_w_m2_k: 0.0,
                    sky_dome_factor: 1.0,
                }]
            } else {
                vec![]
            };
            let wiring = StateSpaceWiring {
                zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
                zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
                zone_sensible_input_indices: HashMap::from([(ZoneId(1), 2)]),
                outdoor_temp_input_indices: vec![0],
                ground_temp_input_indices: vec![],
                ground_drivers: vec![],
                indoor_temp_input_indices: vec![],
                solar_input_indices: HashMap::new(),
                c_zone_j_k: HashMap::new(),
                node_capacitances: HashMap::new(),
                node_index: HashMap::new(),
            };
            let cfg = ThermalSolverConfig {
                soil_diffusivity_m2_per_day:
                    hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
                indoor_zone_id: ZoneId(1),
                window_properties: HashMap::new(),
                window_zone_ids: HashMap::new(),
                window_ids_sorted: Vec::new(),

                exterior_surfaces,
                interior_lwr_zones: vec![],
                infiltration: vec![],
                ventilation_flow_m3_s: 0.0,
                ventilation: MechanicalVentilationParams::default(),
                natural_ventilation: Vec::new(),
                doorways: Vec::new(),
                multi_zone: false,
                supply_duct_leakage_m3_s: 0.0,
                return_duct_leakage_m3_s: 0.0,
                interior_solar_zones: Vec::new(),
                boundary_diagnostics: Vec::new(),
                film_coefficient_model: FilmCoefficientModel::default(),
                interior_convection_injections: Vec::new(),
                floor_buoyancy_surfaces: Vec::new(),
                interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
                ideal_capacity_degraded_threshold: 3,
                ground_domains: Vec::new(),
                ground_interfaces: Vec::new(),
            };
            let mut s =
                ThermalSolver::new(model.clone(), wiring.clone(), cfg, 60.0, env, zone_temp)
                    .unwrap();
            s.x[0] = zone_temp;
            s
        };

        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        let t_no_lw = make_solver(false, &env)
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;

        let t_with_lw = make_solver(true, &env)
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;

        assert!(
            t_with_lw < t_no_lw,
            "cold sky LW radiation must cool zone below no-LW baseline: \
             t_lw={t_with_lw:.5}, t_no_lw={t_no_lw:.5}"
        );
    }

    /// Window IAM correction must reduce solar gain at oblique angles.
    ///
    /// A 1R1C zone driven purely by solar input through a single window surface is
    /// stepped once under two irradiance conditions that differ only in the angle of
    /// incidence: 5° (near-normal, IAM ≈ 1) vs 70° (oblique, IAM substantially < 1).
    /// The near-normal case must produce a higher zone temperature, and the oblique
    /// gain must be less than 95 % of the normal gain.
    #[test]
    fn window_iam_reduces_gain_at_oblique_aoi() {
        let zone_temp = 18.0_f64;
        let outdoor_temp = 5.0_f64;
        // 1R1C: inputs = [outdoor_temp, sensible_gain, solar_gain]
        let r = 2.0_f64;
        let c = 50_000.0_f64;
        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (r * c)]);
        let b_c = DMatrix::from_row_slice(1, 3, &[1.0 / (r * c), 1.0 / c, 1.0 / c]);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();

        let window_surface_id: u32 = 55;
        let (transmittance, radiation_frac) =
            hares_physics::solar::calculate_window_parameters(0.4, 1.8, 0.01);
        let win_props = WindowSolarProperties {
            shgc: 0.4,
            winter_shgc: 0.4,
            u_factor_w_m2_k: 1.8,
            area_m2: 2.0,
            transmittance,
            winter_transmittance: transmittance,
            radiation_frac,
            glazing_curve: hares_physics::solar::GlazingCurve::from_u_shgc(1.8, 0.4),
            tilt_deg: 90.0,
            azimuth_deg: 180.0,
            overhang: None,
        };

        // 500 W/m² direct irradiance, no diffuse or reflected.
        let make_env = |aoi_rad: f64| -> EnvironmentState {
            EnvironmentState {
                ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
                zones: vec![ZoneState {
                    id: ZoneId(1),
                    temperature_c: zone_temp,
                    humidity_ratio: 0.008,
                    volume_m3: 200.0,
                }],
                weather: WeatherState {
                    outdoor_temp_c: outdoor_temp,
                    outdoor_humidity_ratio: 0.004,
                    wind_speed_m_s: 0.0,
                    wind_dir_deg: 0.0,
                    ground_temp_c: outdoor_temp,
                    sky_temp_c: outdoor_temp - 5.0,
                    pressure_kpa: 101.325,
                    solar_irradiance: vec![SurfaceIrradiance {
                        surface_id: window_surface_id,
                        direct_w_m2: 500.0,
                        diffuse_w_m2: 0.0,
                        reflected_w_m2: 0.0,
                        angle_of_incidence_rad: aoi_rad,
                    }],
                    outdoor_wet_bulb_c: 0.0,
                    outdoor_enthalpy_j_kg: 0.0,
                    ghi_w_m2: 0.0,
                    dni_w_m2: 0.0,
                    dhi_w_m2: 0.0,
                    solar_altitude_deg: 0.0,
                    solar_azimuth_deg: 180.0,
                    mains_temp_c: 15.0,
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
                unavailable_periods: hares_types::UnavailablePeriodState::default(),
                domains: hares_types::DomainSlots::default(),
                equipment_telemetry: std::collections::HashMap::new(),
                dst_offset_secs: 0,
                current_time: FixedOffset::east_opt(0)
                    .unwrap()
                    .with_ymd_and_hms(2026, 6, 21, 12, 0, 0)
                    .single()
                    .unwrap(),
                time_res: chrono::Duration::seconds(60),
                price_signal: Default::default(),
                electrical: Default::default(),
                equipment_core: Default::default(),
            }
        };

        let make_solver = |env: &EnvironmentState| -> ThermalSolver {
            let wiring = StateSpaceWiring {
                zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
                zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
                zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
                outdoor_temp_input_indices: vec![0],
                ground_temp_input_indices: vec![],
                ground_drivers: vec![],
                indoor_temp_input_indices: vec![],
                solar_input_indices: HashMap::from([(window_surface_id, 2usize)]),
                c_zone_j_k: HashMap::new(),
                node_capacitances: HashMap::new(),
                node_index: HashMap::new(),
            };
            let cfg = ThermalSolverConfig {
                soil_diffusivity_m2_per_day:
                    hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
                indoor_zone_id: ZoneId(1),
                window_properties: HashMap::from([(window_surface_id, win_props)]),
                window_zone_ids: HashMap::new(),
                window_ids_sorted: Vec::new(),
                exterior_surfaces: vec![],
                interior_lwr_zones: vec![],
                infiltration: vec![],
                ventilation_flow_m3_s: 0.0,
                ventilation: MechanicalVentilationParams::default(),
                natural_ventilation: Vec::new(),
                doorways: Vec::new(),
                multi_zone: false,
                supply_duct_leakage_m3_s: 0.0,
                return_duct_leakage_m3_s: 0.0,
                interior_solar_zones: Vec::new(),
                boundary_diagnostics: Vec::new(),
                film_coefficient_model: FilmCoefficientModel::default(),
                interior_convection_injections: Vec::new(),
                floor_buoyancy_surfaces: Vec::new(),
                interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
                ideal_capacity_degraded_threshold: 3,
                ground_domains: Vec::new(),
                ground_interfaces: Vec::new(),
            };
            let mut s =
                ThermalSolver::new(model.clone(), wiring.clone(), cfg, 60.0, env, zone_temp)
                    .unwrap();
            s.x[0] = zone_temp;
            s
        };

        let env_normal = make_env(5_f64.to_radians()); // near-normal, IAM ≈ 1
        let env_oblique = make_env(70_f64.to_radians()); // oblique, IAM substantially < 1

        let ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        let t_normal = make_solver(&env_normal)
            .resolve_new(&ports, &env_normal, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;

        let t_oblique = make_solver(&env_oblique)
            .resolve_new(&ports, &env_oblique, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;

        assert!(
            t_normal > t_oblique,
            "near-normal incidence must warm zone more than oblique: t_normal={t_normal:.5}, t_oblique={t_oblique:.5}"
        );

        // Compute the transmitted gain in each case and verify oblique < 95 % of normal.
        // gain = area * shgc * direct * iam; with identical irradiance the ratio is just iam.
        // The temperature delta above zone_temp is proportional to gain, so we compare deltas.
        let delta_normal = t_normal - zone_temp;
        let delta_oblique = t_oblique - zone_temp;
        assert!(
            delta_normal > 0.0,
            "near-normal gain must raise zone temperature: delta={delta_normal:.6}"
        );
        assert!(
            delta_oblique < delta_normal * 0.95,
            "oblique gain must be less than 95% of normal gain: delta_oblique={delta_oblique:.6}, delta_normal={delta_normal:.6}"
        );
    }

    /// A window whose SHGC is below its transmittance is a construction
    /// error naming the surface, not a per-step panic: SHGC decomposes into
    /// the transmitted share plus an absorbed share, so the pair is
    /// self-contradictory and the per-step assert that used to police it
    /// panicked on a physics path mid-run.
    #[test]
    fn window_shgc_below_transmittance_is_a_construction_error() {
        let zone_temp = 18.0_f64;
        let r = 2.0_f64;
        let c = 50_000.0_f64;
        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (r * c)]);
        let b_c = DMatrix::from_row_slice(1, 3, &[1.0 / (r * c), 1.0 / c, 1.0 / c]);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();

        let window_surface_id: u32 = 55;
        // SHGC 0.3 cannot decompose into transmittance 0.4 plus an absorbed share.
        let win_props = WindowSolarProperties {
            shgc: 0.3,
            winter_shgc: 0.3,
            u_factor_w_m2_k: 1.8,
            area_m2: 2.0,
            transmittance: 0.4,
            winter_transmittance: 0.4,
            radiation_frac: 0.2,
            glazing_curve: hares_physics::solar::GlazingCurve::from_u_shgc(1.8, 0.3),
            tilt_deg: 90.0,
            azimuth_deg: 180.0,
            overhang: None,
        };
        let env = EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: zone_temp,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: 5.0,
                outdoor_humidity_ratio: 0.004,
                wind_speed_m_s: 0.0,
                wind_dir_deg: 0.0,
                ground_temp_c: 5.0,
                sky_temp_c: 0.0,
                pressure_kpa: 101.325,
                solar_irradiance: vec![],
                outdoor_wet_bulb_c: 0.0,
                outdoor_enthalpy_j_kg: 0.0,
                ghi_w_m2: 0.0,
                dni_w_m2: 0.0,
                dhi_w_m2: 0.0,
                solar_altitude_deg: 0.0,
                solar_azimuth_deg: 180.0,
                mains_temp_c: 15.0,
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
            unavailable_periods: hares_types::UnavailablePeriodState::default(),
            domains: hares_types::DomainSlots::default(),
            equipment_telemetry: std::collections::HashMap::new(),
            dst_offset_secs: 0,
            current_time: FixedOffset::east_opt(0)
                .unwrap()
                .with_ymd_and_hms(2026, 6, 21, 12, 0, 0)
                .single()
                .unwrap(),
            time_res: chrono::Duration::seconds(60),
            price_signal: Default::default(),
            electrical: Default::default(),
            equipment_core: Default::default(),
        };
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::from([(window_surface_id, 2usize)]),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };
        let cfg = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            indoor_zone_id: ZoneId(1),
            window_properties: HashMap::from([(window_surface_id, win_props)]),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),
            exterior_surfaces: vec![],
            interior_lwr_zones: vec![],
            infiltration: vec![],
            ventilation_flow_m3_s: 0.0,
            ventilation: MechanicalVentilationParams::default(),
            natural_ventilation: Vec::new(),
            doorways: Vec::new(),
            multi_zone: false,
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            interior_solar_zones: Vec::new(),
            boundary_diagnostics: Vec::new(),
            film_coefficient_model: FilmCoefficientModel::default(),
            interior_convection_injections: Vec::new(),
            floor_buoyancy_surfaces: Vec::new(),
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            ideal_capacity_degraded_threshold: 3,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        };

        let err = ThermalSolver::new(model, wiring, cfg, 60.0, &env, zone_temp)
            .expect_err("a window whose SHGC is below its transmittance must fail at construction");
        let msg = err.to_string();
        assert!(
            msg.contains("55"),
            "the error must name the surface id: {msg}"
        );
        assert!(
            msg.contains("SHGC") && msg.contains("transmittance"),
            "the error must name the contradicted pair: {msg}"
        );
    }

    /// The reported "Window Transmitted Solar Gain" quantity is the
    /// through-glass flux only, excluding the inward-flowing share of the
    /// glass-absorbed solar: `through_glass = A·τ·POA` and
    /// `injected = through_glass + A·(SHGC − τ)·POA` per window. The
    /// through-glass value is what OCHRE reports under the same name
    /// (Envelope.py:1160: `transmitted_gain = solar_gain × transmittance`).
    ///
    /// The absorbed share `SHGC - τ` already carries the inward fraction, so
    /// two windows with identical SHGC and τ but different valid `N_i` inject
    /// identical solar. Multiplying by `N_i` a second time breaks both the
    /// closure and this invariance.
    #[test]
    fn window_transmitted_report_excludes_absorbed_inward_share() {
        use hares_physics::solar::{GlazingCurve, calculate_window_parameters, window_iam};

        let zone_temp = 18.0_f64;
        let outdoor_temp = 5.0_f64;
        let r = 2.0_f64;
        let c = 50_000.0_f64;
        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (r * c)]);
        let b_c = DMatrix::from_row_slice(1, 3, &[1.0 / (r * c), 1.0 / c, 1.0 / c]);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();

        let window_surface_id: u32 = 55;
        let shgc = 0.4_f64;
        let u = 1.8_f64;
        let area_m2 = 2.0_f64;
        let (transmittance, radiation_frac) = calculate_window_parameters(shgc, u, 0.01);

        let mut env = env_for_temp(zone_temp, outdoor_temp);
        env.weather.solar_irradiance = vec![SurfaceIrradiance {
            surface_id: window_surface_id,
            direct_w_m2: 500.0,
            diffuse_w_m2: 0.0,
            reflected_w_m2: 0.0,
            angle_of_incidence_rad: 5.0_f64.to_radians(),
        }];
        env.current_time = FixedOffset::east_opt(0)
            .unwrap()
            .with_ymd_and_hms(2026, 6, 21, 12, 0, 0)
            .single()
            .unwrap();

        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::from([(window_surface_id, 2usize)]),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };

        let make_solver = |radiation_frac: f64,
                           multi_zone: bool,
                           map_window: bool,
                           commit: bool|
         -> Result<ThermalSolver, ThermalSolverError> {
            let win_props = WindowSolarProperties {
                shgc,
                winter_shgc: shgc,
                u_factor_w_m2_k: u,
                area_m2,
                transmittance,
                winter_transmittance: transmittance,
                radiation_frac,
                glazing_curve: GlazingCurve::from_u_shgc(u, shgc),
                tilt_deg: 90.0,
                azimuth_deg: 180.0,
                overhang: None,
            };
            let cfg = ThermalSolverConfig {
                soil_diffusivity_m2_per_day:
                    hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
                indoor_zone_id: ZoneId(1),
                window_properties: HashMap::from([(window_surface_id, win_props)]),
                window_zone_ids: if map_window {
                    HashMap::from([(window_surface_id, ZoneId(1))])
                } else {
                    HashMap::new()
                },
                window_ids_sorted: Vec::new(),
                exterior_surfaces: vec![],
                interior_lwr_zones: vec![],
                infiltration: vec![],
                ventilation_flow_m3_s: 0.0,
                ventilation: MechanicalVentilationParams::default(),
                natural_ventilation: Vec::new(),
                doorways: Vec::new(),
                multi_zone,
                supply_duct_leakage_m3_s: 0.0,
                return_duct_leakage_m3_s: 0.0,
                interior_solar_zones: Vec::new(),
                boundary_diagnostics: Vec::new(),
                film_coefficient_model: FilmCoefficientModel::default(),
                interior_convection_injections: Vec::new(),
                floor_buoyancy_surfaces: Vec::new(),
                interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
                ideal_capacity_degraded_threshold: 3,
                ground_domains: Vec::new(),
                ground_interfaces: Vec::new(),
            };
            let mut solver =
                ThermalSolver::new(model.clone(), wiring.clone(), cfg, 60.0, &env, zone_temp)?;
            solver.x[0] = zone_temp;
            let ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                ..Default::default()
            };
            if commit {
                solver
                    .resolve_new(&ports, &env, Duration::from_secs(60))
                    .unwrap();
            } else {
                solver.prepare_inputs(&ports, &env).unwrap();
            }
            Ok(solver)
        };

        let iam = window_iam(5.0_f64.to_radians(), GlazingCurve::from_u_shgc(u, shgc));
        let poa_beam = 500.0 * iam;
        let expected_through_glass = area_m2 * transmittance * poa_beam;
        let expected_absorbed = area_m2 * (shgc - transmittance) * poa_beam;
        let expected_injected = expected_through_glass + expected_absorbed;
        // The closure is exact: transmitted plus inward absorbed equals the full
        // `area · SHGC · POA` gain.
        assert!(
            (expected_injected - area_m2 * shgc * poa_beam).abs() < 1e-9,
            "transmitted + absorbed {expected_injected} != area·SHGC·POA {}",
            area_m2 * shgc * poa_beam
        );

        for n_i in [radiation_frac, 0.2, 0.5, 0.9, 1.0] {
            let solver = make_solver(n_i, false, true, false).unwrap();
            let gains = solver.component_gains();
            assert!(
                (gains.window_through_glass_w - expected_through_glass).abs() < 1e-9,
                "N_i={n_i}: through-glass {} != area·τ·POA {}",
                gains.window_through_glass_w,
                expected_through_glass
            );
            assert!(
                (gains.window_solar_w - expected_injected).abs() < 1e-9,
                "N_i={n_i}: injected {} != through-glass + absorbed-inward {}",
                gains.window_solar_w,
                expected_injected
            );
            let zone_gains = &gains.by_zone[0].1;
            assert!(
                (zone_gains.window_solar_w - expected_through_glass).abs() < 1e-9,
                "N_i={n_i}: per-zone transmitted solar {} != area*tau*POA {}",
                zone_gains.window_solar_w,
                expected_through_glass
            );
            assert!(
                gains.window_solar_w > gains.window_through_glass_w,
                "N_i={n_i}: the absorbed-inward share must be part of the injection total only"
            );
        }

        let err = make_solver(radiation_frac, true, false, true)
            .expect_err("a multi-zone window needs an owning zone for per-zone solar totals");
        assert!(
            err.to_string().contains("55") && err.to_string().contains("window_zone_ids"),
            "the refusal names the unmapped window and configuration field: {err}"
        );
    }

    /// Iterative LWR solver with rad_frac produces a different zone temperature
    /// than the simple node-temp-only approach, and exterior_surface_temps is updated.
    #[test]
    fn iterative_lwr_updates_surface_state_and_differs_from_simple() {
        let zone_temp = 25.0;
        let outdoor_temp = 10.0;

        // Build a simple 1R1C model: zone ←→ outdoor.
        // Input columns: [0]=outdoor, [1]=LWR injection, [2]=zone sensible
        let a_c = nalgebra::DMatrix::from_element(1, 1, -0.01);
        let b_c = nalgebra::DMatrix::from_row_slice(1, 3, &[0.01, 0.0, 0.001]);
        let mapping = crate::state_space::OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: Vec::new(),
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();

        let env = {
            let mut e = env_for_temp(zone_temp, outdoor_temp);
            e.weather.sky_temp_c = -20.0;
            e.weather.ground_temp_c = 5.0;
            e
        };

        let make_solver =
            |rad_frac: f64, rad_res_k_w: f64, env: &EnvironmentState| -> ThermalSolver {
                let exterior_surfaces = vec![ExteriorSurfaceInfo {
                    surface_id: 0,
                    state_index: 0,
                    input_index: 1,
                    area_m2: 20.0,
                    emissivity: 0.90,
                    tilt_deg: 0.0, // horizontal roof: SVF=1, maximum sky exposure
                    azimuth_deg: 180.0,
                    rad_frac,
                    rad_res_k_w,
                    local_wind_factor: 1.0,
                    roughness_factor: 1.67,
                    baseline_conductance_w_k: 0.0,
                    absorptance: SOLAR_ABSORPTANCE_DEFAULT,
                    boundary_category: None,
                    u_factor_w_m2_k: 0.0,
                    h_out_w_m2_k: 0.0,
                    sky_dome_factor: 1.0,
                }];
                let wiring = StateSpaceWiring {
                    zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
                    zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
                    zone_sensible_input_indices: HashMap::from([(ZoneId(1), 2)]),
                    outdoor_temp_input_indices: vec![0],
                    ground_temp_input_indices: vec![],
                    ground_drivers: vec![],
                    indoor_temp_input_indices: vec![],
                    solar_input_indices: HashMap::new(),
                    c_zone_j_k: HashMap::new(),
                    node_capacitances: HashMap::new(),
                    node_index: HashMap::new(),
                };
                let cfg = ThermalSolverConfig {
                    soil_diffusivity_m2_per_day:
                        hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
                    indoor_zone_id: ZoneId(1),
                    window_properties: HashMap::new(),
                    window_zone_ids: HashMap::new(),
                    window_ids_sorted: Vec::new(),

                    exterior_surfaces,
                    interior_lwr_zones: vec![],
                    infiltration: vec![],
                    ventilation_flow_m3_s: 0.0,
                    ventilation: MechanicalVentilationParams::default(),
                    natural_ventilation: Vec::new(),
                    doorways: Vec::new(),
                    multi_zone: false,
                    supply_duct_leakage_m3_s: 0.0,
                    return_duct_leakage_m3_s: 0.0,
                    interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
                    interior_solar_zones: Vec::new(),
                    boundary_diagnostics: Vec::new(),
                    film_coefficient_model: FilmCoefficientModel::default(),
                    interior_convection_injections: Vec::new(),
                    floor_buoyancy_surfaces: Vec::new(),
                    ideal_capacity_degraded_threshold: 3,
                    ground_domains: Vec::new(),
                    ground_interfaces: Vec::new(),
                };
                let mut s =
                    ThermalSolver::new(model.clone(), wiring.clone(), cfg, 60.0, env, zone_temp)
                        .unwrap();
                s.x[0] = zone_temp;
                s
            };

        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        // rad_frac > 0: iterative solver estimates true surface temp
        let mut solver = make_solver(0.375, 0.0015, &env);
        let initial_t_prev = solver.exterior_surface_temps[0];
        let _ = solver.resolve_new(&ports, &env, Duration::from_secs(60));
        let updated_t_prev = solver.exterior_surface_temps[0];

        // exterior_surface_temps must be updated from its initial value (outdoor temp)
        assert!(
            (updated_t_prev - initial_t_prev).abs() > 0.01,
            "exterior_surface_temps should be updated by iteration: initial={initial_t_prev:.4}, after={updated_t_prev:.4}"
        );

        // Converged surface temp should be physically reasonable
        assert!(
            updated_t_prev > outdoor_temp - 30.0 && updated_t_prev < zone_temp + 30.0,
            "converged surface temp={updated_t_prev:.2} out of physical range"
        );
    }

    /// Converged surface temperature should be between outdoor temp and node temp.
    #[test]
    fn iterative_lwr_surface_temp_is_bounded() {
        use crate::longwave_radiation::{CELSIUS_TO_KELVIN, STEFAN_BOLTZMANN, sky_view_factor};

        let t_node = 25.0;
        let t_ext = 10.0;
        let t_sky = -20.0;
        let area = 20.0;
        let emissivity = 0.90;
        let rad_frac = 0.375;
        let rad_res_k_w = 0.0015; // R_film / area

        let e_factor = emissivity * STEFAN_BOLTZMANN * area;
        let f_sky = sky_view_factor(0.0); // horizontal roof
        let f_gnd = 1.0 - f_sky;
        let beta = beta_factor(0.0);

        let t_sky_k4 = (t_sky + CELSIUS_TO_KELVIN).powi(4);
        let t_ext_k4 = (t_ext + CELSIUS_TO_KELVIN).powi(4);
        let h_lwr_inj =
            e_factor * ((f_gnd + (1.0 - beta) * f_sky) * t_ext_k4 + beta * f_sky * t_sky_k4);

        let t_surf_init = rad_frac * t_node + (1.0 - rad_frac) * t_ext;

        let mut t_surf = t_ext; // init like OCHRE
        let mut t_prev = t_ext;

        for _ in 0..20 {
            let lwr = h_lwr_inj - e_factor * (t_surf + CELSIUS_TO_KELVIN).powi(4);
            let t_new = t_surf_init + lwr * rad_res_k_w;
            let t_new = t_new.clamp(t_surf - 2.0, t_surf + 2.0);
            let t_next = t_surf + 0.5 * (t_new - t_surf) + 0.1 * (t_surf - t_prev);
            t_prev = t_surf;
            t_surf = t_next;
            if (t_surf - t_prev).abs() < 0.01 {
                break;
            }
        }

        // Surface temp should be between outdoor and node temp, and below t_surf_init
        // because LWR cools the surface.
        assert!(
            t_surf > t_ext - 10.0 && t_surf < t_node + 10.0,
            "converged surface temp {t_surf:.2} should be near [{t_ext}, {t_node}]"
        );
        assert!(
            t_surf < t_surf_init,
            "LWR should cool surface below no-radiation init: \
             t_surf={t_surf:.4}, t_surf_init={t_surf_init:.4}"
        );
    }

    #[test]
    fn iterative_lwr_nan_sky_collapses_to_air_temp() {
        use crate::longwave_radiation::{CELSIUS_TO_KELVIN, STEFAN_BOLTZMANN, sky_view_factor};

        let t_node = 25.0;
        let t_ext = 10.0;
        let area = 20.0;
        let emissivity = 0.90;
        let rad_frac = 0.375;
        let rad_res_k_w = 0.0015;

        let e_factor = emissivity * STEFAN_BOLTZMANN * area;
        let t_ext_k4 = (t_ext + CELSIUS_TO_KELVIN).powi(4);

        // NaN sky → h_lwr_inj collapses to e_factor * T_air⁴ (all terms use air temp)
        let h_lwr_inj_nan = e_factor * t_ext_k4;

        // Valid sky at air temp → should produce the same h_lwr_inj via 4-component formula
        let f_sky = sky_view_factor(45.0); // non-trivial tilt to exercise β
        let f_gnd = 1.0 - f_sky;
        let beta = beta_factor(45.0);
        let h_lwr_inj_air =
            e_factor * ((f_gnd + (1.0 - beta) * f_sky) * t_ext_k4 + beta * f_sky * t_ext_k4);

        // Both must equal e_factor * T_air⁴ since sky = air
        assert!(
            (h_lwr_inj_nan - h_lwr_inj_air).abs() < 1e-6,
            "NaN sky path ({h_lwr_inj_nan:.6}) must match sky=air path ({h_lwr_inj_air:.6})"
        );

        // Run the iterative loop for both and confirm converged temps match
        let run_loop = |h_lwr_inj: f64| -> f64 {
            let t_surf_init = rad_frac * t_node + (1.0 - rad_frac) * t_ext;
            let mut t_surf = t_ext;
            let mut t_prev = t_ext;
            for _ in 0..20 {
                let lwr = h_lwr_inj - e_factor * (t_surf + CELSIUS_TO_KELVIN).powi(4);
                let t_new = t_surf_init + lwr * rad_res_k_w;
                let t_new = t_new.clamp(t_surf - 2.0, t_surf + 2.0);
                let t_next = t_surf + 0.5 * (t_new - t_surf) + 0.1 * (t_surf - t_prev);
                t_prev = t_surf;
                t_surf = t_next;
                if (t_surf - t_prev).abs() < 0.01 {
                    break;
                }
            }
            t_surf
        };

        let t_surf_nan = run_loop(h_lwr_inj_nan);
        let t_surf_air = run_loop(h_lwr_inj_air);
        assert!(
            (t_surf_nan - t_surf_air).abs() < 0.01,
            "NaN sky converged temp ({t_surf_nan:.4}) must match \
             sky=air converged temp ({t_surf_air:.4})"
        );
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Interior surface temperature interpolation (radiation_frac)
    // ─────────────────────────────────────────────────────────────────────────

    #[test]
    fn radiation_frac_interpolates_surface_temp() {
        // Lightweight wall: node at 30 °C, zone at 22 °C, radiation_frac = 0.6
        // True surface temp = 0.6 × 30 + 0.4 × 22 = 26.8 °C
        let t_node = 30.0_f64;
        let t_zone = 22.0_f64;
        let rad_frac = 0.6_f64;
        let t_surf = rad_frac * t_node + (1.0 - rad_frac) * t_zone;
        assert!(
            (t_surf - 26.8).abs() < 1e-10,
            "interpolated surface temp should be 26.8, got {t_surf}"
        );
    }

    #[test]
    fn radiation_frac_one_returns_node_temp() {
        let t_node = 35.0_f64;
        let t_zone = 20.0_f64;
        let t_surf = 1.0 * t_node + (1.0 - 1.0) * t_zone;
        assert!(
            (t_surf - t_node).abs() < 1e-10,
            "radiation_frac=1.0 should yield node temp"
        );
    }

    #[test]
    fn radiation_frac_zero_returns_zone_temp() {
        let t_node = 35.0_f64;
        let t_zone = 20.0_f64;
        let t_surf = 0.0 * t_node + (1.0 - 0.0) * t_zone;
        assert!(
            (t_surf - t_zone).abs() < 1e-10,
            "radiation_frac=0.0 should yield zone temp"
        );
    }

    #[test]
    fn radiation_frac_correction_magnitude_for_lightweight_boundary() {
        // Lightweight wall: R_film = 0.325 m²K/W (convection-only), R_material = 0.05 m²K/W
        // radiation_frac = 0.325 / (0.325 + 0.05) ≈ 0.867
        // Node at 35 °C, zone at 20 °C → true surface ≈ 33.0 °C (2.0 °C correction)
        let r_film = 0.325_f64;
        let r_material = 0.05_f64;
        let rad_frac = r_film / (r_film + r_material);
        let t_node = 35.0_f64;
        let t_zone = 20.0_f64;
        let t_surf = rad_frac * t_node + (1.0 - rad_frac) * t_zone;
        let correction = (t_node - t_surf).abs();

        assert!(
            correction > 1.0,
            "lightweight boundary correction should be > 1 °C, got {correction:.3}"
        );
        assert!(
            t_surf > t_zone && t_surf < t_node,
            "surface temp {t_surf:.3} should be between zone {t_zone} and node {t_node}"
        );
    }

    #[test]
    fn interior_lwr_with_radiation_frac_conserves_energy() {
        // Two surfaces with different radiation_frac values: the LWR exchange
        // using interpolated surface temps must still conserve energy.
        use crate::longwave_radiation::{InteriorSurface, interior_longwave_linearised_w};

        let t_zone = 22.0;
        let infos = [
            InteriorSurfaceInfo {
                state_index: 0,
                input_index: 0,
                area_m2: 40.0,
                azimuth_deg: 0.0,
                tilt_deg: 90.0,
                emissivity: 0.90,
                radiation_frac: 0.7, // lightweight wall
                rad_res_k_w: 0.003,
                solar_absorptance: 0.5,
                is_floor: false,
                driving_temp: None,
            },
            InteriorSurfaceInfo {
                state_index: 1,
                input_index: 1,
                area_m2: 40.0,
                azimuth_deg: 0.0,
                tilt_deg: 180.0,
                emissivity: 0.90,
                radiation_frac: 1.0, // massive floor (node ≈ surface)
                rad_res_k_w: 0.003,
                solar_absorptance: 0.6,
                is_floor: true,
                driving_temp: None,
            },
            InteriorSurfaceInfo {
                state_index: 2,
                input_index: 2,
                area_m2: 60.0,
                azimuth_deg: 0.0,
                tilt_deg: 90.0,
                emissivity: 0.90,
                radiation_frac: 0.85,
                rad_res_k_w: 0.003,
                solar_absorptance: 0.5,
                is_floor: false,
                driving_temp: None,
            },
        ];
        let t_nodes = [28.0, 19.0, 24.0];

        let surfaces: Vec<InteriorSurface> = infos
            .iter()
            .map(|s| InteriorSurface {
                area_m2: s.area_m2,
                emissivity: s.emissivity,
            })
            .collect();
        let t_surfaces: Vec<f64> = infos
            .iter()
            .zip(t_nodes.iter())
            .map(|(s, &t_node)| s.radiation_frac * t_node + (1.0 - s.radiation_frac) * t_zone)
            .collect();

        let net = interior_longwave_linearised_w(&surfaces, &t_surfaces, t_zone);
        let total: f64 = net.iter().sum();
        assert!(
            total.abs() < 1e-8,
            "LWR with radiation_frac must conserve energy: sum={total:.10} W"
        );
    }

    #[test]
    fn interior_lwr_iteration_updates_fluxes_from_one_pass_baseline() {
        let env = env_for_temp(22.0, 10.0);

        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (2.0 * 50_000.0)]);
        let b_c = DMatrix::from_row_slice(1, 3, &[1.0 / (2.0 * 50_000.0), 1.0 / 50_000.0, 0.0]);
        let mapping = crate::state_space::OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 300.0, &mapping).unwrap();

        let mut lwr_zone = InteriorLwrZoneConfig {
            zone_id: ZoneId(1),
            surfaces: vec![
                InteriorSurfaceInfo {
                    state_index: 0,
                    input_index: 1,
                    area_m2: 25.0,
                    azimuth_deg: 0.0,
                    tilt_deg: 90.0,
                    emissivity: 0.9,
                    radiation_frac: 1.0,
                    rad_res_k_w: 0.02,
                    solar_absorptance: 0.5,
                    is_floor: false,
                    driving_temp: None,
                },
                InteriorSurfaceInfo {
                    state_index: 0,
                    input_index: 2,
                    area_m2: 25.0,
                    azimuth_deg: 0.0,
                    tilt_deg: 90.0,
                    emissivity: 0.84,
                    radiation_frac: 0.36,
                    rad_res_k_w: 0.020,
                    solar_absorptance: 0.0,
                    is_floor: false,
                    driving_temp: Some(DrivingTemp::Outdoor),
                },
            ],
            scriptf: None,
        };
        lwr_zone.compute_scriptf();

        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 2)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };
        let config = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            indoor_zone_id: ZoneId(1),
            window_properties: HashMap::new(),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),
            exterior_surfaces: vec![],
            interior_lwr_zones: vec![lwr_zone.clone()],
            infiltration: vec![],
            ventilation_flow_m3_s: 0.0,
            ventilation: MechanicalVentilationParams::default(),
            natural_ventilation: Vec::new(),
            doorways: Vec::new(),
            multi_zone: false,
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            interior_solar_zones: Vec::new(),
            boundary_diagnostics: Vec::new(),
            film_coefficient_model: FilmCoefficientModel::default(),
            interior_convection_injections: Vec::new(),
            floor_buoyancy_surfaces: Vec::new(),
            ideal_capacity_degraded_threshold: 3,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        };
        let mut solver = ThermalSolver::new(model, wiring, config, 300.0, &env, 22.0).unwrap();
        solver.x[0] = 30.0;

        let base_t = vec![30.0, env.weather.outdoor_temp_c];
        let mut one_pass_flux: Vec<f64> = Vec::new();
        lwr_zone
            .scriptf
            .as_ref()
            .expect("scriptf")
            .net_flux_w_into(&base_t, &mut one_pass_flux);

        let mut u = DVector::zeros(solver.model.input_dim());
        solver.apply_interior_longwave_inputs(&mut u, &env).unwrap();

        let iter_flux_1 = u[1];
        let iter_flux_2 = u[2];
        assert!(
            (iter_flux_1 - one_pass_flux[0]).abs() > 1e-9
                || (iter_flux_2 - one_pass_flux[1]).abs() > 1e-9,
            "interior LWR iteration should perturb one-pass fluxes when rad_res_k_w > 0"
        );
    }

    fn solver_with_ventilation(
        env: &EnvironmentState,
        vent: MechanicalVentilationParams,
        vent_flow_m3_s: f64,
    ) -> ThermalSolver {
        let r = 2.0;
        let c = 50_000.0;
        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (r * c)]);
        let b_c = DMatrix::from_row_slice(1, 2, &[1.0 / (r * c), 1.0 / c]);
        let mapping = crate::state_space::OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };
        let config = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            indoor_zone_id: ZoneId(1),
            window_properties: HashMap::new(),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),
            exterior_surfaces: vec![],
            interior_lwr_zones: vec![],
            infiltration: vec![],
            ventilation_flow_m3_s: vent_flow_m3_s,
            ventilation: vent,
            natural_ventilation: Vec::new(),
            doorways: Vec::new(),
            multi_zone: false,
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            interior_solar_zones: Vec::new(),
            boundary_diagnostics: Vec::new(),
            film_coefficient_model: FilmCoefficientModel::default(),
            interior_convection_injections: Vec::new(),
            floor_buoyancy_surfaces: Vec::new(),
            ideal_capacity_degraded_threshold: 3,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        };
        let mut solver =
            ThermalSolver::new(model, wiring, config, 60.0, env, env.zones[0].temperature_c)
                .unwrap();
        solver.x[0] = env.zones[0].temperature_c;
        solver
    }

    /// The prepared duct context carries the live fan-off infiltration and the
    /// directional mechanical supply/exhaust baseline for every direction,
    /// including the raw-parameter `Unknown` fallback whose flows stay zero.
    #[test]
    fn prepared_duct_context_carries_live_infiltration_and_direction() {
        use hares_physics::duct_model::MechanicalVentilationDirection as Direction;

        let env = env_for_temp(22.0, 0.0);
        let ports = PortSlots::default();
        let flow_m3_s = 0.05;
        let cases = [
            (Direction::Balanced, true, flow_m3_s, flow_m3_s),
            (Direction::Supply, false, flow_m3_s, 0.0),
            (Direction::Exhaust, false, 0.0, flow_m3_s),
            (Direction::Unknown, false, 0.0, 0.0),
        ];
        for (direction, balanced, supply, exhaust) in cases {
            let mut solver = solver_with_ventilation(
                &env,
                MechanicalVentilationParams {
                    balanced,
                    mechanical_direction: direction,
                    ..Default::default()
                },
                flow_m3_s,
            );
            solver.config.infiltration = vec![(ZoneId(1), InfiltrationMethod::Ach { ach: 0.5 })];
            solver
                .prepare_inputs_with_control(&ports, &env, AirflowControl::default())
                .unwrap();
            let context = solver.last_prepared_duct_step_context();
            let expected_raw_inf = 0.5 * 200.0 / 3600.0;
            assert_eq!(context.mechanical_direction, direction);
            assert!(
                (context.raw_infiltration_m3_s - expected_raw_inf).abs() < 1e-12,
                "{direction:?}: raw infiltration {} must equal {expected_raw_inf}",
                context.raw_infiltration_m3_s
            );
            assert_eq!(context.mechanical_supply_m3_s, supply);
            assert_eq!(context.mechanical_exhaust_m3_s, exhaust);
        }
    }

    /// Refreshing the equipment-facing duct flow leaves the legacy prepare
    /// inputs bitwise unchanged, including the configured ventilation load.
    #[test]
    fn duct_flow_preview_does_not_change_legacy_prepare_inputs() {
        let env = env_for_temp(22.0, 0.0);
        let ports = PortSlots::default();
        let ventilation = MechanicalVentilationParams {
            balanced: true,
            mechanical_direction:
                hares_physics::duct_model::MechanicalVentilationDirection::Balanced,
            ..Default::default()
        };
        let mut baseline = solver_with_ventilation(&env, ventilation.clone(), 0.05);
        let mut refreshed = solver_with_ventilation(&env, ventilation, 0.05);
        baseline
            .prepare_inputs_with_control(&ports, &env, AirflowControl::default())
            .unwrap();
        refreshed
            .prepare_inputs_with_control_and_duct_flow(
                &ports,
                &env,
                AirflowControl::default(),
                Some(0.0),
            )
            .unwrap();

        let baseline_capacity = baseline.solve_ideal_capacity_for_target(ZoneId(1), 20.0);
        let refreshed_capacity = refreshed.solve_ideal_capacity_for_target(ZoneId(1), 20.0);
        assert_eq!(refreshed_capacity.to_bits(), baseline_capacity.to_bits());
        assert_eq!(refreshed.config().ventilation_flow_m3_s, 0.05);
        assert_eq!(refreshed.component_gains().forced_vent_m3_s, 0.05);
        let context = refreshed.last_prepared_duct_step_context();
        assert_eq!(context.mechanical_supply_m3_s, 0.0);
        assert_eq!(context.mechanical_exhaust_m3_s, 0.0);
    }

    /// A configured flow schedule remains more specific than the constant
    /// equipment preview, matching the legacy ventilation-flow propagation.
    #[test]
    fn scheduled_flow_remains_authoritative_over_duct_preview() {
        let mut env = env_for_temp(22.0, 0.0);
        let scheduled_flow_m3_s = 0.07;
        env.domains.schedule.payload_mut().push(scheduled_flow_m3_s);
        let ports = PortSlots::default();
        let mut solver = flow_variant_solver(&env, &[scheduled_flow_m3_s]);
        solver.config.ventilation.balanced = true;
        solver.config.ventilation.mechanical_direction =
            hares_physics::duct_model::MechanicalVentilationDirection::Balanced;

        solver
            .prepare_inputs_with_control_and_duct_flow(
                &ports,
                &env,
                AirflowControl::default(),
                Some(0.0),
            )
            .unwrap();

        let context = solver.last_prepared_duct_step_context();
        assert_eq!(context.mechanical_supply_m3_s, scheduled_flow_m3_s);
        assert_eq!(context.mechanical_exhaust_m3_s, scheduled_flow_m3_s);
    }

    /// The context is recomputed from each prepare's solved airflow: a changed
    /// zone volume changes the fan-off infiltration, and a scheduled
    /// mechanical flow replaces the constant baseline on the same prepare.
    #[test]
    fn prepared_duct_context_tracks_live_infiltration_and_scheduled_flow() {
        use hares_physics::duct_model::MechanicalVentilationDirection as Direction;

        let mut env = env_for_temp(22.0, 0.0);
        let scheduled_flow_m3_s = 0.07;
        env.domains.schedule.payload_mut().push(scheduled_flow_m3_s);
        let ports = PortSlots::default();
        let mut solver = flow_variant_solver(&env, &[scheduled_flow_m3_s]);
        solver.config.ventilation.balanced = true;
        solver.config.ventilation.mechanical_direction = Direction::Balanced;
        solver.config.infiltration = vec![(ZoneId(1), InfiltrationMethod::Ach { ach: 0.5 })];

        solver
            .prepare_inputs_with_control(&ports, &env, AirflowControl::default())
            .unwrap();
        let first = solver.last_prepared_duct_step_context();
        let first_coupling_raw = solver.infiltration_buf[0].raw_inf_m3_s;
        assert_eq!(first.raw_infiltration_m3_s, first_coupling_raw);
        assert_eq!(first.mechanical_supply_m3_s, scheduled_flow_m3_s);
        assert_eq!(first.mechanical_exhaust_m3_s, scheduled_flow_m3_s);

        env.zones[0].volume_m3 = 400.0;
        solver
            .prepare_inputs_with_control(&ports, &env, AirflowControl::default())
            .unwrap();
        let second = solver.last_prepared_duct_step_context();
        assert_eq!(
            second.raw_infiltration_m3_s,
            solver.infiltration_buf[0].raw_inf_m3_s
        );
        assert!(
            (second.raw_infiltration_m3_s - 2.0 * first.raw_infiltration_m3_s).abs() < 1e-12,
            "doubling the zone volume must double the live infiltration flow"
        );
        assert_eq!(second.mechanical_supply_m3_s, scheduled_flow_m3_s);
        assert_eq!(second.mechanical_exhaust_m3_s, scheduled_flow_m3_s);
    }

    fn natural_ventilation_preview_solver(env: &EnvironmentState) -> ThermalSolver {
        let mut nv = NaturalVentilationConfig::from_window_area(12.0);
        nv.close_on_hvac = false;
        nv.policy = NaturalVentilationPolicy::ForcedOpen {
            max_outdoor_humidity_ratio: None,
            min_outdoor_temp_c: None,
            max_outdoor_temp_c: None,
        };
        let mut solver = env_cache_solver_with_boundary_diagnostics(env, Vec::new(), Some(nv));
        solver.config.infiltration = vec![(ZoneId(1), InfiltrationMethod::Ach { ach: 0.5 })];
        solver.config.supply_duct_leakage_m3_s = 0.01;
        solver.config.return_duct_leakage_m3_s = 0.01;
        solver
    }

    fn natural_vent_floor_buoyancy_solver(env: &EnvironmentState) -> ThermalSolver {
        use hares_physics::duct_model::MechanicalVentilationDirection as Direction;

        let mut nv = NaturalVentilationConfig::from_window_area(12.0);
        nv.policy = NaturalVentilationPolicy::ForcedOpen {
            max_outdoor_humidity_ratio: None,
            min_outdoor_temp_c: None,
            max_outdoor_temp_c: None,
        };
        let config = ThermalSolverConfig {
            infiltration: vec![(ZoneId(1), InfiltrationMethod::Ach { ach: 0.5 })],
            ventilation_flow_m3_s: 0.05,
            ventilation: MechanicalVentilationParams {
                balanced: true,
                mechanical_direction: Direction::Balanced,
                ..MechanicalVentilationParams::default()
            },
            natural_ventilation: vec![(ZoneId(1), nv)],
            supply_duct_leakage_m3_s: 0.01,
            return_duct_leakage_m3_s: 0.01,
            floor_buoyancy_surfaces: vec![discrete_floor_surface()],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let mut solver = ThermalSolver::new(
            discrete_floor_model(),
            discrete_floor_wiring(),
            config,
            60.0,
            env,
            env.zones[0].temperature_c,
        )
        .unwrap();
        solver.x = DVector::from_vec(vec![env.zones[0].temperature_c, 20.0]);
        solver
    }

    fn assert_duct_context_bits_eq(
        actual: hares_physics::duct_model::DuctStepContext,
        expected: hares_physics::duct_model::DuctStepContext,
        label: &str,
    ) {
        assert_eq!(
            actual.mechanical_direction, expected.mechanical_direction,
            "{label}: direction"
        );
        assert_eq!(
            actual.raw_infiltration_m3_s.to_bits(),
            expected.raw_infiltration_m3_s.to_bits(),
            "{label}: raw infiltration"
        );
        assert_eq!(
            actual.mechanical_supply_m3_s.to_bits(),
            expected.mechanical_supply_m3_s.to_bits(),
            "{label}: mechanical supply"
        );
        assert_eq!(
            actual.mechanical_exhaust_m3_s.to_bits(),
            expected.mechanical_exhaust_m3_s.to_bits(),
            "{label}: mechanical exhaust"
        );
    }

    fn assert_domain_update_bits_eq(actual: &DomainUpdate, expected: &DomainUpdate) {
        assert_eq!(actual.domain_id, expected.domain_id);
        assert_eq!(
            actual.zone_temperatures_c.len(),
            expected.zone_temperatures_c.len()
        );
        for ((actual_zone, actual_temp), (expected_zone, expected_temp)) in actual
            .zone_temperatures_c
            .iter()
            .zip(&expected.zone_temperatures_c)
        {
            assert_eq!(actual_zone, expected_zone);
            assert_eq!(actual_temp.to_bits(), expected_temp.to_bits());
        }
        match (&actual.custom_payload, &expected.custom_payload) {
            (Some(actual_payload), Some(expected_payload)) => {
                assert_eq!(actual_payload.len(), expected_payload.len());
                for (actual_value, expected_value) in actual_payload.iter().zip(expected_payload) {
                    assert_eq!(actual_value.to_bits(), expected_value.to_bits());
                }
            }
            (None, None) => {}
            other => panic!("custom payload shape differs: {other:?}"),
        }
        assert_eq!(actual.interzone_exchanges, expected.interzone_exchanges);
    }

    /// The lightweight preview context matches the open full prepare's
    /// context bit for bit across ventilation directions, the ASHRAE 152
    /// duct-leakage adjustment, and scheduled-flow override rules.
    #[test]
    fn preview_duct_context_matches_open_prepare_context() {
        use hares_physics::duct_model::MechanicalVentilationDirection as Direction;

        let env = env_for_temp(22.0, 0.0);
        let open = AirflowControl::default();
        let hvac_ports = PortSlots {
            thermal: vec![{
                let mut accumulator = ThermalAccumulator::new(ZoneId(1));
                accumulator.add(200.0, 0.0, 0.0, ThermalCategory::HvacHeating);
                accumulator
            }],
            ..Default::default()
        };
        let cases = [
            (Direction::Balanced, true, PortSlots::default()),
            (Direction::Supply, false, hvac_ports.clone()),
            (Direction::Exhaust, false, PortSlots::default()),
            (Direction::Unknown, false, hvac_ports),
        ];
        for (direction, balanced, ports) in cases {
            let mut prepared = natural_ventilation_preview_solver(&env);
            let mut previewed = natural_ventilation_preview_solver(&env);
            for solver in [&mut prepared, &mut previewed] {
                solver.config.ventilation.balanced = balanced;
                solver.config.ventilation.mechanical_direction = direction;
                solver.config.ventilation_flow_m3_s = 0.05;
            }
            let duct_flow_m3_s = Some(0.02);
            prepared
                .prepare_inputs_with_control_and_duct_flow(&ports, &env, open, duct_flow_m3_s)
                .unwrap();
            let preview = previewed
                .preview_duct_step_context(&ports, &env, duct_flow_m3_s)
                .unwrap();
            assert_duct_context_bits_eq(
                preview,
                prepared.last_prepared_duct_step_context(),
                &format!("{direction:?} balanced={balanced}"),
            );
            assert!(
                prepared.last_prepared_natural_vent_flow_m3_s() > 0.0,
                "{direction:?}: the open prepare must run the AFN solve"
            );
        }

        // A declared flow schedule stays authoritative over the equipment flow
        // preview; a per-zone schedule supplies the baseline when no equipment
        // flow overrides it.
        let mut env = env_for_temp(22.0, 0.0);
        let scheduled_flow_m3_s = 0.07;
        env.domains.schedule.payload_mut().push(scheduled_flow_m3_s);
        let mut prepared = flow_variant_solver(&env, &[scheduled_flow_m3_s]);
        let mut previewed = flow_variant_solver(&env, &[scheduled_flow_m3_s]);
        for solver in [&mut prepared, &mut previewed] {
            solver.config.ventilation.balanced = true;
            solver.config.ventilation.mechanical_direction = Direction::Balanced;
        }
        let ports = PortSlots::default();
        prepared
            .prepare_inputs_with_control_and_duct_flow(&ports, &env, open, Some(0.0))
            .unwrap();
        let preview = previewed
            .preview_duct_step_context(&ports, &env, Some(0.0))
            .unwrap();
        let prepared_context = prepared.last_prepared_duct_step_context();
        assert_eq!(prepared_context.mechanical_supply_m3_s, scheduled_flow_m3_s);
        assert_duct_context_bits_eq(preview, prepared_context, "scheduled column");

        let mut prepared = natural_ventilation_preview_solver(&env);
        let mut previewed = natural_ventilation_preview_solver(&env);
        for solver in [&mut prepared, &mut previewed] {
            solver.config.ventilation.balanced = true;
            solver.config.ventilation.mechanical_direction = Direction::Balanced;
            solver
                .config
                .ventilation
                .zone_flow_schedule_cols
                .push((ZoneId(1), 0));
        }
        prepared
            .prepare_inputs_with_control_and_duct_flow(&ports, &env, open, None)
            .unwrap();
        let preview = previewed
            .preview_duct_step_context(&ports, &env, None)
            .unwrap();
        let prepared_context = prepared.last_prepared_duct_step_context();
        assert_eq!(prepared_context.mechanical_supply_m3_s, scheduled_flow_m3_s);
        assert_duct_context_bits_eq(preview, prepared_context, "per-zone schedule");
    }

    /// One closed committing prepare after a lightweight preview leaves the
    /// same checkpointed solver state and integration output as the two-step
    /// open-prepare then closed-prepare sequence, with one fewer prepare and
    /// one fewer airflow solve.
    #[test]
    fn single_closed_prepare_matches_two_prepare_sequence() {
        let env = env_for_temp(24.0, 5.0);
        let ports = PortSlots {
            thermal: vec![{
                let mut accumulator = ThermalAccumulator::new(ZoneId(1));
                accumulator.add(120.0, 0.0, 0.0, ThermalCategory::InternalGain);
                accumulator
            }],
            ..Default::default()
        };
        let open = AirflowControl::default();
        let closed = AirflowControl {
            close_windows_for_hvac: true,
            hvac_delivery_call: true,
            actual_dehumidifier_active: None,
        };
        let mut two_prepare = natural_vent_floor_buoyancy_solver(&env);
        let mut one_prepare = natural_vent_floor_buoyancy_solver(&env);

        two_prepare
            .prepare_inputs_with_control_and_duct_flow(&ports, &env, open, None)
            .unwrap();
        let open_context = two_prepare.last_prepared_duct_step_context();
        assert!(two_prepare.last_prepared_natural_vent_flow_m3_s() > 0.0);
        two_prepare
            .prepare_inputs_with_control_and_duct_flow(&ports, &env, closed, None)
            .unwrap();
        assert_eq!(two_prepare.last_prepared_natural_vent_flow_m3_s(), 0.0);

        let preview_context = one_prepare
            .preview_duct_step_context(&ports, &env, None)
            .unwrap();
        assert_duct_context_bits_eq(preview_context, open_context, "preview vs open prepare");
        assert_eq!(one_prepare.preview_duct_context_calls(), 1);
        assert_eq!(one_prepare.full_prepare_calls(), 0);
        assert_eq!(one_prepare.environment_evaluations(), 0);
        assert_eq!(one_prepare.airflow_computations(), 0);

        one_prepare
            .prepare_inputs_with_control_and_duct_flow(&ports, &env, closed, None)
            .unwrap();
        assert_duct_context_bits_eq(
            one_prepare.last_prepared_duct_step_context(),
            two_prepare.last_prepared_duct_step_context(),
            "closed prepare context",
        );
        assert_eq!(two_prepare.full_prepare_calls(), 2);
        assert_eq!(one_prepare.full_prepare_calls(), 1);
        assert_eq!(two_prepare.environment_evaluations(), 1);
        assert_eq!(one_prepare.environment_evaluations(), 1);
        assert_eq!(two_prepare.airflow_computations(), 2);
        assert_eq!(one_prepare.airflow_computations(), 1);
        assert_eq!(
            one_prepare.last_prepared_natural_vent_flow_m3_s().to_bits(),
            two_prepare.last_prepared_natural_vent_flow_m3_s().to_bits()
        );
        assert_eq!(
            serde_json::to_string(&one_prepare.snapshot_state()).unwrap(),
            serde_json::to_string(&two_prepare.snapshot_state()).unwrap(),
            "the single closed prepare must leave the same checkpointed solver state"
        );

        let two_capacity = two_prepare.solve_ideal_capacity_for_target(ZoneId(1), 26.0);
        let one_capacity = one_prepare.solve_ideal_capacity_for_target(ZoneId(1), 26.0);
        assert!(two_capacity.is_finite());
        assert_eq!(one_capacity.to_bits(), two_capacity.to_bits());
        assert_eq!(
            serde_json::to_string(&one_prepare.snapshot_state()).unwrap(),
            serde_json::to_string(&two_prepare.snapshot_state()).unwrap(),
            "the ideal-capacity solve must leave the same checkpointed state"
        );

        let mut two_out = DomainUpdate::empty(hares_types::THERMAL);
        let mut one_out = DomainUpdate::empty(hares_types::THERMAL);
        two_prepare
            .integrate_with_control(&ports, &env, &mut two_out, closed)
            .unwrap();
        one_prepare
            .integrate_with_control(&ports, &env, &mut one_out, closed)
            .unwrap();
        assert_domain_update_bits_eq(&one_out, &two_out);
        assert_eq!(
            serde_json::to_string(&one_prepare.snapshot_state()).unwrap(),
            serde_json::to_string(&two_prepare.snapshot_state()).unwrap(),
            "post-integrate checkpointed solver state must match"
        );
        assert_eq!(two_prepare.environment_evaluations(), 1);
        assert_eq!(one_prepare.environment_evaluations(), 1);
        assert_eq!(two_prepare.airflow_computations(), 2);
        assert_eq!(one_prepare.airflow_computations(), 1);
    }

    /// Two open prepares reuse the second prepare's environment and airflow
    /// captures. Replacing the first with a lightweight preview still leaves
    /// the same committed state and integration output when the committing
    /// prepare has to rebuild those captures once.
    #[test]
    fn single_open_prepare_matches_two_open_prepare_sequence() {
        let env = env_for_temp(24.0, 5.0);
        let ports = PortSlots {
            thermal: vec![{
                let mut accumulator = ThermalAccumulator::new(ZoneId(1));
                accumulator.add(120.0, 0.0, 0.0, ThermalCategory::InternalGain);
                accumulator
            }],
            ..Default::default()
        };
        let preview_control = AirflowControl::default();
        let commit_control = AirflowControl {
            close_windows_for_hvac: false,
            hvac_delivery_call: true,
            actual_dehumidifier_active: None,
        };
        let mut two_prepare = natural_vent_floor_buoyancy_solver(&env);
        let mut one_prepare = natural_vent_floor_buoyancy_solver(&env);

        two_prepare
            .prepare_inputs_with_control_and_duct_flow(&ports, &env, preview_control, None)
            .unwrap();
        let open_context = two_prepare.last_prepared_duct_step_context();
        two_prepare
            .prepare_inputs_with_control_and_duct_flow(&ports, &env, commit_control, None)
            .unwrap();

        let preview_context = one_prepare
            .preview_duct_step_context(&ports, &env, None)
            .unwrap();
        assert_duct_context_bits_eq(preview_context, open_context, "preview vs open prepare");
        one_prepare
            .prepare_inputs_with_control_and_duct_flow(&ports, &env, commit_control, None)
            .unwrap();

        assert_duct_context_bits_eq(
            one_prepare.last_prepared_duct_step_context(),
            two_prepare.last_prepared_duct_step_context(),
            "open commit context",
        );
        assert_eq!(two_prepare.full_prepare_calls(), 2);
        assert_eq!(one_prepare.full_prepare_calls(), 1);
        assert_eq!(two_prepare.environment_evaluations(), 1);
        assert_eq!(one_prepare.environment_evaluations(), 1);
        assert_eq!(two_prepare.airflow_computations(), 1);
        assert_eq!(one_prepare.airflow_computations(), 1);
        assert_eq!(
            serde_json::to_string(&one_prepare.snapshot_state()).unwrap(),
            serde_json::to_string(&two_prepare.snapshot_state()).unwrap()
        );

        let two_capacity = two_prepare.solve_ideal_capacity_for_target(ZoneId(1), 26.0);
        let one_capacity = one_prepare.solve_ideal_capacity_for_target(ZoneId(1), 26.0);
        assert!(two_capacity.is_finite());
        assert_eq!(one_capacity.to_bits(), two_capacity.to_bits());
        assert_eq!(
            serde_json::to_string(&one_prepare.snapshot_state()).unwrap(),
            serde_json::to_string(&two_prepare.snapshot_state()).unwrap()
        );

        let mut two_out = DomainUpdate::empty(hares_types::THERMAL);
        let mut one_out = DomainUpdate::empty(hares_types::THERMAL);
        two_prepare
            .integrate_with_control(&ports, &env, &mut two_out, commit_control)
            .unwrap();
        one_prepare
            .integrate_with_control(&ports, &env, &mut one_out, commit_control)
            .unwrap();
        assert_domain_update_bits_eq(&one_out, &two_out);
        assert_eq!(
            serde_json::to_string(&one_prepare.snapshot_state()).unwrap(),
            serde_json::to_string(&two_prepare.snapshot_state()).unwrap()
        );
    }

    /// A lightweight preview reads a changed environment without touching
    /// committed state: snapshot, caches, and the last prepared context stay
    /// as the previous prepare left them, and the preview call counter is the
    /// only counter that advances. A following identical prepare still reuses
    /// the environment and airflow captures.
    #[test]
    fn preview_duct_context_does_not_mutate_committed_state() {
        let env = env_for_temp(24.0, 5.0);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let closed = AirflowControl {
            close_windows_for_hvac: true,
            hvac_delivery_call: true,
            actual_dehumidifier_active: None,
        };
        let mut solver = natural_vent_floor_buoyancy_solver(&env);
        solver
            .prepare_inputs_with_control_and_duct_flow(&ports, &env, closed, None)
            .unwrap();
        let mut out = DomainUpdate::empty(hares_types::THERMAL);
        solver
            .integrate_with_control(&ports, &env, &mut out, closed)
            .unwrap();
        solver
            .prepare_inputs_with_control_and_duct_flow(&ports, &env, closed, None)
            .unwrap();

        let snapshot_before = serde_json::to_string(&solver.snapshot_state()).unwrap();
        let context_before = solver.last_prepared_duct_step_context();
        let nv_flow_before = solver.last_prepared_natural_vent_flow_m3_s();
        let environment_before = solver.environment_evaluations();
        let airflow_before = solver.airflow_computations();
        let prepares_before = solver.full_prepare_calls();
        let previews_before = solver.preview_duct_context_calls();

        let mut changed_env = env.clone();
        changed_env.zones[0].volume_m3 = 400.0;
        let preview = solver
            .preview_duct_step_context(&ports, &changed_env, Some(0.03))
            .unwrap();
        assert_ne!(
            preview.raw_infiltration_m3_s.to_bits(),
            context_before.raw_infiltration_m3_s.to_bits(),
            "the preview must read the changed environment"
        );
        assert_eq!(solver.preview_duct_context_calls(), previews_before + 1);
        assert_eq!(
            serde_json::to_string(&solver.snapshot_state()).unwrap(),
            snapshot_before
        );
        assert_eq!(solver.last_prepared_duct_step_context(), context_before);
        assert_eq!(
            solver.last_prepared_natural_vent_flow_m3_s().to_bits(),
            nv_flow_before.to_bits()
        );
        assert_eq!(solver.environment_evaluations(), environment_before);
        assert_eq!(solver.airflow_computations(), airflow_before);
        assert_eq!(solver.full_prepare_calls(), prepares_before);

        solver
            .prepare_inputs_with_control_and_duct_flow(&ports, &env, closed, None)
            .unwrap();
        assert_eq!(
            solver.environment_evaluations(),
            environment_before,
            "the preview must not poison the committed environment capture"
        );
        assert_eq!(
            solver.airflow_computations(),
            airflow_before,
            "the preview must not clear or poison the airflow cache"
        );
        assert_eq!(solver.full_prepare_calls(), prepares_before + 1);
    }

    /// The lightweight preview returns the full prepare's typed validation
    /// errors in the same order and leaves the solver untouched on either
    /// failure.
    #[test]
    fn preview_duct_context_returns_full_prepare_errors_and_mutates_nothing() {
        let env = env_for_temp(24.0, 5.0);
        let ports = PortSlots::default();
        let open = AirflowControl::default();

        for bad_flow in [-0.5, f64::NAN] {
            let mut prepared = natural_vent_floor_buoyancy_solver(&env);
            let mut previewed = natural_vent_floor_buoyancy_solver(&env);
            let before = serde_json::to_string(&previewed.snapshot_state()).unwrap();
            let prepared_err = prepared
                .prepare_inputs_with_control_and_duct_flow(&ports, &env, open, Some(bad_flow))
                .expect_err("invalid duct flow must fail the full prepare");
            let preview_err = previewed
                .preview_duct_step_context(&ports, &env, Some(bad_flow))
                .expect_err("invalid duct flow must fail the preview");
            assert_eq!(preview_err.to_string(), prepared_err.to_string());
            assert_eq!(previewed.full_prepare_calls(), 0);
            assert_eq!(previewed.preview_duct_context_calls(), 0);
            assert_eq!(
                serde_json::to_string(&previewed.snapshot_state()).unwrap(),
                before
            );
        }

        let schedule_solver = |env: &EnvironmentState| {
            let mut solver = natural_vent_floor_buoyancy_solver(env);
            solver.config.ventilation.flow_schedule_col = Some(0);
            solver
        };

        // Implausible density wins over a schedule read error in both paths.
        let mut bad_pressure = env.clone();
        bad_pressure.weather.pressure_kpa = 10.0;
        let mut prepared = schedule_solver(&bad_pressure);
        let mut previewed = schedule_solver(&bad_pressure);
        let prepared_err = prepared
            .prepare_inputs_with_control(&ports, &bad_pressure, open)
            .expect_err("implausible density must fail the full prepare");
        let preview_err = previewed
            .preview_duct_step_context(&ports, &bad_pressure, None)
            .expect_err("implausible density must fail the preview");
        assert_eq!(preview_err.to_string(), prepared_err.to_string());

        // A schedule read error with valid density also matches.
        let mut prepared = schedule_solver(&env);
        let mut previewed = schedule_solver(&env);
        let prepared_err = prepared
            .prepare_inputs_with_control(&ports, &env, open)
            .expect_err("missing schedule payload must fail the full prepare");
        let preview_err = previewed
            .preview_duct_step_context(&ports, &env, None)
            .expect_err("missing schedule payload must fail the preview");
        assert_eq!(preview_err.to_string(), prepared_err.to_string());
        assert_eq!(previewed.preview_duct_context_calls(), 0);
        assert_eq!(previewed.full_prepare_calls(), 0);
    }

    /// ScriptF interior longwave warm starts advance on every prepare, so the
    /// StarMesh single-prepare predicate must reject it.
    #[test]
    fn script_f_keeps_the_two_prepare_fallback_requirement() {
        let env = env_for_temp(24.0, 5.0);
        let ports = PortSlots::default();
        let open = AirflowControl::default();
        let mut once = scriptf_cache_solver(&env);
        let mut twice = scriptf_cache_solver(&env);
        assert!(!once.can_drop_open_preview_prepare());
        assert!(natural_vent_floor_buoyancy_solver(&env).can_drop_open_preview_prepare());
        once.prepare_inputs_with_control(&ports, &env, open)
            .unwrap();
        twice
            .prepare_inputs_with_control(&ports, &env, open)
            .unwrap();
        twice
            .prepare_inputs_with_control(&ports, &env, open)
            .unwrap();
        assert_ne!(
            serde_json::to_string(&once.snapshot_state().interior_surface_temps).unwrap(),
            serde_json::to_string(&twice.snapshot_state().interior_surface_temps).unwrap(),
            "ScriptF interior longwave warm starts advance on every prepare"
        );
    }

    /// HRV with 70% sensible recovery should reduce ventilation sensible load
    /// by ~70% compared to no recovery, verified by zone temperature drift.
    #[test]
    fn hrv_sensible_recovery_reduces_ventilation_load() {
        let zone_temp = 22.0;
        let outdoor_temp = 0.0;
        let env = env_for_temp(zone_temp, outdoor_temp);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let vent_flow = 0.05; // m³/s

        // No recovery
        let mut solver_no_recovery = solver_with_ventilation(
            &env,
            MechanicalVentilationParams {
                balanced: false,
                ..Default::default()
            },
            vent_flow,
        );
        let t_no_recovery = solver_no_recovery
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;

        // HRV with 70% sensible recovery
        let mut solver_hrv = solver_with_ventilation(
            &env,
            MechanicalVentilationParams {
                balanced: true,
                sensible_recovery_efficiency: 0.70,
                latent_recovery_efficiency: 0.0,
                ..Default::default()
            },
            vent_flow,
        );
        let t_hrv = solver_hrv
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;

        // Both should cool below zone_temp (outdoor is colder).
        assert!(
            t_no_recovery < zone_temp,
            "ventilation should cool the zone"
        );
        assert!(t_hrv < zone_temp, "HRV should still cool the zone");

        // HRV should be significantly warmer (less cooling).
        let cooling_no_recovery = zone_temp - t_no_recovery;
        let cooling_hrv = zone_temp - t_hrv;
        assert!(
            cooling_hrv < cooling_no_recovery * 0.5,
            "HRV at 70% recovery should reduce cooling by more than 50%: \
             no_recovery cooling={cooling_no_recovery:.4}, hrv cooling={cooling_hrv:.4}"
        );
    }

    /// ERV with latent recovery: latent gains are packed into
    /// `custom_payload`. Verify that ERV reduces latent load magnitude
    /// by extracting the latent gain from the payload.
    #[test]
    fn erv_latent_recovery_reduces_latent_load() {
        let zone_temp = 22.0;
        let outdoor_temp = 0.0;
        let env = env_for_temp(zone_temp, outdoor_temp);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let vent_flow = 0.05;

        // Extract latent gain for zone 1 from custom_payload [zone_id, q_latent_w, m_dot_inf_kg_s, w_outdoor]
        let extract_latent = |update: &DomainUpdate| -> f64 {
            let payload = update.custom_payload.as_ref().expect("must have latent");
            payload
                .chunks(4)
                .find(|chunk| chunk[0] as u16 == 1)
                .map(|chunk| chunk[1])
                .unwrap_or(0.0)
        };

        // No recovery
        let mut solver_no =
            solver_with_ventilation(&env, MechanicalVentilationParams::default(), vent_flow);
        let update_no = solver_no
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .unwrap();
        let latent_no = extract_latent(&update_no);

        // ERV: 70% sensible, 30% latent recovery
        let mut solver_erv = solver_with_ventilation(
            &env,
            MechanicalVentilationParams {
                balanced: true,
                sensible_recovery_efficiency: 0.70,
                latent_recovery_efficiency: 0.30,
                ..Default::default()
            },
            vent_flow,
        );
        let update_erv = solver_erv
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .unwrap();
        let latent_erv = extract_latent(&update_erv);

        // Outdoor humidity (0.004) < indoor (0.008) → latent gain is negative.
        // ERV 30% latent recovery should reduce the magnitude.
        assert!(latent_no.abs() > 0.0, "must have non-zero latent load");
        assert!(
            latent_erv.abs() < latent_no.abs() * 0.80,
            "ERV latent recovery should reduce latent load by >20%: \
             no_recovery={latent_no:.2}, erv={latent_erv:.2}"
        );
    }

    /// Unbalanced fan uses quadrature (Pythagorean) combination of infiltration
    /// and forced ventilation flows. With equal infiltration and forced flows,
    /// the combined flow should be sqrt(2) × individual, not 2× (linear).
    /// This means less cooling than simple linear addition.
    #[test]
    fn unbalanced_fan_uses_quadrature_not_linear_addition() {
        let zone_temp = 22.0;
        let outdoor_temp = 0.0;
        let env = env_for_temp(zone_temp, outdoor_temp);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        // Solver with infiltration only (0.5 ACH)
        let mut solver_inf_only =
            solver_with_infiltration(&env, InfiltrationMethod::Ach { ach: 0.5 });
        let t_inf_only = solver_inf_only
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;

        // Solver with infiltration + unbalanced forced vent (same magnitude)
        // ACH 0.5 on 200 m³ zone = 200 * 0.5 / 3600 ≈ 0.0278 m³/s
        let forced_flow = 200.0 * 0.5 / 3600.0;
        let r = 2.0;
        let c = 50_000.0;
        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (r * c)]);
        let b_c = DMatrix::from_row_slice(1, 2, &[1.0 / (r * c), 1.0 / c]);
        let mapping = crate::state_space::OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };
        let config = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            indoor_zone_id: ZoneId(1),
            window_properties: HashMap::new(),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),
            exterior_surfaces: vec![],
            interior_lwr_zones: vec![],
            infiltration: vec![(ZoneId(1), InfiltrationMethod::Ach { ach: 0.5 })],
            ventilation_flow_m3_s: forced_flow,
            ventilation: MechanicalVentilationParams {
                balanced: false,
                ..Default::default()
            },
            natural_ventilation: Vec::new(),
            doorways: Vec::new(),
            multi_zone: false,
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            interior_solar_zones: Vec::new(),
            boundary_diagnostics: Vec::new(),
            film_coefficient_model: FilmCoefficientModel::default(),
            interior_convection_injections: Vec::new(),
            floor_buoyancy_surfaces: Vec::new(),
            ideal_capacity_degraded_threshold: 3,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        };
        let mut solver_combined = ThermalSolver::new(
            model,
            wiring,
            config,
            60.0,
            &env,
            env.zones[0].temperature_c,
        )
        .unwrap();
        solver_combined.x[0] = env.zones[0].temperature_c;
        let t_combined = solver_combined
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;

        let cooling_inf = zone_temp - t_inf_only;
        let cooling_combined = zone_temp - t_combined;

        // Quadrature: combined = sqrt(inf² + forced²) = sqrt(2) * inf ≈ 1.414× inf.
        // Linear would give 2× inf. So combined cooling should be < 1.6× inf cooling.
        assert!(
            cooling_combined > cooling_inf,
            "adding forced vent must increase cooling"
        );
        assert!(
            cooling_combined < cooling_inf * 1.6,
            "quadrature should give ~1.414× not 2×: inf={cooling_inf:.6}, combined={cooling_combined:.6}"
        );
        assert!(
            cooling_combined > cooling_inf * 1.3,
            "quadrature should give ~1.414×: inf={cooling_inf:.6}, combined={cooling_combined:.6}"
        );
    }

    /// Per ANSI/RESNET 301, winter months (Oct-Apr) must use winter_transmittance and
    /// winter_shgc; summer months (May-Sep) must use the summer values.
    ///
    /// Window has SHGC=0.35 (summer) and winter_shgc=0.46 (winter).
    /// The zone temperature delta is proportional to total window solar, so January
    /// must produce a larger delta than July, and the ratio must match the
    /// SHGC ratio exactly (0.46/0.35 ≈ 1.314).
    #[test]
    fn winter_shading_uses_winter_shgc() {
        let zone_temp = 20.0_f64;
        let outdoor_temp = zone_temp; // no conduction load, isolate solar effect

        let r = 10.0_f64;
        let c = 50_000.0_f64;
        // 1R1C: inputs = [outdoor_temp, sensible_gain, solar_gain]
        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (r * c)]);
        let b_c = DMatrix::from_row_slice(1, 3, &[1.0 / (r * c), 1.0 / c, 1.0 / c]);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();

        let window_surface_id: u32 = 77;
        let summer_transmittance = 0.30_f64;
        let winter_transmittance = 0.40_f64;
        let summer_shgc = 0.35_f64;
        let winter_shgc = 0.46_f64;
        let radiation_frac = 0.15_f64;

        let win_props = WindowSolarProperties {
            shgc: summer_shgc,
            winter_shgc,
            u_factor_w_m2_k: 1.8,
            area_m2: 2.0,
            transmittance: summer_transmittance,
            winter_transmittance,
            radiation_frac,
            glazing_curve: hares_physics::solar::GlazingCurve::from_u_shgc(1.8, summer_shgc),
            tilt_deg: 90.0,
            azimuth_deg: 180.0,
            overhang: None,
        };

        let make_env = |year_month: (i32, u32)| -> EnvironmentState {
            let (year, month) = year_month;
            EnvironmentState {
                ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
                zones: vec![ZoneState {
                    id: ZoneId(1),
                    temperature_c: zone_temp,
                    humidity_ratio: 0.008,
                    volume_m3: 200.0,
                }],
                weather: WeatherState {
                    outdoor_temp_c: outdoor_temp,
                    outdoor_humidity_ratio: 0.004,
                    wind_speed_m_s: 0.0,
                    wind_dir_deg: 0.0,
                    ground_temp_c: outdoor_temp,
                    sky_temp_c: outdoor_temp - 5.0,
                    pressure_kpa: 101.325,
                    solar_irradiance: vec![SurfaceIrradiance {
                        surface_id: window_surface_id,
                        direct_w_m2: 500.0,
                        diffuse_w_m2: 0.0,
                        reflected_w_m2: 0.0,
                        angle_of_incidence_rad: 0.0,
                    }],
                    outdoor_wet_bulb_c: 0.0,
                    outdoor_enthalpy_j_kg: 0.0,
                    ghi_w_m2: 0.0,
                    dni_w_m2: 0.0,
                    dhi_w_m2: 0.0,
                    solar_altitude_deg: 0.0,
                    solar_azimuth_deg: 180.0,
                    mains_temp_c: 15.0,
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
                unavailable_periods: hares_types::UnavailablePeriodState::default(),
                domains: hares_types::DomainSlots::default(),
                equipment_telemetry: std::collections::HashMap::new(),
                dst_offset_secs: 0,
                current_time: FixedOffset::east_opt(0)
                    .unwrap()
                    .with_ymd_and_hms(year, month, 15, 12, 0, 0)
                    .single()
                    .unwrap(),
                time_res: chrono::Duration::seconds(60),
                price_signal: Default::default(),
                electrical: Default::default(),
                equipment_core: Default::default(),
            }
        };

        let make_solver = |env: &EnvironmentState| -> ThermalSolver {
            let wiring = StateSpaceWiring {
                zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
                zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
                zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
                outdoor_temp_input_indices: vec![0],
                ground_temp_input_indices: vec![],
                ground_drivers: vec![],
                indoor_temp_input_indices: vec![],
                solar_input_indices: HashMap::from([(window_surface_id, 2usize)]),
                c_zone_j_k: HashMap::new(),
                node_capacitances: HashMap::new(),
                node_index: HashMap::new(),
            };
            let cfg = ThermalSolverConfig {
                soil_diffusivity_m2_per_day:
                    hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
                indoor_zone_id: ZoneId(1),
                window_properties: HashMap::from([(window_surface_id, win_props)]),
                window_zone_ids: HashMap::new(),
                window_ids_sorted: Vec::new(),
                exterior_surfaces: vec![],
                interior_lwr_zones: vec![],
                infiltration: vec![],
                ventilation_flow_m3_s: 0.0,
                ventilation: MechanicalVentilationParams::default(),
                natural_ventilation: Vec::new(),
                doorways: Vec::new(),
                multi_zone: false,
                supply_duct_leakage_m3_s: 0.0,
                return_duct_leakage_m3_s: 0.0,
                interior_solar_zones: Vec::new(),
                boundary_diagnostics: Vec::new(),
                film_coefficient_model: FilmCoefficientModel::default(),
                interior_convection_injections: Vec::new(),
                floor_buoyancy_surfaces: Vec::new(),
                interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
                ideal_capacity_degraded_threshold: 3,
                ground_domains: Vec::new(),
                ground_interfaces: Vec::new(),
            };
            let mut s =
                ThermalSolver::new(model.clone(), wiring.clone(), cfg, 60.0, env, zone_temp)
                    .unwrap();
            s.x[0] = zone_temp;
            s
        };

        let ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        let env_jan = make_env((2026, 1));
        let env_jul = make_env((2026, 7));

        let t_jan = make_solver(&env_jan)
            .resolve_new(&ports, &env_jan, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;

        let t_jul = make_solver(&env_jul)
            .resolve_new(&ports, &env_jul, Duration::from_secs(60))
            .unwrap()
            .zone_temperatures_c[0]
            .1;

        // January (winter): winter SHGC=0.46 → more solar gain → higher T.
        // July (summer): SHGC=0.35 → less solar gain → lower T.
        assert!(
            t_jan > t_jul,
            "January (winter SHGC=0.46) must produce higher zone temp than July (summer SHGC=0.35): t_jan={t_jan:.6}, t_jul={t_jul:.6}"
        );

        // The temperature rise above zone_temp is proportional to the window solar
        // gain, which closes to `area · SHGC · POA` (transmitted plus inward
        // absorbed). Ratio of gains = winter_shgc / summer_shgc = 0.46/0.35.
        let delta_jan = t_jan - zone_temp;
        let delta_jul = t_jul - zone_temp;
        assert!(
            delta_jan > 0.0,
            "January solar must raise zone temperature: delta={delta_jan:.6}"
        );
        assert!(
            delta_jul > 0.0,
            "July solar must raise zone temperature: delta={delta_jul:.6}"
        );
        let ratio = delta_jan / delta_jul;
        let expected_ratio = winter_shgc / summer_shgc;
        assert!(
            (ratio - expected_ratio).abs() < 1e-12,
            "gain ratio must match SHGC ratio ({expected_ratio:.15}): actual={ratio:.15}"
        );
    }

    /// After `prepare_inputs`, `solve_ideal_capacity_for_target` uses
    /// current-step weather data (not stale previous-step data).
    #[test]
    fn prepare_inputs_updates_ideal_capacity_background() {
        let env_warm = env_for_temp(20.0, 20.0);
        let mut solver = one_zone_solver(&env_warm);
        solver.x[0] = 20.0;
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        // Run one full step at 20 C outdoor to populate last_u.
        let _ = solver.resolve_new(&ports, &env_warm, Duration::from_secs(60));

        // Now change outdoor to 0 C and only call prepare_inputs.
        let env_cold = env_for_temp(20.0, 0.0);
        solver.prepare_inputs(&ports, &env_cold).unwrap();

        // Ideal capacity to hold 20 C should be positive (heating needed)
        // because prepare_inputs updated the background to use 0 C outdoor.
        let cap = solver.solve_ideal_capacity_for_target(ZoneId(1), 20.0);
        assert!(
            cap > 0.0,
            "after prepare_inputs with cold outdoor, heating capacity should be positive, got {cap}"
        );
    }

    /// Single-call `resolve` produces identical zone temperature to the
    /// two-phase `prepare_inputs` + `integrate` path when ports are unchanged.
    #[test]
    fn resolve_matches_prepare_plus_integrate() {
        let env = env_for_temp(20.0, 5.0);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        let mut solver_single = one_zone_solver(&env);
        solver_single.x[0] = 20.0;
        let update_single = solver_single
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .unwrap();

        let mut solver_split = one_zone_solver(&env);
        solver_split.x[0] = 20.0;
        solver_split.prepare_inputs(&ports, &env).unwrap();
        let mut out_split = DomainUpdate::empty(hares_types::THERMAL);
        solver_split
            .integrate(&ports, &env, &mut out_split)
            .unwrap();

        let t_single = update_single.zone_temperatures_c[0].1;
        let t_split = out_split.zone_temperatures_c[0].1;
        assert!(
            (t_single - t_split).abs() < 1e-12,
            "single-call and split-call must produce identical results: single={t_single}, split={t_split}"
        );
    }

    /// HVAC capacity injected between prepare_inputs and integrate is
    /// reflected in the resulting zone temperature.
    #[test]
    fn hvac_between_phases_affects_temperature() {
        let env = env_for_temp(20.0, 0.0);
        let ports_zero = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        // Baseline: no HVAC
        let mut solver_base = one_zone_solver(&env);
        solver_base.x[0] = 20.0;
        solver_base.prepare_inputs(&ports_zero, &env).unwrap();
        let mut out_base = DomainUpdate::empty(hares_types::THERMAL);
        solver_base
            .integrate(&ports_zero, &env, &mut out_base)
            .unwrap();
        let t_base = out_base.zone_temperatures_c[0].1;

        // With heating: add 1000 W between phases
        let mut solver_heat = one_zone_solver(&env);
        solver_heat.x[0] = 20.0;
        solver_heat.prepare_inputs(&ports_zero, &env).unwrap();
        let mut ports_heat = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        ports_heat.thermal[0].sensible_gain_w = 1000.0;
        let mut out_heat = DomainUpdate::empty(hares_types::THERMAL);
        solver_heat
            .integrate(&ports_heat, &env, &mut out_heat)
            .unwrap();
        let t_heat = out_heat.zone_temperatures_c[0].1;

        assert!(
            t_heat > t_base,
            "1000 W heating must raise zone temp: t_heat={t_heat:.6}, t_base={t_base:.6}"
        );
        assert!(
            t_heat - t_base > 0.001,
            "temperature difference must be measurable: delta={:.6}",
            t_heat - t_base
        );
    }

    #[test]
    fn radiant_gains_distributed_by_tmult_to_opaque_surfaces() {
        use hares_types::{THERMAL_CATEGORY_COUNT, ThermalAccumulator};

        let env = env_for_temp(20.0, 10.0);
        let mut solver = interior_lwr_solver(&env);

        let zone = ZoneId(1);
        let radiant_w = 100.0;
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone,
                sensible_gain_w: 0.0,
                radiant_gain_w: radiant_w,
                latent_gain_w: 0.0,
                shortwave_gain_w: 0.0,
                sensible_by_category: [0.0; THERMAL_CATEGORY_COUNT],
                radiant_by_category: [radiant_w, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                latent_by_category: [0.0; THERMAL_CATEGORY_COUNT],
            }],
            ..Default::default()
        };

        let mut u = DVector::zeros(3);
        solver.apply_port_radiant_inputs(&mut u, &ports);

        let surfaces = &solver.config.interior_lwr_zones[0].surfaces;
        let total_weight: f64 = surfaces.iter().map(|s| s.area_m2 * s.emissivity).sum();

        for s in surfaces {
            let q = radiant_w * s.area_m2 * s.emissivity / total_weight;
            let expected_surface = q * s.radiation_frac;
            assert!(
                (u[s.input_index] - expected_surface).abs() < 1e-9,
                "surface input_index={} should receive {:.6}, got {:.6}",
                s.input_index,
                expected_surface,
                u[s.input_index]
            );
        }

        let air_idx = solver.wiring.zone_sensible_input_indices[&zone];
        let total_air: f64 = surfaces
            .iter()
            .map(|s| {
                let q = radiant_w * s.area_m2 * s.emissivity / total_weight;
                q * (1.0 - s.radiation_frac)
            })
            .sum();
        assert!(
            (u[air_idx] - total_air).abs() < 1e-9,
            "zone air should receive {:.6}, got {:.6}",
            total_air,
            u[air_idx]
        );

        let total_deposited: f64 = u.iter().sum();
        assert!(
            (total_deposited - radiant_w).abs() < 1e-9,
            "energy conservation: total deposited = {:.6}, expected {:.6}",
            total_deposited,
            radiant_w
        );
    }

    /// Deposits 80 W of short-wave internal gain on zone 1 of `solver` and
    /// checks it against `surfaces` (input index, area, inside solar
    /// absorptance, radiation fraction): each surface takes its share of area
    /// × absorptance, passes its radiation fraction to its node and the rest
    /// to the zone air, and every watt is deposited.
    fn assert_shortwave_absorbed_like_diffuse_solar(
        solver: &mut ThermalSolver,
        surfaces: &[(usize, f64, f64, f64)],
    ) {
        let zone = ZoneId(1);
        let shortwave_w = 80.0;
        let mut accumulator = hares_types::ThermalAccumulator::new(zone);
        accumulator.shortwave_gain_w = shortwave_w;
        let ports = PortSlots {
            thermal: vec![accumulator],
            ..Default::default()
        };

        let mut u = DVector::zeros(3);
        let (injected_w, _glazing_out_w) =
            solver.apply_port_shortwave_inputs(&mut u, &ports, false);

        let total_weight: f64 = surfaces.iter().map(|&(_, a, abs, _)| a * abs).sum();
        assert!(total_weight > 0.0);
        let air_idx = solver.wiring.zone_sensible_input_indices[&zone];
        let mut air_expected = 0.0;
        for &(input_index, area, absorptance, radiation_frac) in surfaces {
            let q = shortwave_w * area * absorptance / total_weight;
            assert_ne!(input_index, air_idx);
            assert!(
                (u[input_index] - q * radiation_frac).abs() < 1e-9,
                "surface input_index={input_index} receives {}, got {}",
                q * radiation_frac,
                u[input_index]
            );
            air_expected += q * (1.0 - radiation_frac);
        }
        assert!((u[air_idx] - air_expected).abs() < 1e-9);
        assert!(
            (u.iter().sum::<f64>() - shortwave_w).abs() < 1e-9,
            "every short-wave watt is deposited"
        );
        assert!(
            (injected_w - shortwave_w).abs() < 1e-9,
            "the returned count is the deposit: {injected_w} against {shortwave_w}"
        );
        assert!(
            _glazing_out_w.abs() < 1e-9,
            "a zone without windows loses nothing back out through the glazing: {_glazing_out_w}"
        );
    }

    const SHORTWAVE_TEST_SURFACES: [(f64, f64); 2] = [(0.7, 0.8), (0.5, 0.9)];

    /// Short-wave internal gain (the visible part of lighting) is absorbed by
    /// the zone's interior surfaces as transmitted diffuse solar is, in
    /// proportion to area × inside solar absorptance, and every watt reaches
    /// a surface node or the zone air (ScriptF interior exchange).
    #[test]
    fn shortwave_gains_are_absorbed_like_transmitted_diffuse_solar() {
        let env = env_for_temp(20.0, 10.0);
        let mut solver = interior_lwr_solver_with_solar(&env, &SHORTWAVE_TEST_SURFACES);
        let surfaces: Vec<_> = solver.config.interior_lwr_zones[0]
            .surfaces
            .iter()
            .map(|s| {
                (
                    s.input_index,
                    s.area_m2,
                    s.solar_absorptance,
                    s.radiation_frac,
                )
            })
            .collect();
        assert_shortwave_absorbed_like_diffuse_solar(&mut solver, &surfaces);
    }

    /// The short-wave pass's returned injection is the deposit and its
    /// glazing back-out is only the windows' re-transmitted share. A port
    /// whose zone has no sensible-input index injects nothing and loses
    /// nothing through a glazing: the count carries nothing and the
    /// back-out carries nothing, so the dropped joule stays in the
    /// meter-versus-network residual instead of hiding inside the explained
    /// gap.
    #[test]
    fn the_port_shortwave_injected_count_is_the_actual_deposit() {
        let env = env_for_temp(20.0, 10.0);
        let mut solver = interior_lwr_solver(&env);
        // A zone the solver's wiring carries no sensible-input index for:
        // the fallback arm's guard cannot hold, nothing enters u.
        let orphan = ZoneId(9_999);
        let mut accumulator = hares_types::ThermalAccumulator::new(orphan);
        accumulator.shortwave_gain_w = 80.0;
        let ports = PortSlots {
            thermal: vec![accumulator],
            ..Default::default()
        };
        assert!(
            !solver
                .wiring
                .zone_sensible_input_indices
                .contains_key(&orphan)
        );

        let mut u = DVector::zeros(3);
        let before: f64 = u.iter().sum();
        let (returned, glazing_out) = solver.apply_port_shortwave_inputs(&mut u, &ports, false);
        let deposited: f64 = u.iter().sum::<f64>() - before;

        assert!(
            (returned - deposited).abs() < 1e-9,
            "the injected count must be the actual deposit: returned {returned}, deposited {deposited}"
        );
        assert!(
            deposited.abs() < 1e-9,
            "an orphan zone's short-wave joule is dropped, not deposited: {deposited}"
        );
        assert!(
            glazing_out.abs() < 1e-9,
            "an orphan zone has no glazing path, so the back-out must be zero: {glazing_out}"
        );
    }

    /// The same deposit in the default StarMesh mode, where the zone's
    /// surfaces reach the distribution through `interior_solar_zones` and
    /// `interior_lwr_zones` is empty.
    #[test]
    fn shortwave_gains_are_absorbed_like_transmitted_diffuse_solar_in_star_mesh_mode() {
        let env = env_for_temp(20.0, 10.0);
        let mut solver = star_mesh_solar_solver(&env, &SHORTWAVE_TEST_SURFACES);
        let expected: Vec<_> = solver.config.interior_solar_zones[0]
            .surfaces
            .iter()
            .map(|s| {
                (
                    s.input_index.expect("surface input"),
                    s.area_m2,
                    s.solar_absorptance,
                    s.radiation_frac,
                )
            })
            .collect();
        assert_shortwave_absorbed_like_diffuse_solar(&mut solver, &expected);
    }

    #[test]
    fn radiant_gains_with_window_surfaces_go_to_air() {
        use hares_types::THERMAL_CATEGORY_COUNT;
        let env = env_for_temp(20.0, 10.0);
        let a_c = DMatrix::from_row_slice(
            4,
            4,
            &[
                -1.0 / 50_000.0,
                0.0,
                0.0,
                0.0,
                0.0,
                -1.0 / 40_000.0,
                0.0,
                0.0,
                0.0,
                0.0,
                -1.0 / 30_000.0,
                0.0,
                0.0,
                0.0,
                0.0,
                -1.0 / 20_000.0,
            ],
        );
        let b_c = DMatrix::zeros(4, 4);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 0)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };
        let mut interior_lwr_zone = InteriorLwrZoneConfig {
            zone_id: ZoneId(1),
            surfaces: vec![
                InteriorSurfaceInfo {
                    state_index: 1,
                    input_index: 1,
                    area_m2: 10.0,
                    azimuth_deg: 0.0,
                    tilt_deg: 90.0,
                    emissivity: 0.9,
                    radiation_frac: 0.02,
                    rad_res_k_w: 250.0,
                    solar_absorptance: 0.0,
                    is_floor: false,
                    driving_temp: None,
                },
                InteriorSurfaceInfo {
                    state_index: 2,
                    input_index: 2,
                    area_m2: 20.0,
                    azimuth_deg: 0.0,
                    tilt_deg: 90.0,
                    emissivity: 0.9,
                    radiation_frac: 0.02,
                    rad_res_k_w: 250.0,
                    solar_absorptance: 0.0,
                    is_floor: false,
                    driving_temp: None,
                },
                InteriorSurfaceInfo {
                    state_index: 3,
                    input_index: 3,
                    area_m2: 6.0,
                    azimuth_deg: 0.0,
                    tilt_deg: 90.0,
                    emissivity: 0.84,
                    radiation_frac: 1.0,
                    rad_res_k_w: 0.0,
                    solar_absorptance: 0.0,
                    is_floor: false,
                    driving_temp: Some(DrivingTemp::Outdoor),
                },
            ],
            scriptf: None,
        };
        interior_lwr_zone.compute_scriptf();
        let config = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            indoor_zone_id: ZoneId(1),
            window_properties: HashMap::new(),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),
            exterior_surfaces: vec![],
            interior_lwr_zones: vec![interior_lwr_zone],
            infiltration: vec![],
            ventilation_flow_m3_s: 0.0,
            ventilation: MechanicalVentilationParams::default(),
            natural_ventilation: Vec::new(),
            doorways: Vec::new(),
            multi_zone: false,
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            interior_solar_zones: Vec::new(),
            boundary_diagnostics: Vec::new(),
            film_coefficient_model: FilmCoefficientModel::default(),
            interior_convection_injections: Vec::new(),
            floor_buoyancy_surfaces: Vec::new(),
            ideal_capacity_degraded_threshold: 3,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        };
        let mut solver = ThermalSolver::new(model, wiring, config, 60.0, &env, 20.0).unwrap();

        let zone = ZoneId(1);
        let radiant_w = 100.0;
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone,
                sensible_gain_w: 0.0,
                radiant_gain_w: radiant_w,
                latent_gain_w: 0.0,
                shortwave_gain_w: 0.0,
                sensible_by_category: [0.0; THERMAL_CATEGORY_COUNT],
                radiant_by_category: [radiant_w, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                latent_by_category: [0.0; THERMAL_CATEGORY_COUNT],
            }],
            ..Default::default()
        };

        let mut u = DVector::zeros(4);
        solver.apply_port_radiant_inputs(&mut u, &ports);

        let opaque_weight: f64 = 10.0 * 0.9 + 20.0 * 0.9;
        let q1 = radiant_w * (10.0 * 0.9) / opaque_weight;
        let q2 = radiant_w * (20.0 * 0.9) / opaque_weight;
        let air_idx = solver.wiring.zone_sensible_input_indices[&zone];
        let air_from_radiant = q1 * (1.0 - 0.02) + q2 * (1.0 - 0.02);
        assert!(
            (u[air_idx] - air_from_radiant).abs() < 1e-9,
            "zone air should receive {:.6}, got {:.6}",
            air_from_radiant,
            u[air_idx]
        );
        assert!(
            u[3] == 0.0,
            "window surface should receive zero radiant gain, got {}",
            u[3]
        );
        let total: f64 = u.iter().sum();
        assert!(
            (total - radiant_w).abs() < 1e-9,
            "energy conservation: total = {:.6}, expected {:.6}",
            total,
            radiant_w
        );
    }

    #[test]
    fn window_interior_lwr_applied_to_zone_air() {
        let t_zone = 22.0;
        let t_out = -15.0;
        let env = env_for_temp(t_zone, t_out);

        let a_c = DMatrix::from_row_slice(
            3,
            3,
            &[
                -1.0 / 50_000.0,
                0.0,
                0.0,
                0.0,
                -1.0 / 40_000.0,
                0.0,
                0.0,
                0.0,
                -1.0 / 30_000.0,
            ],
        );
        let b_c = DMatrix::zeros(3, 4);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();
        let zone = ZoneId(1);
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(zone, 0)]),
            zone_output_indices: HashMap::from([(zone, 0)]),
            zone_sensible_input_indices: HashMap::from([(zone, 3)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };
        let rad_frac_opaque = 0.7;
        // Window radiation_frac from EnergyPlus interior film decomposition
        // for U=3.0 W/(m²·K): res_int ≈ 0.120, R_total ≈ 0.333, rad_frac ≈ 0.36.
        let rad_frac_window = 0.36;
        let mut interior_lwr_zone = InteriorLwrZoneConfig {
            zone_id: zone,
            surfaces: vec![
                InteriorSurfaceInfo {
                    state_index: 1,
                    input_index: 1,
                    area_m2: 40.0,
                    azimuth_deg: 0.0,
                    tilt_deg: 90.0,
                    emissivity: 0.9,
                    radiation_frac: rad_frac_opaque,
                    rad_res_k_w: 0.003,
                    solar_absorptance: 0.0,
                    is_floor: false,
                    driving_temp: None,
                },
                InteriorSurfaceInfo {
                    state_index: 2,
                    input_index: 2,
                    area_m2: 6.0,
                    azimuth_deg: 0.0,
                    tilt_deg: 90.0,
                    emissivity: 0.84,
                    radiation_frac: rad_frac_window,
                    rad_res_k_w: 0.020,
                    solar_absorptance: 0.0,
                    is_floor: false,
                    driving_temp: Some(DrivingTemp::Outdoor),
                },
            ],
            scriptf: None,
        };
        interior_lwr_zone.compute_scriptf();
        let config = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            indoor_zone_id: zone,
            window_properties: HashMap::new(),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),
            exterior_surfaces: vec![],
            interior_lwr_zones: vec![interior_lwr_zone],
            infiltration: vec![],
            ventilation_flow_m3_s: 0.0,
            ventilation: MechanicalVentilationParams::default(),
            natural_ventilation: Vec::new(),
            doorways: Vec::new(),
            multi_zone: false,
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            interior_solar_zones: Vec::new(),
            boundary_diagnostics: Vec::new(),
            film_coefficient_model: FilmCoefficientModel::default(),
            interior_convection_injections: Vec::new(),
            floor_buoyancy_surfaces: Vec::new(),
            ideal_capacity_degraded_threshold: 3,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        };
        let mut solver = ThermalSolver::new(model, wiring, config, 60.0, &env, t_zone).unwrap();
        solver.x[0] = t_zone;
        solver.x[1] = 24.0;
        solver.x[2] = t_zone;

        let mut u = DVector::zeros(4);
        solver.apply_interior_longwave_inputs(&mut u, &env).unwrap();

        let air_idx = solver.wiring.zone_sensible_input_indices[&zone];
        assert!(
            u[1] != 0.0 || u[air_idx] != 0.0,
            "opaque surface LWR must be deposited somewhere"
        );

        let opaque_flux = u[1] / rad_frac_opaque;
        let opaque_air = opaque_flux * (1.0 - rad_frac_opaque);

        let window_air = u[air_idx] - opaque_air;

        assert!(
            window_air > 0.0,
            "window interior LWR zone-air fraction must be positive (cold window gains from warm surfaces), got {window_air:.4}"
        );

        // Verify the resistance-divider scaling: window zone-air injection
        // must equal q_window × (1 − radiation_frac), which is strictly
        // less than the full q_window. Derive q_window from the opaque
        // surface's contribution (energy conservation: Σq = 0 in a 2-surface
        // zone means q_window = −q_opaque).
        let q_opaque = u[1] / rad_frac_opaque;
        let q_window = -q_opaque; // two-surface energy conservation
        // OCHRE "full" mode: window zone-air injection = q_window × (1 − radiation_frac).
        // Windows have no RC node (t_idx=None), so only the zone-air fraction
        // is injected. The radiation_frac portion is carried by the window's
        // U-factor conduction path. OCHRE `_solve_interior_radiation` lines
        // 1187-1195: `if surface.t_idx is not None` guards h_idx injection.
        let expected_window_air = q_window * (1.0 - rad_frac_window);
        assert!(
            (window_air - expected_window_air).abs() < 1e-6,
            "window zone-air injection ({window_air:.6}) should equal q×(1−rad_frac) = {expected_window_air:.6}"
        );
        assert!(
            window_air.abs() < q_window.abs() || q_window.abs() < 1e-9,
            "window zone-air injection ({window_air:.4}) must be less than full q ({q_window:.4})"
        );

        assert!(
            u[2] == 0.0,
            "window surface input must be zero (no RC node), got {:.6}",
            u[2]
        );
    }

    #[test]
    fn window_interior_lwr_energy_conservation() {
        use crate::longwave_radiation::{InteriorSurface, interior_longwave_linearised_w};

        let t_zone = 20.0;
        let t_out = -10.0;

        let infos = [
            InteriorSurfaceInfo {
                state_index: 0,
                input_index: 0,
                area_m2: 50.0,
                azimuth_deg: 0.0,
                tilt_deg: 90.0,
                emissivity: 0.90,
                radiation_frac: 0.7,
                rad_res_k_w: 0.003,
                solar_absorptance: 0.0,
                is_floor: false,
                driving_temp: None,
            },
            InteriorSurfaceInfo {
                state_index: 1,
                input_index: 1,
                area_m2: 30.0,
                azimuth_deg: 0.0,
                tilt_deg: 90.0,
                emissivity: 0.90,
                radiation_frac: 0.85,
                rad_res_k_w: 0.003,
                solar_absorptance: 0.0,
                is_floor: false,
                driving_temp: None,
            },
            InteriorSurfaceInfo {
                state_index: 2,
                input_index: 2,
                area_m2: 40.0,
                azimuth_deg: 0.0,
                tilt_deg: 180.0,
                emissivity: 0.90,
                radiation_frac: 0.6,
                rad_res_k_w: 0.003,
                solar_absorptance: 0.0,
                is_floor: true,
                driving_temp: None,
            },
            InteriorSurfaceInfo {
                state_index: 0,
                input_index: 3,
                area_m2: 6.0,
                azimuth_deg: 0.0,
                tilt_deg: 90.0,
                emissivity: 0.84,
                radiation_frac: 0.36,
                rad_res_k_w: 0.020,
                solar_absorptance: 0.0,
                is_floor: false,
                driving_temp: Some(DrivingTemp::Outdoor),
            },
        ];

        let t_nodes = [25.0, 18.0, 22.0];
        let surfaces: Vec<InteriorSurface> = infos
            .iter()
            .map(|s| InteriorSurface {
                area_m2: s.area_m2,
                emissivity: s.emissivity,
            })
            .collect();
        let t_surfaces: Vec<f64> = infos
            .iter()
            .zip(t_nodes.iter().chain(std::iter::once(&t_out)))
            .map(|(s, &t_node)| s.radiation_frac * t_node + (1.0 - s.radiation_frac) * t_zone)
            .collect();

        let net = interior_longwave_linearised_w(&surfaces, &t_surfaces, t_zone);

        let sum_flux: f64 = net.iter().sum();
        assert!(
            sum_flux.abs() < 1e-8,
            "LWR exchange must conserve energy: Σq = {sum_flux:.10}"
        );

        // Total injected to solver inputs: opaque surfaces get the full q
        // (split via radiation_frac between surface node and zone air — no
        // double-counting since R_film is convection-only), while window
        // surfaces only get q × (1 − radiation_frac) to zone air (OCHRE
        // "full" mode: t_idx=None → no h_idx injection). The window's
        // q × radiation_frac portion is carried by the U-factor conduction
        // path (boundary temp already reflects LWR exchange).
        let total_injected: f64 = infos
            .iter()
            .zip(net.iter())
            .map(|(info, &q)| {
                if info.driving_temp.is_none() {
                    q * info.radiation_frac + q * (1.0 - info.radiation_frac)
                } else {
                    q * (1.0 - info.radiation_frac)
                }
            })
            .sum();

        // The "missing" energy (Σ q_window × radiation_frac) is not destroyed —
        // it is carried by the window boundary temperature update and the
        // U-factor conduction path (OCHRE `_solve_interior_radiation`:
        // windows skip h_idx injection when t_idx is None).
        let window_to_cond: f64 = infos
            .iter()
            .zip(net.iter())
            .filter(|(info, _)| info.driving_temp.is_some())
            .map(|(info, &q)| q * info.radiation_frac)
            .sum();

        assert!(
            (total_injected + window_to_cond - sum_flux).abs() < 1e-9,
            "total injected ({total_injected:.6}) + window-to-cond ({window_to_cond:.6}) must equal Σq ({sum_flux:.6}) — no energy destroyed"
        );
    }

    // Regression test:
    // The comment at ports.rs:135-136 says "Windows (input_index=None)" but
    // solver_builder always sets input_index: Some(zone_air_idx) for every surface,
    // including windows. Windows are excluded from the solar radiant distribution
    // because solar_absorptance = 0.0 produces zero weight — NOT because
    // input_index is None (which never occurs in production).
    #[test]
    fn window_excluded_via_zero_solar_absorptance_not_none_input_index() {
        use hares_types::{THERMAL_CATEGORY_COUNT, ThermalAccumulator};

        let env = env_for_temp(20.0, 10.0);

        // 3-state, 4-input model: states 0-2, inputs 0 (outdoor temp), 1 (wall RC node),
        // 2 (window input — input_index is Some(2), never None), 3 (zone air sensible).
        let a_c = DMatrix::from_row_slice(
            3,
            3,
            &[
                -1.0 / 50_000.0,
                0.0,
                0.0,
                0.0,
                -1.0 / 40_000.0,
                0.0,
                0.0,
                0.0,
                -1.0 / 30_000.0,
            ],
        );
        let b_c = DMatrix::zeros(3, 4);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 3)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };

        // Use the solar-surface (StarMesh) path: no interior_lwr_zones, only interior_solar_zones.
        // Window has input_index: Some(2) — never None — and solar_absorptance = 0.0.
        // Opaque wall has input_index: Some(1) and solar_absorptance = 0.7.
        let solar_zone = InteriorSolarZoneConfig {
            zone_id: ZoneId(1),
            surfaces: vec![
                InteriorSolarSurfaceInfo {
                    input_index: Some(1),
                    area_m2: 20.0,
                    azimuth_deg: 0.0,
                    tilt_deg: 90.0,
                    solar_absorptance: 0.7,
                    radiation_frac: 0.5,
                    is_floor: false,
                },
                // Window: input_index is Some (not None), excluded by zero solar_absorptance.
                InteriorSolarSurfaceInfo {
                    input_index: Some(2),
                    area_m2: 5.0,
                    azimuth_deg: 0.0,
                    tilt_deg: 90.0,
                    solar_absorptance: 0.0,
                    radiation_frac: 0.1,
                    is_floor: false,
                },
            ],
        };

        let config = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            indoor_zone_id: ZoneId(1),
            window_properties: HashMap::new(),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),
            exterior_surfaces: vec![],
            interior_lwr_zones: vec![],
            infiltration: vec![],
            ventilation_flow_m3_s: 0.0,
            ventilation: MechanicalVentilationParams::default(),
            natural_ventilation: Vec::new(),
            doorways: Vec::new(),
            multi_zone: false,
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            interior_solar_zones: vec![solar_zone],
            boundary_diagnostics: Vec::new(),
            film_coefficient_model: FilmCoefficientModel::default(),
            interior_convection_injections: Vec::new(),
            floor_buoyancy_surfaces: Vec::new(),
            ideal_capacity_degraded_threshold: 3,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        };

        let mut solver = ThermalSolver::new(model, wiring, config, 60.0, &env, 20.0).unwrap();

        let zone = ZoneId(1);
        let radiant_w = 100.0;
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone,
                sensible_gain_w: 0.0,
                radiant_gain_w: radiant_w,
                latent_gain_w: 0.0,
                shortwave_gain_w: 0.0,
                sensible_by_category: [0.0; THERMAL_CATEGORY_COUNT],
                radiant_by_category: [radiant_w, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                latent_by_category: [0.0; THERMAL_CATEGORY_COUNT],
            }],
            ..Default::default()
        };

        let mut u = DVector::zeros(4);
        solver.apply_port_radiant_inputs(&mut u, &ports);

        // Window input (index 2) must receive zero — it is excluded by solar_absorptance=0.0,
        // not by input_index=None (which is never set in production).
        assert_eq!(
            u[2], 0.0,
            "window (input_index=Some(2), solar_absorptance=0.0) must receive zero radiant gain"
        );

        // Wall RC node (index 1) receives radiation_frac of the 100 W.
        let expected_wall_rc = radiant_w * 0.5;
        assert!(
            (u[1] - expected_wall_rc).abs() < 1e-9,
            "wall RC node should receive {expected_wall_rc:.6}, got {:.6}",
            u[1]
        );

        // Zone air (index 3) receives (1 - radiation_frac) of the 100 W.
        let expected_air = radiant_w * 0.5;
        assert!(
            (u[3] - expected_air).abs() < 1e-9,
            "zone air should receive {expected_air:.6}, got {:.6}",
            u[3]
        );

        // Energy conservation.
        let total: f64 = u.iter().sum();
        assert!(
            (total - radiant_w).abs() < 1e-9,
            "energy conservation: total={total:.6}, expected={radiant_w:.6}"
        );
    }

    /// Verify that the `RCNode` boundary diagnostic uses per-step TARP natural
    /// convection (h_conv ∝ ΔT^(1/3)), not the frozen init-time ASHRAE Simple
    /// value (h_conv = 3.076 constant).
    ///
    /// Constructs a 2-state model with a hot interior wall surface (30°C) and
    /// zone air at 20°C. After one step, the diagnostic convective flux must be
    /// consistent with TARP h_conv ≈ 1.31 × ΔT^(1/3) ≈ 2.82 W/(m²·K), not the
    /// frozen ASHRAE Simple 3.076.
    ///
    /// References:
    /// - Walton, G. N. 1983. TARP Reference Manual, NBSSIR 83-2655, Eq. 90.
    /// - EnergyPlus Engineering Reference "Interior Convection / TARP Algorithm".
    #[test]
    #[cfg(any(debug_assertions, feature = "observe_detailed"))]
    fn rc_node_boundary_diagnostic_uses_tarp_natural_convection() {
        let indoor = 20.0;
        let outdoor = 20.0; // same as zone air — outdoor does not drive a gradient
        let env = env_for_temp(indoor, outdoor);

        // 2-state model: state 0 = zone air, state 1 = wall interior surface.
        // Very weak coupling so temperatures barely move in one 60 s step.
        let r_zw = 0.5; // K/W zone↔wall
        let c_z = 50_000.0; // J/K zone air
        let c_w = 500_000.0; // J/K wall (10× zone → wall moves 10× slower)

        let a_c = DMatrix::from_row_slice(
            2,
            2,
            &[
                -1.0 / (r_zw * c_z),
                1.0 / (r_zw * c_z),
                1.0 / (r_zw * c_w),
                -1.0 / (r_zw * c_w),
            ],
        );
        let b_c = DMatrix::zeros(2, 2); // no external inputs needed for this test

        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)], // y[0] = x[0] (zone air)
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();

        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };

        let area_m2 = 10.0;
        let tilt_deg = 90.0; // vertical wall

        let config = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            indoor_zone_id: ZoneId(1),
            window_properties: HashMap::new(),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),
            exterior_surfaces: vec![],
            interior_lwr_zones: vec![],
            infiltration: vec![],
            ventilation_flow_m3_s: 0.0,
            ventilation: MechanicalVentilationParams::default(),
            natural_ventilation: Vec::new(),
            doorways: Vec::new(),
            multi_zone: false,
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            interior_solar_zones: Vec::new(),
            boundary_diagnostics: vec![crate::thermal_solver::BoundaryDiagnosticInfo::RCNode {
                inner_state_index: 1, // wall node
                zone_id: ZoneId(1),
                area_m2,
                tilt_deg,
                radiation_frac: 1.0, // t_surface = t_node (no zone-air mixing)
                category: BoundaryCategory::Wall,
            }],
            film_coefficient_model: FilmCoefficientModel::default(),
            interior_convection_injections: Vec::new(),
            floor_buoyancy_surfaces: Vec::new(),
            ideal_capacity_degraded_threshold: 3,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        };

        let mut solver = ThermalSolver::new(model, wiring, config, 60.0, &env, indoor).unwrap();

        // Override initial state: wall at 30°C, zone air at 20°C.
        // After one 60 s step with weak coupling, ΔT ≈ 10 K.
        solver.x[0] = 20.0;
        solver.x[1] = 30.0;

        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        let mut update = DomainUpdate::empty(hares_types::THERMAL);
        solver
            .resolve(&ports, &env, Duration::from_secs(60), &mut update)
            .unwrap();

        let wall_gain = solver.component_gains().wall_heat_gain_w;

        // Hot wall → heat flows into the zone (positive).
        assert!(
            wall_gain > 0.0,
            "hot wall (30°C) should transfer heat into zone (20°C), got {wall_gain:.2} W"
        );

        // TARP h_conv at ΔT ≈ 10 K, vertical: h = 1.31 × ∛10 ≈ 2.822 W/(m²·K).
        // Frozen ASHRAE Simple: h = 3.076 W/(m²·K) for vertical.
        // The actual flux should be closer to TARP than to frozen.
        let delta_t_approx = 10.0_f64;
        let h_tarp = 1.31 * delta_t_approx.cbrt();
        let q_tarp = h_tarp * area_m2 * delta_t_approx;
        let q_frozen = 3.076 * area_m2 * delta_t_approx;

        let dist_to_tarp = (wall_gain - q_tarp).abs();
        let dist_to_frozen = (wall_gain - q_frozen).abs();
        assert!(
            dist_to_tarp < dist_to_frozen,
            "wall_gain={wall_gain:.2} W should be closer to TARP ({q_tarp:.2} W) \
             than frozen ASHRAE Simple ({q_frozen:.2} W); \
             dist_to_tarp={dist_to_tarp:.2}, dist_to_frozen={dist_to_frozen:.2}"
        );

        // Sanity: the flux should be within 20% of the TARP prediction
        // (ΔT drifts slightly from 10 K during the step).
        let rel_err = (wall_gain - q_tarp).abs() / q_tarp;
        assert!(
            rel_err < 0.20,
            "wall_gain={wall_gain:.2} W deviates from TARP prediction {q_tarp:.2} W by {:.1}%",
            rel_err * 100.0
        );
    }

    const TARP_TEST_C_ZONE: f64 = 50_000.0;
    const TARP_TEST_C_SURFACE: f64 = 500_000.0;
    const TARP_TEST_AREA_M2: f64 = 10.0;
    const TARP_TEST_STATIC_R_FILM: f64 = 1.0 / 3.076;

    fn per_step_tarp_solver(
        env: &EnvironmentState,
        tilt_deg: f64,
        boundary_diagnostics: Vec<crate::thermal_solver::BoundaryDiagnosticInfo>,
    ) -> (StateSpaceModel, ThermalSolver) {
        let r_zw = 0.5;
        let a_c = DMatrix::from_row_slice(
            2,
            2,
            &[
                -1.0 / (r_zw * TARP_TEST_C_ZONE),
                1.0 / (r_zw * TARP_TEST_C_ZONE),
                1.0 / (r_zw * TARP_TEST_C_SURFACE),
                -1.0 / (r_zw * TARP_TEST_C_SURFACE),
            ],
        );
        let b_c = DMatrix::zeros(2, 2);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            ..Default::default()
        };
        let mut config = ThermalSolverConfig::new(ZoneId(1));
        config.boundary_diagnostics = boundary_diagnostics;
        config.film_coefficient_model = FilmCoefficientModel::PerStepTarp;
        config.interior_convection_injections = vec![InteriorConvectionInjection {
            surface_state_index: 1,
            zone_state_index: 0,
            area_m2: TARP_TEST_AREA_M2,
            tilt_deg,
            static_r_film_int_m2_k_w: TARP_TEST_STATIC_R_FILM,
            c_surface_j_k: TARP_TEST_C_SURFACE,
            c_zone_j_k: TARP_TEST_C_ZONE,
        }];
        let solver = ThermalSolver::new(
            model.clone(),
            wiring,
            config,
            60.0,
            env,
            env.zones[0].temperature_c,
        )
        .unwrap();
        (model, solver)
    }

    fn per_step_tarp_airflow_solver(
        env: &EnvironmentState,
        scheduled_flow: Option<f64>,
        forced_conductance_override: Option<f64>,
    ) -> ThermalSolver {
        let r_zw = 0.5;
        let a_c = DMatrix::from_row_slice(
            2,
            2,
            &[
                -1.0 / (r_zw * TARP_TEST_C_ZONE),
                1.0 / (r_zw * TARP_TEST_C_ZONE),
                1.0 / (r_zw * TARP_TEST_C_SURFACE),
                -1.0 / (r_zw * TARP_TEST_C_SURFACE),
            ],
        );
        let b_c = DMatrix::from_row_slice(
            2,
            2,
            &[
                1.0 / (r_zw * TARP_TEST_C_ZONE),
                1.0 / TARP_TEST_C_ZONE,
                0.0,
                0.0,
            ],
        );
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();
        let flow_models = scheduled_flow
            .map(|flow_m3_s| {
                let density = hares_physics::air_properties::moist_air_density_kg_m3(
                    101_325.0,
                    env.weather.outdoor_temp_c,
                    env.weather.outdoor_humidity_ratio,
                );
                let model_conductance_w_k =
                    density * flow_m3_s * hares_physics::constants::CP_DRY_AIR_J_KG_K;
                let forced_conductance_w_k =
                    forced_conductance_override.unwrap_or(model_conductance_w_k);
                let mut a_variant = a_c.clone();
                a_variant[(0, 0)] -= model_conductance_w_k / TARP_TEST_C_ZONE;
                let mut b_variant = b_c.clone();
                b_variant[(0, 0)] += model_conductance_w_k / TARP_TEST_C_ZONE;
                vec![VentilationFlowModel {
                    flow_m3_s,
                    forced_conductance_w_k,
                    unrecovered_conductance_w_k: forced_conductance_w_k,
                    model: StateSpaceModel::from_continuous(&a_variant, &b_variant, 60.0, &mapping)
                        .unwrap(),
                }]
            })
            .unwrap_or_default();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            c_zone_j_k: HashMap::from([(ZoneId(1), TARP_TEST_C_ZONE)]),
            ..Default::default()
        };
        let mut config = ThermalSolverConfig::new(ZoneId(1));
        config.infiltration = vec![(ZoneId(1), InfiltrationMethod::Ach { ach: 0.5 })];
        config.ventilation = MechanicalVentilationParams {
            flow_schedule_col: scheduled_flow.map(|_| 0),
            flow_models,
            ..MechanicalVentilationParams::default()
        };
        config.film_coefficient_model = FilmCoefficientModel::PerStepTarp;
        config.interior_convection_injections = vec![InteriorConvectionInjection {
            surface_state_index: 1,
            zone_state_index: 0,
            area_m2: TARP_TEST_AREA_M2,
            tilt_deg: 90.0,
            static_r_film_int_m2_k_w: TARP_TEST_STATIC_R_FILM,
            c_surface_j_k: TARP_TEST_C_SURFACE,
            c_zone_j_k: TARP_TEST_C_ZONE,
        }];
        ThermalSolver::new(model, wiring, config, 60.0, env, 20.0).unwrap()
    }

    /// The experimental PerStepTarp diagonal corrections travel in their own
    /// optional snapshot field and restore atomically.
    #[test]
    fn per_step_tarp_snapshot_round_trips_diagonal_couplings() {
        let env = env_for_temp(20.0, 20.0);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let (_, mut solver) = per_step_tarp_solver(&env, 90.0, Vec::new());
        solver.x = DVector::from_vec(vec![20.0, 40.0]);
        let mut out = DomainUpdate::empty(hares_types::THERMAL);
        solver
            .resolve(&ports, &env, Duration::from_secs(60), &mut out)
            .unwrap();
        let snapshot = solver.snapshot_state();
        assert!(
            snapshot
                .last_diag_coupling
                .as_ref()
                .is_some_and(|d| !d.is_empty()),
            "the applied PerStepTarp entries must be serialized in last_diag_coupling"
        );
        assert!(
            snapshot.last_coupling.is_empty(),
            "the TARP diagonal entries must not masquerade as column couplings"
        );
        let (_, mut restored) = per_step_tarp_solver(&env, 90.0, Vec::new());
        restored.restore_state(&snapshot).unwrap();
        assert_eq!(restored.snapshot_state(), snapshot);
    }

    /// Diagonal records are meaningful only when the restored solver is
    /// configured for the legacy PerStepTarp operator. Accepting them on the
    /// production film model would silently change the next direct solve.
    #[test]
    fn restore_rejects_diagonal_couplings_when_legacy_model_is_not_configured() {
        let env = env_for_temp(20.0, 5.0);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut source = per_step_tarp_airflow_solver(&env, None, None);
        source.x = DVector::from_vec(vec![20.0, 40.0]);
        let mut out = DomainUpdate::empty(hares_types::THERMAL);
        source
            .resolve(&ports, &env, Duration::from_secs(60), &mut out)
            .unwrap();
        let snapshot = source.snapshot_state();
        assert!(
            snapshot
                .last_diag_coupling
                .as_ref()
                .is_some_and(|diag| !diag.is_empty())
        );

        let mut target = per_step_tarp_airflow_solver(&env, None, None);
        target.config.film_coefficient_model = FilmCoefficientModel::AshraeSimple;
        target.diag_coupling_buf.clear();
        target.last_diag_coupling = None;
        assert_restore_rejected_atomically(&mut target, &snapshot, "PerStepTarp");
    }

    /// Snapshot validation must screen the operator the restored solve will
    /// actually use. Column and diagonal records can be invertible separately
    /// yet sum to a singular diagonal when PerStepTarp selects the legacy path.
    #[test]
    fn restore_rejects_a_singular_combined_legacy_coupling_atomically() {
        let env = env_for_temp(20.0, 5.0);
        let mut solver = per_step_tarp_airflow_solver(&env, None, None);
        solver.x = DVector::from_vec(vec![20.0, 40.0]);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut out = DomainUpdate::empty(hares_types::THERMAL);
        solver
            .resolve(&ports, &env, Duration::from_secs(60), &mut out)
            .unwrap();

        let mut bad_snap = solver.snapshot_state();
        let diag_d = bad_snap
            .last_diag_coupling
            .as_ref()
            .and_then(|diag| diag.iter().find(|&&(state, _, _)| state == 0))
            .map(|&(_, d, _)| d)
            .expect("the zone must have a diagonal correction");
        assert!(diag_d > 0.0);
        let b_zone = solver.model.b_eff()[(0, 1)];
        let signed_conductance = -(1.0 + diag_d) / b_zone;
        assert!((1.0 + signed_conductance * b_zone + diag_d).abs() <= 1e-12);
        bad_snap.last_coupling = vec![ColumnCoupling {
            state_idx: 0,
            input_col: 1,
            conductance_w_k: signed_conductance,
            driving_temp_c: 5.0,
        }];

        assert_restore_rejected_atomically(&mut solver, &bad_snap, "combined legacy coupling");
    }

    /// A singular column-only system does not reject a snapshot when the
    /// diagonal correction makes the legacy operator production uses valid.
    #[test]
    fn restore_accepts_a_column_singular_but_combined_valid_legacy_coupling() {
        let env = env_for_temp(20.0, 5.0);
        let mut solver = per_step_tarp_airflow_solver(&env, None, None);
        solver.x = DVector::from_vec(vec![20.0, 40.0]);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut out = DomainUpdate::empty(hares_types::THERMAL);
        solver
            .resolve(&ports, &env, Duration::from_secs(60), &mut out)
            .unwrap();

        let mut snap = solver.snapshot_state();
        let diag_d = snap
            .last_diag_coupling
            .as_ref()
            .and_then(|diag| diag.iter().find(|&&(state, _, _)| state == 0))
            .map(|&(_, d, _)| d)
            .expect("the zone must have a diagonal correction");
        assert!(diag_d > 0.0);
        let b_zone = solver.model.b_eff()[(0, 1)];
        let signed_conductance = -1.0 / b_zone;
        assert!((1.0 + signed_conductance * b_zone).abs() <= 1e-12);
        assert!((1.0 + signed_conductance * b_zone + diag_d).abs() > 1e-12);
        snap.last_coupling = vec![ColumnCoupling {
            state_idx: 0,
            input_col: 1,
            conductance_w_k: signed_conductance,
            driving_temp_c: 5.0,
        }];

        solver
            .restore_state(&snap)
            .expect("the combined legacy operator is invertible and must restore");
        assert_eq!(solver.snapshot_state(), snap);
        assert!(
            solver
                .solve_ideal_capacity_for_target(ZoneId(1), 21.0)
                .is_finite()
        );
    }

    /// The legacy diagonal balance includes the zone input column's
    /// within-step absorption as well as the diagonal coupling terms.
    #[test]
    fn per_step_tarp_zone_air_balance_includes_direct_input_absorption() {
        for scheduled_flow in [None, Some(0.4731)] {
            let mut env = env_for_temp(20.0, 5.0);
            if let Some(flow) = scheduled_flow {
                env.domains.schedule.payload_mut().push(flow);
            }
            let ports = PortSlots {
                thermal: vec![ThermalAccumulator {
                    zone: ZoneId(1),
                    sensible_gain_w: 500.0,
                    ..ThermalAccumulator::new(ZoneId(1))
                }],
                ..Default::default()
            };
            let mut solver = per_step_tarp_airflow_solver(&env, scheduled_flow, None);
            solver.x = DVector::from_vec(vec![20.0, 40.0]);
            let mut out = DomainUpdate::empty(hares_types::THERMAL);

            solver
                .resolve(&ports, &env, Duration::from_secs(60), &mut out)
                .unwrap();

            assert!(!solver.last_coupling.is_empty() && !solver.diag_coupling_buf.is_empty());
            assert!(
                solver.component_gains().zone_air_balance_residual_w.abs() < 1e-10,
                "the legacy zone-air balance must close with direct input and both coupling \
                 forms (scheduled flow {scheduled_flow:?}): {} W",
                solver.component_gains().zone_air_balance_residual_w
            );
        }
    }

    /// The first post-restore solve matches the written run when column
    /// couplings and PerStepTarp corrections coexist.
    #[test]
    fn per_step_tarp_restore_matches_written_legacy_solve() {
        let env = env_for_temp(20.0, 5.0);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut written = per_step_tarp_airflow_solver(&env, None, None);
        written.x = DVector::from_vec(vec![20.0, 40.0]);
        let mut out = DomainUpdate::empty(hares_types::THERMAL);
        written
            .resolve(&ports, &env, Duration::from_secs(60), &mut out)
            .unwrap();
        assert!(!written.last_coupling.is_empty() && !written.diag_coupling_buf.is_empty());

        let snapshot = written.snapshot_state();
        let expected = written.solve_ideal_capacity_for_target(ZoneId(1), 21.0);
        let mut restored = per_step_tarp_airflow_solver(&env, None, None);
        restored.restore_state(&snapshot).unwrap();
        let actual = restored.solve_ideal_capacity_for_target(ZoneId(1), 21.0);

        assert_eq!(
            actual.to_bits(),
            expected.to_bits(),
            "the restored legacy solve must match the written run: \
             actual={actual} W, expected={expected} W"
        );
    }

    #[test]
    fn per_step_tarp_fresh_restore_prepare_allocates_nothing() {
        let env = env_for_temp(20.0, 5.0);
        let ports = PortSlots::default();
        let mut source = per_step_tarp_airflow_solver(&env, None, None);
        source.x = DVector::from_vec(vec![20.0, 40.0]);
        let mut out = DomainUpdate::empty(hares_types::THERMAL);
        source
            .resolve(&ports, &env, Duration::from_secs(60), &mut out)
            .unwrap();
        let snapshot = source.snapshot_state();
        assert!(
            snapshot
                .last_diag_coupling
                .as_ref()
                .is_some_and(|diag| !diag.is_empty())
        );

        let mut restored = per_step_tarp_airflow_solver(&env, None, None).clone();
        restored.restore_state(&snapshot).unwrap();
        let before = hares_types::alloc_count::thread_allocations()
            .expect("the test counting allocator is installed");
        restored.prepare_inputs(&ports, &env).unwrap();
        let after = hares_types::alloc_count::thread_allocations()
            .expect("the test counting allocator is installed");
        assert_eq!(
            after - before,
            0,
            "a fresh PerStepTarp restore allocated {} times on its first prepare; solar-slot, \
             diagonal, and column scratch must all be rehydrated",
            after - before,
        );
    }

    /// A signed scheduled-flow residual and a diagonal correction can cancel
    /// the legacy divisor even while the production Woodbury matrix is
    /// invertible. The runtime path must reject that operator before stepping.
    #[test]
    fn per_step_tarp_rejects_a_singular_combined_legacy_divisor_at_runtime() {
        let flow_m3_s = 0.4731;
        let mut env = env_for_temp(20.0, 5.0);
        env.domains.schedule.payload_mut().push(flow_m3_s);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut solver = per_step_tarp_airflow_solver(&env, Some(flow_m3_s), None);
        solver.x = DVector::from_vec(vec![20.0, 40.0]);
        let (_u, _latent) = solver
            .build_input_vector(&ports, &env, true, AirflowControl::default())
            .unwrap();
        let h_tarp = hares_physics::film_coefficients::tarp_h_natural(90.0, 20.0, false);
        let delta_h = h_tarp - 1.0 / TARP_TEST_STATIC_R_FILM;
        let diag_d = 60.0 * delta_h * TARP_TEST_AREA_M2 / TARP_TEST_C_ZONE;
        let b_zone = solver.model_for_step().b_eff()[(0, 1)];
        let signed_conductance = -(1.0 + diag_d) / b_zone;
        let h_total = solver.infiltration_buf[0].h_inf_w_k;
        let forced_conductance = h_total - signed_conductance;
        assert!((1.0 + signed_conductance * b_zone + diag_d).abs() <= 1e-12);
        assert!((1.0 + signed_conductance * b_zone).abs() > 0.0);
        let mut solver =
            per_step_tarp_airflow_solver(&env, Some(flow_m3_s), Some(forced_conductance));
        solver.x = DVector::from_vec(vec![20.0, 40.0]);

        let result = solver.resolve_new(&ports, &env, Duration::from_secs(60));
        let err = result.expect_err("a singular combined legacy divisor must fail the step");
        assert!(
            err.to_string().contains("legacy") && err.to_string().contains("divisor"),
            "the failure must name the singular legacy operator: {err}"
        );
    }

    /// The experimental legacy operator must not require the column-only
    /// Woodbury matrix to be invertible when its diagonal correction makes the
    /// combined operator valid.
    #[test]
    fn per_step_tarp_accepts_a_column_singular_but_combined_valid_legacy_coupling() {
        let flow_m3_s = 0.4731;
        let mut env = env_for_temp(20.0, 5.0);
        env.domains.schedule.payload_mut().push(flow_m3_s);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut solver = per_step_tarp_airflow_solver(&env, Some(flow_m3_s), None);
        solver.x = DVector::from_vec(vec![20.0, 40.0]);
        let (_u, _latent) = solver
            .build_input_vector(&ports, &env, true, AirflowControl::default())
            .unwrap();
        let b_zone = solver.model_for_step().b_eff()[(0, 1)];
        let signed_conductance = -1.0 / b_zone;
        let forced_conductance = solver.infiltration_buf[0].h_inf_w_k - signed_conductance;
        let mut solver =
            per_step_tarp_airflow_solver(&env, Some(flow_m3_s), Some(forced_conductance));
        solver.x = DVector::from_vec(vec![20.0, 40.0]);

        solver
            .prepare_inputs_inner(&ports, &env, AirflowControl::default())
            .expect("the prepared combined legacy operator must be valid");
        let prepared = solver.snapshot_state();
        assert!(
            prepared
                .last_diag_coupling
                .as_ref()
                .is_some_and(|diag| !diag.is_empty())
        );
        let prepared_capacity = solver.solve_ideal_capacity_for_target(ZoneId(1), 21.0);
        assert!(
            prepared_capacity.is_finite() && prepared_capacity != 0.0,
            "the prepared ideal solve must use the valid combined legacy operator: \
             {prepared_capacity}"
        );

        solver
            .resolve_new(&ports, &env, Duration::from_secs(60))
            .expect("the combined legacy operator is invertible and must step");
        assert!(solver.x.iter().all(|value| value.is_finite()));
        assert!(
            solver
                .last_diag_coupling
                .as_ref()
                .is_some_and(|diag| !diag.is_empty())
        );
        let expected_model = solver.model_for_step().clone();
        let mut expected = DVector::zeros(2);
        expected_model.step_with_identity_coupling_into(
            &DVector::from_vec(vec![20.0, 40.0]),
            &solver.last_u,
            &mut expected,
            &solver.legacy_coupling_buf,
        );
        assert_state_bits_equal(&solver.x, &expected, "combined legacy runtime step");
    }

    /// Both non-vertical TARP consumers use the same coefficient as a direct
    /// evaluation: the injection determines the next state, and the diagnostic
    /// determines the reported wall gain from that state. A steady-state entry
    /// precedes the RC diagnostic so their parallel tilt storage must preserve
    /// the config's indexing rather than compacting only RC entries.
    #[test]
    fn non_vertical_tarp_paths_match_direct_correlation_bitwise() {
        let env = env_for_temp(20.0, 20.0);
        let tilt_deg = 0.0;
        let (model, mut solver) = per_step_tarp_solver(
            &env,
            tilt_deg,
            vec![
                crate::thermal_solver::BoundaryDiagnosticInfo::SteadyState {
                    zone_id: ZoneId(1),
                    ua_w_k: 0.0,
                    driving_temp: DrivingTemp::Outdoor,
                    category: BoundaryCategory::Floor,
                    surface_id: None,
                },
                crate::thermal_solver::BoundaryDiagnosticInfo::RCNode {
                    inner_state_index: 1,
                    zone_id: ZoneId(1),
                    area_m2: TARP_TEST_AREA_M2,
                    tilt_deg,
                    radiation_frac: 1.0,
                    category: BoundaryCategory::Wall,
                },
            ],
        );
        // A roof-class surface (tilt 0, outward normal up) takes the enhanced
        // branch when the zone is warmer than the surface, matching the
        // EnergyPlus branch criterion `(T_zone - T_surface)·cos(tilt) > 0`.
        let x_initial = DVector::from_vec(vec![40.0, 20.0]);
        solver.x.copy_from(&x_initial);

        let delta_t_k = 20.0;
        let above_hotter = (40.0 - 20.0) * libm::cos(tilt_deg.to_radians()) > 0.0;
        let h_tarp =
            hares_physics::film_coefficients::tarp_h_natural(tilt_deg, delta_t_k, above_hotter);
        let delta_h = h_tarp - 1.0 / TARP_TEST_STATIC_R_FILM;
        assert!(delta_h > 0.0, "the fixture must apply the correction");
        let d_surface = 60.0 * delta_h * TARP_TEST_AREA_M2 / TARP_TEST_C_SURFACE;
        let d_zone = 60.0 * delta_h * TARP_TEST_AREA_M2 / TARP_TEST_C_ZONE;
        let couplings = [
            (
                1,
                d_surface,
                60.0 * delta_h * TARP_TEST_AREA_M2 * 40.0 / TARP_TEST_C_SURFACE,
            ),
            (
                0,
                d_zone,
                60.0 * delta_h * TARP_TEST_AREA_M2 * 20.0 / TARP_TEST_C_ZONE,
            ),
        ];
        let mut expected = DVector::zeros(2);
        model.step_with_identity_coupling_into(
            &x_initial,
            &DVector::zeros(2),
            &mut expected,
            &couplings,
        );

        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut update = DomainUpdate::empty(hares_types::THERMAL);
        solver
            .resolve(&ports, &env, Duration::from_secs(60), &mut update)
            .unwrap();
        assert_state_bits_equal(&solver.x, &expected, "non-vertical TARP injection");

        let t_surface = expected[1];
        let t_zone = expected[0];
        let delta_t_k = (t_surface - t_zone).abs().max(0.1);
        let h_nat = hares_physics::film_coefficients::tarp_h_natural(
            tilt_deg,
            delta_t_k,
            t_surface > t_zone,
        );
        let expected_wall_w = h_nat * TARP_TEST_AREA_M2 * (t_surface - t_zone);
        assert_eq!(
            solver.component_gains().wall_heat_gain_w.to_bits(),
            expected_wall_w.to_bits(),
            "the diagnostic must use the direct non-vertical TARP coefficient"
        );
    }

    /// The withheld-TARP-correction counter counts the documented
    /// withheld-correction limitation's reach when the per-step correction
    /// is armed. The armed solver
    /// (PerStepTarp, one interior-convection injection, vertical wall,
    /// static film 1/3.076) runs one step at two states:
    ///
    /// - Wall at 21 °C, zone at 20 °C (ΔT = 1 K): the TARP coefficient
    ///   1.31·ΔT^(1/3) = 1.31 W/(m²·K) sits below the frozen static
    ///   3.076, the correction is withheld (the A-matrix's frozen value
    ///   stands), and the counter reads 1.
    /// - Wall at 40 °C, zone at 20 °C (ΔT = 20 K): the TARP coefficient
    ///   1.31·20^(1/3) = 3.556 W/(m²·K) exceeds the frozen static, the
    ///   correction applies, and the counter reads 0.
    ///
    /// The thresholds are the two correlations' own crossover: the TARP
    /// coefficient passes the ASHRAE Simple vertical value first at
    /// ΔT = (3.076/1.31)³ ≈ 16.8 K (Walton 1983 NBSSIR 83-2655 Eqs. 90-92
    /// against ASHRAE 1985 Table 1).
    #[test]
    fn tarp_negative_delta_skip_counter_counts_the_withheld_correction() {
        let env = env_for_temp(20.0, 20.0);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        // ΔT = 1 K: the TARP coefficient sits below the frozen static, the
        // correction is withheld, the counter reads the skip.
        let (_, mut solver) = per_step_tarp_solver(&env, 90.0, Vec::new());
        solver.x[0] = 20.0;
        solver.x[1] = 21.0;
        let mut update = DomainUpdate::empty(hares_types::THERMAL);
        solver
            .resolve(&ports, &env, Duration::from_secs(60), &mut update)
            .unwrap();
        assert_eq!(
            solver.component_gains().tarp_negative_delta_skips,
            1,
            "the withheld correction at ΔT = 1 K is the documented limitation's \
             one counted skip"
        );

        // ΔT = 20 K: the TARP coefficient exceeds the frozen static, the
        // correction applies, the counter reads zero.
        let (_, mut solver) = per_step_tarp_solver(&env, 90.0, Vec::new());
        solver.x[0] = 20.0;
        solver.x[1] = 40.0;
        let mut update = DomainUpdate::empty(hares_types::THERMAL);
        solver
            .resolve(&ports, &env, Duration::from_secs(60), &mut update)
            .unwrap();
        assert_eq!(
            solver.component_gains().tarp_negative_delta_skips,
            0,
            "the applied correction at ΔT = 20 K counts no skip"
        );
    }

    /// `port_convective_w` in `EnvelopeComponentGains` is populated from the
    /// convective accumulator slot (`sensible_gain_w`), not from the radiant
    /// slot (`radiant_gain_w`) or their sum. This round-trip exercises the full
    /// `prepare_inputs` path and would catch a regression where a struct literal
    /// wires the wrong accumulator to the wrong field.
    #[test]
    fn port_convective_w_comes_from_sensible_gain_w_not_radiant_or_sum() {
        let env = env_for_temp(22.0, 10.0);
        let mut solver = one_zone_solver(&env);

        let convect = 500.0_f64;
        let radiant = 200.0_f64;
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: ZoneId(1),
                sensible_gain_w: convect,
                radiant_gain_w: radiant,
                latent_gain_w: 0.0,
                shortwave_gain_w: 0.0,
                sensible_by_category: [0.0; hares_types::THERMAL_CATEGORY_COUNT],
                radiant_by_category: [0.0; hares_types::THERMAL_CATEGORY_COUNT],
                latent_by_category: [0.0; hares_types::THERMAL_CATEGORY_COUNT],
            }],
            electrical: Default::default(),
            fuel: Default::default(),
            fluid: vec![],
            custom: vec![],
            humidity: vec![],
            electrical_sub_buses: Vec::new(),
        };

        solver.prepare_inputs(&ports, &env).unwrap();
        let gains = solver.component_gains();

        assert!(
            (gains.port_convective_w - convect).abs() < 1e-9,
            "port_convective_w should come from sensible_gain_w ({} W), got {} W",
            convect,
            gains.port_convective_w
        );
        assert!(
            (gains.port_radiant_w - radiant).abs() < 1e-9,
            "port_radiant_w should come from radiant_gain_w ({} W), got {} W",
            radiant,
            gains.port_radiant_w
        );
    }

    /// `jacket_loss_w` sums `ThermalCategory::JacketLoss` across all zone
    /// accumulators, not just the indoor zone. Water heaters and boilers in
    /// unconditioned zones (garage, basement) deposit jacket losses into that
    /// zone's accumulator; the diagnostic must capture them all.
    #[test]
    fn jacket_loss_w_sums_across_all_zones() {
        let indoor = ZoneId(1);
        let garage = ZoneId(2);

        let env = EnvironmentState {
            zones: vec![
                ZoneState {
                    id: indoor,
                    temperature_c: 20.0,
                    humidity_ratio: 0.008,
                    volume_m3: 200.0,
                },
                ZoneState {
                    id: garage,
                    temperature_c: 10.0,
                    humidity_ratio: 0.004,
                    volume_m3: 100.0,
                },
            ],
            ..env_for_temp(20.0, 5.0)
        };

        // Two independent 1R1C zones, each with one sensible input.
        let r = 2.0;
        let c = 50_000.0;
        let a_c = DMatrix::from_row_slice(2, 2, &[-1.0 / (r * c), 0.0, 0.0, -1.0 / (r * c)]);
        // Inputs: [T_out, H_zone1, H_zone2]
        let b_c = DMatrix::from_row_slice(
            2,
            3,
            &[1.0 / (r * c), 1.0 / c, 0.0, 1.0 / (r * c), 0.0, 1.0 / c],
        );
        let mapping = OutputMapping {
            output_count: 2,
            node_to_output: vec![(0, 0, 1.0), (1, 1, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();

        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(indoor, 0), (garage, 1)]),
            zone_output_indices: HashMap::from([(indoor, 0), (garage, 1)]),
            zone_sensible_input_indices: HashMap::from([(indoor, 1), (garage, 2)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };
        let config = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            indoor_zone_id: indoor,
            window_properties: HashMap::new(),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),
            exterior_surfaces: vec![],
            interior_lwr_zones: vec![],
            infiltration: vec![],
            ventilation_flow_m3_s: 0.0,
            ventilation: MechanicalVentilationParams::default(),
            natural_ventilation: Vec::new(),
            doorways: Vec::new(),
            multi_zone: false,
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            interior_solar_zones: Vec::new(),
            boundary_diagnostics: Vec::new(),
            film_coefficient_model: FilmCoefficientModel::default(),
            interior_convection_injections: Vec::new(),
            floor_buoyancy_surfaces: Vec::new(),
            ideal_capacity_degraded_threshold: 3,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        };

        let mut solver = ThermalSolver::new(
            model,
            wiring,
            config,
            60.0,
            &env,
            env.zones[0].temperature_c,
        )
        .unwrap();
        solver.x[0] = 20.0;
        solver.x[1] = 10.0;

        let indoor_jacket = 300.0_f64;
        let garage_jacket = 150.0_f64;

        let ports = PortSlots {
            thermal: vec![
                ThermalAccumulator {
                    zone: indoor,
                    sensible_gain_w: indoor_jacket,
                    radiant_gain_w: 0.0,
                    latent_gain_w: 0.0,
                    shortwave_gain_w: 0.0,
                    sensible_by_category: {
                        let mut a = [0.0_f64; hares_types::THERMAL_CATEGORY_COUNT];
                        a[ThermalCategory::JacketLoss.index()] = indoor_jacket;
                        a
                    },
                    radiant_by_category: [0.0_f64; hares_types::THERMAL_CATEGORY_COUNT],
                    latent_by_category: [0.0_f64; hares_types::THERMAL_CATEGORY_COUNT],
                },
                ThermalAccumulator {
                    zone: garage,
                    sensible_gain_w: garage_jacket,
                    radiant_gain_w: 0.0,
                    latent_gain_w: 0.0,
                    shortwave_gain_w: 0.0,
                    sensible_by_category: {
                        let mut a = [0.0_f64; hares_types::THERMAL_CATEGORY_COUNT];
                        a[ThermalCategory::JacketLoss.index()] = garage_jacket;
                        a
                    },
                    radiant_by_category: [0.0_f64; hares_types::THERMAL_CATEGORY_COUNT],
                    latent_by_category: [0.0_f64; hares_types::THERMAL_CATEGORY_COUNT],
                },
            ],
            ..Default::default()
        };

        solver.prepare_inputs(&ports, &env).unwrap();
        let gains = solver.component_gains();

        let expected_total = indoor_jacket + garage_jacket;
        assert!(
            (gains.jacket_loss_w - expected_total).abs() < 1e-9,
            "jacket_loss_w ({}) should be the sum of indoor ({} W) and garage ({} W) jacket losses = {} W",
            gains.jacket_loss_w,
            indoor_jacket,
            garage_jacket,
            expected_total,
        );
        assert_eq!(
            gains.indoor_jacket_loss_w, indoor_jacket,
            "the indoor balance must not include the garage jacket loss"
        );

        // When only the indoor zone has jacket loss, it should still equal the zone contribution.
        let ports_indoor_only = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: indoor,
                sensible_gain_w: indoor_jacket,
                radiant_gain_w: 0.0,
                latent_gain_w: 0.0,
                shortwave_gain_w: 0.0,
                sensible_by_category: {
                    let mut a = [0.0_f64; hares_types::THERMAL_CATEGORY_COUNT];
                    a[ThermalCategory::JacketLoss.index()] = indoor_jacket;
                    a
                },
                radiant_by_category: [0.0_f64; hares_types::THERMAL_CATEGORY_COUNT],
                latent_by_category: [0.0_f64; hares_types::THERMAL_CATEGORY_COUNT],
            }],
            ..Default::default()
        };

        solver.prepare_inputs(&ports_indoor_only, &env).unwrap();
        let gains = solver.component_gains();

        assert!(
            (gains.jacket_loss_w - indoor_jacket).abs() < 1e-9,
            "jacket_loss_w ({}) should equal indoor-only jacket loss ({})",
            gains.jacket_loss_w,
            indoor_jacket,
        );
        assert_eq!(gains.indoor_jacket_loss_w, indoor_jacket);

        // When only the unconditioned zone has jacket loss, it should still be captured.
        let ports_garage_only = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: garage,
                sensible_gain_w: garage_jacket,
                radiant_gain_w: 0.0,
                latent_gain_w: 0.0,
                shortwave_gain_w: 0.0,
                sensible_by_category: {
                    let mut a = [0.0_f64; hares_types::THERMAL_CATEGORY_COUNT];
                    a[ThermalCategory::JacketLoss.index()] = garage_jacket;
                    a
                },
                radiant_by_category: [0.0_f64; hares_types::THERMAL_CATEGORY_COUNT],
                latent_by_category: [0.0_f64; hares_types::THERMAL_CATEGORY_COUNT],
            }],
            ..Default::default()
        };

        solver.prepare_inputs(&ports_garage_only, &env).unwrap();
        let gains = solver.component_gains();

        assert!(
            (gains.jacket_loss_w - garage_jacket).abs() < 1e-9,
            "jacket_loss_w ({}) should capture garage-only jacket loss ({})",
            gains.jacket_loss_w,
            garage_jacket,
        );
        assert_eq!(
            gains.indoor_jacket_loss_w, 0.0,
            "garage-only jacket loss must not enter the indoor balance"
        );
    }

    /// `jacket_loss_by_zone` captures per-zone jacket loss breakdown when
    /// the `observe` feature is enabled, helping verify equipment in
    /// unconditioned zones produces expected output.
    #[cfg(feature = "observe")]
    #[test]
    fn jacket_loss_by_zone_captures_all_zone_contributions() {
        let indoor = ZoneId(1);
        let garage = ZoneId(2);

        let env = EnvironmentState {
            zones: vec![
                ZoneState {
                    id: indoor,
                    temperature_c: 20.0,
                    humidity_ratio: 0.008,
                    volume_m3: 200.0,
                },
                ZoneState {
                    id: garage,
                    temperature_c: 10.0,
                    humidity_ratio: 0.004,
                    volume_m3: 100.0,
                },
            ],
            ..env_for_temp(20.0, 5.0)
        };

        let r = 2.0;
        let c = 50_000.0;
        let a_c = DMatrix::from_row_slice(2, 2, &[-1.0 / (r * c), 0.0, 0.0, -1.0 / (r * c)]);
        let b_c = DMatrix::from_row_slice(
            2,
            3,
            &[1.0 / (r * c), 1.0 / c, 0.0, 1.0 / (r * c), 0.0, 1.0 / c],
        );
        let mapping = OutputMapping {
            output_count: 2,
            node_to_output: vec![(0, 0, 1.0), (1, 1, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();

        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(indoor, 0), (garage, 1)]),
            zone_output_indices: HashMap::from([(indoor, 0), (garage, 1)]),
            zone_sensible_input_indices: HashMap::from([(indoor, 1), (garage, 2)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };
        let config = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            indoor_zone_id: indoor,
            window_properties: HashMap::new(),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),
            exterior_surfaces: vec![],
            interior_lwr_zones: vec![],
            infiltration: vec![],
            ventilation_flow_m3_s: 0.0,
            ventilation: MechanicalVentilationParams::default(),
            natural_ventilation: Vec::new(),
            doorways: Vec::new(),
            multi_zone: false,
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            interior_solar_zones: Vec::new(),
            boundary_diagnostics: Vec::new(),
            film_coefficient_model: FilmCoefficientModel::default(),
            interior_convection_injections: Vec::new(),
            floor_buoyancy_surfaces: Vec::new(),
            ideal_capacity_degraded_threshold: 3,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        };

        let mut solver = ThermalSolver::new(
            model,
            wiring,
            config,
            60.0,
            &env,
            env.zones[0].temperature_c,
        )
        .unwrap();
        solver.x[0] = 20.0;
        solver.x[1] = 10.0;

        let indoor_jacket = 250.0_f64;
        let garage_jacket = 180.0_f64;

        let ports = PortSlots {
            thermal: vec![
                ThermalAccumulator {
                    zone: indoor,
                    sensible_gain_w: indoor_jacket,
                    radiant_gain_w: 0.0,
                    latent_gain_w: 0.0,
                    shortwave_gain_w: 0.0,
                    sensible_by_category: {
                        let mut a = [0.0_f64; hares_types::THERMAL_CATEGORY_COUNT];
                        a[ThermalCategory::JacketLoss.index()] = indoor_jacket;
                        a
                    },
                    radiant_by_category: [0.0_f64; hares_types::THERMAL_CATEGORY_COUNT],
                    latent_by_category: [0.0_f64; hares_types::THERMAL_CATEGORY_COUNT],
                },
                ThermalAccumulator {
                    zone: garage,
                    sensible_gain_w: garage_jacket,
                    radiant_gain_w: 0.0,
                    latent_gain_w: 0.0,
                    shortwave_gain_w: 0.0,
                    sensible_by_category: {
                        let mut a = [0.0_f64; hares_types::THERMAL_CATEGORY_COUNT];
                        a[ThermalCategory::JacketLoss.index()] = garage_jacket;
                        a
                    },
                    radiant_by_category: [0.0_f64; hares_types::THERMAL_CATEGORY_COUNT],
                    latent_by_category: [0.0_f64; hares_types::THERMAL_CATEGORY_COUNT],
                },
            ],
            ..Default::default()
        };

        solver.prepare_inputs(&ports, &env).unwrap();
        let gains = solver.component_gains();

        let by_zone: std::collections::HashMap<ZoneId, f64> =
            gains.jacket_loss_by_zone.iter().copied().collect();
        assert!(
            (by_zone.get(&indoor).copied().unwrap_or(0.0) - indoor_jacket).abs() < 1e-9,
            "jacket_loss_by_zone[{}] equals {} W, expected {} W",
            indoor,
            by_zone.get(&indoor).copied().unwrap_or(0.0),
            indoor_jacket,
        );
        assert!(
            (by_zone.get(&garage).copied().unwrap_or(0.0) - garage_jacket).abs() < 1e-9,
            "jacket_loss_by_zone[{}] equals {} W, expected {} W",
            garage,
            by_zone.get(&garage).copied().unwrap_or(0.0),
            garage_jacket,
        );
    }

    /// The AFN natural ventilation observe fields populate in
    /// `EnvelopeComponentGains` after a solver step with a warm zone, proving
    /// the wiring from `InfiltrationCoupling` through
    /// `ThermalSolver::prepare_inputs` is correct.
    #[cfg(feature = "observe")]
    #[test]
    fn natural_ventilation_observe_fields_reach_component_gains() {
        let r = 2.0;
        let c = 50_000.0;
        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (r * c)]);
        let b_c = DMatrix::from_row_slice(1, 2, &[1.0 / (r * c), 1.0 / c]);
        let mapping = crate::state_space::OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };
        let config = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            indoor_zone_id: ZoneId(1),
            window_properties: HashMap::new(),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),
            exterior_surfaces: vec![],
            interior_lwr_zones: vec![],
            interior_solar_zones: Vec::new(),
            infiltration: vec![],
            ventilation_flow_m3_s: 0.0,
            ventilation: MechanicalVentilationParams::default(),
            natural_ventilation: vec![(ZoneId(1), NaturalVentilationConfig::from_window_area(1.0))],
            doorways: Vec::new(),
            multi_zone: false,
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            film_coefficient_model: FilmCoefficientModel::default(),
            interior_convection_injections: Vec::new(),
            floor_buoyancy_surfaces: Vec::new(),
            boundary_diagnostics: Vec::new(),
            ideal_capacity_degraded_threshold: 3,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        };

        let env = env_for_temp(26.0, 18.0);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        let mut solver = ThermalSolver::new(model, wiring, config, 60.0, &env, 26.0).unwrap();
        solver.x[0] = 26.0;
        solver.prepare_inputs(&ports, &env).unwrap();
        let gains = solver.component_gains();

        assert!(
            gains.natural_ventilation_afn_m3_s > 0.0,
            "afn_m3_s = {} must be > 0 under a warm zone",
            gains.natural_ventilation_afn_m3_s
        );
        assert!(
            gains.natural_ventilation_zone_pressure_pa.is_finite(),
            "zone_pressure_pa = {} must be finite",
            gains.natural_ventilation_zone_pressure_pa
        );
        assert!(
            gains.natural_ventilation_iterations > 0.0,
            "iterations = {} must be positive",
            gains.natural_ventilation_iterations
        );
        assert!(
            gains.natural_ventilation_mass_residual_kg_s.is_finite(),
            "mass_residual_kg_s = {} must be finite",
            gains.natural_ventilation_mass_residual_kg_s
        );
    }

    // ── restore_state atomicity: validation before mutation ──────────────

    /// Asserts `restore_state` rejects `bad_snap` with an error naming
    /// `expected_in_error` and, because it validates every field before
    /// mutating any, leaves every piece of snapshotted state as it was.
    fn assert_restore_rejected_atomically(
        solver: &mut ThermalSolver,
        bad_snap: &ThermalSnapshot,
        expected_in_error: &str,
    ) {
        let before = solver.snapshot_state();
        let err = solver
            .restore_state(bad_snap)
            .expect_err("an invalid snapshot must be rejected");
        assert!(
            err.to_string().contains(expected_in_error),
            "the rejection must name '{expected_in_error}'; got: {err}"
        );
        assert!(
            matches!(
                err,
                ThermalSolverError::InvalidSnapshot(_)
                    | ThermalSolverError::InvalidVentilationRecovery { .. }
            ),
            "a restore must reject with a snapshot error, got: {err:?}"
        );
        assert_eq!(
            solver.snapshot_state(),
            before,
            "solver state must be unchanged after a rejected restore (atomicity)"
        );
    }

    #[test]
    fn restore_state_rejects_non_finite_x_and_leaves_solver_unchanged() {
        let env = env_for_temp(22.0, 5.0);
        let mut solver = one_zone_solver(&env);
        let bad_snap = ThermalSnapshot {
            x: vec![f64::NAN],
            ..solver.snapshot_state()
        };
        assert_restore_rejected_atomically(&mut solver, &bad_snap, "non-finite x[0]");
    }

    #[test]
    fn restore_state_rejects_non_finite_last_u_and_leaves_solver_unchanged() {
        let env = env_for_temp(22.0, 5.0);
        let mut solver = one_zone_solver(&env);
        let bad_snap = ThermalSnapshot {
            last_u: vec![f64::NAN, 0.0],
            ..solver.snapshot_state()
        };
        assert_restore_rejected_atomically(&mut solver, &bad_snap, "non-finite last_u[0]");
    }

    #[test]
    fn validate_snapshot_success_allocates_nothing_with_seventeen_couplings() {
        let n = crate::state_space::MAX_STACK_COUPLINGS + 1;
        let identity = DMatrix::identity(n, n);
        let model = StateSpaceModel::from_discrete(
            identity.clone() * 0.5,
            identity.clone() * 0.1,
            identity,
            DMatrix::zeros(n, n),
        )
        .expect("model builds");
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 0)]),
            ..Default::default()
        };
        let exterior_surfaces = (1..n)
            .map(|index| ExteriorSurfaceInfo {
                surface_id: index as u32,
                state_index: index,
                input_index: index,
                area_m2: 10.0,
                emissivity: 0.9,
                tilt_deg: 90.0,
                azimuth_deg: 0.0,
                rad_frac: 0.0,
                rad_res_k_w: 0.0,
                local_wind_factor: 1.0,
                roughness_factor: 1.0,
                baseline_conductance_w_k: 10.0,
                absorptance: 0.7,
                boundary_category: None,
                u_factor_w_m2_k: 0.0,
                h_out_w_m2_k: 0.0,
                sky_dome_factor: 1.0,
            })
            .collect();
        let config = ThermalSolverConfig {
            exterior_surfaces,
            infiltration: vec![(ZoneId(1), InfiltrationMethod::Ach { ach: 0.5 })],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let env = env_for_temp(22.0, 5.0);
        let mut solver =
            ThermalSolver::new(model, wiring, config, 60.0, &env, 22.0).expect("solver builds");
        let ports = PortSlots::default();
        let mut out = DomainUpdate::empty(hares_types::THERMAL);
        solver.prepare_inputs(&ports, &env).expect("prepare");
        solver.integrate(&ports, &env, &mut out).expect("integrate");
        let snapshot = solver.snapshot_state();
        assert_eq!(
            snapshot.last_coupling.len(),
            n,
            "precondition: one infiltration and sixteen exterior LWR couplings are active"
        );

        let cloned_solver = solver.clone();
        for (label, candidate) in [("original", &solver), ("clone", &cloned_solver)] {
            let before = hares_types::alloc_count::thread_allocations()
                .expect("the test build installs the counting allocator");
            candidate
                .validate_snapshot(&snapshot)
                .expect("valid snapshot must pass");
            let after = hares_types::alloc_count::thread_allocations()
                .expect("the test build installs the counting allocator");

            assert_eq!(
                after - before,
                0,
                "{label} successful validation allocated with {n} supported column couplings"
            );
        }
    }

    #[test]
    fn restore_state_rejects_a_last_u_of_the_wrong_length() {
        let env = env_for_temp(22.0, 5.0);
        let mut solver = one_zone_solver(&env);
        let bad_snap = ThermalSnapshot {
            last_u: vec![],
            ..solver.snapshot_state()
        };
        assert_restore_rejected_atomically(&mut solver, &bad_snap, "last_u length");
    }

    #[test]
    fn restore_state_rejects_a_floor_buoyancy_pre_u_this_solver_does_not_configure() {
        // A solver with no floor buoyancy surface snapshots an empty
        // pre-buoyancy background; a snapshot carrying one is from a
        // differently configured solver and must be rejected before the fold
        // can index it.
        let env = env_for_temp(22.0, 5.0);
        let mut solver = one_zone_solver(&env);
        let bad_snap = ThermalSnapshot {
            floor_buoyancy_pre_u: vec![0.0],
            ..solver.snapshot_state()
        };
        assert_restore_rejected_atomically(&mut solver, &bad_snap, "floor_buoyancy_pre_u length");
    }

    #[test]
    fn restore_state_rejects_unprepared_snapshot_with_non_zero_late_port_delta() {
        // A freshly constructed solver is in the unprepared phase: no prepare
        // or integrate has committed, so a non-zero late-arrival delta cannot
        // exist and must be rejected atomically before any solve can apply it.
        let env = env_for_temp(22.0, 5.0);
        let mut solver = one_zone_solver(&env);
        let mut bad_snap = solver.snapshot_state();
        bad_snap.late_non_hvac_port_input_delta[1] = 300.0;
        assert_restore_rejected_atomically(
            &mut solver,
            &bad_snap,
            "late_non_hvac_port_input_delta",
        );
    }

    #[test]
    fn restore_state_rejects_invalid_non_port_zone_input_w_and_leaves_solver_unchanged() {
        let env = env_for_temp(22.0, 5.0);
        let mut solver = one_zone_solver(&env);
        let valid = solver.snapshot_state();
        for (non_port_zone_input_w, expected_in_error) in [
            (vec![(ZoneId(9), 10.0)], "does not solve"),
            (vec![(ZoneId(1), f64::NAN)], "non_port_zone_input_w[0]"),
            (
                vec![(ZoneId(1), 1.0), (ZoneId(1), 2.0)],
                "strictly increasing zone order",
            ),
        ] {
            let bad_snap = ThermalSnapshot {
                non_port_zone_input_w,
                ..valid.clone()
            };
            assert_restore_rejected_atomically(&mut solver, &bad_snap, expected_in_error);
        }
    }

    #[test]
    fn restore_state_rejects_unprepared_snapshot_carrying_committed_state() {
        let env = env_for_temp(22.0, 5.0);
        let mut solver = one_zone_solver(&env);
        let valid = solver.snapshot_state();
        let zone_state = solver.wiring.zone_state_indices[&ZoneId(1)];
        let zone_input = solver.wiring.zone_sensible_input_indices[&ZoneId(1)];
        let mut non_zero_port = valid.non_hvac_port_input_w.clone();
        non_zero_port[zone_input] = 250.0;

        for (bad_snap, expected_in_error) in [
            (
                ThermalSnapshot {
                    non_port_zone_input_w: vec![(ZoneId(1), 120.0)],
                    ..valid.clone()
                },
                "non_port_zone_input_w",
            ),
            (
                ThermalSnapshot {
                    non_hvac_zone_input_w: vec![(ZoneId(1), 80.0)],
                    ..valid.clone()
                },
                "non_hvac_zone_input_w",
            ),
            (
                ThermalSnapshot {
                    non_hvac_port_input_w: non_zero_port,
                    ..valid.clone()
                },
                "non_hvac_port_input_w",
            ),
            (
                ThermalSnapshot {
                    last_coupling: vec![ColumnCoupling {
                        state_idx: zone_state,
                        input_col: zone_input,
                        conductance_w_k: 0.1,
                        driving_temp_c: 20.0,
                    }],
                    ..valid.clone()
                },
                "last_coupling",
            ),
        ] {
            assert_restore_rejected_atomically(&mut solver, &bad_snap, expected_in_error);
        }

        let mut floor_solver = ThermalSolver::new(
            discrete_floor_model(),
            discrete_floor_wiring(),
            ThermalSolverConfig {
                floor_buoyancy_surfaces: vec![discrete_floor_surface()],
                ..ThermalSolverConfig::new(ZoneId(1))
            },
            60.0,
            &env,
            22.0,
        )
        .unwrap();
        let mut non_zero_pre_u = floor_solver.snapshot_state();
        non_zero_pre_u.floor_buoyancy_pre_u[0] = 10.0;
        assert_restore_rejected_atomically(
            &mut floor_solver,
            &non_zero_pre_u,
            "floor_buoyancy_pre_u",
        );

        let (_, mut tarp_solver) = per_step_tarp_solver(&env, 90.0, Vec::new());
        let mut non_empty_diag = tarp_solver.snapshot_state();
        non_empty_diag.last_diag_coupling = Some(vec![(0, 0.5, 1.0)]);
        assert_restore_rejected_atomically(&mut tarp_solver, &non_empty_diag, "last_diag_coupling");
    }

    #[test]
    fn restore_state_rejects_an_envelope_state_of_the_wrong_length() {
        // The assembled chain's state count is a model property (the
        // band-limited reduction takes the default synthetic building from
        // 91 states to 31), so a checkpoint written against a different
        // model's count must be rejected before any mutation rather than
        // restored into the shorter solver.
        let env = env_for_temp(22.0, 5.0);
        let mut solver = one_zone_solver(&env);
        let mut stale = solver.snapshot_state();
        stale.x.push(0.0);
        assert_restore_rejected_atomically(&mut solver, &stale, "x length");
    }

    #[test]
    fn restore_state_rejects_invalid_coupling_state_and_leaves_solver_unchanged() {
        let env = env_for_temp(22.0, 5.0);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut solver = solver_with_infiltration(&env, InfiltrationMethod::Ach { ach: 0.5 });
        solver.prepare_inputs(&ports, &env).unwrap();
        let valid = solver.snapshot_state();
        let n_states = valid.x.len();
        let zone_state = solver.wiring.zone_state_indices[&ZoneId(1)];
        let zone_input = solver.wiring.zone_sensible_input_indices[&ZoneId(1)];
        let b_zone = solver.model.b_eff()[(zone_state, zone_input)];
        let singular_h = -1.0 / b_zone;

        for (bad_couplings, expected_in_error) in [
            (
                vec![ColumnCoupling {
                    state_idx: n_states,
                    input_col: zone_input,
                    conductance_w_k: 0.1,
                    driving_temp_c: 20.0,
                }],
                "last_coupling[0]",
            ),
            (
                vec![ColumnCoupling {
                    state_idx: zone_state,
                    input_col: solver.model.input_dim(),
                    conductance_w_k: 0.1,
                    driving_temp_c: 20.0,
                }],
                "last_coupling[0]",
            ),
            (
                vec![ColumnCoupling {
                    state_idx: zone_state,
                    input_col: zone_input,
                    conductance_w_k: f64::NAN,
                    driving_temp_c: 20.0,
                }],
                "last_coupling[0]",
            ),
            (
                vec![ColumnCoupling {
                    state_idx: zone_state,
                    input_col: zone_input,
                    conductance_w_k: f64::INFINITY,
                    driving_temp_c: 20.0,
                }],
                "last_coupling[0]",
            ),
            (
                vec![ColumnCoupling {
                    state_idx: zone_state,
                    input_col: zone_input,
                    conductance_w_k: 0.1,
                    driving_temp_c: f64::NAN,
                }],
                "last_coupling[0]",
            ),
            (
                vec![ColumnCoupling {
                    state_idx: zone_state,
                    input_col: zone_input,
                    conductance_w_k: 0.1,
                    driving_temp_c: f64::INFINITY,
                }],
                "last_coupling[0]",
            ),
            (
                vec![ColumnCoupling {
                    state_idx: zone_state,
                    input_col: zone_input,
                    conductance_w_k: 0.1,
                    driving_temp_c: 1.0e5,
                }],
                "last_coupling[0]",
            ),
            (
                vec![ColumnCoupling {
                    state_idx: zone_state,
                    input_col: zone_input,
                    conductance_w_k: singular_h,
                    driving_temp_c: 20.0,
                }],
                "singular",
            ),
            (
                vec![ColumnCoupling {
                    state_idx: zone_state,
                    input_col: zone_input,
                    conductance_w_k: 1.0e300,
                    driving_temp_c: 0.0,
                }],
                "damps zone",
            ),
        ] {
            let bad_snap = ThermalSnapshot {
                last_coupling: bad_couplings,
                ..valid.clone()
            };
            assert_restore_rejected_atomically(&mut solver, &bad_snap, expected_in_error);
        }

        // Allow diagnostic records through the capacity gate so the value
        // validation itself is exercised; the oversized case below checks the
        // preallocated-capacity rejection.
        solver.max_diag_couplings = 2;
        for (bad_diag, expected_in_error) in [
            (vec![(n_states, 0.1, 1.0)], "last_diag_coupling[0]"),
            (vec![(zone_state, -0.1, 1.0)], "last_diag_coupling[0]"),
            (vec![(zone_state, f64::NAN, 1.0)], "last_diag_coupling[0]"),
            (
                vec![(zone_state, 0.1, f64::INFINITY)],
                "last_diag_coupling[0]",
            ),
            (vec![(zone_state, 0.1, f64::MAX)], "last_diag_coupling[0]"),
            (vec![(zone_state, 0.0, 1.0)], "last_diag_coupling[0]"),
            (
                vec![(zone_state, f64::MAX, 0.0), (zone_state, f64::MAX, 0.0)],
                "aggregates to a non-finite coefficient",
            ),
            (vec![(zone_state, 1.0e300, 0.0)], "damps zone"),
        ] {
            let bad_snap = ThermalSnapshot {
                last_diag_coupling: Some(bad_diag),
                ..valid.clone()
            };
            assert_restore_rejected_atomically(&mut solver, &bad_snap, expected_in_error);
        }

        let oversized_column = ColumnCoupling {
            state_idx: zone_state,
            input_col: zone_input,
            conductance_w_k: 0.1,
            driving_temp_c: 20.0,
        };
        let bad_snap = ThermalSnapshot {
            last_coupling: vec![oversized_column; solver.max_column_couplings + 1],
            ..valid.clone()
        };
        assert_restore_rejected_atomically(
            &mut solver,
            &bad_snap,
            "exceeding this solver's preallocated capacity",
        );
        let bad_snap = ThermalSnapshot {
            last_diag_coupling: Some(vec![(zone_state, 0.1, 1.0); solver.max_diag_couplings + 1]),
            ..valid.clone()
        };
        assert_restore_rejected_atomically(
            &mut solver,
            &bad_snap,
            "exceeding this solver's preallocated capacity",
        );
    }

    /// Snapshot validation applies the same direct-column invariant as
    /// construction, so a malformed record cannot route a zone's coupling
    /// through another node after the solver was built.
    #[test]
    fn restore_rejects_an_indirect_column_coupling() {
        let c_zone = 50_000.0;
        let c_mass = 200_000.0;
        let g = 100.0;
        let a_c =
            DMatrix::from_row_slice(2, 2, &[-g / c_zone, g / c_zone, g / c_mass, -g / c_mass]);
        // Zone sensible input 1 is direct and valid. Input 2 injects only into
        // the mass node and must not be accepted as a zone-air coupling.
        let b_c = DMatrix::from_row_slice(2, 3, &[0.0, 1.0 / c_zone, 0.0, 0.0, 0.0, 1.0 / c_mass]);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            c_zone_j_k: HashMap::from([(ZoneId(1), c_zone)]),
            ..Default::default()
        };
        let config = ThermalSolverConfig {
            infiltration: vec![(ZoneId(1), InfiltrationMethod::Ach { ach: 0.5 })],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let env = env_for_temp(20.0, 10.0);
        let mut solver = ThermalSolver::new(model, wiring, config, 60.0, &env, 20.0).unwrap();
        let snapshot = solver.snapshot_state();
        let indirect = ColumnCoupling {
            state_idx: 0,
            input_col: 2,
            conductance_w_k: 1.0,
            driving_temp_c: 10.0,
        };
        let bad_snap = ThermalSnapshot {
            last_coupling: vec![indirect],
            ..snapshot
        };

        assert_restore_rejected_atomically(&mut solver, &bad_snap, "direct");
    }

    #[test]
    fn restore_state_rejects_invalid_ventilation_recovery_and_leaves_solver_unchanged() {
        let env = env_for_temp(22.0, 5.0);
        let mut solver = one_zone_solver(&env);
        let valid = solver.snapshot_state();
        for (sensible, latent) in [(-0.1, 0.5), (1.1, 0.5), (0.5, f64::NAN)] {
            let bad_snap = ThermalSnapshot {
                sensible_recovery_efficiency: sensible,
                latent_recovery_efficiency: latent,
                ventilation_flow_m3_s: latent,
                ..valid.clone()
            };
            assert_restore_rejected_atomically(&mut solver, &bad_snap, "is outside [0, 1]");
        }
    }

    /// A snapshot written against another version of the snapshot schema
    /// does not describe a state this build's solver can hold, so the
    /// restore rejects it before any mutation.
    #[test]
    fn restore_state_rejects_a_foreign_snapshot_schema_version() {
        let env = env_for_temp(22.0, 5.0);
        let mut solver = one_zone_solver(&env);
        let valid = solver.snapshot_state();
        for wrong in [THERMAL_SNAPSHOT_SCHEMA_VERSION + 1, 0] {
            let bad_snap = ThermalSnapshot {
                schema_version: wrong,
                ..valid.clone()
            };
            assert_restore_rejected_atomically(
                &mut solver,
                &bad_snap,
                &format!("schema version: got {wrong}, expected {THERMAL_SNAPSHOT_SCHEMA_VERSION}"),
            );
        }
    }

    /// A snapshot whose active flow variant names a model this solver was
    /// not configured with cannot be restored: the next ideal solve would
    /// index past the variant list.
    #[test]
    fn restore_state_rejects_an_unknown_active_flow_variant() {
        let env = env_for_temp(22.0, 5.0);
        let mut solver = one_zone_solver(&env);
        let mut bad_snap = solver.snapshot_state();
        bad_snap.active_flow_model = Some(0);
        assert_restore_rejected_atomically(
            &mut solver,
            &bad_snap,
            "not one of this solver's 0 configured ventilation-flow variants",
        );
    }

    #[test]
    fn restore_state_rejects_invalid_fallback_state_and_leaves_solver_unchanged() {
        let env = env_for_temp(22.0, 5.0);
        let mut solver = one_zone_solver(&env);
        let valid = solver.snapshot_state();
        for (bad_snap, expected_in_error) in [
            (
                ThermalSnapshot {
                    ideal_capacity_failure_counts: vec![(ZoneId(9), 1)],
                    ..valid.clone()
                },
                "does not solve",
            ),
            (
                ThermalSnapshot {
                    ideal_capacity_failure_counts: vec![(ZoneId(1), 0)],
                    ..valid.clone()
                },
                "ideal_capacity_failure_counts[0]",
            ),
            (
                ThermalSnapshot {
                    last_good_capacity_w: vec![(ZoneId(1), f64::INFINITY)],
                    ..valid.clone()
                },
                "last_good_capacity_w[0]",
            ),
            (
                ThermalSnapshot {
                    last_good_capacity_w: vec![(ZoneId(1), 1.0), (ZoneId(1), 2.0)],
                    ..valid.clone()
                },
                "strictly increasing zone order",
            ),
        ] {
            assert_restore_rejected_atomically(&mut solver, &bad_snap, expected_in_error);
        }
    }

    /// Forces the next `solve_ideal_capacity_for_target` on zone 1 to fail
    /// with a zero effective gain and restores the solver's own couplings
    /// afterwards; returns the solve's capacity.
    fn failing_zone_one_solve(solver: &mut ThermalSolver) -> f64 {
        let zone_state = solver.wiring.zone_state_indices[&ZoneId(1)];
        let zone_input = solver.wiring.zone_sensible_input_indices[&ZoneId(1)];
        let couplings = std::mem::replace(
            &mut solver.last_coupling,
            vec![ColumnCoupling {
                state_idx: zone_state,
                input_col: zone_input,
                conductance_w_k: 1.0e300,
                driving_temp_c: 0.0,
            }],
        );
        solver.invalidate_woodbury_factorization();
        let capacity = solver.solve_ideal_capacity_for_target(ZoneId(1), 21.0);
        solver.last_coupling = couplings;
        solver.invalidate_woodbury_factorization();
        capacity
    }

    /// The consecutive-failure counts and last-good capacities decide what a
    /// failing solve returns (zero below the degraded threshold, the
    /// last-good capacity at or above it), so a restored solver must fall
    /// back exactly as the solver its snapshot came from.
    #[test]
    fn restore_state_restores_ideal_capacity_fallback_state() {
        let env = env_for_temp(20.0, 5.0);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut original = solver_with_infiltration(&env, InfiltrationMethod::Ach { ach: 0.5 });
        original.prepare_inputs(&ports, &env).unwrap();
        let last_good = original.solve_ideal_capacity_for_target(ZoneId(1), 21.0);
        assert_ne!(last_good, 0.0, "the healthy solve must deliver a capacity");
        let threshold = original.config.ideal_capacity_degraded_threshold;
        for _ in 1..threshold {
            assert_eq!(
                failing_zone_one_solve(&mut original),
                0.0,
                "a failure below the threshold returns zero"
            );
        }
        let snap = original.snapshot_state();

        let mut restored = solver_with_infiltration(&env, InfiltrationMethod::Ach { ach: 0.5 });
        restored.restore_state(&snap).unwrap();

        let expected = failing_zone_one_solve(&mut original);
        let actual = failing_zone_one_solve(&mut restored);
        assert_eq!(
            expected.to_bits(),
            last_good.to_bits(),
            "the failure reaching the threshold returns the last-good capacity"
        );
        assert_eq!(
            actual.to_bits(),
            expected.to_bits(),
            "the restored solver's failing solve ({actual} W) is not the snapshot \
             source's ({expected} W)"
        );
        assert!(restored.zone_capacity_degraded(ZoneId(1)));
    }

    /// The ventilation recovery effectiveness set by the dwelling after one
    /// step is read by the next step's input build, so a restored solver
    /// must hold the snapshot's values, not its own.
    #[test]
    fn restore_state_restores_ventilation_recovery() {
        let env = env_for_temp(20.0, 5.0);
        let mut original = one_zone_solver(&env);
        original.set_ventilation_recovery(0.34, 0.12).unwrap();
        let snap = original.snapshot_state();

        let mut restored = one_zone_solver(&env);
        restored.set_ventilation_recovery(0.72, 0.5).unwrap();
        restored.restore_state(&snap).unwrap();
        let ventilation = &restored.config().ventilation;
        assert_eq!(ventilation.sensible_recovery_efficiency, 0.34);
        assert_eq!(ventilation.latent_recovery_efficiency, 0.12);
    }

    /// Restoring changed recovery into a discrete-model solver with no
    /// scheduled flow variants must not require continuous matrices: there is
    /// no variant to re-discretize, matching `set_ventilation_recovery`.
    #[test]
    fn restore_state_accepts_changed_recovery_without_scheduled_variants() {
        let env = env_for_temp(20.0, 5.0);
        let build = |sensible_recovery_efficiency: f64| {
            let a_d = DMatrix::from_row_slice(1, 1, &[0.99]);
            let b_d = DMatrix::from_row_slice(1, 2, &[1.0e-4, 1.0 / 50_000.0]);
            let c = DMatrix::from_row_slice(1, 1, &[1.0]);
            let d = DMatrix::from_row_slice(1, 2, &[0.0, 0.0]);
            let model = StateSpaceModel::from_discrete(a_d, b_d, c, d).expect("model");
            let wiring = StateSpaceWiring {
                zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
                zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
                zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
                outdoor_temp_input_indices: vec![0],
                ..Default::default()
            };
            let config = ThermalSolverConfig {
                indoor_zone_id: ZoneId(1),
                ventilation: MechanicalVentilationParams {
                    balanced: true,
                    sensible_recovery_efficiency,
                    ..MechanicalVentilationParams::default()
                },
                ..ThermalSolverConfig::new(ZoneId(1))
            };
            ThermalSolver::new(model, wiring, config, 60.0, &env, 20.0).expect("solver")
        };

        let source = build(0.75);
        assert!(source.model.a_c().is_none(), "the fixture is discrete-only");
        assert!(
            source.config().ventilation.flow_models.is_empty(),
            "the fixture has no scheduled flow variants"
        );
        let snapshot = source.snapshot_state();

        let mut target = build(0.0);
        assert!(target.model.a_c().is_none(), "the target is discrete-only");
        target.restore_state(&snapshot).expect(
            "a discrete solver without scheduled variants needs no variant re-discretization",
        );
        assert_eq!(
            target.config().ventilation.sensible_recovery_efficiency,
            0.75
        );
    }

    /// The forced ventilation flow set by the dwelling after one step rides
    /// the snapshot beside the recovery effectiveness it sits with: the
    /// first post-restore solve (the ideal-capacity solve's input build)
    /// reads it before the step's own propagation overwrites it.
    #[test]
    fn restore_state_restores_ventilation_flow() {
        let env = env_for_temp(20.0, 5.0);
        let mut original = one_zone_solver(&env);
        original.set_ventilation_flow(0.0175).unwrap();
        let snap = original.snapshot_state();

        let mut restored = one_zone_solver(&env);
        restored.set_ventilation_flow(0.035).unwrap();
        restored.restore_state(&snap).unwrap();
        assert_eq!(restored.config().ventilation_flow_m3_s, 0.0175);
        // And the snapshot round-trips the flow on bits.
        assert_eq!(
            restored.snapshot_state().ventilation_flow_m3_s.to_bits(),
            0.0175_f64.to_bits()
        );
    }

    /// The per-zone forced ventilation flows ride the snapshot beside the
    /// primary scalar flow, so a restored multi-zone solver resumes every
    /// zone's effective flow rather than its construction-time values.
    #[test]
    fn restore_state_restores_zone_ventilation_flows() {
        let env = env_for_temp(20.0, 5.0);
        let mut original = one_zone_solver(&env);
        original
            .set_ventilation_flow_for_zone(ZoneId(1), 0.0125)
            .unwrap();
        let snap = original.snapshot_state();
        assert_eq!(
            snap.zone_ventilation_flow_m3_s,
            vec![(ZoneId(1), 0.0125)],
            "the snapshot carries the per-zone flow in zone order"
        );

        let mut restored = one_zone_solver(&env);
        restored
            .set_ventilation_flow_for_zone(ZoneId(1), 0.05)
            .unwrap();
        restored.restore_state(&snap).unwrap();
        assert_eq!(
            restored
                .config()
                .ventilation
                .zone_flow_m3_s
                .get(&ZoneId(1))
                .copied(),
            Some(0.0125)
        );
        assert_eq!(
            restored
                .snapshot_state()
                .zone_ventilation_flow_m3_s
                .iter()
                .map(|(zone, flow)| (*zone, flow.to_bits()))
                .collect::<Vec<_>>(),
            vec![(ZoneId(1), 0.0125_f64.to_bits())]
        );
    }

    /// Invalid per-zone forced flows are rejected atomically before any
    /// solver state mutates, matching the scalar flow and zone-pair rules.
    #[test]
    fn restore_state_rejects_invalid_zone_ventilation_flows() {
        let env = env_for_temp(22.0, 5.0);
        let mut solver = one_zone_solver(&env);
        let valid = solver.snapshot_state();
        for (bad, expected) in [
            (vec![(ZoneId(1), -0.1)], "zone_ventilation_flow_m3_s[0]"),
            (vec![(ZoneId(1), f64::NAN)], "zone_ventilation_flow_m3_s[0]"),
            (vec![(ZoneId(9), 0.01)], "does not solve"),
            (
                vec![(ZoneId(1), 0.01), (ZoneId(1), 0.02)],
                "strictly increasing zone order",
            ),
        ] {
            let bad_snap = ThermalSnapshot {
                zone_ventilation_flow_m3_s: bad,
                ..valid.clone()
            };
            assert_restore_rejected_atomically(&mut solver, &bad_snap, expected);
        }
    }

    #[test]
    fn zone_ventilation_rejects_an_unknown_zone_even_when_stopped() {
        let env = env_for_temp(20.0, 5.0);
        let mut solver = one_zone_solver(&env);
        let err = solver
            .set_ventilation_flow_for_zone(ZoneId(9), 0.0)
            .expect_err("an unknown zone is invalid even when its requested flow is zero");
        assert!(
            err.to_string().contains("not wired"),
            "the rejection names the unwired zone: {err}"
        );
        assert!(
            !solver
                .config()
                .ventilation
                .zone_flow_m3_s
                .contains_key(&ZoneId(9)),
            "a rejected zero-flow entry must not enter the checkpointed map"
        );
    }

    /// The natural-ventilation open-fraction override validates its domain,
    /// canonicalizes signed zero, and leaves the previous value unchanged on
    /// rejection.
    #[test]
    fn set_natural_ventilation_open_fraction_override_validates_and_canonicalizes() {
        let env = env_for_temp(20.0, 5.0);
        let mut solver = one_zone_solver(&env);
        assert_eq!(
            solver.natural_ventilation_open_fraction_override(),
            None,
            "a fresh solver has no override"
        );
        for accepted in [0.0, 0.25, 1.0] {
            solver
                .set_natural_ventilation_open_fraction_override(Some(accepted))
                .unwrap();
            assert_eq!(
                solver
                    .natural_ventilation_open_fraction_override()
                    .expect("the override is set"),
                accepted
            );
        }
        solver
            .set_natural_ventilation_open_fraction_override(Some(-0.0))
            .unwrap();
        assert_eq!(
            solver
                .natural_ventilation_open_fraction_override()
                .expect("the override is set")
                .to_bits(),
            0.0_f64.to_bits(),
            "-0.0 canonicalizes to +0.0"
        );
        solver
            .set_natural_ventilation_open_fraction_override(Some(0.5))
            .unwrap();
        for bad in [-0.001, 1.001, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let err = solver
                .set_natural_ventilation_open_fraction_override(Some(bad))
                .expect_err("an out-of-domain override must be rejected");
            assert!(
                err.to_string().contains("open-fraction override"),
                "the error names the control: {err}"
            );
            assert_eq!(
                solver.natural_ventilation_open_fraction_override(),
                Some(0.5),
                "a rejected override leaves the previous value unchanged"
            );
        }
        solver
            .set_natural_ventilation_open_fraction_override(None)
            .unwrap();
        assert_eq!(solver.natural_ventilation_open_fraction_override(), None);
    }

    /// The override rides the thermal snapshot across restore_state, and an
    /// invalid snapshot override rejects the restore atomically.
    #[test]
    fn restore_state_restores_natural_ventilation_open_fraction_override() {
        let env = env_for_temp(20.0, 5.0);
        let mut original = one_zone_solver(&env);
        original
            .set_natural_ventilation_open_fraction_override(Some(0.42))
            .unwrap();
        let snap = original.snapshot_state();
        assert_eq!(snap.natural_ventilation_open_fraction_override, Some(0.42));

        let mut restored = one_zone_solver(&env);
        restored
            .set_natural_ventilation_open_fraction_override(Some(0.9))
            .unwrap();
        restored.restore_state(&snap).unwrap();
        assert_eq!(
            restored.natural_ventilation_open_fraction_override(),
            Some(0.42)
        );
        assert_eq!(
            restored.snapshot_state(),
            snap,
            "the restored override round-trips through the snapshot"
        );

        let mut bad_snap = snap.clone();
        bad_snap.natural_ventilation_open_fraction_override = Some(1.5);
        assert_restore_rejected_atomically(
            &mut restored,
            &bad_snap,
            "natural-ventilation open-fraction override",
        );
    }

    /// A flow that is not finite and non-negative is the typed error.
    #[test]
    fn set_ventilation_flow_rejects_values_outside_the_domain() {
        let env = env_for_temp(20.0, 5.0);
        let mut solver = one_zone_solver(&env);
        for flow in [-1e-3, f64::NAN, f64::NEG_INFINITY] {
            let err = solver
                .set_ventilation_flow(flow)
                .expect_err("a flow outside the domain must fail");
            assert!(
                err.to_string().contains("finite"),
                "the error states the domain: {err}"
            );
        }
    }

    #[test]
    fn set_ventilation_recovery_rejects_values_outside_unit_interval() {
        let env = env_for_temp(20.0, 5.0);
        let mut solver = one_zone_solver(&env);
        for (sensible, latent) in [(1.5, 0.0), (0.0, -0.5), (f64::NAN, 0.0)] {
            let err = solver
                .set_ventilation_recovery(sensible, latent)
                .expect_err("an efficiency outside [0, 1] must be rejected");
            assert!(err.to_string().contains("is outside [0, 1]"), "got: {err}");
        }
    }

    /// The ideal-capacity solve reads the coupling terms of the step as well
    /// as `x` and `last_u`, so a restored solver must solve exactly as the
    /// solver the snapshot was taken from. Covered both ways the coupling
    /// state can differ: a coupled snapshot restored onto a solver holding
    /// other coupling values, and an uncoupled snapshot restored onto a
    /// coupled solver.
    #[test]
    fn restore_state_restores_coupling_state() {
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mild_env = env_for_temp(20.0, 5.0);
        let cold_env = env_for_temp(20.0, -15.0);
        let target_c = 21.0;

        for (scenario, prepare_original) in [
            ("coupled snapshot onto other couplings", true),
            ("uncoupled snapshot onto a coupled solver", false),
        ] {
            let mut original =
                solver_with_infiltration(&mild_env, InfiltrationMethod::Ach { ach: 0.5 });
            if prepare_original {
                original.prepare_inputs(&ports, &mild_env).unwrap();
            }
            let snap = original.snapshot_state();

            let mut restored = original.clone();
            restored.prepare_inputs(&ports, &cold_env).unwrap();
            assert_ne!(
                restored.last_coupling, original.last_coupling,
                "{scenario}: the solver restored onto must hold different couplings"
            );
            restored.restore_state(&snap).unwrap();

            let expected = original.solve_ideal_capacity_for_target(ZoneId(1), target_c);
            let actual = restored.solve_ideal_capacity_for_target(ZoneId(1), target_c);
            assert_eq!(
                actual.to_bits(),
                expected.to_bits(),
                "{scenario}: the solve after restore_state ({actual} W) is not bitwise \
                 the snapshot source's ({expected} W)"
            );
        }
    }

    /// A valid signed residual conductance under an active scheduled-flow
    /// variant is a legitimate snapshot record: the validation factors the
    /// active variant's Woodbury system and accepts it, and the restore
    /// round-trips the signed record without changing it.
    #[test]
    fn snapshot_accepts_signed_residual_conductance_under_active_flow_variant() {
        let flow_m3_s = 0.4731_f64;
        let mut env = env_for_temp(22.0, 5.0);
        env.domains.schedule.payload_mut().push(flow_m3_s);
        let make_solver = || {
            let mut solver = flow_variant_solver(&env, &[flow_m3_s]);
            solver.config.infiltration = vec![(ZoneId(1), InfiltrationMethod::Ach { ach: 0.5 })];
            solver
        };
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut source = make_solver();
        source.prepare_inputs(&ports, &env).unwrap();
        assert_eq!(source.active_flow_model, Some(0));
        let mut snapshot = source.snapshot_state();
        snapshot.last_coupling = vec![ColumnCoupling {
            state_idx: 0,
            input_col: 1,
            conductance_w_k: -2.0,
            driving_temp_c: 5.0,
        }];

        let mut restored = make_solver();
        restored.restore_state(&snapshot).unwrap();
        assert_eq!(
            restored.snapshot_state(),
            snapshot,
            "the signed residual conductance must round-trip through restore"
        );
        let capacity = restored.solve_ideal_capacity_for_target(ZoneId(1), 21.0);
        assert!(
            capacity.is_finite(),
            "the signed residual coupling must yield a finite ideal capacity"
        );
    }

    #[test]
    fn restore_state_rejects_non_finite_interior_surface_temps_and_leaves_solver_unchanged() {
        let env = env_for_temp(22.0, 5.0);
        let mut solver = interior_lwr_solver(&env);
        let mut bad_snap = solver.snapshot_state();
        bad_snap.interior_surface_temps[0][1] = f64::NAN;
        assert_restore_rejected_atomically(
            &mut solver,
            &bad_snap,
            "non-finite interior_surface_temps[0][1]",
        );
    }

    /// A two-window, one-zone solar solver: the `interior_lwr_zones` surfaces
    /// carry the distribution and both windows route through zone 1.
    fn window_solar_solver(env: &EnvironmentState) -> ThermalSolver {
        let (model, mut wiring) = interior_lwr_model_and_wiring();
        wiring.solar_input_indices = HashMap::from([(10, 1), (20, 2)]);
        let mut zone = InteriorLwrZoneConfig {
            zone_id: ZoneId(1),
            surfaces: vec![
                InteriorSurfaceInfo {
                    state_index: 1,
                    input_index: 1,
                    area_m2: 12.0,
                    azimuth_deg: 0.0,
                    tilt_deg: 90.0,
                    emissivity: 0.9,
                    radiation_frac: 0.6,
                    rad_res_k_w: 250.0,
                    solar_absorptance: 0.6,
                    is_floor: false,
                    driving_temp: None,
                },
                InteriorSurfaceInfo {
                    state_index: 2,
                    input_index: 2,
                    area_m2: 8.0,
                    azimuth_deg: 180.0,
                    tilt_deg: 90.0,
                    emissivity: 0.65,
                    radiation_frac: 0.4,
                    rad_res_k_w: 175.0,
                    solar_absorptance: 0.5,
                    is_floor: false,
                    driving_temp: None,
                },
            ],
            scriptf: None,
        };
        zone.compute_scriptf();
        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            window_properties: HashMap::from([
                (10, solar_test_window_props(3.0, 0.5, 0.4)),
                (20, solar_test_window_props(2.0, 0.6, 0.5)),
            ]),
            window_zone_ids: HashMap::from([(10, ZoneId(1)), (20, ZoneId(1))]),
            window_ids_sorted: vec![10, 20],
            interior_lwr_zones: vec![zone],
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        ThermalSolver::new(model, wiring, config, 60.0, env, env.zones[0].temperature_c).unwrap()
    }

    fn solar_test_window_props(area_m2: f64, shgc: f64, winter_shgc: f64) -> WindowSolarProperties {
        WindowSolarProperties {
            shgc,
            winter_shgc,
            u_factor_w_m2_k: 1.8,
            area_m2,
            transmittance: 0.34,
            winter_transmittance: 0.28,
            radiation_frac: 0.45,
            glazing_curve: hares_physics::solar::GlazingCurve::from_u_shgc(1.8, shgc),
            tilt_deg: 90.0,
            azimuth_deg: 180.0,
            overhang: None,
        }
    }

    fn zone_window_shares(
        config: &ThermalSolverConfig,
        zone_id: ZoneId,
        is_winter: bool,
    ) -> Vec<WindowDiffuseShare> {
        let mut shares = Vec::new();
        for &surface_id in &config.window_ids_sorted {
            if config.window_zone_ids.get(&surface_id) != Some(&zone_id) {
                continue;
            }
            let Some(win) = config.window_properties.get(&surface_id) else {
                continue;
            };
            let transmittance = if is_winter {
                win.winter_transmittance
            } else {
                win.transmittance
            };
            let shgc = if is_winter { win.winter_shgc } else { win.shgc };
            let tau_diff = transmittance * win.glazing_curve.diffuse_iam();
            let alpha = (shgc - transmittance).max(0.0) / win.radiation_frac;
            shares.push(WindowDiffuseShare {
                tau_weight: win.area_m2 * tau_diff,
                alpha_weight: win.area_m2 * alpha,
                n_i: win.radiation_frac,
            });
        }
        shares
    }

    /// The pre-prepared window-solar reference: the window loop with the
    /// generic distribution oracle, over the same weather the production
    /// `apply_solar_inputs` sees.
    fn reference_solar_inputs(
        solver: &ThermalSolver,
        env: &EnvironmentState,
    ) -> (DVector<f64>, super::config::WindowSolarTotals) {
        let mut u = DVector::zeros(solver.model.input_dim());
        let mut total_w = 0.0;
        let mut through_glass_w = 0.0;
        let is_winter = super::solar::resnet_is_winter(env.current_time.month());
        for irr in &env.weather.solar_irradiance {
            let Some(&idx) = solver.wiring.solar_input_indices.get(&irr.surface_id) else {
                continue;
            };
            if idx >= u.len() {
                continue;
            }
            let Some(win) = solver.config.window_properties.get(&irr.surface_id) else {
                continue;
            };
            let iam_beam =
                hares_physics::solar::window_iam(irr.angle_of_incidence_rad, win.glazing_curve);
            let iam_diffuse = win.glazing_curve.diffuse_iam();
            let poa_beam = irr.direct_w_m2 * iam_beam;
            let poa_diffuse = (irr.diffuse_w_m2 + irr.reflected_w_m2) * iam_diffuse;
            let poa_w_m2 = poa_beam + poa_diffuse;
            let transmittance = if is_winter {
                win.winter_transmittance
            } else {
                win.transmittance
            };
            let shgc = if is_winter { win.winter_shgc } else { win.shgc };
            let transmitted_beam_w = win.area_m2 * transmittance * poa_beam;
            let transmitted_diffuse_w = win.area_m2 * transmittance * poa_diffuse;
            let transmitted_total_w = transmitted_beam_w + transmitted_diffuse_w;
            through_glass_w += transmitted_total_w;
            let absorbed_inward = (shgc - transmittance).max(0.0);
            let absorbed_zone_w = win.area_m2 * absorbed_inward * poa_w_m2;
            let zone_id = solver.config.window_zone_ids.get(&irr.surface_id).copied();
            let air_idx = zone_id
                .and_then(|zid| solver.wiring.zone_sensible_input_indices.get(&zid).copied())
                .unwrap_or(idx);
            u[air_idx] += absorbed_zone_w;
            total_w += absorbed_zone_w;

            let distributed = zone_id.and_then(|zid| {
                let zone_cfg = solver
                    .config
                    .interior_lwr_zones
                    .iter()
                    .find(|z| z.zone_id == zid && !z.surfaces.is_empty())?;
                let windows = zone_window_shares(&solver.config, zid, is_winter);
                let mut absorbed = Vec::new();
                let split = super::solar::compute_solar_distribution_into(
                    &zone_cfg.surfaces,
                    &windows,
                    transmitted_beam_w,
                    transmitted_diffuse_w,
                    env.weather.solar_altitude_deg,
                    env.weather.solar_azimuth_deg,
                    &mut absorbed,
                );
                let (nodes_w, air_spillover) = super::solar::deposit_solar_to_surface_nodes(
                    &zone_cfg.surfaces,
                    &absorbed,
                    &mut u,
                );
                let mut injected = nodes_w;
                if let Some(&ai) = solver.wiring.zone_sensible_input_indices.get(&zid) {
                    let air_total = split.undistributed_w + air_spillover + split.window_air_w;
                    if ai < u.len() && air_total > 0.0 {
                        u[ai] += air_total;
                        injected += air_total;
                    }
                }
                Some(injected)
            });
            total_w += match distributed {
                Some(injected) => injected,
                None => {
                    u[air_idx] += transmitted_total_w;
                    transmitted_total_w
                }
            };
        }
        (
            u,
            super::config::WindowSolarTotals {
                injected_w: total_w,
                through_glass_w,
            },
        )
    }

    /// The production prepared solar pass must reproduce the generic
    /// distribution reference bit for bit across summer and winter optics and
    /// across a slot-map change (weather order swap), which re-resolves the
    /// per-slot window optics.
    #[test]
    fn apply_solar_inputs_matches_reference_across_seasons_and_slot_map_changes() {
        for is_winter in [false, true] {
            let mut env = env_for_temp(20.0, 5.0);
            env.current_time = if is_winter {
                FixedOffset::east_opt(0)
                    .unwrap()
                    .with_ymd_and_hms(2026, 1, 15, 12, 0, 0)
                    .single()
                    .unwrap()
            } else {
                FixedOffset::east_opt(0)
                    .unwrap()
                    .with_ymd_and_hms(2026, 6, 15, 12, 0, 0)
                    .single()
                    .unwrap()
            };
            env.weather.solar_altitude_deg = 40.0;
            env.weather.solar_azimuth_deg = 200.0;

            let irradiance = |surface_id: u32, direct: f64| SurfaceIrradiance {
                surface_id,
                direct_w_m2: direct,
                diffuse_w_m2: 120.0,
                reflected_w_m2: 60.0,
                angle_of_incidence_rad: 0.4,
            };

            let mut solver = window_solar_solver(&env);

            // Weather order A.
            env.weather.solar_irradiance = vec![irradiance(10, 600.0), irradiance(20, 450.0)];
            solver.refresh_solar_slot_map(&env);
            let mut u = DVector::zeros(3);
            let totals = solver.apply_solar_inputs(&mut u, &env);
            let (reference, reference_totals) = reference_solar_inputs(&solver, &env);
            for i in 0..u.len() {
                assert_eq!(
                    u[i].to_bits(),
                    reference[i].to_bits(),
                    "season is_winter={is_winter}, order A, input {i}"
                );
            }
            assert_eq!(
                totals.injected_w.to_bits(),
                reference_totals.injected_w.to_bits()
            );
            assert_eq!(
                totals.through_glass_w.to_bits(),
                reference_totals.through_glass_w.to_bits()
            );

            // Weather order B: the slot map changes, so the prepared window
            // optics are re-resolved.
            env.weather.solar_irradiance = vec![irradiance(20, 450.0), irradiance(10, 600.0)];
            solver.refresh_solar_slot_map(&env);
            let mut u_swapped = DVector::zeros(3);
            let swapped_totals = solver.apply_solar_inputs(&mut u_swapped, &env);
            let (reference_swapped, reference_swapped_totals) =
                reference_solar_inputs(&solver, &env);
            for i in 0..u_swapped.len() {
                assert_eq!(
                    u_swapped[i].to_bits(),
                    reference_swapped[i].to_bits(),
                    "season is_winter={is_winter}, order B, input {i}"
                );
            }
            assert_eq!(
                swapped_totals.injected_w.to_bits(),
                reference_swapped_totals.injected_w.to_bits()
            );
            assert_eq!(
                swapped_totals.through_glass_w.to_bits(),
                reference_swapped_totals.through_glass_w.to_bits()
            );

            // Change only the season. The unchanged surface-id sequence must
            // not leave the previous season's optics active.
            env.current_time = env
                .current_time
                .with_month(if is_winter { 6 } else { 1 })
                .unwrap();
            solver.refresh_solar_slot_map(&env);
            let mut u_transition = DVector::zeros(3);
            let transition_totals = solver.apply_solar_inputs(&mut u_transition, &env);
            let (reference_transition, reference_transition_totals) =
                reference_solar_inputs(&solver, &env);
            for i in 0..u_transition.len() {
                assert_eq!(
                    u_transition[i].to_bits(),
                    reference_transition[i].to_bits(),
                    "season transition from is_winter={is_winter}, input {i}"
                );
            }
            assert_eq!(
                transition_totals.injected_w.to_bits(),
                reference_transition_totals.injected_w.to_bits()
            );
            assert_eq!(
                transition_totals.through_glass_w.to_bits(),
                reference_transition_totals.through_glass_w.to_bits()
            );
        }
    }

    #[test]
    fn solar_slot_map_first_build_allocates_nothing() {
        let env = env_for_temp(20.0, 10.0);
        let mut solver = per_step_tarp_airflow_solver(&env, None, None);
        let before = hares_types::alloc_count::thread_allocations()
            .expect("the test counting allocator is installed");
        solver.refresh_solar_slot_map(&env);
        let after = hares_types::alloc_count::thread_allocations()
            .expect("the test counting allocator is installed");
        assert_eq!(
            after - before,
            0,
            "the first irradiance-slot map build allocated {} times; construction must reserve \
             for weather slots even when they outnumber opaque exterior surfaces",
            after - before,
        );
        assert_eq!(solver.solar_irr_slot_buf.get(&1), Some(&0));
    }

    /// The per-step irradiance slot map resolves duplicate `surface_id`s
    /// FIRST-WINS — the resolution the pre-slot-map linear `.find()` gave.
    /// A plain insert loop would silently flip duplicates to last-wins,
    /// making the lookup a semantics change instead of a performance
    /// refactor. Weather producers emitting duplicate ids are malformed
    /// input; this pins that their handling stays deterministic and
    /// backward-compatible.
    #[test]
    fn solar_slot_map_resolves_duplicate_surface_ids_first_wins() {
        let mut env = env_for_temp(20.0, 10.0);
        env.weather.solar_irradiance = vec![
            SurfaceIrradiance {
                surface_id: 7,
                direct_w_m2: 111.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            },
            SurfaceIrradiance {
                surface_id: 7,
                direct_w_m2: 999.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            },
        ];
        let a_c = DMatrix::from_row_slice(1, 1, &[-1e-4]);
        let b_c = DMatrix::from_row_slice(1, 2, &[1e-4, 1e-5]);
        let mapping = crate::state_space::OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model =
            crate::state_space::StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping)
                .expect("model");
        let wiring = crate::thermal_solver::StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ..Default::default()
        };
        let config = ThermalSolverConfig::new(ZoneId(1));
        let mut solver =
            ThermalSolver::new(model, wiring, config, 60.0, &env, 20.0).expect("solver");
        solver.refresh_solar_slot_map(&env);
        assert_eq!(
            solver.solar_irr_slot_buf.get(&7),
            Some(&0),
            "duplicate surface_id must resolve to the FIRST entry (slot 0, \
             direct=111 W/m²), matching the pre-slot-map `.find()` — got \
             {:?} (last-wins would be slot 1)",
            solver.solar_irr_slot_buf.get(&7)
        );
    }

    /// The per-step slot map is rebuilt only when the incoming surface-id
    /// sequence differs from the one it was built from. Over 100 steps with a
    /// fixed surface list the map is rebuilt exactly once (its first
    /// refresh); a changed list rebuilds it again. Detected with a sentinel
    /// entry a rebuild would clear: `solar_irr_slot_buf` is otherwise only
    /// mutated inside `refresh_solar_slot_map`.
    #[test]
    fn solar_slot_map_rebuilt_only_on_surface_change() {
        let mut env = env_for_temp(20.0, 10.0);
        env.weather.solar_irradiance = vec![
            SurfaceIrradiance {
                surface_id: 3,
                direct_w_m2: 100.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            },
            SurfaceIrradiance {
                surface_id: 5,
                direct_w_m2: 200.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            },
        ];
        let a_c = DMatrix::from_row_slice(1, 1, &[-1e-4]);
        let b_c = DMatrix::from_row_slice(1, 2, &[1e-4, 1e-5]);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).expect("model");
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ..Default::default()
        };
        let config = ThermalSolverConfig::new(ZoneId(1));
        let mut solver =
            ThermalSolver::new(model, wiring, config, 60.0, &env, 20.0).expect("solver");

        // The first refresh builds the map once.
        solver.refresh_solar_slot_map(&env);
        assert_eq!(solver.solar_irr_slot_buf.get(&3), Some(&0));
        assert_eq!(solver.solar_irr_slot_buf.get(&5), Some(&1));

        // 100 more refreshes over the SAME surface sequence must not rebuild:
        // the sentinel survives every one of them.
        solver.solar_irr_slot_buf.insert(u32::MAX, usize::MAX);
        for _ in 0..100 {
            solver.refresh_solar_slot_map(&env);
            assert_eq!(
                solver.solar_irr_slot_buf.get(&u32::MAX),
                Some(&usize::MAX),
                "slot map was rebuilt although the surface-id sequence did \
                 not change: refresh_solar_slot_map must compare the \
                 incoming sequence and rebuild only on difference"
            );
        }

        // A changed surface list rebuilds the map: the sentinel is gone and
        // the new ids are mapped.
        env.weather.solar_irradiance = vec![SurfaceIrradiance {
            surface_id: 9,
            direct_w_m2: 50.0,
            diffuse_w_m2: 0.0,
            reflected_w_m2: 0.0,
            angle_of_incidence_rad: 0.0,
        }];
        solver.refresh_solar_slot_map(&env);
        assert_eq!(
            solver.solar_irr_slot_buf.get(&u32::MAX),
            None,
            "a changed surface-id sequence must rebuild the slot map"
        );
        assert_eq!(solver.solar_irr_slot_buf.get(&9), Some(&0));
    }

    /// The coupled solve divides a coupled state's update by `1 + d_i`. The
    /// divisor's model-side factor (the B_eff coefficient at every coupling
    /// site) is checked once at construction: a negative coefficient lets
    /// `1 + d_i` reach zero or go negative under a physical conductance, and
    /// a non-finite coefficient makes the divisor non-finite, so construction
    /// fails with the state named; a healthy model constructs, at the zone
    /// sensible site and at an exterior surface's LWR site alike.
    #[test]
    fn coupled_solve_divisor_checked_at_construction() {
        // 1-state model: state 0 = zone air; inputs 0 = outdoor temp,
        // 1 = zone sensible heat. The infiltration coupling site is
        // (state 0, input 1); `b_coeff` is the B_eff coefficient there.
        fn one_zone_solver_result(
            b_coeff: f64,
        ) -> std::result::Result<ThermalSolver, ThermalSolverError> {
            let a_d = DMatrix::from_row_slice(1, 1, &[0.99]);
            let b_d = DMatrix::from_row_slice(1, 2, &[1.0e-4, b_coeff]);
            let c = DMatrix::from_row_slice(1, 1, &[1.0]);
            let d = DMatrix::from_row_slice(1, 2, &[0.0, 0.0]);
            let model = StateSpaceModel::from_discrete(a_d, b_d, c, d).expect("model");
            let wiring = StateSpaceWiring {
                zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
                zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
                zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
                outdoor_temp_input_indices: vec![0],
                ..Default::default()
            };
            let config = ThermalSolverConfig {
                indoor_zone_id: ZoneId(1),
                // Non-zero ACH keeps a coupling entry alive on every step, so
                // the coupled solve runs with the divisor this checks.
                infiltration: vec![(ZoneId(1), InfiltrationMethod::Ach { ach: 0.5 })],
                ..ThermalSolverConfig::new(ZoneId(1))
            };
            let env = env_for_temp(20.0, 10.0);
            ThermalSolver::new(model, wiring, config, 60.0, &env, 20.0)
        }

        // A healthy model constructs.
        assert!(
            one_zone_solver_result(1.0 / 50_000.0).is_ok(),
            "a model whose coupling coefficients are finite and non-negative \
             must construct"
        );

        let expect_coefficient_error =
            |b_coeff: f64, scenario: &str| match one_zone_solver_result(b_coeff) {
                Err(ThermalSolverError::CouplingCoefficientInvalid {
                    site,
                    state_index,
                    coefficient,
                }) => {
                    assert_eq!(state_index, 0, "{scenario}: wrong state named");
                    assert_eq!(
                        coefficient.to_bits(),
                        b_coeff.to_bits(),
                        "{scenario}: wrong coefficient reported"
                    );
                    assert_eq!(site, "zone ZoneId(1)", "{scenario}: wrong site named");
                }
                Err(other) => panic!(
                    "{scenario}: expected Err(CouplingCoefficientInvalid) with the \
                     state named, but got {other:?}"
                ),
                Ok(_) => panic!(
                    "{scenario}: expected construction to fail with \
                     Err(CouplingCoefficientInvalid); a coupling coefficient of \
                     {b_coeff} lets the coupled solve's divisor 1 + d_i reach \
                     zero, go negative or become non-finite"
                ),
            };

        // b_coeff = -1: with a physical conductance h = 1 W/K the divisor is
        // exactly 1 + 1·(-1) = 0.
        expect_coefficient_error(-1.0, "divisor zero");
        // b_coeff = -2: with h = 1 W/K the divisor is 1 + 1·(-2) = -1 < 0.
        expect_coefficient_error(-2.0, "divisor negative");
        // A non-finite coefficient makes the divisor non-finite.
        expect_coefficient_error(f64::NAN, "divisor non-finite");
        expect_coefficient_error(f64::NEG_INFINITY, "divisor non-finite (-inf)");

        // 2-state model: state 0 = zone air, state 1 = surface node; inputs
        // 0 = outdoor temp, 1 = zone sensible heat, 2 = surface heat. Covers
        // both direct-node (`rad_frac == 0`) and eliminated-skin (`rad_frac > 0`)
        // exterior sites across the base model and configured flow-model variants.
        fn surface_solver_result_with_variants(
            base_zone_b: f64,
            base_surface_b: f64,
            rad_frac: f64,
            rad_res_k_w: f64,
            variant_bs: Option<(f64, f64)>,
        ) -> std::result::Result<ThermalSolver, ThermalSolverError> {
            let make_model = |zone_b: f64, surface_b: f64| {
                let a_d = DMatrix::from_row_slice(2, 2, &[0.99, 0.0, 0.0, 0.98]);
                let b_d = DMatrix::from_row_slice(
                    2,
                    3,
                    &[
                        1.0e-4, zone_b, 0.0, // zone air: outdoor + HVAC sensible drive
                        0.0, 0.0, surface_b, // surface node: surface heat input
                    ],
                );
                let c = DMatrix::identity(2, 2);
                let d = DMatrix::zeros(2, 3);
                StateSpaceModel::from_discrete(a_d, b_d, c, d).expect("model")
            };
            let model = make_model(base_zone_b, base_surface_b);
            let wiring = StateSpaceWiring {
                zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
                zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
                zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
                outdoor_temp_input_indices: vec![0],
                ..Default::default()
            };
            let ventilation = match variant_bs {
                Some((v_zone_b, v_surface_b)) => MechanicalVentilationParams {
                    flow_schedule_col: Some(0),
                    flow_models: vec![crate::state_space::VentilationFlowModel {
                        flow_m3_s: 0.1,
                        forced_conductance_w_k: 120.0,
                        unrecovered_conductance_w_k: 120.0,
                        model: make_model(v_zone_b, v_surface_b),
                    }],
                    ..MechanicalVentilationParams::default()
                },
                None => MechanicalVentilationParams::default(),
            };
            let config = ThermalSolverConfig {
                indoor_zone_id: ZoneId(1),
                exterior_surfaces: vec![ExteriorSurfaceInfo {
                    surface_id: 11,
                    state_index: 1,
                    input_index: 2,
                    area_m2: 10.0,
                    emissivity: 0.9,
                    tilt_deg: 90.0,
                    azimuth_deg: 180.0,
                    rad_frac,
                    rad_res_k_w,
                    local_wind_factor: 1.0,
                    roughness_factor: 1.67,
                    baseline_conductance_w_k: 0.0,
                    absorptance: 0.7,
                    boundary_category: Some(BoundaryCategory::Wall),
                    u_factor_w_m2_k: 0.0,
                    h_out_w_m2_k: 0.0,
                    sky_dome_factor: 1.0,
                }],
                ventilation,
                ..ThermalSolverConfig::new(ZoneId(1))
            };
            let env = env_for_temp(20.0, 10.0);
            ThermalSolver::new(model, wiring, config, 60.0, &env, 20.0)
        }

        let healthy_zone_b = 1.0 / 50_000.0;
        let healthy_surf_b = 1.0 / 30_000.0;

        // Healthy direct-node and eliminated-skin sites (with and without variants) construct.
        assert!(
            surface_solver_result_with_variants(
                healthy_zone_b,
                healthy_surf_b,
                0.0,
                0.0,
                Some((healthy_zone_b, healthy_surf_b)),
            )
            .is_ok(),
            "healthy direct-node model and variant must construct"
        );
        assert!(
            surface_solver_result_with_variants(
                healthy_zone_b,
                healthy_surf_b,
                0.5,
                0.01,
                Some((healthy_zone_b, healthy_surf_b)),
            )
            .is_ok(),
            "healthy eliminated-skin model and variant must construct"
        );

        let expect_site_err = |res: std::result::Result<ThermalSolver, ThermalSolverError>,
                               expected_site: &str,
                               expected_state: usize,
                               expected_coeff: f64,
                               label: &str| match res {
            Err(ThermalSolverError::CouplingCoefficientInvalid {
                site,
                state_index,
                coefficient,
            }) => {
                assert_eq!(state_index, expected_state, "{label}: wrong state named");
                assert_eq!(
                    coefficient.to_bits(),
                    expected_coeff.to_bits(),
                    "{label}: wrong coefficient reported"
                );
                assert_eq!(site, expected_site, "{label}: wrong site named");
            }
            Err(other) => {
                panic!("{label}: expected Err(CouplingCoefficientInvalid), got {other:?}")
            }
            Ok(_) => panic!("{label}: expected Err(CouplingCoefficientInvalid), got Ok"),
        };

        // Direct-node negative coefficient on base model.
        expect_site_err(
            surface_solver_result_with_variants(healthy_zone_b, -0.5, 0.0, 0.0, None),
            "exterior surface 11",
            1,
            -0.5,
            "direct-node base negative",
        );
        // Eliminated-skin negative and NaN coefficients on base model.
        expect_site_err(
            surface_solver_result_with_variants(healthy_zone_b, -0.5, 0.5, 0.01, None),
            "exterior surface 11",
            1,
            -0.5,
            "eliminated-skin base negative",
        );
        expect_site_err(
            surface_solver_result_with_variants(healthy_zone_b, f64::NAN, 0.5, 0.01, None),
            "exterior surface 11",
            1,
            f64::NAN,
            "eliminated-skin base NaN",
        );
        // Zone coupling site malformed on a flow-model variant while base is healthy.
        expect_site_err(
            surface_solver_result_with_variants(
                healthy_zone_b,
                healthy_surf_b,
                0.5,
                0.01,
                Some((-0.25, healthy_surf_b)),
            ),
            "zone ZoneId(1) (ventilation flow model variant 0)",
            0,
            -0.25,
            "zone flow-model variant negative",
        );
        // Direct-node exterior site malformed on a flow-model variant while base is healthy.
        expect_site_err(
            surface_solver_result_with_variants(
                healthy_zone_b,
                healthy_surf_b,
                0.0,
                0.0,
                Some((healthy_zone_b, f64::NAN)),
            ),
            "exterior surface 11 (ventilation flow model variant 0)",
            1,
            f64::NAN,
            "direct-node flow-model variant NaN",
        );
        // Eliminated-skin exterior site malformed on a flow-model variant while base is healthy.
        expect_site_err(
            surface_solver_result_with_variants(
                healthy_zone_b,
                healthy_surf_b,
                0.5,
                0.01,
                Some((healthy_zone_b, -0.75)),
            ),
            "exterior surface 11 (ventilation flow model variant 0)",
            1,
            -0.75,
            "eliminated-skin flow-model variant negative",
        );
    }

    /// A continuous model whose zone sensible column injects only into a mass
    /// node is not a direct zone-air coupling column, even though ZOH mixes
    /// that input back into the zone row. Construction must reject it rather
    /// than applying the zone's airflow conductance through the mass node.
    #[test]
    fn construction_rejects_an_indirect_zone_air_coupling_column() {
        let c_zone = 50_000.0;
        let c_mass = 200_000.0;
        let g = 100.0;
        let a_c =
            DMatrix::from_row_slice(2, 2, &[-g / c_zone, g / c_zone, g / c_mass, -g / c_mass]);
        let b_c = DMatrix::from_row_slice(2, 2, &[0.0, 0.0, 0.0, 1.0 / c_mass]);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();
        assert!(
            model.b_eff()[(0, 1)] > 0.0,
            "the fixture's ZOH mixing must make the indirect coefficient positive"
        );
        let discrete = StateSpaceModel::from_discrete(
            DMatrix::from_row_slice(2, 2, &[0.99, 0.0, 0.0, 0.98]),
            DMatrix::from_row_slice(2, 2, &[0.0, 0.0, 0.0, 0.0003]),
            DMatrix::identity(2, 2),
            DMatrix::zeros(2, 2),
        )
        .unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            c_zone_j_k: HashMap::from([(ZoneId(1), c_zone)]),
            ..Default::default()
        };
        let config = ThermalSolverConfig {
            infiltration: vec![(ZoneId(1), InfiltrationMethod::Ach { ach: 0.5 })],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let env = env_for_temp(20.0, 10.0);

        for indirect in [model, discrete] {
            let err =
                ThermalSolver::new(indirect, wiring.clone(), config.clone(), 60.0, &env, 20.0)
                    .expect_err("an indirect zone-air coupling column must fail construction");
            assert!(
                matches!(
                    err,
                    ThermalSolverError::CouplingCoefficientInvalid { state_index: 0, .. }
                ),
                "unexpected error: {err}"
            );
        }
    }

    fn solver_with_indirect_zone_air_input(env: &EnvironmentState) -> ThermalSolver {
        let c_zone = 50_000.0;
        let c_mass = 200_000.0;
        let g = 100.0;
        let a_c =
            DMatrix::from_row_slice(2, 2, &[-g / c_zone, g / c_zone, g / c_mass, -g / c_mass]);
        let b_c = DMatrix::from_row_slice(2, 2, &[0.0, 0.0, 0.0, 1.0 / c_mass]);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            c_zone_j_k: HashMap::from([(ZoneId(1), c_zone)]),
            ..Default::default()
        };
        ThermalSolver::new(
            model,
            wiring,
            ThermalSolverConfig::new(ZoneId(1)),
            60.0,
            env,
            20.0,
        )
        .expect("a solver with no initial airflow constructs")
    }

    /// The constant-flow setter can activate ventilation after construction,
    /// so it must apply the same direct-column invariant before changing state.
    #[test]
    fn ventilation_flow_setter_rejects_an_indirect_zone_air_coupling_column() {
        let env = env_for_temp(20.0, 10.0);
        let mut solver = solver_with_indirect_zone_air_input(&env);

        let err = solver
            .set_ventilation_flow(0.1)
            .expect_err("activating airflow through an indirect zone column must fail");
        assert!(
            matches!(
                err,
                ThermalSolverError::CouplingCoefficientInvalid { state_index: 0, .. }
            ),
            "unexpected error: {err}"
        );
        assert_eq!(
            solver.config().ventilation_flow_m3_s,
            0.0,
            "a rejected activation leaves the configured flow unchanged"
        );
    }

    /// Restoring a positive constant flow is another way to activate airflow
    /// after construction. It must not bypass the setter's direct-column check.
    #[test]
    fn restore_rejects_positive_constant_flow_through_an_indirect_zone_air_column() {
        let env = env_for_temp(20.0, 10.0);
        let mut solver = solver_with_indirect_zone_air_input(&env);
        let mut snapshot = solver.snapshot_state();
        snapshot.ventilation_flow_m3_s = 0.1;

        assert_restore_rejected_atomically(&mut solver, &snapshot, "direct");
    }

    /// Scheduled-flow variants are production coupling models too: their
    /// direct injection sites must satisfy the same construction invariant as
    /// the base model rather than failing or reversing orientation mid-run.
    #[test]
    fn scheduled_flow_variant_coupling_coefficient_is_checked_at_construction() {
        let a_d = DMatrix::from_row_slice(1, 1, &[0.99]);
        let c = DMatrix::from_row_slice(1, 1, &[1.0]);
        let d = DMatrix::from_row_slice(1, 2, &[0.0, 0.0]);
        let model = StateSpaceModel::from_discrete(
            a_d.clone(),
            DMatrix::from_row_slice(1, 2, &[1.0e-4, 1.0 / 50_000.0]),
            c.clone(),
            d.clone(),
        )
        .unwrap();
        let invalid_variant = StateSpaceModel::from_discrete(
            a_d,
            DMatrix::from_row_slice(1, 2, &[1.0e-4, -1.0 / 50_000.0]),
            c,
            d,
        )
        .unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ..Default::default()
        };
        let config = ThermalSolverConfig {
            infiltration: vec![(ZoneId(1), InfiltrationMethod::Ach { ach: 0.5 })],
            ventilation: MechanicalVentilationParams {
                flow_schedule_col: Some(0),
                flow_models: vec![VentilationFlowModel {
                    flow_m3_s: 0.1,
                    forced_conductance_w_k: 100.0,
                    unrecovered_conductance_w_k: 100.0,
                    model: invalid_variant,
                }],
                ..MechanicalVentilationParams::default()
            },
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let env = env_for_temp(20.0, 10.0);

        let err = ThermalSolver::new(model, wiring, config, 60.0, &env, 20.0)
            .expect_err("a negative variant coupling coefficient must fail construction");
        assert!(
            matches!(
                err,
                ThermalSolverError::CouplingCoefficientInvalid { state_index: 0, .. }
            ),
            "unexpected error: {err}"
        );
    }

    /// The ideal-capacity solves of one step share the prefix (`N·x`,
    /// `B_eff·u`, rhs): exactly one prefix fill per step no matter how many
    /// targets run against the unchanged solver state, one target-dependent
    /// tail per target, and every returned capacity is bitwise the per-call
    /// computation's (same-run A/B against the full solve with a local
    /// scratch). Runs twice, once with couplings active (the Woodbury-coupled
    /// tail) and once with none (the uncoupled tail). Each invalidation
    /// window is exercised separately: a solve after `integrate` (before the
    /// next prepare), after `prepare_inputs` with changed weather, and after
    /// `restore_state`; each must refill exactly once and match a per-call
    /// recomputation from the new state; a stale prefix would fail the
    /// bitwise A/B.
    #[test]
    fn shared_terms_computed_once_per_step() {
        for (scenario, coupled) in [
            ("no couplings (uncoupled tail)", false),
            ("couplings active (Woodbury-coupled tail)", true),
        ] {
            let env = env_for_temp(20.0, 0.0);
            let mut solver = if coupled {
                solver_with_infiltration(&env, InfiltrationMethod::Ach { ach: 0.5 })
            } else {
                one_zone_solver(&env)
            };
            let ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                ..Default::default()
            };
            let cold_env = env_for_temp(20.0, -10.0);
            let mut out = DomainUpdate::empty(hares_types::THERMAL);

            let input_idx = solver.wiring().zone_sensible_input_indices[&ZoneId(1)];
            let output_idx = solver.wiring().zone_output_indices[&ZoneId(1)];
            let n_states = solver.model_dims().0;
            let mut reference_scratch = crate::state_space::SolveScratch::new(n_states);
            let mut reference_woodbury =
                WoodburyScratch::new(n_states, solver.last_coupling.capacity().max(1));

            // Per-call recomputation: the full solve with a local scratch,
            // from the same (x, last_u, last_coupling), minus the same
            // `last_u[input_idx]` baseline the solver subtracts. Asserts the
            // shared path's capacity is bitwise identical.
            let mut assert_bitwise_reference = |solver: &mut ThermalSolver, target: f64| {
                let raw = if coupled {
                    solver
                        .model
                        .solve_for_scalar_input_column_coupled(
                            &solver.x,
                            &solver.last_u,
                            crate::state_space::ScalarSolveTarget {
                                y_target: target,
                                output_index: output_idx,
                                input_index: input_idx,
                            },
                            &solver.last_coupling,
                            &mut reference_scratch,
                            &mut reference_woodbury,
                        )
                        .unwrap()
                } else {
                    solver
                        .model
                        .solve_for_output_input(
                            &solver.x,
                            &solver.last_u,
                            target,
                            output_idx,
                            input_idx,
                            &mut reference_scratch,
                        )
                        .unwrap()
                };
                raw - solver.last_u[input_idx]
            };
            // Three equipment in one zone: three targets resolved against the
            // same step state, as `SolverFeedbackActor::collect_and_solve`
            // does per step.
            let targets = [20.0, 21.0, 22.0];
            let mut mid_snapshot: Option<ThermalSnapshot> = None;

            for step in 0..2 {
                solver.prepare_inputs(&ports, &env).unwrap();
                solver.shared_prefix_fills = 0;
                solver.solve_tail_calls = 0;

                for &target in &targets {
                    let capacity = solver.solve_ideal_capacity_for_target(ZoneId(1), target);
                    let expected = assert_bitwise_reference(&mut solver, target);
                    assert_eq!(
                        capacity.to_bits(),
                        expected.to_bits(),
                        "{scenario}: step {step} target {target}: shared-path capacity \
                         {capacity} is not bitwise the per-call computation's {expected}"
                    );
                }

                assert_eq!(
                    solver.shared_prefix_fills,
                    1,
                    "{scenario}: step {step} must fill the shared prefix exactly once \
                     for {} targets",
                    targets.len()
                );
                assert_eq!(
                    solver.solve_tail_calls,
                    targets.len(),
                    "{scenario}: step {step} must run one target-dependent tail per target"
                );

                // Step the solver: integrate changes x and last_u.
                solver.integrate(&ports, &env, &mut out).unwrap();
                if step == 0 {
                    mid_snapshot = Some(solver.snapshot_state());
                }
            }

            // Window 1: a solve between integrate and the next prepare (the
            // public API allows it) must refill from the new x and last_u.
            solver.shared_prefix_fills = 0;
            solver.solve_tail_calls = 0;
            let capacity = solver.solve_ideal_capacity_for_target(ZoneId(1), 21.5);
            let expected = assert_bitwise_reference(&mut solver, 21.5);
            assert_eq!(
                capacity.to_bits(),
                expected.to_bits(),
                "{scenario}: the post-integrate solve is not bitwise the per-call \
                 computation's: the prefix survived across integrate"
            );
            assert_eq!(
                solver.shared_prefix_fills, 1,
                "{scenario}: the first solve after integrate must refill the prefix"
            );
            assert_eq!(solver.solve_tail_calls, 1);

            // Window 2: prepare_inputs with changed weather rebuilds last_u;
            // the first solve after it must refill.
            solver.prepare_inputs(&ports, &cold_env).unwrap();
            solver.shared_prefix_fills = 0;
            solver.solve_tail_calls = 0;
            let capacity = solver.solve_ideal_capacity_for_target(ZoneId(1), 21.5);
            let expected = assert_bitwise_reference(&mut solver, 21.5);
            assert_eq!(
                capacity.to_bits(),
                expected.to_bits(),
                "{scenario}: the post-prepare solve is not bitwise the per-call \
                 computation's: the prefix survived across prepare_inputs"
            );
            assert_eq!(
                solver.shared_prefix_fills, 1,
                "{scenario}: the first solve after prepare_inputs must refill the prefix"
            );
            assert_eq!(solver.solve_tail_calls, 1);

            // Window 3: restore_state replaces x and last_u (here with the
            // step-0 values, which differ from the current ones); the first
            // solve after it must refill.
            let snap = mid_snapshot.expect("step 0 ran");
            solver.restore_state(&snap).unwrap();
            solver.shared_prefix_fills = 0;
            solver.solve_tail_calls = 0;
            let capacity = solver.solve_ideal_capacity_for_target(ZoneId(1), 21.5);
            let expected = assert_bitwise_reference(&mut solver, 21.5);
            assert_eq!(
                capacity.to_bits(),
                expected.to_bits(),
                "{scenario}: the post-restore solve is not bitwise the per-call \
                 computation's: the prefix survived across restore_state"
            );
            assert_eq!(
                solver.shared_prefix_fills, 1,
                "{scenario}: the first solve after restore_state must refill the prefix"
            );
            assert_eq!(solver.solve_tail_calls, 1);
        }
    }

    /// The Woodbury coupling factorization is cached per unchanged operator:
    /// one factorization serves `prepare_inputs`, every ideal-capacity solve,
    /// and `integrate` while the coupling operator and active flow model stay
    /// fixed. An operator change or flow-model change refactors, while a
    /// forcing-only driving-temperature change reuses the factorization.
    #[test]
    fn woodbury_factorization_is_reused_across_unchanged_step_and_refactors_on_change() {
        let env = env_for_temp(20.0, 0.0);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut out = DomainUpdate::empty(hares_types::THERMAL);

        let mut solver = solver_with_infiltration(&env, InfiltrationMethod::Ach { ach: 0.5 });
        solver.woodbury_factorizations = 0;
        solver.prepare_inputs(&ports, &env).unwrap();
        let _ = solver.solve_ideal_capacity_for_target(ZoneId(1), 20.0);
        let _ = solver.solve_ideal_capacity_for_target(ZoneId(1), 21.0);
        solver.integrate(&ports, &env, &mut out).unwrap();
        assert_eq!(
            solver.woodbury_factorizations, 1,
            "an unchanged coupled step must factor once across prepare, both ideal \
             solves, and integrate"
        );

        // A changed outdoor temperature changes the air-density-scaled
        // infiltration conductance (and its driving temperature), so the
        // Woodbury operator changes and the cached factorization is stale.
        let cold_env = env_for_temp(20.0, -10.0);
        solver.prepare_inputs(&ports, &cold_env).unwrap();
        assert_eq!(
            solver.woodbury_factorizations, 2,
            "changed couplings must refactor the Woodbury system"
        );

        // A scheduled flow-model switch invalidates the factorization even
        // when the step's weather and coupling list are unchanged.
        let rates = [0.1_f64, 0.2_f64];
        let mut scheduled_env = env_for_temp(30.0, 10.0);
        scheduled_env.domains.schedule.payload_mut().push(rates[0]);
        let mut scheduled = flow_variant_solver(&scheduled_env, &rates);
        scheduled.config.infiltration = vec![(ZoneId(1), InfiltrationMethod::Ach { ach: 0.5 })];
        scheduled.woodbury_factorizations = 0;
        scheduled.prepare_inputs(&ports, &scheduled_env).unwrap();
        assert_eq!(
            scheduled.woodbury_factorizations, 1,
            "the first prepared scheduled step must factor once"
        );
        scheduled_env.domains.schedule.payload_mut()[0] = rates[1];
        scheduled.prepare_inputs(&ports, &scheduled_env).unwrap();
        assert_eq!(
            scheduled.woodbury_factorizations, 2,
            "switching the active flow-model variant must refactor the Woodbury system"
        );
    }

    /// One-state solver whose only column coupling is a linearised exterior
    /// LWR surface on the zone column, so changing sky temperature alone
    /// changes the coupling driving temperature while its conductance stays
    /// fixed.
    fn linearised_exterior_lwr_solver(env: &EnvironmentState) -> ThermalSolver {
        let r = 2.0;
        let c = 50_000.0;
        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (r * c)]);
        let b_c = DMatrix::from_row_slice(1, 2, &[1.0 / (r * c), 1.0 / c]);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ..StateSpaceWiring::default()
        };
        let config = ThermalSolverConfig {
            exterior_surfaces: vec![ExteriorSurfaceInfo {
                surface_id: 200,
                state_index: 0,
                input_index: 1,
                area_m2: 20.0,
                emissivity: 0.9,
                tilt_deg: 90.0,
                azimuth_deg: 180.0,
                rad_frac: 0.0,
                rad_res_k_w: 0.0,
                local_wind_factor: 1.0,
                roughness_factor: 1.67,
                baseline_conductance_w_k: 100.0,
                absorptance: 0.0,
                boundary_category: Some(BoundaryCategory::Wall),
                u_factor_w_m2_k: 0.0,
                h_out_w_m2_k: 5.0,
                sky_dome_factor: 1.0,
            }],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let mut solver =
            ThermalSolver::new(model, wiring, config, 60.0, env, env.zones[0].temperature_c)
                .unwrap();
        solver.x[0] = env.zones[0].temperature_c;
        solver
    }

    /// A sky-temperature-only change alters the linearised LWR driving
    /// temperature without changing the coupling operator. The cached
    /// factorization and solve gains must survive, and the resulting step
    /// must match a solver that factors the new coupling fresh bit for bit.
    #[test]
    fn woodbury_factorization_is_reused_across_forcing_only_sky_change() {
        let env_a = env_for_temp(24.0, 5.0);
        let mut env_b = env_a.clone();
        env_b.weather.sky_temp_c -= 20.0;
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        let mut reused = linearised_exterior_lwr_solver(&env_a);
        reused.woodbury_factorizations = 0;
        reused.prepare_inputs(&ports, &env_a).unwrap();
        let couplings_a = reused.last_coupling.clone();
        assert!(
            !couplings_a.is_empty(),
            "the fixture must carry the linearised exterior LWR coupling"
        );
        assert_eq!(
            reused.woodbury_factorizations, 1,
            "the first coupled prepare must factor once"
        );
        let target_c = 22.0;
        let _ = reused.solve_ideal_capacity_for_target(ZoneId(1), target_c);
        assert_eq!(
            reused.woodbury_factorizations, 1,
            "the ideal-capacity coupled tail must reuse the prepared factorization"
        );

        reused.prepare_inputs(&ports, &env_b).unwrap();
        let couplings_b = reused.last_coupling.clone();
        assert_eq!(couplings_b.len(), couplings_a.len());
        for (a, b) in couplings_a.iter().zip(&couplings_b) {
            assert_eq!(a.state_idx, b.state_idx);
            assert_eq!(a.input_col, b.input_col);
            assert_eq!(
                a.conductance_w_k.to_bits(),
                b.conductance_w_k.to_bits(),
                "the sky-temperature change must leave the coupling operator unchanged"
            );
        }
        assert!(
            couplings_a
                .iter()
                .zip(&couplings_b)
                .any(|(a, b)| a.driving_temp_c.to_bits() != b.driving_temp_c.to_bits()),
            "the fixture must change the coupling driving temperature"
        );
        assert_eq!(
            reused.woodbury_factorizations, 1,
            "a forcing-only change must reuse the cached Woodbury factorization"
        );
        let reused_capacity = reused.solve_ideal_capacity_for_target(ZoneId(1), target_c);
        assert_eq!(
            reused.woodbury_factorizations, 1,
            "the forcing-only ideal-capacity coupled tail must reuse the factorization"
        );

        let mut fresh = linearised_exterior_lwr_solver(&env_b);
        fresh.woodbury_factorizations = 0;
        fresh.prepare_inputs(&ports, &env_b).unwrap();
        assert_eq!(fresh.woodbury_factorizations, 1);
        let fresh_capacity = fresh.solve_ideal_capacity_for_target(ZoneId(1), target_c);
        assert_eq!(fresh.woodbury_factorizations, 1);
        assert_eq!(
            reused_capacity.to_bits(),
            fresh_capacity.to_bits(),
            "forcing-only reuse: ideal-capacity coupled tail differs from a fresh factorization"
        );

        let mut reused_out = DomainUpdate::empty(hares_types::THERMAL);
        let mut fresh_out = DomainUpdate::empty(hares_types::THERMAL);
        reused.integrate(&ports, &env_b, &mut reused_out).unwrap();
        fresh.integrate(&ports, &env_b, &mut fresh_out).unwrap();
        assert_eq!(
            reused.woodbury_factorizations, 1,
            "the integrate phase must keep the reused factorization"
        );
        assert_eq!(fresh.woodbury_factorizations, 1);
        assert_state_bits_equal(
            &reused.x,
            &fresh.x,
            "forcing-only reuse: state matches a fresh factorization",
        );
        let reused_q = reused.woodbury_scratch.committed_q();
        let fresh_q = fresh.woodbury_scratch.committed_q();
        assert_eq!(reused_q.len(), fresh_q.len());
        for (k, (&reused_value, &fresh_value)) in reused_q.iter().zip(fresh_q).enumerate() {
            assert_eq!(
                reused_value.to_bits(),
                fresh_value.to_bits(),
                "forcing-only reuse: committed q[{k}] differs from a fresh factorization"
            );
        }
        let (reused_gains, _, reused_loss) = reused.thermal_balance_terms();
        let (fresh_gains, _, fresh_loss) = fresh.thermal_balance_terms();
        assert_eq!(reused_gains.len(), fresh_gains.len());
        for (i, (&reused_gain, &fresh_gain)) in
            reused_gains.iter().zip(fresh_gains.iter()).enumerate()
        {
            assert_eq!(
                reused_gain.to_bits(),
                fresh_gain.to_bits(),
                "forcing-only reuse: thermal balance gain {i} differs from a fresh factorization"
            );
        }
        assert_eq!(
            reused_loss.to_bits(),
            fresh_loss.to_bits(),
            "forcing-only reuse: thermal balance loss differs from a fresh factorization"
        );
    }

    /// Builds a two-state fixture with an active zone-air column, a live
    /// outdoor window on that column (when `window_u_factor > 0`), and a floor
    /// surface whose input column is an all-zero placeholder with no state
    /// transfer in `B_eff`.
    fn inert_placeholder_solver(env: &EnvironmentState, window_u_factor: f64) -> ThermalSolver {
        // Two states: 0 = zone air, 1 = slab node.
        // Three inputs: 0 = outdoor, 1 = zone sensible (active), 2 = inert placeholder (all zero).
        let c_zone = 360_000.0;
        let c_slab = 1_800_000.0;
        let mut a_c = DMatrix::zeros(2, 2);
        let mut b_c = DMatrix::zeros(2, 3);
        a_c[(0, 0)] = -(5.0 + 4.0) / c_zone;
        a_c[(0, 1)] = 4.0 / c_zone;
        a_c[(1, 0)] = 4.0 / c_slab;
        a_c[(1, 1)] = -(4.0 + 2.0) / c_slab;
        b_c[(0, 0)] = 5.0 / c_zone;
        b_c[(0, 1)] = 1.0 / c_zone;
        b_c[(1, 0)] = 2.0 / c_slab;
        // Column 2 is intentionally all zeros (inert placeholder).

        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 900.0, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            c_zone_j_k: HashMap::from([(ZoneId(1), c_zone)]),
            node_capacitances: HashMap::from([
                (crate::NodeId(0), c_zone),
                (crate::NodeId(1), c_slab),
            ]),
            node_index: HashMap::from([(crate::NodeId(0), 0), (crate::NodeId(1), 1)]),
            ..Default::default()
        };
        let config = ThermalSolverConfig {
            exterior_surfaces: vec![
                ExteriorSurfaceInfo {
                    surface_id: 20,
                    state_index: 0,
                    input_index: 1,
                    area_m2: 8.0,
                    emissivity: 0.84,
                    tilt_deg: 90.0,
                    azimuth_deg: 180.0,
                    rad_frac: 0.0,
                    rad_res_k_w: 0.0,
                    local_wind_factor: 1.0,
                    roughness_factor: 1.67,
                    baseline_conductance_w_k: 8.0 / 0.04,
                    absorptance: 0.0,
                    boundary_category: Some(BoundaryCategory::Window),
                    u_factor_w_m2_k: window_u_factor,
                    h_out_w_m2_k: 25.0,
                    sky_dome_factor: 1.0,
                },
                ExteriorSurfaceInfo {
                    surface_id: 30,
                    state_index: 1,
                    input_index: 2,
                    area_m2: 48.0,
                    emissivity: 0.9,
                    tilt_deg: 180.0,
                    azimuth_deg: 180.0,
                    rad_frac: 0.0,
                    rad_res_k_w: 0.0,
                    local_wind_factor: 1.0,
                    roughness_factor: 1.67,
                    baseline_conductance_w_k: 48.0 / 0.04,
                    absorptance: 0.0,
                    boundary_category: Some(BoundaryCategory::Floor),
                    u_factor_w_m2_k: 0.0,
                    h_out_w_m2_k: 25.0,
                    sky_dome_factor: 1.0,
                },
            ],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        ThermalSolver::new(model, wiring, config, 900.0, env, 22.0).unwrap()
    }

    /// An all-zero placeholder input column carries zero state transfer through
    /// `B_eff`. When paired with an active live-window conductance coupling,
    /// the inert column must neither inflate the Woodbury system past the
    /// scalar `m = 1` path nor force a refactorization when only the inert
    /// surface's node temperature changes.
    #[test]
    fn inert_placeholder_column_does_not_inflate_woodbury_system_or_trigger_refactorization() {
        let mut env = env_for_temp(24.0, 33.0);
        env.time_res = chrono::Duration::seconds(900);
        env.weather.sky_temp_c = 12.0;
        env.weather.wind_speed_m_s = 3.5;
        env.weather.wind_dir_deg = 220.0;
        let ports = PortSlots::default();
        let mut out = DomainUpdate::empty(hares_types::THERMAL);

        let mut solver = inert_placeholder_solver(&env, 2.5);
        let initial_zone_temp = solver.x[0];

        solver.woodbury_factorizations = 0;
        solver.prepare_inputs(&ports, &env).unwrap();
        solver.integrate(&ports, &env, &mut out).unwrap();
        out.clear();

        assert_eq!(
            solver.woodbury_factorizations, 1,
            "the first step must factor the active live-window Woodbury system once"
        );
        assert_eq!(
            solver.woodbury_scratch.committed_q().len(),
            1,
            "an inert all-zero placeholder column must not inflate the active Woodbury \
             system past the scalar m = 1 live-window coupling"
        );
        assert_state_bits_equal(
            &solver.x,
            &dense_step_reference(&solver),
            "mixed inert placeholder coupling: dense state",
        );
        assert_balance_and_receipt_match_dense(
            &solver,
            "mixed inert placeholder coupling: balance and receipt",
        );

        // Keep the zone temperature (and therefore the active live-window coupling)
        // bitwise unchanged while perturbing only the inert slab node temperature.
        solver.x[0] = initial_zone_temp;
        solver.x[1] += 5.0;
        solver.prepare_inputs(&ports, &env).unwrap();
        assert_eq!(
            solver.woodbury_factorizations, 1,
            "perturbing only an inert zero-transfer surface must not invalidate or \
             refactor the active Woodbury system"
        );
    }

    /// An inert column candidate must not mark the step inert while a
    /// PerStepTarp diagonal correction still runs the combined legacy operator.
    #[test]
    fn inert_column_candidate_is_not_inert_when_diagonal_corrections_run() {
        let env = env_for_temp(24.0, 33.0);
        let mut solver = inert_placeholder_solver(&env, 0.0);
        solver.config.film_coefficient_model = FilmCoefficientModel::PerStepTarp;
        solver.config.interior_convection_injections = vec![InteriorConvectionInjection {
            surface_state_index: 1,
            zone_state_index: 0,
            area_m2: TARP_TEST_AREA_M2,
            tilt_deg: 90.0,
            static_r_film_int_m2_k_w: TARP_TEST_STATIC_R_FILM,
            c_surface_j_k: TARP_TEST_C_SURFACE,
            c_zone_j_k: TARP_TEST_C_ZONE,
        }];
        solver.max_diag_couplings = 2;
        solver.per_boundary_static_r_film = vec![TARP_TEST_STATIC_R_FILM];
        solver.per_injection_cos_tilt = vec![libm::cos(90.0_f64.to_radians())];
        solver.x = DVector::from_vec(vec![20.0, 40.0]);
        solver.lwr_coupling_buf = vec![(1, 2, 5.0, 20.0)];

        solver.build_coupling().unwrap();

        assert!(solver.coupling_buf.is_empty());
        assert!(!solver.diag_coupling_buf.is_empty());
        assert!(
            !solver.coupling_is_inert,
            "a non-empty diagonal correction must keep the step non-inert"
        );
    }

    /// When only inert zero-transfer placeholder columns are emitted, the
    /// solver stays on the uncoupled operator while preserving the two-term
    /// `[external_w, 0.0]` thermal-balance gain layout and an empty committed
    /// coupling list.
    #[test]
    fn inert_only_coupling_preserves_two_term_balance_gain_layout() {
        let mut env = env_for_temp(24.0, 33.0);
        env.time_res = chrono::Duration::seconds(900);
        env.weather.sky_temp_c = 12.0;
        env.weather.wind_speed_m_s = 3.5;
        env.weather.wind_dir_deg = 220.0;
        let ports = PortSlots::default();
        let mut out = DomainUpdate::empty(hares_types::THERMAL);

        let mut solver = inert_placeholder_solver(&env, 0.0);
        solver.prepare_inputs(&ports, &env).unwrap();
        solver.integrate(&ports, &env, &mut out).unwrap();

        assert!(solver.last_coupling.is_empty());
        assert!(solver.coupling_is_inert);
        assert!(solver.woodbury_scratch.committed_q().is_empty());
        let (gains, _, _) = solver.thermal_balance_terms();
        assert_eq!(gains.len(), 2);
        assert_eq!(gains[1].to_bits(), 0.0_f64.to_bits());
        assert_state_bits_equal(
            &solver.x,
            &dense_step_reference(&solver),
            "inert-only coupling: dense state",
        );
        assert_balance_and_receipt_match_dense(&solver, "inert-only coupling: balance and receipt");
    }

    /// The zero-transfer skip follows the active flow model's `B_eff`: the
    /// same exterior LWR column is inert on the base model (column 0 has no
    /// state transfer) and active on the scheduled flow variant (column 0
    /// carries the fan conductance). Both steps must match their dense state
    /// and thermal balance.
    #[test]
    fn zero_transfer_column_selection_follows_the_active_flow_model() {
        let rate = 0.4731_f64;
        let c_air = 129_262.0_f64;
        let c_mass = 1_000_000.0_f64;
        let mut env_on = env_for_temp(30.0, 10.0);
        env_on.domains.schedule.payload_mut().push(rate);
        let mut env_off = env_for_temp(30.0, 10.0);
        env_off.domains.schedule.payload_mut().push(0.0);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let configured = || {
            let mut solver = flow_variant_solver(&env_on, &[rate]);
            solver.wiring.node_capacitances =
                HashMap::from([(crate::NodeId(0), c_air), (crate::NodeId(1), c_mass)]);
            solver.wiring.node_index =
                HashMap::from([(crate::NodeId(0), 0), (crate::NodeId(1), 1)]);
            solver.balance_node_terms = vec![(0, c_air), (1, c_mass)];
            let info = ExteriorSurfaceInfo {
                surface_id: 40,
                state_index: 1,
                input_index: 0,
                area_m2: 8.0,
                emissivity: 0.84,
                tilt_deg: 180.0,
                azimuth_deg: 180.0,
                rad_frac: 0.0,
                rad_res_k_w: 0.0,
                local_wind_factor: 1.0,
                roughness_factor: 1.67,
                baseline_conductance_w_k: 0.0,
                absorptance: 0.0,
                boundary_category: Some(BoundaryCategory::Floor),
                u_factor_w_m2_k: 0.0,
                h_out_w_m2_k: 25.0,
                sky_dome_factor: 1.0,
            };
            let prepared = super::longwave::PreparedExteriorSurface::new(&info, false, 0.0, None);
            let window = super::longwave::PreparedWindowSurface::new(&info);
            solver.config.exterior_surfaces.push(info);
            solver.prepared_exterior_surfaces.push(prepared);
            solver.prepared_window_surfaces.push(window);
            solver.exterior_surface_temps.push(10.0);
            solver.initial_exterior_surface_temps.push(10.0);
            solver.ext_temps_save_buf.push(0.0);
            solver.x[0] = 30.0;
            solver.x[1] = 30.0;
            solver
        };

        let mut base = configured();
        let mut base_out = DomainUpdate::empty(hares_types::THERMAL);
        base.prepare_inputs(&ports, &env_off).unwrap();
        base.integrate(&ports, &env_off, &mut base_out).unwrap();
        assert_eq!(base.active_flow_model, None);
        assert!(
            base.last_coupling.is_empty() && base.coupling_is_inert,
            "the base model's zero-transfer input column must leave the coupling inert"
        );
        assert_state_bits_equal(
            &base.x,
            &dense_step_reference(&base),
            "base-model inert exterior LWR column: dense state",
        );
        assert_balance_and_receipt_match_dense(
            &base,
            "base-model inert exterior LWR column: balance and receipt",
        );

        let mut variant = configured();
        let mut variant_out = DomainUpdate::empty(hares_types::THERMAL);
        variant.prepare_inputs(&ports, &env_on).unwrap();
        variant
            .integrate(&ports, &env_on, &mut variant_out)
            .unwrap();
        assert_eq!(variant.active_flow_model, Some(0));
        assert!(
            !variant.last_coupling.is_empty() && !variant.coupling_is_inert,
            "the flow variant's active input column must retain the exterior LWR coupling"
        );
        assert_state_bits_equal(
            &variant.x,
            &dense_step_reference(&variant),
            "flow-variant active exterior LWR column: dense state",
        );
        assert_balance_and_receipt_match_dense(
            &variant,
            "flow-variant active exterior LWR column: balance and receipt",
        );
    }

    /// Restoring an active-coupling snapshot onto an inert-only solver must
    /// discard the inert marker and expose the restored coupling directly to
    /// the next ideal-capacity solve, without any rebuild masking the restore.
    #[test]
    fn restore_of_active_coupling_snapshot_onto_inert_solver_uses_restored_operator() {
        let mut env = env_for_temp(24.0, 33.0);
        env.time_res = chrono::Duration::seconds(900);
        env.weather.sky_temp_c = 12.0;
        env.weather.wind_speed_m_s = 3.5;
        env.weather.wind_dir_deg = 220.0;
        let ports = PortSlots::default();
        let mut out = DomainUpdate::empty(hares_types::THERMAL);

        let mut active = inert_placeholder_solver(&env, 2.5);
        active.prepare_inputs(&ports, &env).unwrap();
        active.integrate(&ports, &env, &mut out).unwrap();
        assert!(
            !active.last_coupling.is_empty(),
            "the live-window fixture must produce an active coupling"
        );
        let snapshot = active.snapshot_state();
        let active_capacity = active.solve_ideal_capacity_for_target(ZoneId(1), 21.0);

        let mut inert = inert_placeholder_solver(&env, 0.0);
        inert.prepare_inputs(&ports, &env).unwrap();
        inert.integrate(&ports, &env, &mut out).unwrap();
        assert!(inert.coupling_is_inert && inert.last_coupling.is_empty());
        let inert_capacity = inert.solve_ideal_capacity_for_target(ZoneId(1), 21.0);
        assert_ne!(
            inert_capacity.to_bits(),
            active_capacity.to_bits(),
            "the inert operator must differ from the active coupled operator"
        );

        inert.restore_state(&snapshot).unwrap();
        assert_eq!(inert.coupling_buf, snapshot.last_coupling);
        assert_eq!(inert.last_coupling, snapshot.last_coupling);
        assert!(
            !inert.coupling_is_inert,
            "restoring an active coupling must clear the inert marker"
        );
        let restored_capacity = inert.solve_ideal_capacity_for_target(ZoneId(1), 21.0);
        assert_eq!(
            restored_capacity.to_bits(),
            active_capacity.to_bits(),
            "the first post-restore ideal solve must use the restored active coupling"
        );
    }

    /// An inert-only snapshot restores onto a fresh solver with an empty
    /// coupling and a cleared inert marker, and the subsequent stepped runs
    /// match the continuous inert-only run bit for bit.
    #[test]
    fn inert_only_snapshot_round_trip_matches_continuous_run() {
        let mut env = env_for_temp(24.0, 33.0);
        env.time_res = chrono::Duration::seconds(900);
        env.weather.sky_temp_c = 12.0;
        env.weather.wind_speed_m_s = 3.5;
        env.weather.wind_dir_deg = 220.0;
        let ports = PortSlots::default();
        let mut out = DomainUpdate::empty(hares_types::THERMAL);

        let mut continuous = inert_placeholder_solver(&env, 0.0);
        continuous.prepare_inputs(&ports, &env).unwrap();
        continuous.integrate(&ports, &env, &mut out).unwrap();
        assert!(continuous.coupling_is_inert && continuous.last_coupling.is_empty());
        let snapshot = continuous.snapshot_state();

        let mut restored = inert_placeholder_solver(&env, 0.0);
        restored.restore_state(&snapshot).unwrap();
        assert!(restored.last_coupling.is_empty());
        assert!(restored.coupling_buf.is_empty());
        assert!(!restored.coupling_is_inert);

        for step in 0..2 {
            let mut env_step = env.clone();
            env_step.weather.outdoor_temp_c = 33.0 - step as f64;
            let mut continuous_out = DomainUpdate::empty(hares_types::THERMAL);
            let mut restored_out = DomainUpdate::empty(hares_types::THERMAL);
            continuous.prepare_inputs(&ports, &env_step).unwrap();
            continuous
                .integrate(&ports, &env_step, &mut continuous_out)
                .unwrap();
            restored.prepare_inputs(&ports, &env_step).unwrap();
            restored
                .integrate(&ports, &env_step, &mut restored_out)
                .unwrap();
            assert_state_bits_equal(
                &restored.x,
                &continuous.x,
                &format!("inert-only restore round trip: step {step} state"),
            );
            assert_eq!(
                restored_out, continuous_out,
                "inert-only restore round trip: step {step} output"
            );
            assert!(restored.last_coupling.is_empty() && restored.coupling_is_inert);
        }
    }

    /// Malformed inert candidates must fail closed on their bounds and
    /// finiteness before the zero-transfer table decides to skip them.
    #[test]
    fn malformed_inert_coupling_candidates_fail_closed_before_filtering() {
        let mut env = env_for_temp(24.0, 33.0);
        env.time_res = chrono::Duration::seconds(900);
        env.weather.sky_temp_c = 12.0;
        env.weather.wind_speed_m_s = 3.5;
        env.weather.wind_dir_deg = 220.0;
        let mut solver = inert_placeholder_solver(&env, 2.5);

        solver
            .lwr_coupling_buf
            .push((7, 2, 1.0, env.weather.outdoor_temp_c));
        let err = solver
            .build_coupling()
            .expect_err("out-of-bounds inert candidate must fail closed");
        assert!(
            err.to_string().contains("out of bounds"),
            "expected an index-bounds error, got: {err}"
        );

        solver.lwr_coupling_buf.clear();
        solver.lwr_coupling_buf.push((1, 2, 1.0, f64::NAN));
        let err = solver
            .build_coupling()
            .expect_err("non-finite inert candidate must fail closed");
        assert!(
            err.to_string().contains("driving_temp_c"),
            "expected a non-finite driving-temperature error, got: {err}"
        );
    }

    /// Pre-coalescing candidate validation failures in both the general
    /// candidate pusher and the skin-damping loop must not falsely report
    /// the coalescing stage before coalescing is reached.
    #[test]
    fn pre_coalesce_coupling_candidate_validation_error_does_not_report_coalescing_stage() {
        let mut env = env_for_temp(24.0, 33.0);
        env.time_res = chrono::Duration::seconds(900);
        env.weather.sky_temp_c = 12.0;
        env.weather.wind_speed_m_s = 3.5;
        env.weather.wind_dir_deg = 220.0;
        let mut solver = inert_placeholder_solver(&env, 2.5);

        solver
            .lwr_coupling_buf
            .push((7, 2, 1.0, env.weather.outdoor_temp_c));
        let lwr_err = solver
            .build_coupling()
            .expect_err("out-of-bounds LWR candidate must fail closed")
            .to_string();
        assert!(
            lwr_err.contains("out of bounds") && !lwr_err.contains("coalescing"),
            "pre-coalesce LWR validation must not claim coalescing failed, got: {lwr_err}"
        );

        solver.lwr_coupling_buf.clear();
        solver.skin_damping_buf.push((0, 9, 10.0, 1.0));
        let skin_err = solver
            .build_coupling()
            .expect_err("out-of-bounds skin-damping candidate must fail closed")
            .to_string();
        assert!(
            skin_err.contains("out of bounds") && !skin_err.contains("coalescing"),
            "pre-coalesce skin-damping validation must not claim coalescing failed, got: {skin_err}"
        );
    }

    /// A length mismatch between `prepared_window_surfaces` and
    /// `config.exterior_surfaces` must fail closed during environment
    /// preparation instead of silently treating a configured window as
    /// degenerate.
    #[test]
    fn mismatched_prepared_window_sidecar_length_fails_closed_during_prepare() {
        let mut env = env_for_temp(24.0, 33.0);
        env.time_res = chrono::Duration::seconds(900);
        env.weather.sky_temp_c = 12.0;
        env.weather.wind_speed_m_s = 3.5;
        env.weather.wind_dir_deg = 220.0;
        let ports = PortSlots::default();
        let mut solver = inert_placeholder_solver(&env, 2.5);
        solver.prepared_window_surfaces.clear();

        let err = solver
            .prepare_inputs(&ports, &env)
            .expect_err("mismatched prepared_window_surfaces length must fail closed");
        assert!(
            matches!(err, hares_types::HaresError::Envelope(_)),
            "expected an Envelope invariant error, got: {err}"
        );
    }

    /// Asserts two state vectors are equal bit for bit.
    fn assert_state_bits_equal(actual: &DVector<f64>, expected: &DVector<f64>, label: &str) {
        assert_eq!(actual.len(), expected.len(), "{label}: length mismatch");
        for i in 0..actual.len() {
            assert_eq!(
                actual[i].to_bits(),
                expected[i].to_bits(),
                "{label}: state {i} differs: production={} ({:#018x}) dense={} ({:#018x})",
                actual[i],
                actual[i].to_bits(),
                expected[i],
                expected[i].to_bits()
            );
        }
    }

    /// Recomputes a step's next state through the original dense
    /// `step_with_identity_coupling_into_scratch` path (which computes `N·x`
    /// fresh and, with no couplings, is `step_into`), from the solver's
    /// post-step `rhs_buf` (the pre-step state), `last_u` and `last_coupling`,
    /// on the model the step actually used.
    fn dense_step_reference(solver: &ThermalSolver) -> DVector<f64> {
        let model = solver.model_for_step();
        let n = model.state_dim();
        let mut buf = DVector::zeros(n);
        if !solver.diag_coupling_buf.is_empty() {
            let mut d_agg = vec![0.0f64; n];
            model.step_with_identity_coupling_into_scratch(
                &solver.rhs_buf,
                &solver.last_u,
                &mut buf,
                &solver.legacy_coupling_buf,
                &mut d_agg,
            );
            return buf;
        }
        let mut scratch = WoodburyScratch::new(n, solver.last_coupling.len().max(1));
        model
            .step_with_column_coupling_into(
                &solver.rhs_buf,
                &solver.last_u,
                &solver.last_coupling,
                &mut scratch,
                &mut buf,
            )
            .unwrap();
        buf
    }

    /// The production step reuses the ideal-capacity solve's `N·x` and the
    /// construction-time zero products; the resulting state must be bitwise
    /// the dense `build_coupled_rhs`/`step_into` path's. Covers coupled and
    /// uncoupled steps, with and without an ideal solve, and after a
    /// `restore_state`.
    #[test]
    fn production_step_matches_dense_path_bit_for_bit() {
        let env = env_for_temp(20.0, -10.0);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut out = DomainUpdate::empty(hares_types::THERMAL);

        for (scenario, coupled) in [("uncoupled", false), ("coupled (infiltration)", true)] {
            let mut solver = if coupled {
                solver_with_infiltration(&env, InfiltrationMethod::Ach { ach: 0.5 })
            } else {
                one_zone_solver(&env)
            };

            // With an ideal solve: the step reuses the solve's `N·x`, so it
            // refills nothing.
            solver.prepare_inputs(&ports, &env).unwrap();
            let _ = solver.solve_ideal_capacity_for_target(ZoneId(1), 21.0);
            solver.step_n_x_fills = 0;
            solver.integrate(&ports, &env, &mut out).unwrap();
            assert_state_bits_equal(
                &solver.x,
                &dense_step_reference(&solver),
                &format!("{scenario}: step after ideal solve"),
            );
            assert_eq!(
                solver.step_n_x_fills, 0,
                "{scenario}: the step must reuse the ideal solve's N·x"
            );

            // Without an ideal solve: the step fills `N·x` exactly once.
            solver.prepare_inputs(&ports, &env).unwrap();
            solver.step_n_x_fills = 0;
            solver.integrate(&ports, &env, &mut out).unwrap();
            assert_state_bits_equal(
                &solver.x,
                &dense_step_reference(&solver),
                &format!("{scenario}: step without ideal solve"),
            );
            assert_eq!(
                solver.step_n_x_fills, 1,
                "{scenario}: the step must fill N·x exactly once when no ideal solve ran"
            );

            // Restore over a valid cache for a different state, then integrate
            // directly: no prepare call may mask restore's invalidation.
            let snapshot = solver.snapshot_state();
            solver.integrate(&ports, &env, &mut out).unwrap();
            solver.prepare_inputs(&ports, &env).unwrap();
            let _ = solver.solve_ideal_capacity_for_target(ZoneId(1), 21.0);
            assert!(solver.n_x_valid);
            solver.restore_state(&snapshot).unwrap();
            solver.step_n_x_fills = 0;
            solver.integrate(&ports, &env, &mut out).unwrap();
            assert_state_bits_equal(
                &solver.x,
                &dense_step_reference(&solver),
                &format!("{scenario}: direct step after restore_state"),
            );
            assert_eq!(
                solver.step_n_x_fills, 1,
                "{scenario}: restore_state must invalidate the cached N·x"
            );
        }
    }

    /// Recomputes the public balance terms and port receipt through the
    /// original dense operations from the completed step's saved inputs.
    fn assert_balance_and_receipt_match_dense(solver: &ThermalSolver, label: &str) {
        let model = solver.model_for_step();
        let n = model.state_dim();
        let x_zero = DVector::zeros(n);
        let u_zero = DVector::zeros(model.input_dim());
        let x_prev = &solver.rhs_buf;
        let u = &solver.last_u;
        let couplings = &solver.coupling_buf;
        let mut expected_gains = Vec::new();
        let mut expected_receipt = 0.0;
        let expected_gap: f64;

        let u_port = &solver.port_receipt_u_buf;
        if couplings.is_empty() && solver.diag_coupling_buf.is_empty() {
            let mut b_d_u = DVector::zeros(n);
            model.step_into(&x_zero, u, &mut b_d_u);
            let mut external_w = 0.0;
            for &(idx, capacitance) in &solver.balance_node_terms {
                external_w += capacitance * b_d_u[idx] / solver.dt_s;
            }
            expected_gains.push(external_w);
            if solver.coupling_is_inert {
                expected_gains.push(0.0);
            }

            let mut a_d_x = DVector::zeros(n);
            model.step_into(x_prev, &u_zero, &mut a_d_x);
            let mut internal_w = 0.0;
            for &(idx, capacitance) in &solver.balance_node_terms {
                internal_w += capacitance * (a_d_x[idx] - x_prev[idx]) / solver.dt_s;
            }
            let mut port_response = DVector::zeros(n);
            model.step_into(&x_zero, u_port, &mut port_response);
            for &(idx, capacitance) in &solver.balance_node_terms {
                expected_receipt += capacitance * port_response[idx] / solver.dt_s;
            }
            expected_gap = u_port.iter().sum::<f64>() - expected_receipt;
            let (actual_gains, _, actual_loss) = solver.thermal_balance_terms();
            assert_eq!(actual_gains.len(), expected_gains.len(), "{label}");
            for (i, (&actual, &expected)) in actual_gains.iter().zip(&expected_gains).enumerate() {
                assert_eq!(actual.to_bits(), expected.to_bits(), "{label}: gain {i}");
            }
            assert_eq!(
                actual_loss.to_bits(),
                (-internal_w).to_bits(),
                "{label}: loss"
            );
        } else if !solver.diag_coupling_buf.is_empty() {
            let mut h = DVector::zeros(n);
            let mut d_agg = vec![0.0; n];
            let mut g_u = DVector::zeros(n);
            let mut f_minus_i_x = DVector::zeros(n);
            let legacy = &solver.legacy_coupling_buf;
            for &(idx, d, _) in legacy {
                d_agg[idx] += d;
            }
            model.build_coupled_rhs(&x_zero, &u_zero, &mut h, legacy);
            model.build_coupled_rhs(&x_zero, u, &mut g_u, legacy);
            model.build_coupled_rhs(x_prev, &u_zero, &mut f_minus_i_x, legacy);
            for i in 0..n {
                if d_agg[i] != 0.0 {
                    h[i] /= 1.0 + d_agg[i];
                    g_u[i] /= 1.0 + d_agg[i];
                    f_minus_i_x[i] /= 1.0 + d_agg[i];
                }
                g_u[i] -= h[i];
                f_minus_i_x[i] = f_minus_i_x[i] - h[i] - x_prev[i];
            }
            let mut external_w = 0.0;
            let mut internal_w = 0.0;
            let mut affine_w = 0.0;
            for &(idx, capacitance) in &solver.balance_node_terms {
                external_w += capacitance * g_u[idx] / solver.dt_s;
                internal_w += capacitance * f_minus_i_x[idx] / solver.dt_s;
                affine_w += capacitance * h[idx] / solver.dt_s;
            }
            expected_gains.push(external_w);
            expected_gains.push(affine_w);
            let mut port_response = DVector::zeros(n);
            model.build_coupled_rhs(&x_zero, u_port, &mut port_response, legacy);
            for i in 0..n {
                if d_agg[i] != 0.0 {
                    port_response[i] /= 1.0 + d_agg[i];
                }
                port_response[i] -= h[i];
            }
            for &(idx, capacitance) in &solver.balance_node_terms {
                expected_receipt += capacitance * port_response[idx] / solver.dt_s;
            }
            expected_gap = u_port.iter().sum::<f64>() - expected_receipt;
            let (actual_gains, _, actual_loss) = solver.thermal_balance_terms();
            assert_eq!(actual_gains.len(), expected_gains.len(), "{label}");
            for (i, (&actual, &expected)) in actual_gains.iter().zip(&expected_gains).enumerate() {
                assert_eq!(actual.to_bits(), expected.to_bits(), "{label}: gain {i}");
            }
            assert_eq!(
                actual_loss.to_bits(),
                (-internal_w).to_bits(),
                "{label}: loss"
            );
        } else {
            let mut scratch = WoodburyScratch::new(n, couplings.len().max(1));
            model
                .factor_column_couplings(couplings, &mut scratch)
                .unwrap();
            let mut h = DVector::zeros(n);
            model
                .step_with_column_coupling_from_raw_into(&x_zero, &mut h, &mut scratch)
                .unwrap();
            let mut b_u = DVector::zeros(n);
            model.b_eff().mul_to(u, &mut b_u);
            let mut g_u = DVector::zeros(n);
            model
                .column_coupling_response_into(&b_u, &mut g_u, &mut scratch)
                .unwrap();
            let mut n_x = DVector::zeros(n);
            model.n_mat().mul_to(x_prev, &mut n_x);
            let mut f_minus_i_x = DVector::zeros(n);
            model
                .column_coupling_response_into(&n_x, &mut f_minus_i_x, &mut scratch)
                .unwrap();
            for i in 0..n {
                f_minus_i_x[i] -= x_prev[i];
            }
            let mut external_w = 0.0;
            let mut internal_w = 0.0;
            let mut affine_w = 0.0;
            for &(idx, capacitance) in &solver.balance_node_terms {
                external_w += capacitance * g_u[idx] / solver.dt_s;
                internal_w += capacitance * f_minus_i_x[idx] / solver.dt_s;
                affine_w += capacitance * h[idx] / solver.dt_s;
            }
            expected_gains.push(external_w);
            expected_gains.push(affine_w);
            let mut b_u_port = DVector::zeros(n);
            model.b_eff().mul_to(u_port, &mut b_u_port);
            let mut port_response = DVector::zeros(n);
            model
                .column_coupling_response_into(&b_u_port, &mut port_response, &mut scratch)
                .unwrap();
            for &(idx, capacitance) in &solver.balance_node_terms {
                expected_receipt += capacitance * port_response[idx] / solver.dt_s;
            }
            expected_gap = u_port.iter().sum::<f64>() - expected_receipt;
            let (actual_gains, _, actual_loss) = solver.thermal_balance_terms();
            assert_eq!(actual_gains.len(), expected_gains.len(), "{label}");
            for (i, (&actual, &expected)) in actual_gains.iter().zip(&expected_gains).enumerate() {
                assert_eq!(actual.to_bits(), expected.to_bits(), "{label}: gain {i}");
            }
            assert_eq!(
                actual_loss.to_bits(),
                (-internal_w).to_bits(),
                "{label}: loss"
            );
        }

        assert_eq!(
            solver.port_receipt_w().to_bits(),
            expected_receipt.to_bits(),
            "{label}: port receipt"
        );
        assert_eq!(
            solver.port_receipt_gap_w().to_bits(),
            expected_gap.to_bits(),
            "{label}: port receipt gap"
        );
    }

    /// The optimized balance decomposition and port receipt must reproduce the
    /// original dense products bit for bit, not merely close within a tolerance.
    /// Nonzero node capacitance and port delivery make every term observable.
    #[test]
    fn production_balance_and_port_receipt_match_dense_path_bit_for_bit() {
        let env = env_for_temp(20.0, -10.0);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        ports.thermal[0].sensible_gain_w = 250.0;
        let mut out = DomainUpdate::empty(hares_types::THERMAL);

        for coupled in [false, true] {
            for with_ideal_solve in [false, true] {
                let mut solver = if coupled {
                    solver_with_infiltration(&env, InfiltrationMethod::Ach { ach: 0.5 })
                } else {
                    one_zone_solver(&env)
                };
                solver
                    .wiring
                    .node_capacitances
                    .insert(crate::NodeId(0), 50_000.0);
                solver.wiring.node_index.insert(crate::NodeId(0), 0);
                solver.balance_node_terms.push((0, 50_000.0));

                solver.prepare_inputs(&ports, &env).unwrap();
                if with_ideal_solve {
                    let _ = solver.solve_ideal_capacity_for_target(ZoneId(1), 21.0);
                }
                solver.integrate(&ports, &env, &mut out).unwrap();
                assert_eq!(
                    !solver.last_coupling.is_empty(),
                    coupled,
                    "the fixture must select its intended coupling path"
                );
                assert_balance_and_receipt_match_dense(
                    &solver,
                    &format!("coupled={coupled}, ideal_solve={with_ideal_solve}"),
                );
            }
        }
    }

    /// A flow-model switch between the ideal solve and the step invalidates
    /// the cached `N·x`: the step must refill against the step's model and
    /// produce that model's dense result, never the prepare model's product.
    #[test]
    fn step_refills_n_x_when_the_flow_model_switches() {
        let flow_m3_s = 0.4731_f64;
        let mut env_flow = env_for_temp(30.0, 10.0);
        env_flow.domains.schedule.payload_mut().push(flow_m3_s);
        let mut env_off = env_for_temp(30.0, 10.0);
        env_off.domains.schedule.payload_mut().push(0.0);

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        ports.thermal[0].sensible_gain_w = 250.0;
        let mut out = DomainUpdate::empty(hares_types::THERMAL);
        let mut solver = flow_variant_solver(&env_flow, &[flow_m3_s]);
        solver.config.infiltration = vec![(ZoneId(1), InfiltrationMethod::Ach { ach: 0.5 })];
        solver.wiring.node_capacitances =
            HashMap::from([(crate::NodeId(0), 129_262.0), (crate::NodeId(1), 1.0e6)]);
        solver.wiring.node_index = HashMap::from([(crate::NodeId(0), 0), (crate::NodeId(1), 1)]);
        solver.balance_node_terms = vec![(0, 129_262.0), (1, 1.0e6)];
        solver.x[0] = 30.0;
        solver.x[1] = 30.0;

        // Prepare selects the fan-on variant and the ideal solve caches its
        // `N·x`; the integrate phase's zero schedule selects the base model.
        solver.prepare_inputs(&ports, &env_flow).unwrap();
        assert_eq!(solver.active_flow_model, Some(0));
        let _ = solver.solve_ideal_capacity_for_target(ZoneId(1), 25.0);
        solver.step_n_x_fills = 0;
        solver.integrate(&ports, &env_off, &mut out).unwrap();
        assert_eq!(solver.active_flow_model, None);
        assert!(
            !solver.last_coupling.is_empty(),
            "the base-model step must exercise the coupled balance path"
        );
        assert_eq!(
            solver.step_n_x_fills, 1,
            "a flow-model switch must invalidate the cached N·x and force a refill"
        );
        assert_state_bits_equal(
            &solver.x,
            &dense_step_reference(&solver),
            "flow-model switch: base-model step",
        );
        assert_balance_and_receipt_match_dense(&solver, "flow-model switch");
    }

    /// A solver shaped like the standing step bench, at test scale: one
    /// zone, one iterative-path exterior wall, one linearized-path slab to
    /// ground, one window on the sky-correction branch, a ground depth, and
    /// solar irradiance on every exterior surface. The environment half
    /// runs every pass of it, so the input-build reuse witnesses exercise
    /// the real hot path.
    fn env_cache_solver(env: &EnvironmentState) -> ThermalSolver {
        env_cache_solver_with_boundary_diagnostics(env, Vec::new(), None)
    }

    fn env_cache_solver_with_boundary_diagnostics(
        env: &EnvironmentState,
        boundary_diagnostics: Vec<crate::thermal_solver::config::BoundaryDiagnosticInfo>,
        natural_ventilation: Option<NaturalVentilationConfig>,
    ) -> ThermalSolver {
        use crate::thermal_solver::WindowSolarProperties;

        let n_states = 3usize;
        let n_inputs = 6usize;
        let c_zone = 360_000.0;
        let c_node = 900_000.0;
        let mut a_c = DMatrix::zeros(n_states, n_states);
        let mut b_c = DMatrix::zeros(n_states, n_inputs);
        // Zone air: window UA to outdoor, wall and slab couplings.
        a_c[(0, 0)] = -(3.0 + 4.0 + 5.0) / c_zone;
        a_c[(0, 1)] = 3.0 / c_zone;
        a_c[(0, 2)] = 4.0 / c_zone;
        b_c[(0, 0)] = 5.0 / c_zone;
        b_c[(0, 5)] = 1.0 / c_zone;
        // Wall node: exterior film + zone coupling, injection column 2.
        a_c[(1, 1)] = -(3.0 + 3.0) / c_node;
        a_c[(1, 0)] = 3.0 / c_node;
        b_c[(1, 0)] = 3.0 / c_node;
        b_c[(1, 2)] = 1.0 / c_node;
        // Slab node: zone coupling + ground column, injection column 3.
        a_c[(2, 2)] = -(4.0 + 2.0) / (2.0 * c_node);
        a_c[(2, 0)] = 4.0 / (2.0 * c_node);
        b_c[(2, 1)] = 2.0 / (2.0 * c_node);
        b_c[(0, 2)] = 0.0;

        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();

        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 5)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![1],
            ground_drivers: vec![crate::boundary_rc::GroundDriver::legacy_kusuda(0.5)],
            solar_input_indices: HashMap::from([(20_u32, 4_usize)]),
            c_zone_j_k: HashMap::from([(ZoneId(1), c_zone)]),
            ..Default::default()
        };

        let (transmittance, radiation_frac) =
            hares_physics::solar::calculate_window_parameters(0.4, 1.8, 0.01);
        let window = WindowSolarProperties {
            shgc: 0.4,
            winter_shgc: 0.4,
            u_factor_w_m2_k: 1.8,
            area_m2: 8.0,
            transmittance,
            winter_transmittance: transmittance,
            radiation_frac,
            glazing_curve: hares_physics::solar::GlazingCurve::from_u_shgc(1.8, 0.4),
            tilt_deg: 90.0,
            azimuth_deg: 180.0,
            overhang: None,
        };

        let r_film = 0.04;
        let r_half = 0.10;
        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            window_properties: HashMap::from([(20_u32, window)]),
            window_zone_ids: HashMap::from([(20_u32, ZoneId(1))]),
            window_ids_sorted: vec![20_u32],
            exterior_surfaces: vec![
                ExteriorSurfaceInfo {
                    surface_id: 10,
                    state_index: 1,
                    input_index: 2,
                    area_m2: 40.0,
                    emissivity: 0.9,
                    tilt_deg: 90.0,
                    azimuth_deg: 180.0,
                    rad_frac: r_film / (r_film + r_half),
                    rad_res_k_w: (r_film * r_half / (r_film + r_half)) / 40.0,
                    local_wind_factor: 1.0,
                    roughness_factor: 1.67,
                    baseline_conductance_w_k: 40.0 / r_film,
                    absorptance: 0.7,
                    boundary_category: Some(BoundaryCategory::Wall),
                    u_factor_w_m2_k: 0.0,
                    h_out_w_m2_k: 25.0,
                    sky_dome_factor: 1.0,
                },
                ExteriorSurfaceInfo {
                    surface_id: 20,
                    state_index: 0,
                    input_index: 5,
                    area_m2: 8.0,
                    emissivity: 0.84,
                    tilt_deg: 90.0,
                    azimuth_deg: 180.0,
                    rad_frac: 0.0,
                    rad_res_k_w: 0.0,
                    local_wind_factor: 1.0,
                    roughness_factor: 1.67,
                    baseline_conductance_w_k: 40.0 / r_film,
                    absorptance: 0.0,
                    boundary_category: Some(BoundaryCategory::Window),
                    u_factor_w_m2_k: 2.5,
                    h_out_w_m2_k: 25.0,
                    sky_dome_factor: 1.0,
                },
                ExteriorSurfaceInfo {
                    surface_id: 30,
                    state_index: 2,
                    input_index: 3,
                    area_m2: 48.0,
                    emissivity: 0.9,
                    tilt_deg: 180.0,
                    azimuth_deg: 180.0,
                    rad_frac: 0.0,
                    rad_res_k_w: 0.0,
                    local_wind_factor: 1.0,
                    roughness_factor: 1.67,
                    baseline_conductance_w_k: 40.0 / r_film,
                    absorptance: 0.0,
                    boundary_category: Some(BoundaryCategory::Floor),
                    u_factor_w_m2_k: 0.0,
                    h_out_w_m2_k: 25.0,
                    sky_dome_factor: 1.0,
                },
            ],
            boundary_diagnostics,
            natural_ventilation: natural_ventilation
                .map(|nv| vec![(ZoneId(1), nv)])
                .unwrap_or_default(),
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let mut solver =
            ThermalSolver::new(model, wiring, config, 60.0, env, env.zones[0].temperature_c)
                .expect("env cache witness solver");
        solver.x[0] = env.zones[0].temperature_c;
        solver
    }

    fn env_cache_env() -> EnvironmentState {
        let mut env = env_for_temp(24.0, 5.0);
        env.weather.sky_temp_c = -5.0;
        env.weather.ground_temp_c = 10.0;
        env.weather.solar_irradiance = vec![
            SurfaceIrradiance {
                surface_id: 10,
                direct_w_m2: 300.0,
                diffuse_w_m2: 100.0,
                reflected_w_m2: 40.0,
                angle_of_incidence_rad: 0.9,
            },
            SurfaceIrradiance {
                surface_id: 20,
                direct_w_m2: 250.0,
                diffuse_w_m2: 110.0,
                reflected_w_m2: 60.0,
                angle_of_incidence_rad: 0.7,
            },
            SurfaceIrradiance {
                surface_id: 30,
                direct_w_m2: 0.0,
                diffuse_w_m2: 120.0,
                reflected_w_m2: 30.0,
                angle_of_incidence_rad: 0.0,
            },
        ];
        env
    }

    /// The environment-half evaluation is once per ordinary step, not once
    /// per build: the prepare phase's build evaluates the environment half
    /// and the integrate phase reuses that evaluation (the environment it
    /// reads and the thermal state it reads are unchanged between the two
    /// builds), so one `resolve` step advances the counter by exactly one.
    #[test]
    fn environment_evaluation_is_once_per_ordinary_step() {
        let env = env_cache_env();
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut solver = env_cache_solver(&env);

        // Warm the skin fixed points; the steady-state path is the contract.
        for _ in 0..5 {
            solver
                .resolve_new(&ports, &env, std::time::Duration::from_secs(60))
                .unwrap();
        }
        let before = solver.environment_evaluations();
        solver
            .resolve_new(&ports, &env, std::time::Duration::from_secs(60))
            .unwrap();
        assert_eq!(
            solver.environment_evaluations() - before,
            1,
            "an ordinary step evaluates the environment half once"
        );
    }

    /// The interlock re-prepare reuses the environment capture: a prepare
    /// with the windows open followed by a prepare with them closed evaluates
    /// the environment half exactly once, and the natural-ventilation flow
    /// tracks the control bit. The closed prepare misses the airflow cache
    /// (the control bit is part of its key) and the integrate reuses the
    /// environment capture.
    #[test]
    fn repeated_prepare_with_control_reuses_the_environment_capture_once() {
        let env = env_cache_env();
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut natural_ventilation = NaturalVentilationConfig::from_window_area(12.0);
        natural_ventilation.policy = NaturalVentilationPolicy::ForcedOpen {
            max_outdoor_humidity_ratio: None,
            min_outdoor_temp_c: None,
            max_outdoor_temp_c: None,
        };
        let mut solver =
            env_cache_solver_with_boundary_diagnostics(&env, Vec::new(), Some(natural_ventilation));
        for _ in 0..3 {
            solver
                .resolve_new(&ports, &env, std::time::Duration::from_secs(60))
                .unwrap();
        }
        let before = solver.environment_evaluations();

        solver
            .prepare_inputs_with_control(&ports, &env, AirflowControl::default())
            .unwrap();
        let open_flow = solver.last_prepared_natural_vent_flow_m3_s();
        solver
            .prepare_inputs_with_control(
                &ports,
                &env,
                AirflowControl {
                    close_windows_for_hvac: true,
                    hvac_delivery_call: true,
                    actual_dehumidifier_active: None,
                },
            )
            .unwrap();
        let closed_flow = solver.last_prepared_natural_vent_flow_m3_s();
        let mut out = DomainUpdate::empty(hares_types::THERMAL);
        solver
            .integrate_with_control(
                &ports,
                &env,
                &mut out,
                AirflowControl {
                    close_windows_for_hvac: true,
                    hvac_delivery_call: true,
                    actual_dehumidifier_active: None,
                },
            )
            .unwrap();

        assert_eq!(
            solver.environment_evaluations() - before,
            1,
            "repeated prepares and an integrate evaluate the environment half once"
        );
        assert!(
            open_flow > 0.0,
            "the open prepare solves natural ventilation, got {open_flow}"
        );
        assert_eq!(closed_flow, 0.0, "the closed prepare latches the interlock");
    }

    /// A changed stateless schedule value reaches the AFN solve instead of
    /// reusing the prior fraction's airflow, while unchanged prepare and
    /// integrate builds share one computation.
    #[test]
    fn natural_ventilation_schedule_change_invalidates_the_airflow_result() {
        let mut env = env_cache_env();
        env.domains.schedule.set_from(&DomainUpdate {
            domain_id: hares_types::SCHEDULE_DOMAIN_ID,
            zone_temperatures_c: vec![(ZoneId(1), 24.0)],
            custom_payload: Some(vec![1.0]),
            interzone_exchanges: Vec::new(),
        });
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut natural_ventilation = NaturalVentilationConfig::from_window_area(12.0);
        natural_ventilation.policy = NaturalVentilationPolicy::Scheduled {
            schedule: hares_types::ScheduleSource::ColumnRef {
                col_idx: 0,
                boundary: hares_types::BoundaryPolicy::Wrap,
            },
            max_outdoor_humidity_ratio: None,
            min_outdoor_temp_c: None,
            max_outdoor_temp_c: None,
        };
        let mut solver =
            env_cache_solver_with_boundary_diagnostics(&env, Vec::new(), Some(natural_ventilation));
        let mut out = DomainUpdate::empty(hares_types::THERMAL);

        solver.prepare_inputs(&ports, &env).unwrap();
        let full_flow = solver.last_prepared_natural_vent_flow_m3_s();
        solver.integrate(&ports, &env, &mut out).unwrap();
        let computations = solver.airflow_computations;
        assert_eq!(computations, 1, "integrate reuses the prepare airflow");
        assert!(full_flow > 0.0);

        solver.prepare_inputs(&ports, &env).unwrap();
        assert_eq!(
            solver.airflow_computations, computations,
            "an unchanged schedule fraction hits the airflow cache"
        );

        env.domains.schedule.set_from(&DomainUpdate {
            domain_id: hares_types::SCHEDULE_DOMAIN_ID,
            zone_temperatures_c: vec![(ZoneId(1), 24.0)],
            custom_payload: Some(vec![0.5]),
            interzone_exchanges: Vec::new(),
        });
        solver.prepare_inputs(&ports, &env).unwrap();
        let half_flow = solver.last_prepared_natural_vent_flow_m3_s();
        assert_eq!(
            solver.airflow_computations,
            computations + 1,
            "the changed schedule fraction forces a fresh AFN solve"
        );
        assert!(
            half_flow > 0.0 && half_flow < full_flow,
            "the fresh solve uses the new fraction: half {half_flow}, full {full_flow}"
        );
        solver.integrate(&ports, &env, &mut out).unwrap();
        assert_eq!(
            solver.airflow_computations,
            computations + 1,
            "integrate reuses the changed schedule's prepare airflow"
        );
    }

    /// With an override active the schedule fraction is keyed as `None`, so a
    /// schedule transition hits the airflow cache while any override change
    /// misses and re-solves the AFN.
    #[test]
    fn natural_ventilation_override_schedule_transitions_hit_and_override_changes_miss() {
        let mut env = env_cache_env();
        env.domains.schedule.set_from(&DomainUpdate {
            domain_id: hares_types::SCHEDULE_DOMAIN_ID,
            zone_temperatures_c: vec![(ZoneId(1), 24.0)],
            custom_payload: Some(vec![1.0]),
            interzone_exchanges: Vec::new(),
        });
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut natural_ventilation = NaturalVentilationConfig::from_window_area(12.0);
        natural_ventilation.policy = NaturalVentilationPolicy::Scheduled {
            schedule: hares_types::ScheduleSource::ColumnRef {
                col_idx: 0,
                boundary: hares_types::BoundaryPolicy::Wrap,
            },
            max_outdoor_humidity_ratio: None,
            min_outdoor_temp_c: None,
            max_outdoor_temp_c: None,
        };
        let mut solver =
            env_cache_solver_with_boundary_diagnostics(&env, Vec::new(), Some(natural_ventilation));
        let mut out = DomainUpdate::empty(hares_types::THERMAL);
        solver
            .set_natural_ventilation_open_fraction_override(Some(0.8))
            .unwrap();

        solver.prepare_inputs(&ports, &env).unwrap();
        let override_flow = solver.last_prepared_natural_vent_flow_m3_s();
        solver.integrate(&ports, &env, &mut out).unwrap();
        let computations = solver.airflow_computations;
        assert_eq!(computations, 1, "the first build solves the airflow");
        assert!(override_flow > 0.0, "the override opens the windows");

        // A schedule transition under the override is not part of the key:
        // the cached airflow still holds.
        env.domains.schedule.set_from(&DomainUpdate {
            domain_id: hares_types::SCHEDULE_DOMAIN_ID,
            zone_temperatures_c: vec![(ZoneId(1), 24.0)],
            custom_payload: Some(vec![0.2]),
            interzone_exchanges: Vec::new(),
        });
        solver.prepare_inputs(&ports, &env).unwrap();
        assert_eq!(
            solver.airflow_computations, computations,
            "schedule transitions must hit the cache while an override is active"
        );
        assert_eq!(
            solver.last_prepared_natural_vent_flow_m3_s().to_bits(),
            override_flow.to_bits(),
            "the cached airflow is the override's"
        );

        // Rewriting the same override hits; changing it misses and re-solves.
        solver
            .set_natural_ventilation_open_fraction_override(Some(0.8))
            .unwrap();
        solver.prepare_inputs(&ports, &env).unwrap();
        assert_eq!(
            solver.airflow_computations, computations,
            "rewriting the same override must hit"
        );
        solver
            .set_natural_ventilation_open_fraction_override(Some(0.4))
            .unwrap();
        solver.prepare_inputs(&ports, &env).unwrap();
        let changed_flow = solver.last_prepared_natural_vent_flow_m3_s();
        assert_eq!(
            solver.airflow_computations,
            computations + 1,
            "a changed override must miss the airflow cache"
        );
        assert!(
            changed_flow > 0.0 && changed_flow < override_flow,
            "the fresh solve uses the new override: changed {changed_flow}, original {override_flow}"
        );

        // Clearing the override restores the schedule-driven fraction and
        // misses again.
        solver
            .set_natural_ventilation_open_fraction_override(None)
            .unwrap();
        solver.prepare_inputs(&ports, &env).unwrap();
        assert_eq!(
            solver.airflow_computations,
            computations + 2,
            "clearing the override must miss"
        );
    }

    /// An override remains closed by both the pipeline's predictive bit and
    /// the solver's actual-port HVAC fail-safe.
    #[test]
    fn natural_ventilation_override_keeps_predictive_and_actual_port_hvac_interlock() {
        let env = env_cache_env();
        let mut natural_ventilation = NaturalVentilationConfig::from_window_area(12.0);
        natural_ventilation.policy = NaturalVentilationPolicy::ForcedOpen {
            max_outdoor_humidity_ratio: None,
            min_outdoor_temp_c: None,
            max_outdoor_temp_c: None,
        };
        let mut solver =
            env_cache_solver_with_boundary_diagnostics(&env, Vec::new(), Some(natural_ventilation));
        solver
            .set_natural_ventilation_open_fraction_override(Some(1.0))
            .unwrap();
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        // Predictive closure from the pipeline control bit.
        solver
            .prepare_inputs_with_control(
                &ports,
                &env,
                AirflowControl {
                    close_windows_for_hvac: true,
                    hvac_delivery_call: true,
                    actual_dehumidifier_active: None,
                },
            )
            .unwrap();
        assert_eq!(
            solver.last_prepared_natural_vent_flow_m3_s(),
            0.0,
            "the predictive HVAC interlock closes overridden windows"
        );

        // Actual space-conditioning port delivery closes windows on the
        // legacy default-control path too.
        ports.thermal[0].add(2000.0, 0.0, 0.0, ThermalCategory::HvacHeating);
        solver.prepare_inputs(&ports, &env).unwrap();
        assert_eq!(
            solver.last_prepared_natural_vent_flow_m3_s(),
            0.0,
            "an actual HVAC port delivery closes overridden windows"
        );

        // With no predictive closure and no actual port delivery the
        // override opens the windows.
        ports.thermal[0].zero();
        solver.prepare_inputs(&ports, &env).unwrap();
        assert!(
            solver.last_prepared_natural_vent_flow_m3_s() > 0.0,
            "an idle unit leaves overridden windows open"
        );
    }

    /// The assembled default policy reports `close_on_hvac = true`, and a
    /// dwelling whose config opts out reports false.
    #[test]
    fn natural_ventilation_closes_on_hvac_reads_the_policy() {
        let env = env_cache_env();
        let closing = env_cache_solver_with_boundary_diagnostics(
            &env,
            Vec::new(),
            Some(NaturalVentilationConfig::from_window_area(2.0)),
        );
        assert!(closing.natural_ventilation_closes_on_hvac());
        let mut open = NaturalVentilationConfig::from_window_area(2.0);
        open.close_on_hvac = false;
        let never_closes = env_cache_solver_with_boundary_diagnostics(&env, Vec::new(), Some(open));
        assert!(!never_closes.natural_ventilation_closes_on_hvac());
        let none = env_cache_solver_with_boundary_diagnostics(&env, Vec::new(), None);
        assert!(!none.natural_ventilation_closes_on_hvac());

        let mut disabled = NaturalVentilationConfig::from_window_area(2.0);
        disabled.policy = NaturalVentilationPolicy::NoVent;
        let disabled = env_cache_solver_with_boundary_diagnostics(&env, Vec::new(), Some(disabled));
        assert!(
            !disabled.natural_ventilation_closes_on_hvac(),
            "a disabled policy needs no HVAC reconciliation"
        );

        let mut aperture_free = NaturalVentilationConfig::from_window_area(2.0);
        aperture_free.openings.clear();
        let aperture_free =
            env_cache_solver_with_boundary_diagnostics(&env, Vec::new(), Some(aperture_free));
        assert!(
            !aperture_free.natural_ventilation_closes_on_hvac(),
            "an aperture-free policy needs no HVAC reconciliation"
        );
    }

    // ── The environment-half reuse: equivalence and invalidation witnesses ──

    /// One step's observed state for the reuse equivalence comparison: the
    /// bit patterns of every quantity the step computes or carries (the
    /// input vector, the state, the exterior fixed point, the ground
    /// temperatures, the couplings), the typed update, and the diagnostic
    /// struct's rendering. Bit patterns, not floats: the comparison is
    /// bitwise, so any semantic delta is visible.
    struct CacheStepRecord {
        last_u_bits: Vec<u64>,
        x_bits: Vec<u64>,
        ext_temps_bits: Vec<u64>,
        ground_temps_bits: Vec<u64>,
        last_coupling_bits: Vec<(usize, usize, u64, u64)>,
        update: DomainUpdate,
        gains_debug: String,
    }

    /// The trajectory's cache mode.
    #[derive(Clone, Copy)]
    enum CacheMode {
        /// The prepare capture stands; the integrate build adopts it when
        /// the reuse check passes. The shipped behavior.
        Adopt,
        /// The capture is dropped after the prepare build, so the integrate
        /// build re-evaluates the environment half fresh: the pre-reuse
        /// behavior, the equivalence comparison's reference.
        Defeated,
    }

    fn record_cache_step(solver: &ThermalSolver, update: &DomainUpdate) -> CacheStepRecord {
        CacheStepRecord {
            last_u_bits: solver.last_u.iter().map(|v| v.to_bits()).collect(),
            x_bits: solver.x.iter().map(|v| v.to_bits()).collect(),
            ext_temps_bits: solver
                .exterior_surface_temps
                .iter()
                .map(|v| v.to_bits())
                .collect(),
            ground_temps_bits: solver
                .cached_ground_temps_c
                .iter()
                .map(|v| v.to_bits())
                .collect(),
            last_coupling_bits: solver
                .last_coupling
                .iter()
                .map(|c| {
                    (
                        c.state_idx,
                        c.input_col,
                        c.conductance_w_k.to_bits(),
                        c.driving_temp_c.to_bits(),
                    )
                })
                .collect(),
            update: update.clone(),
            gains_debug: format!("{:?}", solver.component_gains),
        }
    }

    fn assert_trajectories_bitwise_identical(
        adopted: &[CacheStepRecord],
        fresh: &[CacheStepRecord],
    ) {
        assert_eq!(adopted.len(), fresh.len(), "the trajectories' step counts");
        for (step, (a, f)) in adopted.iter().zip(fresh.iter()).enumerate() {
            assert_eq!(
                a.last_u_bits, f.last_u_bits,
                "step {step}: the input vector's bits differ under the reuse"
            );
            assert_eq!(
                a.x_bits, f.x_bits,
                "step {step}: the state vector's bits differ under the reuse"
            );
            assert_eq!(
                a.ext_temps_bits, f.ext_temps_bits,
                "step {step}: the exterior fixed point's bits differ under the reuse"
            );
            assert_eq!(
                a.ground_temps_bits, f.ground_temps_bits,
                "step {step}: the cached ground temperatures' bits differ under the reuse"
            );
            assert_eq!(
                a.last_coupling_bits, f.last_coupling_bits,
                "step {step}: the coupling tuples' bits differ under the reuse"
            );
            assert_eq!(
                a.update, f.update,
                "step {step}: the DomainUpdate differs under the reuse"
            );
            assert_eq!(
                a.gains_debug, f.gains_debug,
                "step {step}: the component diagnostics differ under the reuse"
            );
        }
    }

    /// Runs a two-phase trajectory whose per-step environment and ports
    /// vary (drifting weather, a marching clock, alternating gains), in the
    /// given cache mode. `on_step` applies the scenario's own per-step
    /// variation before the prepare build; the runner applies the
    /// between-steps shape every scenario shares.
    fn run_cache_trajectory(
        make_solver: impl Fn(&EnvironmentState) -> ThermalSolver,
        mode: CacheMode,
        steps: usize,
        mut on_step: impl FnMut(usize, &mut EnvironmentState, &mut PortSlots),
    ) -> Vec<CacheStepRecord> {
        let mut env = env_cache_env();
        let mut solver = make_solver(&env);
        let mut records = Vec::new();
        for step in 0..steps {
            env.weather.outdoor_temp_c = 5.0 + (step % 8) as f64;
            env.weather.sky_temp_c = env.weather.outdoor_temp_c - 8.0;
            env.current_time += chrono::Duration::seconds(60);
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                ..Default::default()
            };
            ports.thermal[0].sensible_gain_w = 50.0 * (step % 3) as f64;
            on_step(step, &mut env, &mut ports);
            solver.prepare_inputs(&ports, &env).unwrap();
            if matches!(mode, CacheMode::Defeated) {
                solver.env_cache_valid = false;
                for prep in &mut solver.prepared_exterior_surfaces {
                    prep.clear_memo();
                }
            }
            let mut out = DomainUpdate::empty(hares_types::THERMAL);
            solver.integrate(&ports, &env, &mut out).unwrap();
            records.push(record_cache_step(&solver, &out));
            // The dwelling's between-steps update: the committed zone
            // temperature becomes the next step's environment state.
            env.zones[0].temperature_c = out.zone_temperatures_c[0].1;
        }
        records
    }

    /// The reuse is semantically transparent: with the cache adopted, a
    /// multi-step trajectory under drifting weather, a marching clock and
    /// alternating ports produces the same bit patterns in every quantity
    /// the step computes or carries as the same trajectory with the capture
    /// dropped and the environment half re-evaluated fresh every build.
    #[test]
    fn adopted_cache_reproduces_the_fresh_build_bitwise_star_mesh() {
        let fresh = run_cache_trajectory(env_cache_solver, CacheMode::Defeated, 12, |_, _, _| {});
        let adopted = run_cache_trajectory(env_cache_solver, CacheMode::Adopt, 12, |_, _, _| {});
        assert_trajectories_bitwise_identical(&adopted, &fresh);
    }

    /// A ScriptF-mode solver: the standing witness topology plus an interior
    /// two-surface zone with precomputed ScriptF factors, the interior LWR
    /// method selected. The interior pass is deliberately NOT part of the
    /// reuse (its fixed point advances on every pass), so this scenario
    /// proves the capture's boundary: the interior pass still runs on both
    /// builds and the trajectory is still bitwise the fresh path's.
    fn scriptf_cache_solver(env: &EnvironmentState) -> ThermalSolver {
        let mut solver = env_cache_solver(env);
        let mut zone = InteriorLwrZoneConfig {
            zone_id: ZoneId(1),
            surfaces: vec![
                InteriorSurfaceInfo {
                    state_index: 1,
                    input_index: 2,
                    area_m2: 12.0,
                    azimuth_deg: 0.0,
                    tilt_deg: 90.0,
                    emissivity: 0.90,
                    radiation_frac: 1.0,
                    rad_res_k_w: 250.0,
                    solar_absorptance: 0.0,
                    is_floor: false,
                    driving_temp: None,
                },
                InteriorSurfaceInfo {
                    state_index: 2,
                    input_index: 3,
                    area_m2: 8.0,
                    azimuth_deg: 0.0,
                    tilt_deg: 90.0,
                    emissivity: 0.65,
                    radiation_frac: 1.0,
                    rad_res_k_w: 175.0,
                    solar_absorptance: 0.0,
                    is_floor: false,
                    driving_temp: None,
                },
            ],
            scriptf: None,
        };
        zone.compute_scriptf();
        solver.config.interior_lwr_zones = vec![zone];
        solver.config.interior_lwr_method = crate::boundary_rc::InteriorLwrMethod::ScriptF;
        // The interior warm starts sized to the zone's surface list: the
        // constructor sized them against the config the solver was built
        // with, which carried no interior zones.
        solver.interior_surface_temps = vec![vec![env.zones[0].temperature_c; 2]];
        solver.interior_surface_prev_temps = vec![vec![env.zones[0].temperature_c; 2]];
        solver
    }

    #[test]
    fn adopted_cache_reproduces_the_fresh_build_bitwise_script_f() {
        let fresh =
            run_cache_trajectory(scriptf_cache_solver, CacheMode::Defeated, 12, |_, _, _| {});
        let adopted =
            run_cache_trajectory(scriptf_cache_solver, CacheMode::Adopt, 12, |_, _, _| {});
        assert_trajectories_bitwise_identical(&adopted, &fresh);
    }

    /// The scheduled-ventilation variants: the flow schedule's read selects
    /// the discretization variant per step, alternating fan-on and fan-off
    /// hours. The airflow terms are not part of the reuse (they read the
    /// ports), so the trajectory proves the capture coexists with the
    /// variant selection and stays bitwise the fresh path's.
    #[test]
    fn adopted_cache_reproduces_the_fresh_build_bitwise_scheduled_ventilation() {
        let flow_m3_s = 0.4731_f64;
        let fresh = run_cache_trajectory(
            |env| flow_variant_solver(env, &[flow_m3_s]),
            CacheMode::Defeated,
            12,
            |step, env, _| {
                let payload = env.domains.schedule.payload_mut();
                payload.clear();
                payload.push(if step % 2 == 0 { flow_m3_s } else { 0.0 });
            },
        );
        let adopted = run_cache_trajectory(
            |env| flow_variant_solver(env, &[flow_m3_s]),
            CacheMode::Adopt,
            12,
            |step, env, _| {
                let payload = env.domains.schedule.payload_mut();
                payload.clear();
                payload.push(if step % 2 == 0 { flow_m3_s } else { 0.0 });
            },
        );
        assert_trajectories_bitwise_identical(&adopted, &fresh);
    }

    /// The ideal-capacity dispatch: the target solve runs between the
    /// phases (its shared prefix filled from the prepare build's last_u),
    /// and the solved capacity is deposited into the ports the integrate
    /// build reads. The trajectory proves the capture survives the solve
    /// and the deposited ports reach the integration, bitwise the fresh
    /// path's. The deposit is phase-ordered (the solve runs between the
    /// builds), so the arms run by hand instead of through the generic
    /// runner.
    #[test]
    fn adopted_cache_reproduces_the_fresh_build_bitwise_ideal_capacity() {
        let run = |mode: CacheMode| -> Vec<CacheStepRecord> {
            let mut env = env_cache_env();
            let mut solver = env_cache_solver(&env);
            let mut records = Vec::new();
            for step in 0..12 {
                env.weather.outdoor_temp_c = 5.0 + (step % 8) as f64;
                env.weather.sky_temp_c = env.weather.outdoor_temp_c - 8.0;
                env.current_time += chrono::Duration::seconds(60);
                let mut ports = PortSlots {
                    thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                    ..Default::default()
                };
                solver.prepare_inputs(&ports, &env).unwrap();
                if matches!(mode, CacheMode::Defeated) {
                    solver.env_cache_valid = false;
                    for prep in &mut solver.prepared_exterior_surfaces {
                        prep.clear_memo();
                    }
                }
                // The dispatch: the ideal solve against the prepare build's
                // inputs, the capacity deposited into the ports.
                let target = 21.0 + 0.1 * (step % 4) as f64;
                let capacity = solver.solve_ideal_capacity_for_target(ZoneId(1), target);
                ports.thermal[0].sensible_gain_w = capacity;
                let mut out = DomainUpdate::empty(hares_types::THERMAL);
                solver.integrate(&ports, &env, &mut out).unwrap();
                records.push(record_cache_step(&solver, &out));
                env.zones[0].temperature_c = out.zone_temperatures_c[0].1;
            }
            records
        };
        let fresh = run(CacheMode::Defeated);
        let adopted = run(CacheMode::Adopt);
        assert_trajectories_bitwise_identical(&adopted, &fresh);
    }

    /// The checkpoint/restore control: a mid-run checkpoint written after an
    /// ordinary step, restored into a fresh solver, and the continued
    /// trajectory compared bitwise against the uninterrupted one. The
    /// restore clears the capture, so the restored solver's next step
    /// re-evaluates the environment half fresh and lands on the same bits.
    #[test]
    fn adopted_cache_checkpoint_restore_control_is_bitwise() {
        let run_until = |mode: CacheMode, restore: Option<usize>| -> Vec<CacheStepRecord> {
            let mut env = env_cache_env();
            let mut solver = env_cache_solver(&env);
            let mut records = Vec::new();
            let mut snapshot = None;
            for step in 0..12 {
                if Some(step) == restore {
                    let snap = snapshot.take().expect("checkpoint written");
                    solver.restore_state(&snap).unwrap();
                }
                env.weather.outdoor_temp_c = 5.0 + (step % 8) as f64;
                env.weather.sky_temp_c = env.weather.outdoor_temp_c - 8.0;
                env.current_time += chrono::Duration::seconds(60);
                let ports = PortSlots {
                    thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                    ..Default::default()
                };
                solver.prepare_inputs(&ports, &env).unwrap();
                if matches!(mode, CacheMode::Defeated) {
                    solver.env_cache_valid = false;
                    for prep in &mut solver.prepared_exterior_surfaces {
                        prep.clear_memo();
                    }
                }
                let mut out = DomainUpdate::empty(hares_types::THERMAL);
                solver.integrate(&ports, &env, &mut out).unwrap();
                records.push(record_cache_step(&solver, &out));
                env.zones[0].temperature_c = out.zone_temperatures_c[0].1;
                if step == 4 {
                    snapshot = Some(solver.snapshot_state());
                }
            }
            records
        };
        // The uninterrupted adopted trajectory is the fresh trajectory's.
        let fresh = run_until(CacheMode::Defeated, None);
        let adopted = run_until(CacheMode::Adopt, None);
        assert_trajectories_bitwise_identical(&adopted, &fresh);
        // The restore control: the adopted trajectory with a mid-run
        // restore is bitwise the same restore sequence run with the capture
        // dropped: the restore rolls the state back (its step 6 re-lives
        // the checkpoint's state, not the uninterrupted step 6's), so the
        // comparison is against the same sequence, not the uninterrupted
        // one.
        let restored_adopted = run_until(CacheMode::Adopt, Some(6));
        let restored_fresh = run_until(CacheMode::Defeated, Some(6));
        assert_trajectories_bitwise_identical(&restored_adopted, &restored_fresh);
    }

    /// An invalidation event's rebuild produces the fresh path's bits, and
    /// the step that contains the event evaluates the environment half
    /// twice: the capture is dropped and the integrate build re-evaluates.
    /// `event` runs between the phases; `reference_event` runs on the
    /// reference arm where the capture is defeated anyway, so both arms
    /// apply the same state change at the same point.
    fn assert_event_rebuilds(
        mut event: impl FnMut(&mut ThermalSolver, &mut EnvironmentState, &mut PortSlots),
        mut reference_event: impl FnMut(&mut ThermalSolver, &mut EnvironmentState, &mut PortSlots),
        label: &'static str,
    ) {
        let mut run = |defeat: bool| -> (CacheStepRecord, u64) {
            let mut env = env_cache_env();
            let mut solver = env_cache_solver(&env);
            // Warm the skin fixed points: the steady-state path is the
            // contract.
            for _ in 0..5 {
                solver
                    .resolve_new(
                        &PortSlots {
                            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                            ..Default::default()
                        },
                        &env,
                        std::time::Duration::from_secs(60),
                    )
                    .unwrap();
            }
            let count_before = solver.environment_evaluations();
            let mut ports = PortSlots {
                thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                ..Default::default()
            };
            solver.prepare_inputs(&ports, &env).unwrap();
            if defeat {
                solver.env_cache_valid = false;
            }
            event(&mut solver, &mut env, &mut ports);
            reference_event(&mut solver, &mut env, &mut ports);
            let mut out = DomainUpdate::empty(hares_types::THERMAL);
            solver.integrate(&ports, &env, &mut out).unwrap();
            let record = record_cache_step(&solver, &out);
            (record, solver.environment_evaluations() - count_before)
        };
        // The reference arm: the capture defeated AND the event applied, so
        // the compare isolates the reuse, not the event.
        let (fresh, fresh_count) = run(true);
        let (adopted, adopted_count) = run(false);
        assert_eq!(
            adopted.last_u_bits, fresh.last_u_bits,
            "{label}: the rebuilt step's input vector is not the fresh path's bits"
        );
        assert_eq!(adopted.x_bits, fresh.x_bits, "{label}: state bits");
        assert_eq!(
            adopted.ext_temps_bits, fresh.ext_temps_bits,
            "{label}: exterior fixed point bits"
        );
        assert_eq!(
            adopted.ground_temps_bits, fresh.ground_temps_bits,
            "{label}: ground temperature bits"
        );
        assert_eq!(
            adopted.last_coupling_bits, fresh.last_coupling_bits,
            "{label}: coupling bits"
        );
        assert_eq!(adopted.update, fresh.update, "{label}: DomainUpdate");
        assert_eq!(
            adopted.gains_debug, fresh.gains_debug,
            "{label}: component diagnostics"
        );
        assert_eq!(
            adopted_count, 2,
            "{label}: the invalidation event must rebuild (two evaluations in the step)"
        );
        assert_eq!(fresh_count, 2, "{label}: the reference arm's own count");
    }

    /// A solar override between the phases: the irradiance the environment
    /// half reads changes, so the reuse must drop and the integrate build
    /// must see the new sun.
    #[test]
    fn a_solar_override_between_phases_rebuilds() {
        assert_event_rebuilds(
            |solver, env, _| {
                env.weather.solar_irradiance[0].direct_w_m2 = 850.0;
                env.weather.solar_irradiance[1].direct_w_m2 = 400.0;
                let _ = solver;
            },
            |_, _, _| {},
            "solar override",
        );
    }

    /// An exterior-surface fixed-point update between the phases: the warm
    /// start the capture's iteration ran from changes, so the reuse must
    /// drop and the integrate build must iterate from the updated skin.
    #[test]
    fn an_exterior_fixed_point_update_between_phases_rebuilds() {
        assert_event_rebuilds(
            |solver, _, _| {
                solver.exterior_surface_temps[0] = 41.3;
            },
            |_, _, _| {},
            "exterior fixed-point update",
        );
    }

    /// A restore between the phases: `restore_state` clears the capture,
    /// so the integrate build re-evaluates. The restore here is
    /// content-neutral (the solver's own post-prepare state written back),
    /// which isolates the clearing: the reuse check itself would pass on
    /// this state, so the rebuild proves the restore's invalidation fired.
    #[test]
    fn a_restore_between_phases_rebuilds() {
        assert_event_rebuilds(
            |solver, _, _| {
                let snap = solver.snapshot_state();
                solver.restore_state(&snap).unwrap();
            },
            |_, _, _| {},
            "restore",
        );
    }

    /// A schedule/environment identity change between the phases: the clock
    /// and the schedule row move, so the reuse must drop.
    #[test]
    fn a_schedule_or_environment_identity_change_between_phases_rebuilds() {
        assert_event_rebuilds(
            |_, env, _| {
                env.current_time += chrono::Duration::seconds(60);
                env.schedule_row = Some(7);
            },
            |_, _, _| {},
            "schedule/environment identity change",
        );
    }

    /// A thermal state change between the phases: the state vector the
    /// environment half read changes, so the reuse must drop.
    #[test]
    fn a_thermal_state_change_between_phases_rebuilds() {
        assert_event_rebuilds(
            |solver, _, _| {
                solver.x[1] = 31.5;
            },
            |_, _, _| {},
            "thermal state change",
        );
    }

    /// A timestep change voids the capture's identity. The public integrate
    /// rejects a changed timestep by its own dt assertion in debug builds;
    /// the identity check is the release-build guard, so the witness runs
    /// against the check directly.
    #[test]
    fn a_timestep_change_voids_the_capture_identity() {
        let env = env_cache_env();
        let mut solver = env_cache_solver(&env);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        solver.prepare_inputs(&ports, &env).unwrap();
        assert!(solver.env_cache_valid, "the prepare build stages a capture");
        let mut env_changed = env.clone();
        env_changed.time_res = chrono::Duration::seconds(120);
        assert!(
            !solver.env_cache_reusable(&env_changed),
            "a timestep change must void the capture's identity"
        );
        assert!(
            solver.env_cache_reusable(&env),
            "the unchanged environment must keep the capture's identity"
        );
    }

    /// The post-dispatch ports reach the integration exactly once through
    /// the reuse: a two-phase step whose ports change between the phases is
    /// bitwise the single-call resolve with the post-dispatch ports, and
    /// the step still evaluated the environment half once.
    #[test]
    fn post_dispatch_ports_reach_the_integrated_vector_through_the_cache() {
        let env = env_cache_env();
        let ports_zero = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut ports_hvac = ports_zero.clone();
        ports_hvac.thermal[0].sensible_gain_w = 1000.0;
        ports_hvac.thermal[0].radiant_gain_w = 300.0;
        ports_hvac.thermal[0].shortwave_gain_w = 75.0;

        // Two-phase with the dispatch between the phases (the cache adopted).
        let mut solver = env_cache_solver(&env);
        solver.prepare_inputs(&ports_zero, &env).unwrap();
        let mut out_split = DomainUpdate::empty(hares_types::THERMAL);
        solver.integrate(&ports_hvac, &env, &mut out_split).unwrap();

        // Single call with the post-dispatch ports.
        let mut solver_ref = env_cache_solver(&env);
        let out_ref = solver_ref
            .resolve_new(&ports_hvac, &env, std::time::Duration::from_secs(60))
            .unwrap();

        assert_eq!(
            out_split, out_ref,
            "the two-phase step with the dispatch between the phases must be \
             bitwise the single-call resolve with the post-dispatch ports"
        );
        assert_eq!(
            solver
                .last_u
                .iter()
                .map(|v| v.to_bits())
                .collect::<Vec<_>>(),
            solver_ref
                .last_u
                .iter()
                .map(|v| v.to_bits())
                .collect::<Vec<_>>(),
            "the rebuilt input vector's bits"
        );
        assert_eq!(
            solver.x.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
            solver_ref.x.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
            "the post-step state's bits"
        );
        assert_eq!(
            format!("{:?}", solver.component_gains),
            format!("{:?}", solver_ref.component_gains),
            "the component diagnostics must carry the post-dispatch ports' \
             contributions exactly once"
        );
    }

    /// A wind-direction change between the phases invalidates the capture:
    /// the live windward/leeward exterior convection branch reads it.
    #[test]
    fn wind_direction_change_between_phases_rebuilds() {
        assert_event_rebuilds(
            |_, env, _| {
                env.weather.wind_dir_deg = 0.0;
            },
            |_, _, _| {},
            "wind direction change",
        );
    }

    /// Windward and leeward wind directions produce different live exterior
    /// convection and miss the environment reuse cache when the direction
    /// changes.
    #[test]
    fn wind_direction_switches_live_convection_and_invalidates_cache() {
        let env = env_cache_env();
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut windward_solver = env_cache_solver(&env);
        windward_solver.prepare_inputs(&ports, &env).unwrap();

        let mut leeward_env = env.clone();
        leeward_env.weather.wind_dir_deg = 0.0;
        assert!(
            !windward_solver.env_cache_reusable(&leeward_env),
            "a wind-direction change must invalidate the environment capture"
        );
        let mut leeward_solver = env_cache_solver(&leeward_env);
        leeward_solver.prepare_inputs(&ports, &leeward_env).unwrap();

        assert_ne!(
            windward_solver
                .last_u
                .iter()
                .map(|v| v.to_bits())
                .collect::<Vec<_>>(),
            leeward_solver
                .last_u
                .iter()
                .map(|v| v.to_bits())
                .collect::<Vec<_>>(),
            "windward and leeward directions must change the exterior convection input"
        );
    }

    /// A failed environment rebuild must invalidate the older capture: the
    /// failed pass clears the direct-node coupling buffer before returning,
    /// so adopting the older input capture on retry would omit that coupling.
    #[test]
    fn failed_environment_rebuild_does_not_reuse_an_uncoupled_capture() {
        let env = env_cache_env();
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let direct_node_only = |env: &EnvironmentState| {
            let mut solver = env_cache_solver(env);
            solver.config.exterior_surfaces.truncate(1);
            solver.prepared_exterior_surfaces.truncate(1);
            solver.prepared_window_surfaces.truncate(1);
            solver.exterior_surface_temps.truncate(1);
            solver.ext_temps_save_buf.truncate(1);
            let info = &mut solver.config.exterior_surfaces[0];
            info.rad_frac = 0.0;
            info.rad_res_k_w = 0.0;
            solver.prepared_exterior_surfaces[0] =
                super::longwave::PreparedExteriorSurface::new(info, false, 0.0, None);
            solver
        };
        let mut solver = direct_node_only(&env);
        solver.prepare_inputs(&ports, &env).unwrap();

        let mut invalid_env = env.clone();
        invalid_env.weather.wind_speed_m_s = f64::NAN;
        let mut failed_out = DomainUpdate::empty(hares_types::THERMAL);
        solver
            .integrate(&ports, &invalid_env, &mut failed_out)
            .expect_err("non-finite wind must fail the environment rebuild");

        let mut retried_out = DomainUpdate::empty(hares_types::THERMAL);
        solver
            .integrate(&ports, &env, &mut retried_out)
            .expect("the corrected environment must retry successfully");
        let mut reference = direct_node_only(&env);
        let expected_out = reference
            .resolve_new(&ports, &env, std::time::Duration::from_secs(60))
            .expect("the fresh reference solve succeeds");
        assert_eq!(
            solver.last_coupling, reference.last_coupling,
            "the retry must restore the direct-node coupling cleared by the failed rebuild"
        );
        assert_eq!(
            retried_out.zone_temperatures_c[0].1.to_bits(),
            expected_out.zone_temperatures_c[0].1.to_bits(),
            "the retry must restore both the captured inputs and their direct-node coupling"
        );
    }

    /// A failed public `integrate` must not leave earlier exterior surfaces'
    /// solved temperatures committed in the checkpointed `lwr_t_prev_c` warm
    /// start: restoring on error matches `prepare_inputs` so a checkpoint or
    /// retry sees only committed step state.
    #[test]
    fn failed_integrate_restores_pre_build_exterior_warm_start() {
        use crate::boundary_rc::{
            BoundaryInput, ExteriorTarget, LayerInput, ZoneInput, assemble_building_rc,
            derive_zone_capacitances,
        };
        use crate::state_space::OutputMapping;
        use crate::{
            EMISSIVITY_DEFAULT, InteriorLwrMethod, SOLAR_ABSORPTANCE_DEFAULT, skin_rad_coupling,
        };
        use hares_physics::film_coefficients::{SurfaceRoughness, ZoneLabel, film_resistances};

        let zone = ZoneId(1);
        let area_m2 = 20.0;
        let tilt_deg = 90.0;
        let t_air_c = 10.0;
        let dt_s = 600.0;
        let roughness = SurfaceRoughness::Rough;

        let mut good = env_for_temp(t_air_c, t_air_c);
        good.weather.sky_temp_c = 0.0;
        good.weather.wind_speed_m_s = 3.0;
        good.weather.wind_dir_deg = 180.0;
        good.time_res = chrono::Duration::seconds(dt_s as i64);
        good.weather.solar_irradiance = vec![
            hares_types::SurfaceIrradiance {
                surface_id: 1,
                direct_w_m2: 500.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            },
            hares_types::SurfaceIrradiance {
                surface_id: 2,
                direct_w_m2: 500.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            },
        ];

        let zone_caps = derive_zone_capacitances(
            &[ZoneInput {
                floor_area_m2: Some(48.0),
                volume_m3: Some(129.6),
                temperature_capacitance_multiplier: 1.0,
            }],
            101_325.0,
        )
        .expect("zone capacitances");
        let r_film_ext = film_resistances(
            tilt_deg,
            ZoneLabel::Conditioned,
            ZoneLabel::Outdoor,
            3.0,
            t_air_c,
            t_air_c,
            roughness,
        )
        .1;
        let layer = || LayerInput {
            thickness_m: 0.02,
            conductivity_w_m_k: 0.5,
            density_kg_m3: 500.0,
            specific_heat_j_kg_k: 1000.0,
            area_m2,
        };
        let bd = || BoundaryInput {
            area_m2,
            interior_zone_idx: 0,
            exterior: ExteriorTarget::Outdoor,
            material_layers: vec![layer()],
            precomputed_rc: Vec::new(),
            exterior_extra_r_m2_k_w: 0.0,
            fallback_r_m2_k_w: 0.0,
            r_film_interior_m2_k_w: 0.12,
            r_film_exterior_m2_k_w: r_film_ext,
            framing_factor: None,
            interior_emissivity: EMISSIVITY_DEFAULT,
            exterior_emissivity: EMISSIVITY_DEFAULT,
            ground_driver: crate::boundary_rc::GroundDriver::legacy_kusuda(0.0),
            reported_r_total_m2_k_w: None,
            #[cfg(feature = "observe")]
            used_default_r: false,
        };
        let (rc, diag) =
            assemble_building_rc(&[bd(), bd()], 1, &zone_caps, InteriorLwrMethod::ScriptF)
                .expect("assembly");
        let n_states = rc.a_c.nrows();
        let n_ext = rc.n_ext;
        let outdoor_col = rc.outdoor_col.expect("outdoor column");
        let zone_state_row = rc.zone_state_rows[0];
        let mut b_c = DMatrix::<f64>::zeros(n_states, n_ext + 3);
        for row in 0..n_states {
            for col in 0..n_ext {
                b_c[(row, col)] = rc.b_ext[(row, col)];
            }
        }
        let mut surfaces = Vec::new();
        for (idx, inj) in [(0usize, n_ext), (1usize, n_ext + 1)] {
            let outer_node = rc.layer_info[&idx].outer_node;
            let outer_state_row = rc.node_index[&outer_node];
            let c_outer = rc.node_capacitances[&outer_node];
            b_c[(outer_state_row, inj)] = 1.0 / c_outer;
            let r_outer_half = diag.boundaries[idx]
                .r_outer_half_m2_k_w
                .expect("outer half");
            let coupling = skin_rad_coupling(r_film_ext, r_outer_half, area_m2).expect("coupling");
            surfaces.push(ExteriorSurfaceInfo {
                surface_id: 1 + idx as u32,
                state_index: outer_state_row,
                input_index: inj,
                area_m2,
                emissivity: EMISSIVITY_DEFAULT,
                tilt_deg,
                azimuth_deg: 180.0,
                rad_frac: coupling.rad_frac,
                rad_res_k_w: coupling.rad_res_k_w,
                local_wind_factor: 1.0,
                roughness_factor: roughness.factor(),
                baseline_conductance_w_k: area_m2 / r_film_ext,
                absorptance: SOLAR_ABSORPTANCE_DEFAULT,
                boundary_category: Some(BoundaryCategory::Wall),
                u_factor_w_m2_k: 0.0,
                h_out_w_m2_k: 1.0 / r_film_ext,
                sky_dome_factor: 1.0,
            });
        }
        b_c[(zone_state_row, n_ext + 2)] = 1.0 / zone_caps[0];
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(zone_state_row, 0, 1.0)],
            input_to_output: Vec::new(),
        };
        let model = StateSpaceModel::from_continuous(&rc.a_c, &b_c, dt_s, &mapping).expect("model");
        let mut wiring = StateSpaceWiring::default();
        wiring.zone_state_indices.insert(zone, zone_state_row);
        wiring.zone_output_indices.insert(zone, 0);
        wiring.zone_sensible_input_indices.insert(zone, n_ext + 2);
        wiring.outdoor_temp_input_indices = vec![outdoor_col];
        wiring.node_capacitances = rc.node_capacitances.clone();
        let config = ThermalSolverConfig {
            indoor_zone_id: zone,
            exterior_surfaces: surfaces,
            ..ThermalSolverConfig::new(zone)
        };
        let mut solver =
            ThermalSolver::new(model, wiring, config, dt_s, &good, t_air_c).expect("solver");
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(zone)],
            ..Default::default()
        };
        solver.prepare_inputs(&ports, &good).expect("prepare");
        let before = solver.snapshot_state().lwr_t_prev_c;

        // Second surface becomes unbracketable after first surface solves.
        let mut bad = good.clone();
        bad.weather.solar_irradiance[1].direct_w_m2 = 1.0e8;
        let mut out = DomainUpdate::empty(hares_types::THERMAL);
        solver
            .integrate(&ports, &bad, &mut out)
            .expect_err("the unbracketable second surface must fail integrate");
        assert_eq!(
            solver.snapshot_state().lwr_t_prev_c,
            before,
            "a failed integrate must not advance the checkpointed exterior warm start"
        );
    }

    /// Eliminated-skin semi-implicit damping must evaluate the 0.15 feedback
    /// gain threshold against the active flow model's `B_eff`, not the base
    /// model's:
    /// - when the base model is below threshold and a scheduled-flow variant
    ///   is above threshold, the variant step materializes skin damping while
    ///   the base step omits it;
    /// - when the base model is above threshold and the scheduled-flow variant
    ///   is below threshold, the variant step omits unnecessary skin damping.
    #[test]
    fn eliminated_skin_damping_gates_on_active_flow_model_b_eff() {
        let zone = ZoneId(1);
        let flow_m3_s = 0.25_f64;
        let rad_frac = 0.6;
        let rad_res_k_w = 0.01;
        // Pick two distinct `B_eff[(1, 2)]` values that straddle `0.15 / H`
        // for this surface (at `H ~ 20 W/K`, `0.15 / H ~ 0.0075 K/W`):
        // `b_low = 0.001` gives `d ~ 0.02 <= 0.15`, `b_high = 0.02` gives `d ~ 0.40 > 0.15`.
        let b_low = 0.001_f64;
        let b_high = 0.02_f64;

        let build_solver = |base_surf_b: f64, variant_surf_b: f64, env: &EnvironmentState| {
            let make_model = |surf_b: f64| {
                let a_d = DMatrix::from_row_slice(2, 2, &[0.98, 0.01, 0.01, 0.95]);
                let b_d =
                    DMatrix::from_row_slice(2, 3, &[0.01, 1.0 / 50_000.0, 0.0, 0.04, 0.0, surf_b]);
                let c = DMatrix::identity(2, 2);
                let d = DMatrix::zeros(2, 3);
                StateSpaceModel::from_discrete(a_d, b_d, c, d).expect("model")
            };
            let model = make_model(base_surf_b);
            let variant_model = make_model(variant_surf_b);
            let wiring = StateSpaceWiring {
                zone_state_indices: HashMap::from([(zone, 0)]),
                zone_output_indices: HashMap::from([(zone, 0)]),
                zone_sensible_input_indices: HashMap::from([(zone, 1)]),
                outdoor_temp_input_indices: vec![0],
                ..Default::default()
            };
            let config = ThermalSolverConfig {
                indoor_zone_id: zone,
                exterior_surfaces: vec![ExteriorSurfaceInfo {
                    surface_id: 1,
                    state_index: 1,
                    input_index: 2,
                    area_m2: 20.0,
                    emissivity: 0.9,
                    tilt_deg: 90.0,
                    azimuth_deg: 180.0,
                    rad_frac,
                    rad_res_k_w,
                    local_wind_factor: 1.0,
                    roughness_factor: 1.67,
                    baseline_conductance_w_k: 40.0,
                    absorptance: 0.7,
                    boundary_category: Some(BoundaryCategory::Wall),
                    u_factor_w_m2_k: 0.0,
                    h_out_w_m2_k: 2.0,
                    sky_dome_factor: 1.0,
                }],
                ventilation: MechanicalVentilationParams {
                    flow_schedule_col: Some(0),
                    flow_models: vec![crate::state_space::VentilationFlowModel {
                        flow_m3_s,
                        forced_conductance_w_k: 300.0,
                        unrecovered_conductance_w_k: 300.0,
                        model: variant_model,
                    }],
                    ..MechanicalVentilationParams::default()
                },
                ..ThermalSolverConfig::new(zone)
            };
            ThermalSolver::new(model, wiring, config, 60.0, env, 20.0).expect("solver")
        };

        let mut env_base = env_for_temp(20.0, 10.0);
        env_base.weather.sky_temp_c = 0.0;
        env_base.weather.wind_speed_m_s = 12.0;
        env_base.weather.wind_dir_deg = 180.0;
        env_base.weather.solar_irradiance = vec![hares_types::SurfaceIrradiance {
            surface_id: 1,
            direct_w_m2: 400.0,
            diffuse_w_m2: 0.0,
            reflected_w_m2: 0.0,
            angle_of_incidence_rad: 0.0,
        }];
        env_base.domains.schedule.payload_mut().push(0.0);

        let mut env_variant = env_base.clone();
        env_variant.domains.schedule.payload_mut()[0] = flow_m3_s;

        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(zone)],
            ..Default::default()
        };

        // Case 1: base below threshold (b_low), scheduled-flow variant above threshold (b_high).
        let mut solver = build_solver(b_low, b_high, &env_base);
        solver.prepare_inputs(&ports, &env_base).unwrap();
        let base_surface_couplings: Vec<_> = solver
            .snapshot_state()
            .last_coupling
            .into_iter()
            .filter(|c| c.state_idx == 1 && c.input_col == 2 && c.conductance_w_k > 0.0)
            .collect();
        assert!(
            base_surface_couplings.is_empty(),
            "base step with b_low must not materialize skin damping, got {base_surface_couplings:?}"
        );

        let mut out = DomainUpdate::empty(hares_types::THERMAL);
        solver.prepare_inputs(&ports, &env_variant).unwrap();
        solver.integrate(&ports, &env_variant, &mut out).unwrap();
        let variant_surface_couplings: Vec<_> = solver
            .snapshot_state()
            .last_coupling
            .into_iter()
            .filter(|c| c.state_idx == 1 && c.input_col == 2 && c.conductance_w_k > 0.0)
            .collect();
        assert_eq!(
            variant_surface_couplings.len(),
            1,
            "scheduled-flow variant with b_high must materialize skin damping"
        );
        assert!(
            variant_surface_couplings[0].conductance_w_k * b_high
                > super::longwave::SKIN_DAMPING_COUPLING_THRESHOLD,
            "materialized variant damping {} must exceed 0.15",
            variant_surface_couplings[0].conductance_w_k * b_high
        );

        // Case 2: base above threshold (b_high), scheduled-flow variant below threshold (b_low).
        let mut solver = build_solver(b_high, b_low, &env_base);
        solver.prepare_inputs(&ports, &env_base).unwrap();
        let base_surface_couplings: Vec<_> = solver
            .snapshot_state()
            .last_coupling
            .into_iter()
            .filter(|c| c.state_idx == 1 && c.input_col == 2 && c.conductance_w_k > 0.0)
            .collect();
        assert_eq!(
            base_surface_couplings.len(),
            1,
            "base step with b_high must materialize skin damping"
        );

        let mut out = DomainUpdate::empty(hares_types::THERMAL);
        solver.prepare_inputs(&ports, &env_variant).unwrap();
        solver.integrate(&ports, &env_variant, &mut out).unwrap();
        let variant_surface_couplings: Vec<_> = solver
            .snapshot_state()
            .last_coupling
            .into_iter()
            .filter(|c| c.state_idx == 1 && c.input_col == 2 && c.conductance_w_k > 0.0)
            .collect();
        assert!(
            variant_surface_couplings.is_empty(),
            "scheduled-flow variant with b_low must suppress skin damping, got {variant_surface_couplings:?}"
        );
    }

    /// The observe-gated skin solver diagnostics survive prepare-to-integrate
    /// reuse bit for bit: the adopted capture reports the same iteration
    /// count, certified bracket, and residual as the prepare solve.
    #[cfg(feature = "observe")]
    #[test]
    fn env_cache_adopts_skin_solver_diagnostics_bitwise() {
        let env = env_cache_env();
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut solver = env_cache_solver(&env);
        solver.prepare_inputs(&ports, &env).unwrap();
        let prepared = solver.component_gains().clone();
        assert!(
            prepared.skin_solver_iterations > 0,
            "the iterative exterior surface must report its solver iterations"
        );
        assert!(
            prepared.max_skin_bracket_k <= 1e-10,
            "certified bracket must close within tolerance, got {}",
            prepared.max_skin_bracket_k
        );
        assert!(
            prepared.max_skin_residual_k < 1e-5,
            "certified residual must be tiny, got {}",
            prepared.max_skin_residual_k
        );

        let mut out = DomainUpdate::empty(hares_types::THERMAL);
        solver.integrate(&ports, &env, &mut out).unwrap();
        let adopted = solver.component_gains();
        assert_eq!(
            adopted.skin_solver_iterations, prepared.skin_solver_iterations,
            "adopted capture must keep the iteration count"
        );
        assert_eq!(
            adopted.skin_solver_memo_hits, prepared.skin_solver_memo_hits,
            "adopted capture must keep the memo-hit count"
        );
        assert_eq!(
            adopted.skin_solver_full_bracket_fallbacks, prepared.skin_solver_full_bracket_fallbacks,
            "adopted capture must keep the full-bracket fallback count"
        );
        assert_eq!(
            adopted.max_skin_bracket_k.to_bits(),
            prepared.max_skin_bracket_k.to_bits(),
            "adopted capture must keep the certified bracket"
        );
        assert_eq!(
            adopted.max_skin_residual_k.to_bits(),
            prepared.max_skin_residual_k.to_bits(),
            "adopted capture must keep the certified residual"
        );
    }

    // ── Ground-temperature and airflow input caches ──────────────────────

    /// The Kusuda-Achenbach evaluation the ground cache must reproduce bit
    /// for bit.
    fn direct_ground_temp(env: &EnvironmentState, depth_m: f64) -> f64 {
        hares_physics::ground::kusuda_achenbach_temp(
            depth_m,
            env.weather.day_of_year,
            env.weather.ground_t_mean_c,
            env.weather.ground_t_amplitude_c,
            env.weather.ground_phase_day,
            hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
        )
    }

    /// The environment-half reuse check is bitwise: signed-zero flips or NaN
    /// in weather, the state, or the exterior warm start void the capture.
    #[test]
    fn env_cache_reuse_rejects_signed_zero_and_nan_inputs() {
        let mut env = env_cache_env();
        env.weather.wind_speed_m_s = 0.0;
        let mut solver = env_cache_solver(&env);
        solver.x[1] = 0.0;
        solver.exterior_surface_temps[0] = 0.0;
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        solver.prepare_inputs(&ports, &env).unwrap();
        assert!(solver.env_cache_valid, "the prepare build stages a capture");
        assert!(solver.env_cache_reusable(&env));

        let mut signed = env.clone();
        signed.weather.wind_speed_m_s = -0.0;
        assert!(
            !solver.env_cache_reusable(&signed),
            "+0.0 and -0.0 weather must not alias the capture's identity"
        );

        let mut nan = env.clone();
        nan.weather.wind_speed_m_s = f64::NAN;
        assert!(
            !solver.env_cache_reusable(&nan),
            "a NaN weather scalar must always miss"
        );

        solver.x[1] = -0.0;
        assert!(
            !solver.env_cache_reusable(&env),
            "a signed-zero flip in the captured state must miss"
        );
        solver.x[1] = 0.0;
        solver.exterior_surface_temps[0] = -0.0;
        assert!(
            !solver.env_cache_reusable(&env),
            "a signed-zero flip in the exterior warm start must miss"
        );
        solver.exterior_surface_temps[0] = 0.0;

        solver.x[1] = f64::NAN;
        assert!(
            !solver.env_cache_reusable(&env),
            "a NaN captured state must always miss"
        );
        solver.x[1] = 0.0;
        solver.exterior_surface_temps[0] = f64::NAN;
        assert!(
            !solver.env_cache_reusable(&env),
            "a NaN exterior warm start must always miss"
        );
    }

    /// A reconstructed Kiva interface reads an already-populated legacy
    /// ground column rather than the zero-initialized input vector.
    #[test]
    fn mixed_legacy_and_kiva_ground_inputs_are_seeded_before_coupling() {
        let mut env = env_for_temp(20.0, 15.0);
        env.weather.ground_t_amplitude_c = 8.0;
        let model = StateSpaceModel::from_continuous(
            &DMatrix::from_row_slice(1, 1, &[-0.01]),
            &DMatrix::from_row_slice(1, 3, &[0.02, 0.03, 0.1]),
            60.0,
            &OutputMapping {
                output_count: 1,
                node_to_output: vec![(0, 0, 1.0)],
                input_to_output: Vec::new(),
            },
        )
        .expect("mixed-driver model");
        let kiva_driver = crate::boundary_rc::GroundDriver::kiva_interface(
            0,
            hares_physics::kiva_2d::FoundationFace::Floor,
        );
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 2)]),
            ground_temp_input_indices: vec![0, 1],
            ground_drivers: vec![
                crate::boundary_rc::GroundDriver::legacy_kusuda(1.0),
                kiva_driver,
            ],
            c_zone_j_k: HashMap::from([(ZoneId(1), 1_000.0)]),
            ..Default::default()
        };
        let config = ThermalSolverConfig {
            ground_domains: vec![KivaGroundDomainConfig {
                domain: hares_physics::kiva_2d::GroundDomain2DConfig::new(
                    48.0, 28.0, 0.0, 1.5, 0.05, 10.0,
                ),
                initialization: GroundDomainInitialization::ApproximateHarmonic(
                    hares_physics::kiva_2d::HarmonicWeather {
                        mean_ground_temp_c: 10.0,
                        amplitude_c: 0.0,
                        phase_day: 35.0,
                        day_of_year: 1.0,
                    },
                ),
                floor_surface_resistance_m2_k_w: 0.17,
                wall_surface_resistance_m2_k_w: 0.17,
                local_wind_factor: 1.0,
            }],
            ground_interfaces: vec![GroundInterface {
                driver: kiva_driver,
                state_index: 0,
                conductance_w_k: 4.0,
                reconstruction: Some(GroundInterfaceReconstruction {
                    temp_from_state: vec![(0, 0.5)],
                    temp_from_ext: vec![(0, 0.25), (1, 0.25)],
                    cross_sources: Vec::new(),
                }),
            }],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let mut solver = ThermalSolver::new(model, wiring, config, 60.0, &env, 20.0)
            .expect("mixed legacy and Kiva solver");
        let before_x = solver.state_vector().to_vec();
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        solver
            .prepare_inputs(&ports, &env)
            .expect("mixed-driver prepare");
        let prepared = solver.snapshot_state();
        let legacy_temperature_c = hares_physics::ground::kusuda_achenbach_temp(
            1.0,
            env.weather.day_of_year,
            env.weather.ground_t_mean_c,
            env.weather.ground_t_amplitude_c,
            env.weather.ground_phase_day,
            hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
        );
        assert!(
            (prepared.last_u[0] - legacy_temperature_c).abs() < 1.0e-12,
            "the legacy driver must be populated from Kusuda"
        );
        let domain = solver.ground_domain(0).expect("Kiva domain");
        let soil_conductance = domain
            .face_flux_conductance_w_k(hares_physics::kiva_2d::FoundationFace::Floor)
            .expect("soil conductance");
        let soil_temperature = domain
            .face_cell_temperature_c(hares_physics::kiva_2d::FoundationFace::Floor)
            .expect("soil temperature");
        let base = 0.5 * before_x[0] + 0.25 * legacy_temperature_c;
        let expected = (soil_conductance * soil_temperature + 4.0 * base)
            / (soil_conductance + 4.0 - 4.0 * 0.25);
        assert!(
            (prepared.last_u[1] - expected).abs() < 1.0e-9,
            "the coupled Kiva temperature must read the populated legacy input: got {}, expected {expected}",
            prepared.last_u[1]
        );
    }

    /// A late-arrival delta that makes a cross-source Kiva driver solve
    /// non-finite routes into the existing degraded fallback instead of
    /// panicking or aborting the caller.
    #[test]
    fn ideal_capacity_degrades_cleanly_on_non_finite_cross_source_late_delta() {
        let env = env_for_temp(20.0, 15.0);
        let model = StateSpaceModel::from_continuous(
            &DMatrix::from_row_slice(1, 1, &[-10.0 / 200_000.0]),
            &DMatrix::from_row_slice(1, 2, &[10.0 / 200_000.0, 1.0 / 200_000.0]),
            60.0,
            &OutputMapping {
                output_count: 1,
                node_to_output: vec![(0, 0, 1.0)],
                input_to_output: Vec::new(),
            },
        )
        .expect("cross-source model");
        let kiva_driver = crate::boundary_rc::GroundDriver::kiva_interface(
            0,
            hares_physics::kiva_2d::FoundationFace::Floor,
        );
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            ground_temp_input_indices: vec![0],
            ground_drivers: vec![kiva_driver],
            c_zone_j_k: HashMap::from([(ZoneId(1), 200_000.0)]),
            ..Default::default()
        };
        let config = ThermalSolverConfig {
            ideal_capacity_degraded_threshold: 1,
            ground_domains: vec![KivaGroundDomainConfig {
                domain: hares_physics::kiva_2d::GroundDomain2DConfig::new(
                    48.0, 28.0, 0.0, 1.5, 0.05, 10.0,
                ),
                initialization: GroundDomainInitialization::ApproximateHarmonic(
                    hares_physics::kiva_2d::HarmonicWeather {
                        mean_ground_temp_c: 10.0,
                        amplitude_c: 0.0,
                        phase_day: 35.0,
                        day_of_year: 1.0,
                    },
                ),
                floor_surface_resistance_m2_k_w: 0.17,
                wall_surface_resistance_m2_k_w: 0.17,
                local_wind_factor: 1.0,
            }],
            ground_interfaces: vec![GroundInterface {
                driver: kiva_driver,
                state_index: 0,
                conductance_w_k: 10.0,
                reconstruction: Some(GroundInterfaceReconstruction {
                    temp_from_state: vec![(0, 1.0)],
                    temp_from_ext: Vec::new(),
                    cross_sources: vec![(1, 0.5)],
                }),
            }],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let mut solver = ThermalSolver::new(model, wiring, config, 60.0, &env, 20.0)
            .expect("cross-source solver");
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        solver.prepare_inputs(&ports, &env).expect("prepare");
        let first = solver.solve_ideal_capacity_for_target(ZoneId(1), 22.0);
        assert!(first.is_finite(), "the baseline solve is finite");
        let last_good = *solver
            .last_good_capacity_w
            .get(&ZoneId(1))
            .expect("the baseline solve records a last-good capacity");

        solver.late_non_hvac_port_input_delta[1] = f64::INFINITY;
        let degraded = solver.solve_ideal_capacity_for_target(ZoneId(1), 22.0);
        assert_eq!(
            degraded, last_good,
            "the failed cross-source refresh falls back to the last-good capacity"
        );
        assert!(
            solver.ideal_capacity_degraded_zones.contains(&ZoneId(1)),
            "the failed refresh marks the zone degraded"
        );
    }

    #[test]
    fn doorway_coupled_scalar_failure_degrades_and_recovers_with_accounting() {
        let mut env = env_for_temp(20.0, 15.0);
        env.zones.push(ZoneState {
            id: ZoneId(2),
            temperature_c: 15.0,
            humidity_ratio: 0.008,
            volume_m3: 200.0,
        });
        let c = 547_000.0;
        let ua_inter = 32.0;
        let ua_ext = 43.0;
        let a_c = DMatrix::from_row_slice(
            2,
            2,
            &[
                -(ua_ext + ua_inter) / c,
                ua_inter / c,
                ua_inter / c,
                -(ua_ext + ua_inter) / c,
            ],
        );
        let b_c =
            DMatrix::from_row_slice(2, 3, &[ua_ext / c, 1.0 / c, 0.0, ua_ext / c, 0.0, 1.0 / c]);
        let model = StateSpaceModel::from_continuous(
            &a_c,
            &b_c,
            60.0,
            &OutputMapping {
                output_count: 2,
                node_to_output: vec![(0, 0, 1.0), (1, 1, 1.0)],
                input_to_output: Vec::new(),
            },
        )
        .expect("two-zone model");
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0), (ZoneId(2), 1)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0), (ZoneId(2), 1)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1), (ZoneId(2), 2)]),
            outdoor_temp_input_indices: vec![0],
            ..Default::default()
        };
        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            multi_zone: true,
            ideal_capacity_degraded_threshold: 2,
            doorways: vec![crate::DoorwayConfig::new(
                "living_bedroom_door",
                ZoneId(1),
                ZoneId(2),
                0.9,
                2.1,
                crate::DoorwayOpenFraction::Constant(1.0),
            )],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let mut solver = ThermalSolver::new(model, wiring, config, 60.0, &env, 20.0)
            .expect("two-zone doorway solver");
        solver.x[0] = 20.0;
        solver.x[1] = 15.0;
        let ports = PortSlots {
            thermal: vec![
                ThermalAccumulator::new(ZoneId(1)),
                ThermalAccumulator::new(ZoneId(2)),
            ],
            ..Default::default()
        };
        solver.prepare_inputs(&ports, &env).expect("prepare");
        assert!(
            solver.doorway_mixing_active(),
            "precondition: the open doorway activates the coupled scalar path"
        );

        let baseline = solver.solve_ideal_capacity_for_target(ZoneId(1), 22.0);
        assert!(
            baseline.is_finite() && baseline > 0.0,
            "the baseline doorway-coupled solve is finite: {baseline}"
        );
        let last_good = *solver
            .last_good_capacity_w
            .get(&ZoneId(1))
            .expect("the baseline solve records a last-good capacity");

        // The non-finite late-port delta makes the coupled solve fail inside
        // the doorway-coupled joint path.
        solver.late_non_hvac_port_input_delta[1] = f64::INFINITY;
        let first_failure = solver.solve_ideal_capacity_for_target(ZoneId(1), 22.0);
        assert_eq!(
            first_failure, 0.0,
            "the first failure returns zero capacity"
        );
        assert_eq!(
            solver.ideal_capacity_failure_counts.get(&ZoneId(1)),
            Some(&1)
        );
        assert!(solver.ideal_capacity_warned_zones.contains(&ZoneId(1)));
        assert!(!solver.ideal_capacity_degraded_zones.contains(&ZoneId(1)));

        let degraded = solver.solve_ideal_capacity_for_target(ZoneId(1), 22.0);
        assert_eq!(
            degraded, last_good,
            "reaching the threshold falls back to the last-good capacity"
        );
        assert_eq!(
            solver.ideal_capacity_failure_counts.get(&ZoneId(1)),
            Some(&2)
        );
        assert!(solver.ideal_capacity_degraded_zones.contains(&ZoneId(1)));
        assert!(
            solver
                .ideal_capacity_degraded_warned_zones
                .contains(&ZoneId(1))
        );

        let repeated = solver.solve_ideal_capacity_for_target(ZoneId(1), 22.0);
        assert_eq!(repeated, last_good);
        assert_eq!(
            solver.ideal_capacity_failure_counts.get(&ZoneId(1)),
            Some(&3)
        );

        solver.late_non_hvac_port_input_delta[1] = 0.0;
        let recovered = solver.solve_ideal_capacity_for_target(ZoneId(1), 22.0);
        assert!(
            recovered.is_finite() && recovered > 0.0,
            "a valid solve recovers a positive capacity: {recovered}"
        );
        assert!(
            !solver
                .ideal_capacity_failure_counts
                .contains_key(&ZoneId(1))
        );
        assert!(!solver.ideal_capacity_warned_zones.contains(&ZoneId(1)));
        assert!(
            !solver
                .ideal_capacity_degraded_warned_zones
                .contains(&ZoneId(1))
        );
        assert!(
            solver.ideal_capacity_degraded_zones.contains(&ZoneId(1)),
            "the step-scoped degraded flag survives until prepare_inputs"
        );
        solver
            .prepare_inputs(&ports, &env)
            .expect("prepare next step");
        assert!(!solver.zone_capacity_degraded(ZoneId(1)));
    }

    #[test]
    fn buoyancy_corrected_kiva_step_closes_raw_interface_energy() {
        let env = env_for_temp(20.0, 15.0);
        // The ground column is G * M_FI / C_i, and each diagonal decay uses
        // the corresponding ground-path conductance over capacitance.
        let model = StateSpaceModel::from_continuous(
            &DMatrix::from_row_slice(2, 2, &[-0.002, 0.0, 0.0, -0.0002]),
            &DMatrix::from_row_slice(2, 3, &[0.002, 0.0, 0.001, 0.0002, 0.0002, 0.0]),
            60.0,
            &OutputMapping {
                output_count: 1,
                node_to_output: vec![(0, 0, 1.0)],
                input_to_output: Vec::new(),
            },
        )
        .expect("buoyancy energy model");
        let kiva_driver = crate::boundary_rc::GroundDriver::kiva_interface(
            0,
            hares_physics::kiva_2d::FoundationFace::Floor,
        );
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 2)]),
            ground_temp_input_indices: vec![0],
            ground_drivers: vec![kiva_driver],
            c_zone_j_k: HashMap::from([(ZoneId(1), 1_000.0)]),
            node_capacitances: HashMap::from([
                (crate::NodeId(0), 1_000.0),
                (crate::NodeId(1), 5_000.0),
            ]),
            node_index: HashMap::from([(crate::NodeId(0), 0), (crate::NodeId(1), 1)]),
            ..Default::default()
        };
        let config = ThermalSolverConfig {
            floor_buoyancy_surfaces: vec![crate::FloorBuoyancySurface {
                surface_input_col: 1,
                zone_state_row: 0,
                zone_input_col: 2,
                diagnostic_index: None,
                area_m2: 20.0,
                c_up_w_m2_k43: 1.52,
                h_static_w_m2_k: 0.948,
                x_thresh_k: (0.948_f64 / 1.52_f64).powi(3),
                r_th_k_w: 0.01,
                temp_from_state: vec![(1, 1.0)],
                temp_from_ext: Vec::new(),
                cross_surface_inputs: Vec::new(),
            }],
            ground_domains: vec![KivaGroundDomainConfig {
                domain: hares_physics::kiva_2d::GroundDomain2DConfig::new(
                    48.0, 28.0, 0.0, 1.5, 0.05, 10.0,
                ),
                initialization: GroundDomainInitialization::ApproximateHarmonic(
                    hares_physics::kiva_2d::HarmonicWeather {
                        mean_ground_temp_c: 10.0,
                        amplitude_c: 0.0,
                        phase_day: 35.0,
                        day_of_year: 1.0,
                    },
                ),
                floor_surface_resistance_m2_k_w: 0.17,
                wall_surface_resistance_m2_k_w: 0.17,
                local_wind_factor: 1.0,
            }],
            ground_interfaces: vec![GroundInterface {
                driver: kiva_driver,
                state_index: 0,
                conductance_w_k: 4.0,
                reconstruction: Some(GroundInterfaceReconstruction {
                    temp_from_state: vec![(0, 0.5), (1, 0.25)],
                    temp_from_ext: vec![(0, 0.25)],
                    cross_sources: vec![(1, 0.01)],
                }),
            }],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let mut solver = ThermalSolver::new(model, wiring, config, 60.0, &env, 20.0)
            .expect("buoyancy energy solver");
        solver.x = DVector::from_vec(vec![20.0, 20.0]);
        let before_x = solver.x.clone();
        let before_hares = 1_000.0 * before_x[0] + 5_000.0 * before_x[1];
        let before_soil = solver.ground_domain(0).unwrap().stored_energy_j();
        let mut u = DVector::zeros(3);
        solver.apply_outdoor_inputs(&mut u, &env).unwrap();
        u[1] = 50_000.0;
        solver
            .apply_floor_buoyancy_forcing(&mut u)
            .expect("active buoyancy projection");
        assert!(
            solver.floor_buoyancy_flux_buf[0].abs() > 0.0,
            "the fixture must apply a nonzero buoyancy transfer"
        );
        solver.refresh_kiva_ground_temperatures(&mut u).unwrap();
        let soil_conductance = solver
            .ground_domain(0)
            .unwrap()
            .face_flux_conductance_w_k(hares_physics::kiva_2d::FoundationFace::Floor)
            .unwrap();
        let soil_temperature = solver
            .ground_domain(0)
            .unwrap()
            .face_cell_temperature_c(hares_physics::kiva_2d::FoundationFace::Floor)
            .unwrap();
        let base = 0.5 * before_x[0] + 0.25 * before_x[1] + 0.01 * u[1];
        let expected_driver = (soil_conductance * soil_temperature + 4.0 * base)
            / (soil_conductance + 4.0 - 4.0 * 0.25);
        assert!(
            (u[0] - expected_driver).abs() < 1.0e-9,
            "the ground driver must be refreshed after buoyancy: got {}, expected {expected_driver}",
            u[0]
        );
        let probe_template = solver.clone();
        solver
            .ground_system
            .advance(&before_x, &u, 60.0, &env, 0)
            .expect("committed Kiva advance");
        let domain = solver.ground_domain(0).unwrap();
        let applied_interface_j = domain
            .face_heat_flow_w(hares_physics::kiva_2d::FoundationFace::Floor)
            .unwrap()
            * 60.0;
        let soil_delta_j = domain.stored_energy_j() - before_soil;
        let outcome = solver.last_ground_domain_outcome(0).unwrap();
        assert!(
            (soil_delta_j - outcome.net_boundary_energy_j).abs()
                <= 1.0e-9 * soil_delta_j.abs().max(1.0),
            "the soil domain must close its own boundary energy"
        );
        let raw_next = solver.model.step(&before_x, &u);
        let raw_after_hares = 1_000.0 * raw_next[0] + 5_000.0 * raw_next[1];
        // Determine the zero-flux ground input from two independent cloned
        // advances. Keeping every source in this control isolates the ground
        // contribution without charging sibling heat to the soil.
        let flux_at = |ground_temperature_c: f64| {
            let mut probe = probe_template.clone();
            let mut probe_u = u.clone();
            probe_u[0] = ground_temperature_c;
            probe
                .ground_system
                .advance(&before_x, &probe_u, 60.0, &env, 0)
                .expect("neutral-ground probe");
            probe
                .ground_domain(0)
                .unwrap()
                .face_heat_flow_w(hares_physics::kiva_2d::FoundationFace::Floor)
                .unwrap()
        };
        let flux_zero = flux_at(0.0);
        let flux_one = flux_at(1.0);
        let slope = flux_one - flux_zero;
        assert!(
            slope.abs() > 1.0e-9,
            "the ground flux must depend on its input"
        );
        let neutral_temperature_c = -flux_zero / slope;
        let mut neutral_ground = u.clone();
        neutral_ground[0] = neutral_temperature_c;
        let raw_next_neutral_ground = solver.model.step(&before_x, &neutral_ground);
        let raw_after_neutral_ground =
            1_000.0 * raw_next_neutral_ground[0] + 5_000.0 * raw_next_neutral_ground[1];
        let ground_only_delta = raw_after_hares - raw_after_neutral_ground;
        let scale =
            (raw_after_hares.abs() + before_hares.abs() + applied_interface_j.abs()).max(1.0);
        assert!(
            (ground_only_delta + applied_interface_j).abs() <= 1.0e-8 * scale,
            "raw RC-network plus soil interface energy must close: residual={:.6e}, ground_delta={ground_only_delta:.6e}, applied={applied_interface_j:.6e}, neutral={neutral_temperature_c}, flux_zero={flux_zero}, flux_one={flux_one}, raw={raw_next:?}, neutral_raw={raw_next_neutral_ground:?}, b_ground={:?}",
            ground_only_delta + applied_interface_j,
            (solver.model.b_eff()[(0, 0)], solver.model.b_eff()[(1, 0)])
        );
    }

    /// The wiring columns and the deepest-depth diagnostic read the flat
    /// ground-temperature registry, and the values match a direct Kusuda
    /// evaluation bit for bit.
    #[test]
    fn ground_temperature_cache_serves_wiring_and_diagnostic_depths() {
        let mut env = env_cache_env();
        env.weather.ground_t_amplitude_c = 8.0;
        let diagnostic_depth_m = 0.500_000_4;
        let mut solver = env_cache_solver_with_boundary_diagnostics(
            &env,
            vec![
                crate::thermal_solver::config::BoundaryDiagnosticInfo::SteadyState {
                    zone_id: ZoneId(1),
                    ua_w_k: 20.0,
                    driving_temp: DrivingTemp::Ground(
                        crate::boundary_rc::GroundDriver::legacy_kusuda(diagnostic_depth_m),
                    ),
                    category: BoundaryCategory::Floor,
                    surface_id: None,
                },
            ],
            None,
        );
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut out = DomainUpdate::empty(hares_types::THERMAL);
        solver.prepare_inputs(&ports, &env).unwrap();
        solver.integrate(&ports, &env, &mut out).unwrap();

        assert_eq!(
            solver.cached_ground_temps_c.len(),
            solver.wiring.ground_drivers.len()
        );
        for (cached, depth_m) in solver.cached_ground_temps_c.iter().zip(
            solver
                .wiring
                .ground_drivers
                .iter()
                .filter_map(|d| d.legacy_depth_m()),
        ) {
            assert_eq!(
                cached.to_bits(),
                direct_ground_temp(&env, depth_m).to_bits(),
                "wiring depth {depth_m} must match the direct Kusuda evaluation"
            );
        }
        let deepest = solver
            .wiring
            .ground_drivers
            .iter()
            .filter_map(|d| d.legacy_depth_m())
            .fold(0.0_f64, f64::max);
        assert_eq!(
            solver.component_gains().driving_ground_temp_c.to_bits(),
            direct_ground_temp(&env, deepest).to_bits(),
            "the deepest-depth diagnostic must match the direct evaluation"
        );

        assert_eq!(
            crate::boundary_rc::depth_mm_key(diagnostic_depth_m),
            crate::boundary_rc::depth_mm_key(0.5)
        );
        assert_ne!(
            direct_ground_temp(&env, diagnostic_depth_m).to_bits(),
            direct_ground_temp(&env, 0.5).to_bits(),
            "the fixture must distinguish exact-depth evaluation from the mm contract"
        );
        let zone_temp_c = out.zone_temperatures_c[0].1;
        let expected_floor_w = 20.0 * (direct_ground_temp(&env, 0.5) - zone_temp_c);
        assert_eq!(
            solver.component_gains().floor_heat_gain_w.to_bits(),
            expected_floor_w.to_bits(),
            "a sub-millimetre diagnostic depth must use the first matching wiring depth"
        );
    }

    /// A ScriptF interior-LWR solver with a ground-driven surface: the LWR
    /// pass must resolve the surface's depth from the construction-time
    /// registry (an unregistered depth would panic) and match a direct
    /// evaluation.
    fn interior_lwr_ground_solver(
        env: &EnvironmentState,
        depth_m: f64,
        soil_diffusivity_m2_per_day: f64,
    ) -> ThermalSolver {
        let (model, wiring) = interior_lwr_model_and_wiring();
        let mut interior_lwr_zone = InteriorLwrZoneConfig {
            zone_id: ZoneId(1),
            surfaces: vec![
                InteriorSurfaceInfo {
                    state_index: 1,
                    input_index: 1,
                    area_m2: 12.0,
                    azimuth_deg: 0.0,
                    tilt_deg: 90.0,
                    emissivity: 0.90,
                    radiation_frac: 1.0,
                    rad_res_k_w: 250.0,
                    solar_absorptance: 0.0,
                    is_floor: true,
                    driving_temp: Some(DrivingTemp::Ground(
                        crate::boundary_rc::GroundDriver::legacy_kusuda(depth_m),
                    )),
                },
                InteriorSurfaceInfo {
                    state_index: 2,
                    input_index: 2,
                    area_m2: 8.0,
                    azimuth_deg: 0.0,
                    tilt_deg: 90.0,
                    emissivity: 0.65,
                    radiation_frac: 1.0,
                    rad_res_k_w: 175.0,
                    solar_absorptance: 0.0,
                    is_floor: false,
                    driving_temp: None,
                },
            ],
            scriptf: None,
        };
        interior_lwr_zone.compute_scriptf();
        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            interior_lwr_zones: vec![interior_lwr_zone],
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::ScriptF,
            soil_diffusivity_m2_per_day,
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        ThermalSolver::new(model, wiring, config, 60.0, env, env.zones[0].temperature_c).unwrap()
    }

    #[test]
    fn ground_temperature_cache_serves_interior_lwr_ground_surfaces() {
        let env = env_cache_env();
        let depth_m = 2.4;
        let mut solver = interior_lwr_ground_solver(
            &env,
            depth_m,
            hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
        );
        let run_lwr = |solver: &mut ThermalSolver, env: &EnvironmentState| {
            // Equal fixed warm starts isolate the ground-driven base
            // temperature from the iterative solver's persistent state.
            solver.interior_surface_temps = vec![vec![20.0, 20.0]];
            solver.interior_surface_prev_temps = vec![vec![20.0, 20.0]];
            let mut u = DVector::zeros(solver.model.input_dim());
            solver.apply_interior_longwave_inputs(&mut u, env).unwrap();
            u
        };

        let initial = run_lwr(&mut solver, &env);
        assert_eq!(
            solver.ground_temp_cache.temp_at(depth_m).to_bits(),
            direct_ground_temp(&env, depth_m).to_bits(),
            "the registry must carry the interior-LWR ground depth"
        );

        let mut changed = env.clone();
        changed.weather.ground_t_mean_c += 3.0;
        let changed_u = run_lwr(&mut solver, &changed);
        assert!(
            initial
                .iter()
                .zip(changed_u.iter())
                .any(|(a, b)| a.to_bits() != b.to_bits()),
            "the interior-LWR injection must consume the refreshed ground temperature"
        );
        assert_eq!(
            solver.ground_temp_cache.temp_at(depth_m).to_bits(),
            direct_ground_temp(&changed, depth_m).to_bits(),
            "a direct LWR caller must refresh the registry for changed weather"
        );
    }

    /// The interior-LWR ground surface warm start is set from the Kusuda
    /// temperature at the config's soil diffusivity, so two diffusivities give
    /// two distinct warm starts at the same depth and weather.
    #[test]
    fn interior_lwr_ground_warm_start_uses_the_config_soil_diffusivity() {
        let mut env = env_cache_env();
        // A non-zero amplitude makes the diffusivity observable.
        env.weather.ground_t_amplitude_c = 8.0;
        let depth_m = 2.4;

        let slow = interior_lwr_ground_solver(&env, depth_m, 0.02);
        let fast = interior_lwr_ground_solver(&env, depth_m, 0.10);

        let direct = |diffusivity_m2_per_day: f64| {
            hares_physics::ground::kusuda_achenbach_temp(
                depth_m,
                env.weather.day_of_year,
                env.weather.ground_t_mean_c,
                env.weather.ground_t_amplitude_c,
                env.weather.ground_phase_day,
                diffusivity_m2_per_day,
            )
        };
        // The ground-driven surface's radiation_frac is 1.0, so its warm start
        // is exactly the Kusuda ground temperature.
        assert_eq!(
            slow.interior_surface_temps[0][0].to_bits(),
            direct(0.02).to_bits(),
            "the warm start must use the config's soil diffusivity"
        );
        assert_eq!(
            fast.interior_surface_temps[0][0].to_bits(),
            direct(0.10).to_bits(),
            "the warm start must use the config's soil diffusivity"
        );
        assert_ne!(
            slow.interior_surface_temps[0][0].to_bits(),
            fast.interior_surface_temps[0][0].to_bits(),
            "a diffusivity change must change the interior-LWR ground warm start"
        );
    }

    /// The airflow cache absorbs unchanged HRV/ERV setter writes and hits
    /// within a step; a real recovery or flow change misses once.
    #[test]
    fn airflow_cache_absorbs_unchanged_setter_writes_and_misses_on_change() {
        let env = env_cache_env();
        let mut solver = env_cache_solver(&env);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut out = DomainUpdate::empty(hares_types::THERMAL);

        // Step 3c writes the equipment's effective recovery/flow every step.
        solver.set_ventilation_recovery(0.7, 0.5).unwrap();
        solver.set_ventilation_flow(0.05).unwrap();
        solver.prepare_inputs(&ports, &env).unwrap();
        solver.integrate(&ports, &env, &mut out).unwrap();
        let base = solver.airflow_computations;
        assert_eq!(base, 1, "the first step computes the airflow solve once");

        for _ in 0..3 {
            solver.set_ventilation_recovery(0.7, 0.5).unwrap();
            solver.set_ventilation_flow(0.05).unwrap();
            solver.prepare_inputs(&ports, &env).unwrap();
            solver.integrate(&ports, &env, &mut out).unwrap();
        }
        assert_eq!(
            solver.airflow_computations, base,
            "unchanged setter writes and the integrate-phase build must hit the cache"
        );

        solver.set_ventilation_recovery(0.6, 0.5).unwrap();
        solver.prepare_inputs(&ports, &env).unwrap();
        assert_eq!(
            solver.airflow_computations,
            base + 1,
            "a changed recovery efficiency must miss once"
        );
        solver.set_ventilation_recovery(0.6, 0.5).unwrap();
        solver.prepare_inputs(&ports, &env).unwrap();
        assert_eq!(
            solver.airflow_computations,
            base + 1,
            "rewriting the same recovery value must hit"
        );

        solver.set_ventilation_flow(0.06).unwrap();
        solver.prepare_inputs(&ports, &env).unwrap();
        assert_eq!(
            solver.airflow_computations,
            base + 2,
            "a changed ventilation flow must miss once"
        );
        solver.set_ventilation_flow(0.06).unwrap();
        solver.prepare_inputs(&ports, &env).unwrap();
        assert_eq!(
            solver.airflow_computations,
            base + 2,
            "rewriting the same flow value must hit"
        );
    }

    /// Per-zone scheduled ventilation reuses its flow storage across both the
    /// cache identity read and a forced airflow recomputation.
    #[test]
    fn per_zone_scheduled_ventilation_reuses_flow_storage() {
        let mut env = env_cache_env();
        let mut schedule = DomainUpdate::empty(hares_types::SCHEDULE_DOMAIN_ID);
        schedule.custom_payload = Some(vec![0.05]);
        env.domains.schedule.set_from(&schedule);
        let mut solver = env_cache_solver(&env);
        solver
            .config
            .ventilation
            .zone_flow_schedule_cols
            .push((ZoneId(1), 0));
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut out = DomainUpdate::empty(hares_types::THERMAL);
        for _ in 0..3 {
            solver.airflow_cache.invalidate();
            solver.prepare_inputs(&ports, &env).unwrap();
            solver.integrate(&ports, &env, &mut out).unwrap();
        }

        let before = hares_types::alloc_count::thread_allocations()
            .expect("the unit-test binary installs the counting allocator");
        for _ in 0..20 {
            solver.airflow_cache.invalidate();
            solver.prepare_inputs(&ports, &env).unwrap();
            solver.integrate(&ports, &env, &mut out).unwrap();
        }
        let after = hares_types::alloc_count::thread_allocations()
            .expect("the unit-test binary installs the counting allocator");
        assert_eq!(
            after - before,
            0,
            "scheduled per-zone airflow allocated {} times in steady state",
            after - before
        );
    }

    /// The airflow cache misses when the HVAC interlock flips the window state
    /// and hits on an unchanged prepare-to-integrate step, so a closure flip
    /// never serves the open-window airflow and an unchanged step never
    /// re-solves.
    #[test]
    fn airflow_cache_misses_on_hvac_interlock_flip() {
        let env = env_cache_env();
        let mut natural_ventilation = NaturalVentilationConfig::from_window_area(12.0);
        natural_ventilation.policy = NaturalVentilationPolicy::ForcedOpen {
            max_outdoor_humidity_ratio: None,
            min_outdoor_temp_c: None,
            max_outdoor_temp_c: None,
        };
        let mut solver =
            env_cache_solver_with_boundary_diagnostics(&env, Vec::new(), Some(natural_ventilation));
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut out = DomainUpdate::empty(hares_types::THERMAL);
        let open = AirflowControl::default();
        let closed = AirflowControl {
            close_windows_for_hvac: true,
            hvac_delivery_call: true,
            actual_dehumidifier_active: None,
        };

        solver
            .prepare_inputs_with_control(&ports, &env, open)
            .unwrap();
        let open_flow = solver.last_prepared_natural_vent_flow_m3_s();
        solver
            .integrate_with_control(&ports, &env, &mut out, open)
            .unwrap();
        let base = solver.airflow_computations;
        assert!(open_flow > 0.0, "the open-window solve produced flow");
        assert_eq!(base, 1, "the first step computes the airflow once");

        solver
            .prepare_inputs_with_control(&ports, &env, open)
            .unwrap();
        assert_eq!(
            solver.airflow_computations, base,
            "an unchanged open control hits the cache"
        );

        solver
            .prepare_inputs_with_control(&ports, &env, closed)
            .unwrap();
        let closed_flow = solver.last_prepared_natural_vent_flow_m3_s();
        assert_eq!(
            solver.airflow_computations,
            base + 1,
            "the interlock flip must miss the airflow cache"
        );
        assert_eq!(closed_flow, 0.0, "closed windows produce no AFN flow");

        solver
            .integrate_with_control(&ports, &env, &mut out, closed)
            .unwrap();
        assert_eq!(
            solver.airflow_computations,
            base + 1,
            "the closed step's integrate build hits the prepare's airflow"
        );
    }

    /// A failed solve clears the coupling buffer before erroring; the next
    /// cache hit must restore the couplings from the cache rather than trust
    /// the cleared working buffer.
    #[test]
    fn airflow_cache_restores_couplings_after_an_intervening_failed_solve() {
        let env = env_cache_env();
        let mut solver = env_cache_solver(&env);
        solver.config.infiltration = vec![(ZoneId(1), InfiltrationMethod::Ach { ach: 0.5 })];
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut out = DomainUpdate::empty(hares_types::THERMAL);

        // A successful step caches the couplings.
        solver.prepare_inputs(&ports, &env).unwrap();
        solver.integrate(&ports, &env, &mut out).unwrap();
        let cached: Vec<ZoneId> = solver.infiltration_buf.iter().map(|c| c.zone).collect();
        assert!(!cached.is_empty(), "the fixture must produce couplings");

        // An implausible density makes the next solve fail after clearing the
        // coupling buffer.
        let mut bad = env.clone();
        bad.weather.pressure_kpa = 10.0;
        assert!(solver.prepare_inputs(&ports, &bad).is_err());
        assert!(
            solver.infiltration_buf.is_empty(),
            "the failed solve cleared the working coupling buffer"
        );

        // Back to the cached weather: the hit must restore the couplings from
        // the cache, not leave the cleared buffer.
        solver.prepare_inputs(&ports, &env).unwrap();
        let restored: Vec<ZoneId> = solver.infiltration_buf.iter().map(|c| c.zone).collect();
        assert_eq!(
            restored, cached,
            "a cache hit must restore the couplings from the cache"
        );
    }

    /// `restore_state` forces the next airflow solve to recompute even when
    /// the restored config matches the cache's identity.
    #[test]
    fn airflow_cache_restore_state_forces_a_recompute() {
        let env = env_cache_env();
        let mut solver = env_cache_solver(&env);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut out = DomainUpdate::empty(hares_types::THERMAL);
        solver.prepare_inputs(&ports, &env).unwrap();
        solver.integrate(&ports, &env, &mut out).unwrap();
        let base = solver.airflow_computations;

        let snap = solver.snapshot_state();
        solver.restore_state(&snap).unwrap();
        solver.prepare_inputs(&ports, &env).unwrap();
        assert_eq!(
            solver.airflow_computations,
            base + 1,
            "restore_state must void the airflow cache"
        );
    }

    /// A schedule read error is a cache miss, so the solve's density screen
    /// fires first: an implausible density returns the density error, not the
    /// schedule error.
    #[test]
    fn airflow_schedule_error_preserves_the_air_density_error_order() {
        let mut env = env_for_temp(21.0, 20.0);
        // ~10 kPa makes the air density implausible (below 0.6 kg/m3).
        env.weather.pressure_kpa = 10.0;
        // The declared schedule column has no payload, so its read errors.
        let mut solver = flow_variant_solver(&env, &[0.5]);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let err = solver
            .prepare_inputs(&ports, &env)
            .expect_err("an implausible air density must error");
        assert!(
            err.to_string().contains("air density"),
            "the density screen must fire before the schedule read error, got: {err}"
        );

        let mut zone_solver = flow_variant_solver(&env, &[0.5]);
        zone_solver.config.ventilation.flow_schedule_col = None;
        zone_solver
            .config
            .ventilation
            .zone_flow_schedule_cols
            .push((ZoneId(1), 0));
        let err = zone_solver
            .prepare_inputs(&ports, &env)
            .expect_err("a missing per-zone schedule payload must error");
        assert!(
            err.to_string().contains("air density"),
            "the density screen must precede the per-zone schedule error, got: {err}"
        );
    }

    /// The cache is semantically transparent: a trajectory with the cache
    /// adopted reproduces, bit for bit, the same trajectory with the airflow
    /// cache voided before every build.
    #[test]
    fn airflow_cache_reproduces_the_fresh_solve_bitwise() {
        let run = |defeat_airflow: bool| -> Vec<CacheStepRecord> {
            let mut env = env_cache_env();
            // Exercise the AFN-active path: the cache must be transparent over
            // the precomputed natural-ventilation solve too.
            let mut solver = env_cache_solver_with_boundary_diagnostics(
                &env,
                Vec::new(),
                Some(NaturalVentilationConfig::from_window_area(12.0)),
            );
            solver.config.infiltration = vec![(ZoneId(1), InfiltrationMethod::Ach { ach: 0.5 })];
            let mut records = Vec::new();
            for step in 0..12 {
                // Weather changes in blocks of three: within a block the
                // airflow identity is stable, so the cache takes its hit path;
                // at each block boundary it misses.
                env.weather.outdoor_temp_c = 5.0 + ((step / 3) % 2) as f64;
                env.weather.sky_temp_c = env.weather.outdoor_temp_c - 8.0;
                env.current_time += chrono::Duration::seconds(60);
                let mut ports = PortSlots {
                    thermal: vec![ThermalAccumulator::new(ZoneId(1))],
                    ..Default::default()
                };
                ports.thermal[0].sensible_gain_w = 50.0 * (step % 3) as f64;
                if defeat_airflow {
                    solver.airflow_cache.invalidate();
                }
                solver.prepare_inputs(&ports, &env).unwrap();
                if defeat_airflow {
                    solver.airflow_cache.invalidate();
                }
                let mut out = DomainUpdate::empty(hares_types::THERMAL);
                solver.integrate(&ports, &env, &mut out).unwrap();
                records.push(record_cache_step(&solver, &out));
            }
            records
        };
        let fresh = run(true);
        let cached = run(false);
        assert_trajectories_bitwise_identical(&cached, &fresh);
    }

    fn discrete_floor_model() -> StateSpaceModel {
        StateSpaceModel::from_discrete(
            DMatrix::from_row_slice(2, 2, &[0.5, 0.0, 0.0, 1.0]),
            DMatrix::from_row_slice(2, 2, &[0.003, 0.0, 0.0, 0.0002]),
            DMatrix::from_row_slice(1, 2, &[1.0, 0.0]),
            DMatrix::zeros(1, 2),
        )
        .unwrap()
    }

    fn discrete_floor_wiring() -> StateSpaceWiring {
        StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 0)]),
            c_zone_j_k: HashMap::from([(ZoneId(1), 1_000.0)]),
            node_capacitances: HashMap::from([
                (crate::NodeId(0), 1_000.0),
                (crate::NodeId(1), 5_000.0),
            ]),
            node_index: HashMap::from([(crate::NodeId(0), 0), (crate::NodeId(1), 1)]),
            ..StateSpaceWiring::default()
        }
    }

    fn discrete_floor_surface() -> crate::FloorBuoyancySurface {
        let c_up = 1.520_f64;
        let h_static = 0.948_f64;
        crate::FloorBuoyancySurface {
            surface_input_col: 1,
            zone_state_row: 0,
            zone_input_col: 0,
            diagnostic_index: None,
            area_m2: 20.0,
            c_up_w_m2_k43: c_up,
            h_static_w_m2_k: h_static,
            x_thresh_k: (h_static / c_up).powi(3),
            r_th_k_w: 0.01,
            temp_from_state: vec![(1, 1.0)],
            temp_from_ext: Vec::new(),
            cross_surface_inputs: Vec::new(),
        }
    }

    /// The backward-Euler balance is defined on the unaugmented next-step
    /// surface-air difference, including the production coupled operator,
    /// not on the current state difference.
    #[test]
    fn floor_buoyancy_satisfies_the_next_step_balance_with_coupling() {
        let model = discrete_floor_model();
        let surface = discrete_floor_surface();
        let r_th = surface.r_th_k_w;
        let config = ThermalSolverConfig {
            floor_buoyancy_surfaces: vec![surface],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let env = env_for_temp(24.0, 24.0);
        let mut solver = ThermalSolver::new(
            model.clone(),
            discrete_floor_wiring(),
            config,
            60.0,
            &env,
            24.0,
        )
        .unwrap();
        solver.x = DVector::from_vec(vec![24.0, 20.0]);
        // Couple the zone input column so the coupled operator applies the
        // full-column response to the surface-to-zone transfer.
        let h = 0.75 / model.b_eff()[(0, 0)];
        solver.coupling_buf = vec![ColumnCoupling {
            state_idx: 0,
            input_col: 0,
            conductance_w_k: h,
            driving_temp_c: 24.0,
        }];
        solver.last_coupling = solver.coupling_buf.clone();
        solver.invalidate_woodbury_factorization();
        solver.ensure_woodbury_factorization().unwrap();

        let mut u = DVector::zeros(2);
        let mut base_next = DVector::zeros(2);
        let mut scratch = WoodburyScratch::new(2, 1);
        model
            .step_with_column_coupling_into(
                &solver.x,
                &u,
                &solver.coupling_buf,
                &mut scratch,
                &mut base_next,
            )
            .unwrap();
        let x0 = base_next[1] - base_next[0];
        assert!(x0 > 0.0, "the base next-step floor must be warmer");

        solver.apply_floor_buoyancy_forcing(&mut u).unwrap();
        let q = u[0];
        assert!(
            q > 0.0,
            "a floor that becomes warmer than the air over the base step must activate"
        );
        let mut corrected_next = DVector::zeros(2);
        model
            .step_with_column_coupling_into(
                &solver.x,
                &u,
                &solver.coupling_buf,
                &mut scratch,
                &mut corrected_next,
            )
            .unwrap();
        let corrected_difference = corrected_next[1] + r_th * u[1] - corrected_next[0];
        let raw_transfer = DVector::from_vec(vec![
            model.b_eff()[(0, 0)] - model.b_eff()[(0, 1)],
            model.b_eff()[(1, 0)] - model.b_eff()[(1, 1)],
        ]);
        let mut coupled_transfer = DVector::zeros(2);
        model
            .factor_column_couplings(&solver.coupling_buf, &mut scratch)
            .unwrap();
        model
            .column_coupling_response_into(&raw_transfer, &mut coupled_transfer, &mut scratch)
            .unwrap();
        let r_eff = r_th - coupled_transfer[1] + coupled_transfer[0];
        let balance_residual = corrected_difference + r_eff * q - x0;
        assert!(
            balance_residual.abs() < 1e-9,
            "corrected next-step balance must close: residual {balance_residual}, \
             x0={x0}, corrected difference={corrected_difference}, q={q}"
        );
    }

    #[test]
    fn floor_buoyancy_rejects_a_non_positive_effective_resistance() {
        let mut surface = discrete_floor_surface();
        surface.temp_from_state = vec![(0, 10.0)];
        let config = ThermalSolverConfig {
            floor_buoyancy_surfaces: vec![surface],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let env = env_for_temp(24.0, 24.0);
        let mut solver = ThermalSolver::new(
            discrete_floor_model(),
            discrete_floor_wiring(),
            config,
            60.0,
            &env,
            24.0,
        )
        .unwrap();
        solver.x = DVector::from_vec(vec![24.0, 30.0]);
        let mut u = DVector::zeros(2);

        let err = solver
            .apply_floor_buoyancy_forcing(&mut u)
            .expect_err("a non-positive response must fail closed");

        assert!(
            err.to_string()
                .contains("non-positive effective resistance"),
            "unexpected error: {err}"
        );
        assert_eq!(u, DVector::zeros(2));

        let err = solver
            .autosize_design_day_heating(ZoneId(1), 21.0, -10.0)
            .expect_err("design-day sizing must not continue without the failed projection");
        assert!(
            err.to_string().contains("floor buoyancy projection"),
            "unexpected design-day error: {err}"
        );
    }

    /// The network's port receipt uses the full-minus-environment buoyancy
    /// transfer. With only port radiant gain active, the corrected port vector
    /// is exactly that incremental surface loss and zone gain.
    #[test]
    fn port_receipt_uses_the_buoyancy_corrected_port_inputs() {
        let model = discrete_floor_model();
        let config = ThermalSolverConfig {
            interior_solar_zones: vec![InteriorSolarZoneConfig {
                zone_id: ZoneId(1),
                surfaces: vec![InteriorSolarSurfaceInfo {
                    input_index: Some(1),
                    area_m2: 20.0,
                    solar_absorptance: 1.0,
                    radiation_frac: 1.0,
                    is_floor: true,
                    tilt_deg: 180.0,
                    azimuth_deg: 180.0,
                }],
            }],
            floor_buoyancy_surfaces: vec![discrete_floor_surface()],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let env = env_for_temp(12.0, 12.0);
        let mut solver = ThermalSolver::new(
            model.clone(),
            discrete_floor_wiring(),
            config,
            60.0,
            &env,
            12.0,
        )
        .unwrap();
        solver.x = DVector::from_vec(vec![12.0, 30.0]);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: ZoneId(1),
                radiant_gain_w: 2_000.0,
                radiant_by_category: [2_000.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                ..ThermalAccumulator::new(ZoneId(1))
            }],
            ..Default::default()
        };
        let empty_ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut environment_only = solver.clone();
        let mut environment_out = DomainUpdate::empty(hares_types::THERMAL);
        environment_only
            .resolve(
                &empty_ports,
                &env,
                Duration::from_secs(60),
                &mut environment_out,
            )
            .unwrap();
        let q_environment = environment_only.last_u[0];

        let mut out = DomainUpdate::empty(hares_types::THERMAL);
        solver
            .resolve(&ports, &env, Duration::from_secs(60), &mut out)
            .unwrap();

        let q = solver.last_u[0] - q_environment;
        assert!(q > 0.0, "the port-driven floor must add buoyancy");
        let corrected_port = DVector::from_vec(vec![q, 2_000.0 - q]);
        let response = model.step(&DVector::zeros(2), &corrected_port);
        let expected_receipt = (1_000.0 * response[0] + 5_000.0 * response[1]) / 60.0;
        assert!(
            (solver.port_receipt_w() - expected_receipt).abs() < 1e-9,
            "receipt must use the corrected port inputs: actual={}, expected={expected_receipt}, q={q}",
            solver.port_receipt_w()
        );
    }

    /// The first post-restore capacity solve uses both the saved raw inputs
    /// and the saved coupling when folding floor buoyancy.
    #[test]
    fn floor_buoyancy_ideal_capacity_restore_preserves_coupling() {
        let config = ThermalSolverConfig {
            infiltration: vec![(ZoneId(1), InfiltrationMethod::Ach { ach: 0.5 })],
            floor_buoyancy_surfaces: vec![discrete_floor_surface()],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let env = env_for_temp(24.0, 5.0);
        let make_solver = || {
            let mut solver = ThermalSolver::new(
                discrete_floor_model(),
                discrete_floor_wiring(),
                config.clone(),
                60.0,
                &env,
                24.0,
            )
            .unwrap();
            solver.x = DVector::from_vec(vec![24.0, 30.0]);
            solver
        };
        let mut written = make_solver();
        let _ = written
            .resolve_new(&PortSlots::default(), &env, Duration::from_secs(60))
            .unwrap();
        let expected = written.solve_ideal_capacity_for_target(ZoneId(1), 26.0);
        let snapshot = written.snapshot_state();
        assert!(
            !snapshot.last_coupling.is_empty(),
            "real infiltration must exercise the coupled restore path"
        );

        let mut restored = make_solver();
        restored.restore_state(&snapshot).unwrap();
        let actual = restored.solve_ideal_capacity_for_target(ZoneId(1), 26.0);
        assert_eq!(
            actual.to_bits(),
            expected.to_bits(),
            "the coupled post-restore capacity must match the written run"
        );
    }

    /// The buoyancy projection reads the response vector of the active
    /// ventilation flow-model variant, not the base model: a variant with extra
    /// zone-air conductance changes the effective resistance and therefore the
    /// projected flux.
    #[test]
    fn floor_buoyancy_uses_the_active_flow_variant_response() {
        // 2 states: 0 zone air, 1 slab. 3 inputs: 0 outdoor, 1 zone sensible,
        // 2 slab surface source.
        let (cz, cs) = (200_000.0_f64, 500_000.0);
        let (g_zs, g_out) = (100.0_f64, 50.0);
        let a_c = DMatrix::from_row_slice(
            2,
            2,
            &[-(g_zs + g_out) / cz, g_zs / cz, g_zs / cs, -g_zs / cs],
        );
        let b_c = DMatrix::from_row_slice(2, 3, &[g_out / cz, 1.0 / cz, 0.0, 0.0, 0.0, 1.0 / cs]);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();

        let g_variant = 200.0_f64;
        let mut a_variant = a_c.clone();
        a_variant[(0, 0)] -= g_variant / cz;
        let mut b_variant = b_c.clone();
        b_variant[(0, 0)] += g_variant / cz;
        let variant_model =
            StateSpaceModel::from_continuous(&a_variant, &b_variant, 60.0, &mapping).unwrap();

        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::from([(ZoneId(1), cz)]),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };
        let config = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            indoor_zone_id: ZoneId(1),
            window_properties: HashMap::new(),
            window_zone_ids: HashMap::new(),
            window_ids_sorted: Vec::new(),
            exterior_surfaces: vec![],
            interior_lwr_zones: vec![],
            interior_solar_zones: vec![],
            infiltration: vec![],
            ventilation_flow_m3_s: 0.0,
            ventilation: MechanicalVentilationParams {
                flow_schedule_col: Some(0),
                flow_models: vec![VentilationFlowModel {
                    flow_m3_s: 0.1,
                    forced_conductance_w_k: g_variant,
                    unrecovered_conductance_w_k: g_variant,
                    model: variant_model,
                }],
                ..MechanicalVentilationParams::default()
            },
            natural_ventilation: Vec::new(),
            doorways: Vec::new(),
            multi_zone: false,
            supply_duct_leakage_m3_s: 0.0,
            return_duct_leakage_m3_s: 0.0,
            interior_lwr_method: crate::boundary_rc::InteriorLwrMethod::StarMesh,
            boundary_diagnostics: vec![],
            film_coefficient_model: FilmCoefficientModel::default(),
            interior_convection_injections: vec![],
            floor_buoyancy_surfaces: vec![crate::FloorBuoyancySurface {
                surface_input_col: 2,
                zone_state_row: 0,
                zone_input_col: 1,
                diagnostic_index: None,
                area_m2: 20.0,
                c_up_w_m2_k43: 1.520,
                h_static_w_m2_k: 0.948,
                x_thresh_k: (0.948_f64 / 1.520).powi(3),
                r_th_k_w: 0.01,
                temp_from_state: vec![],
                temp_from_ext: vec![(0, 1.0)],
                cross_surface_inputs: vec![],
            }],
            ideal_capacity_degraded_threshold: 3,
            ground_domains: Vec::new(),
            ground_interfaces: Vec::new(),
        };
        let env = env_for_temp(24.0, 30.0);
        let mut solver = ThermalSolver::new(model, wiring, config, 60.0, &env, 24.0).unwrap();

        let source_u = DVector::from_vec(vec![30.0, 0.0, 0.0]);
        let projected_flux = |solver: &mut ThermalSolver, active: Option<usize>| {
            solver.active_flow_model = active;
            let mut u = source_u.clone();
            solver.apply_floor_buoyancy_forcing(&mut u).unwrap();
            u[1]
        };
        let base_flux = projected_flux(&mut solver, None);
        let variant_flux = projected_flux(&mut solver, Some(0));
        assert!(base_flux > 0.0, "the fixture must activate: {base_flux}");
        assert!(
            variant_flux > 0.0,
            "the variant must activate: {variant_flux}"
        );
        assert!(
            (base_flux - variant_flux).abs() > 1e-9,
            "the active flow variant's response must change the projected flux: \
             base={base_flux}, variant={variant_flux}"
        );
    }

    #[test]
    fn single_surface_closed_form_matches_fixed_point_capacity_fold() {
        let model = discrete_floor_model();
        let config = ThermalSolverConfig {
            floor_buoyancy_surfaces: vec![discrete_floor_surface()],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let env = env_for_temp(24.0, 24.0);
        let mut solver = ThermalSolver::new(
            model.clone(),
            discrete_floor_wiring(),
            config,
            60.0,
            &env,
            24.0,
        )
        .unwrap();

        for (label, couplings) in [
            ("uncoupled", Vec::new()),
            (
                "coupled",
                vec![ColumnCoupling {
                    state_idx: 0,
                    input_col: 0,
                    conductance_w_k: 0.75 / model.b_eff()[(0, 0)],
                    driving_temp_c: 18.0,
                }],
            ),
        ] {
            let coupled = !couplings.is_empty();
            solver.coupling_buf = couplings.clone();
            solver.last_coupling = couplings;
            if coupled {
                solver.invalidate_woodbury_factorization();
                solver.ensure_woodbury_factorization().unwrap();
            }
            // Warm floor with solar source so buoyancy activates across targets,
            // plus a cool-floor case below threshold.
            for (x_vec, surf_q, target_c) in [
                (vec![24.0, 30.0], 1500.0, 21.0),
                (vec![24.0, 28.0], 800.0, 23.0),
                (vec![24.0, 22.0], 0.0, 25.0),
            ] {
                solver.x = DVector::from_vec(x_vec);
                solver.ideal_background_buf = DVector::from_vec(vec![0.0, surf_q]);
                solver.invalidate_shared_prefix();

                let b_zone = solver.model.b_eff()[(0, 0)];
                let n_states = solver.model.state_dim();
                solver.model.fill_shared_prefix(
                    &solver.x,
                    &solver.ideal_background_buf,
                    &mut solver.solve_scratch,
                );
                let total = if coupled {
                    solver
                        .model
                        .solve_column_coupled_tail(
                            &solver.ideal_background_buf,
                            crate::state_space::ScalarSolveTarget {
                                y_target: target_c,
                                output_index: 0,
                                input_index: 0,
                            },
                            &mut solver.solve_scratch,
                            &mut solver.woodbury_scratch,
                        )
                        .unwrap()
                } else {
                    solver
                        .model
                        .solve_uncoupled_tail(
                            &solver.x,
                            &solver.ideal_background_buf,
                            target_c,
                            0,
                            0,
                            &mut solver.solve_scratch,
                        )
                        .unwrap()
                };

                let (closed_z, closed_valid) =
                    solver.floor_buoyancy_capacity_share(ZoneId(1), total, coupled);
                let closed_q = solver.floor_buoyancy_flux_buf[0];

                let (fp_z, fp_converged) = solver.floor_buoyancy_capacity_share_fixed_point(
                    0, 0, b_zone, n_states, total, coupled,
                );
                let fp_q = solver.floor_buoyancy_flux_buf[0];

                assert!(
                    closed_valid && fp_converged,
                    "{label} target={target_c}: both paths must converge"
                );
                assert!(
                    (closed_z - fp_z).abs() <= 1e-9,
                    "{label} target={target_c}: closed-form z={closed_z} vs fixed-point z={fp_z}"
                );
                assert!(
                    (closed_q - fp_q).abs() <= 1e-9,
                    "{label} target={target_c}: closed-form q={closed_q} vs fixed-point q={fp_q}"
                );
            }
        }
    }

    /// Convection joins the operator before buoyancy, without bypassing the
    /// zero-flux staging optimization or changing the combined legacy step.
    #[test]
    fn integrate_inner_composes_convection_with_buoyancy() {
        let model = discrete_floor_model();
        let wiring = discrete_floor_wiring();
        let env = env_for_temp(24.0, 24.0);
        let conv_injection = InteriorConvectionInjection {
            surface_state_index: 1,
            zone_state_index: 0,
            area_m2: 20.0,
            tilt_deg: 0.0,
            static_r_film_int_m2_k_w: 1.0,
            c_surface_j_k: 5_000.0,
            c_zone_j_k: 1_000.0,
        };
        let make_solver = |with_buoyancy: bool, film_model: FilmCoefficientModel| {
            let config = ThermalSolverConfig {
                floor_buoyancy_surfaces: if with_buoyancy {
                    let mut surface = discrete_floor_surface();
                    // Isolate the zero-flux staging branch: convection is
                    // built before the projection, so its coupled base step
                    // must not activate a transfer in this fixture.
                    surface.x_thresh_k = 1.0e6;
                    vec![surface]
                } else {
                    Vec::new()
                },
                film_coefficient_model: film_model,
                interior_convection_injections: vec![conv_injection.clone()],
                ..ThermalSolverConfig::new(ZoneId(1))
            };
            let mut solver =
                ThermalSolver::new(model.clone(), wiring.clone(), config, 60.0, &env, 24.0)
                    .unwrap();
            // Zone air at 30 C and surface at 10 C gives PerStepTarp a 20 K
            // difference and nonempty diagonal couplings. The high activation
            // threshold above keeps floor buoyancy inactive.
            solver.x = DVector::from_vec(vec![30.0, 10.0]);
            solver
        };

        let mut with_both = make_solver(true, FilmCoefficientModel::PerStepTarp);
        let mut without_buoyancy = make_solver(false, FilmCoefficientModel::PerStepTarp);
        let mut without_convection = make_solver(true, FilmCoefficientModel::AshraeSimple);

        let ports = PortSlots::default();
        let mut out_both = DomainUpdate::empty(hares_types::THERMAL);
        let mut out_no_buoy = DomainUpdate::empty(hares_types::THERMAL);
        let mut out_no_conv = DomainUpdate::empty(hares_types::THERMAL);
        with_both
            .integrate_inner(&ports, &env, &mut out_both, AirflowControl::default())
            .unwrap();
        without_buoyancy
            .integrate_inner(&ports, &env, &mut out_no_buoy, AirflowControl::default())
            .unwrap();
        without_convection
            .integrate_inner(&ports, &env, &mut out_no_conv, AirflowControl::default())
            .unwrap();

        assert_eq!(
            with_both.floor_buoyancy_flux_buf,
            vec![0.0],
            "buoyancy must be inactive so the zero-flux staging branch runs"
        );
        assert!(
            !with_both.diag_coupling_buf.is_empty(),
            "apply_convection_forcing must append diagonal couplings on this step"
        );
        assert!(
            (with_both.x[0] - without_convection.x[0]).abs() > 1e-3
                && (with_both.x[1] - without_convection.x[1]).abs() > 1e-3,
            "convection couplings must materially move the next state instead of \
             reusing the uncoupled buoyancy base state: both={:?}, no_conv={:?}",
            with_both.x,
            without_convection.x
        );
        for i in 0..2 {
            assert_eq!(
                with_both.x[i].to_bits(),
                without_buoyancy.x[i].to_bits(),
                "zero-flux buoyancy with convection couplings must match the \
                 no-buoyancy coupled step bit-for-bit on state {i}"
            );
        }

        let mut active = make_solver(true, FilmCoefficientModel::PerStepTarp);
        active.config.floor_buoyancy_surfaces[0].x_thresh_k = discrete_floor_surface().x_thresh_k;
        let mut active_out = DomainUpdate::empty(hares_types::THERMAL);
        active
            .integrate_inner(&ports, &env, &mut active_out, AirflowControl::default())
            .unwrap();

        assert!(
            active.floor_buoyancy_flux_buf[0] > 0.0,
            "the convection-coupled base state must activate buoyancy"
        );
        let mut expected = DVector::zeros(2);
        model.step_with_identity_coupling_into(
            &DVector::from_vec(vec![30.0, 10.0]),
            &active.last_u,
            &mut expected,
            &active.legacy_coupling_buf,
        );
        assert_state_bits_equal(&active.x, &expected, "active buoyancy combined legacy step");
    }

    /// Trial solves during floor buoyancy and the debug port receipt reuse
    /// the Woodbury scratch, but the committed step products (and the staged
    /// zero-flux base state) must survive: the final state, thermal balance
    /// terms, port receipt and exact zone-air residual all match the dense
    /// Woodbury oracle for the compiled inputs.
    #[test]
    fn committed_step_products_survive_buoyancy_and_port_receipt_trials() {
        let model = discrete_floor_model();
        let config = ThermalSolverConfig {
            infiltration: vec![(ZoneId(1), InfiltrationMethod::Ach { ach: 0.5 })],
            floor_buoyancy_surfaces: vec![discrete_floor_surface()],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let env = env_for_temp(24.0, 5.0);
        let mut solver =
            ThermalSolver::new(model, discrete_floor_wiring(), config, 60.0, &env, 24.0).unwrap();
        solver.x = DVector::from_vec(vec![30.0, 5.0]);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: ZoneId(1),
                sensible_gain_w: 500.0,
                ..ThermalAccumulator::new(ZoneId(1))
            }],
            ..Default::default()
        };
        solver.prepare_inputs(&ports, &env).unwrap();
        let _ = solver.solve_ideal_capacity_for_target(ZoneId(1), 22.0);
        let mut out = DomainUpdate::empty(hares_types::THERMAL);
        solver.integrate(&ports, &env, &mut out).unwrap();

        assert!(
            !solver.last_coupling.is_empty(),
            "the fixture must exercise the coupled path"
        );
        assert!(
            solver.floor_buoyancy_flux_buf.iter().all(|&q| q == 0.0),
            "the fixture must exercise the staged zero-flux buoyancy branch"
        );
        assert_eq!(
            solver.woodbury_scratch.committed_q().len(),
            solver.last_coupling.len(),
            "the committed coupling corrections must match the compiled couplings"
        );
        assert_state_bits_equal(
            &solver.x,
            &dense_step_reference(&solver),
            "committed step products with buoyancy and receipt trials",
        );
        assert_balance_and_receipt_match_dense(&solver, "committed step products");
        assert!(
            solver.component_gains().zone_air_balance_residual_w.abs() < 1e-10,
            "the zone-air residual must use the committed coupling correction: {} W",
            solver.component_gains().zone_air_balance_residual_w
        );
    }

    #[test]
    fn floor_buoyancy_capacity_share_falls_back_to_fixed_point_when_r_eff_fold_non_positive() {
        // Choose b_eff so r_eff > 0 while r_eff_fold = r_eff + alpha * beta <= 0:
        // d = [0.003 - 0.002, 0.001 - 0.0001] = [0.001, 0.0009],
        // beta = 0.001 / 0.003 = 1/3, alpha = 0.001 - 0.003 = -0.002,
        // r_eff = 0.0001 - 0.0009 + 0.001 = 0.0002 > 0,
        // r_eff_fold = 0.0002 + (-0.002) * (1/3) = -0.0004667 <= 0.
        let model = StateSpaceModel::from_discrete(
            DMatrix::from_row_slice(2, 2, &[0.5, 0.0, 0.0, 1.0]),
            DMatrix::from_row_slice(2, 2, &[0.003, 0.002, 0.001, 0.0001]),
            DMatrix::from_row_slice(1, 2, &[1.0, 0.0]),
            DMatrix::zeros(1, 2),
        )
        .unwrap();
        let mut surface = discrete_floor_surface();
        surface.r_th_k_w = 0.0001;
        surface.area_m2 = 1.0;

        let config = ThermalSolverConfig {
            floor_buoyancy_surfaces: vec![surface],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let env = env_for_temp(24.0, 24.0);
        let mut solver = ThermalSolver::new(
            model.clone(),
            discrete_floor_wiring(),
            config,
            60.0,
            &env,
            24.0,
        )
        .unwrap();
        solver.x = DVector::from_vec(vec![20.0, 26.0]);
        solver.ideal_background_buf = DVector::from_vec(vec![0.0, 0.0]);
        solver.invalidate_shared_prefix();

        let target_c = 20.0;
        solver.model.fill_shared_prefix(
            &solver.x,
            &solver.ideal_background_buf,
            &mut solver.solve_scratch,
        );
        let total = solver
            .model
            .solve_uncoupled_tail(
                &solver.x,
                &solver.ideal_background_buf,
                target_c,
                0,
                0,
                &mut solver.solve_scratch,
            )
            .unwrap();

        let (share_z, share_valid) = solver.floor_buoyancy_capacity_share(ZoneId(1), total, false);
        let share_q = solver.floor_buoyancy_flux_buf[0];

        let b_zone = solver.model.b_eff()[(0, 0)];
        let n_states = solver.model.state_dim();
        let (fp_z, fp_converged) =
            solver.floor_buoyancy_capacity_share_fixed_point(0, 0, b_zone, n_states, total, false);
        let fp_q = solver.floor_buoyancy_flux_buf[0];

        assert!(
            share_valid && fp_converged,
            "fixed-point fallback must converge when r_eff_fold <= 0"
        );
        assert!(
            share_q > 0.0,
            "buoyancy must be active in the fallback test: q={share_q}"
        );
        assert_eq!(
            share_z.to_bits(),
            fp_z.to_bits(),
            "r_eff_fold <= 0 must fall back to the fixed-point fold bit-for-bit"
        );
        assert_eq!(
            share_q.to_bits(),
            fp_q.to_bits(),
            "fallback flux must match the fixed-point fold bit-for-bit"
        );

        let mut u = DVector::from_vec(vec![share_z, 0.0]);
        solver.apply_floor_buoyancy_forcing(&mut u).unwrap();
        let mut x_next = DVector::zeros(2);
        model.step_into(&solver.x, &u, &mut x_next);
        assert!(
            (x_next[0] - target_c).abs() <= 1e-8,
            "stepping with the fallback capacity share must land on target: \
             got {}, target={target_c}",
            x_next[0]
        );
    }

    #[test]
    fn clone_with_state_resets_design_day_warm_starts_bitwise() {
        let c_zone = 250_000.0_f64;
        let c_wall = 500_000.0_f64;
        let g_zone_wall = 300.0_f64;
        let g_zone_out = 50.0_f64;
        let g_wall_out = 20.0_f64;
        let a_c = DMatrix::from_row_slice(
            2,
            2,
            &[
                -(g_zone_wall + g_zone_out) / c_zone,
                g_zone_wall / c_zone,
                g_zone_wall / c_wall,
                -(g_zone_wall + g_wall_out) / c_wall,
            ],
        );
        let b_c = DMatrix::from_row_slice(
            2,
            3,
            &[
                g_zone_out / c_zone,
                1.0 / c_zone,
                0.0,
                g_wall_out / c_wall,
                0.0,
                1.0 / c_wall,
            ],
        );
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 3600.0, &mapping)
            .expect("minimal design-day model");
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ..StateSpaceWiring::default()
        };
        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            exterior_surfaces: vec![ExteriorSurfaceInfo {
                surface_id: 1,
                state_index: 1,
                input_index: 2,
                area_m2: 20.0,
                emissivity: 0.9,
                tilt_deg: 90.0,
                azimuth_deg: 180.0,
                rad_frac: 0.5,
                rad_res_k_w: 0.01,
                local_wind_factor: 1.0,
                roughness_factor: 1.67,
                baseline_conductance_w_k: 20.0,
                absorptance: 0.7,
                boundary_category: Some(BoundaryCategory::Wall),
                u_factor_w_m2_k: 0.0,
                h_out_w_m2_k: 25.0,
                sky_dome_factor: 1.0,
            }],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let env = env_for_temp(24.0, 35.0);
        let fresh = ThermalSolver::new(model, wiring, config, 3600.0, &env, 24.0)
            .expect("fresh design-day solver");
        assert!(
            fresh
                .config()
                .exterior_surfaces
                .iter()
                .any(|surface| surface.rad_frac > 0.0),
            "the fixture must configure an iterative exterior skin (rad_frac > 0.0)"
        );
        let initial_state = fresh.state_vector().to_vec();
        let site = super::SiteLocation::default();
        let expected = fresh
            .autosize_design_day_cooling(ZoneId(1), 24.0, 35.0, site, 0.0)
            .expect("fresh design-day cooling capacity");

        let mut live = fresh.clone();
        live.exterior_surface_temps.fill(41.3);
        live.last_u.fill(7.0);
        live.floor_buoyancy_pre_u.fill(3.0);

        let reference = live
            .clone_with_state(&initial_state)
            .expect("clone_with_state accepts the initial state");
        assert_eq!(
            reference.state_vector().len(),
            initial_state.len(),
            "the reference clone keeps the initial state dimension"
        );
        for (index, (actual, initial)) in reference
            .exterior_surface_temps
            .iter()
            .zip(&fresh.exterior_surface_temps)
            .enumerate()
        {
            assert_eq!(
                actual.to_bits(),
                initial.to_bits(),
                "exterior warm start {index} must reset to the assembly value"
            );
        }
        assert!(
            reference.last_u.iter().all(|&value| value.to_bits() == 0),
            "the reference clone must clear the previous input vector"
        );
        assert!(
            reference
                .floor_buoyancy_pre_u
                .iter()
                .all(|&value| value.to_bits() == 0),
            "the reference clone must clear the buoyancy background input"
        );

        let actual = reference
            .autosize_design_day_cooling(ZoneId(1), 24.0, 35.0, site, 0.0)
            .expect("reference design-day cooling capacity");
        assert_eq!(
            actual.to_bits(),
            expected.to_bits(),
            "clone_with_state must match the fresh solver's cooling design day bitwise: \
             reference={actual}, fresh={expected}"
        );
    }

    #[test]
    fn run_design_day_applies_floor_buoyancy_for_non_target_zone_slab() {
        // 3 states: 0 = Zone 1 (target), 1 = Zone 2 (other zone), 2 = Zone 2 slab.
        // 4 inputs: 0 = outdoor/ground temp, 1 = Zone 1 sensible,
        //           2 = Zone 2 sensible, 3 = Zone 2 slab surface source.
        let (c1, c2, cs) = (200_000.0_f64, 200_000.0_f64, 500_000.0_f64);
        let (g_12, g_1_out, g_2_slab, g_slab_gnd) = (100.0_f64, 50.0_f64, 20.0_f64, 80.0_f64);
        let a_c = DMatrix::from_row_slice(
            3,
            3,
            &[
                -(g_12 + g_1_out) / c1,
                g_12 / c1,
                0.0,
                g_12 / c2,
                -(g_12 + g_2_slab) / c2,
                g_2_slab / c2,
                0.0,
                g_2_slab / cs,
                -(g_2_slab + g_slab_gnd) / cs,
            ],
        );
        let b_c = DMatrix::from_row_slice(
            3,
            4,
            &[
                g_1_out / c1,
                1.0 / c1,
                0.0,
                0.0,
                0.0,
                0.0,
                1.0 / c2,
                0.0,
                g_slab_gnd / cs,
                0.0,
                0.0,
                1.0 / cs,
            ],
        );
        let mapping = OutputMapping {
            output_count: 2,
            node_to_output: vec![(0, 0, 1.0), (1, 1, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 3600.0, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0), (ZoneId(2), 1)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0), (ZoneId(2), 1)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1), (ZoneId(2), 2)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![0],
            ground_drivers: vec![crate::boundary_rc::GroundDriver::legacy_kusuda(0.0)],
            c_zone_j_k: HashMap::from([(ZoneId(1), c1), (ZoneId(2), c2)]),
            ..StateSpaceWiring::default()
        };
        let zone2_slab = crate::FloorBuoyancySurface {
            surface_input_col: 3,
            zone_state_row: 1,
            zone_input_col: 2,
            diagnostic_index: None,
            area_m2: 30.0,
            c_up_w_m2_k43: 1.520,
            h_static_w_m2_k: 0.948,
            x_thresh_k: (0.948_f64 / 1.520).powi(3),
            r_th_k_w: 0.01,
            temp_from_state: vec![(2, 1.0)],
            temp_from_ext: Vec::new(),
            cross_surface_inputs: Vec::new(),
        };
        let env = env_for_temp(24.0, 35.0);
        let make_solver = |surfaces: Vec<crate::FloorBuoyancySurface>| {
            let config = ThermalSolverConfig {
                floor_buoyancy_surfaces: surfaces,
                ..ThermalSolverConfig::new(ZoneId(1))
            };
            ThermalSolver::new(model.clone(), wiring.clone(), config, 3600.0, &env, 24.0).unwrap()
        };

        let mut with_other_slab = make_solver(vec![zone2_slab]);
        let without_slab = make_solver(Vec::new());

        // Confirm directly that capacity folding for Zone 1 returns
        // fluxes_ready == false when the only slab serves Zone 2.
        let (folded_total, fluxes_ready) =
            with_other_slab.floor_buoyancy_capacity_share(ZoneId(1), -500.0, false);
        assert!(
            !fluxes_ready,
            "non-target-zone slab must report fluxes_ready == false"
        );
        assert_eq!(folded_total, -500.0);

        let peak_with = with_other_slab
            .autosize_design_day_cooling(ZoneId(1), 24.0, 35.0, super::SiteLocation::default(), 0.0)
            .unwrap();
        let peak_without = without_slab
            .autosize_design_day_cooling(ZoneId(1), 24.0, 35.0, super::SiteLocation::default(), 0.0)
            .unwrap();

        assert!(
            peak_with > peak_without + 1.0,
            "run_design_day must force apply_floor_buoyancy_forcing for Zone 2's warm \
             slab when fluxes_ready is false, increasing Zone 1's cooling load: \
             with={peak_with}, without={peak_without}"
        );
    }

    #[test]
    fn coupled_zone_air_residual_helper_matches_diagnostic_and_perturbs_exactly() {
        use super::stepping::woodbury_zone_air_balance_residual_w;

        let dt_s = 300.0;
        let c_zone = 200_000.0_f64;
        let c_wall = 500_000.0_f64;
        let g_zone_wall = 2_000.0_f64;
        let g_zone_out = 50.0_f64;
        let a_c = DMatrix::from_row_slice(
            2,
            2,
            &[
                -(g_zone_wall + g_zone_out) / c_zone,
                g_zone_wall / c_zone,
                g_zone_wall / c_wall,
                -g_zone_wall / c_wall,
            ],
        );
        let b_c = DMatrix::from_row_slice(
            2,
            3,
            &[
                g_zone_out / c_zone,
                1.0 / c_zone,
                0.0,
                0.0,
                0.0,
                1.0 / c_wall,
            ],
        );
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, dt_s, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            c_zone_j_k: HashMap::from([(ZoneId(1), c_zone)]),
            ..Default::default()
        };
        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            infiltration: vec![(ZoneId(1), InfiltrationMethod::Ach { ach: 1.0 })],
            exterior_surfaces: vec![ExteriorSurfaceInfo {
                surface_id: 200,
                state_index: 1,
                input_index: 2,
                area_m2: 200.0,
                emissivity: 0.9,
                tilt_deg: 90.0,
                azimuth_deg: 180.0,
                rad_frac: 0.0,
                rad_res_k_w: 0.0,
                local_wind_factor: 1.0,
                roughness_factor: 1.67,
                baseline_conductance_w_k: 200.0 * 5.0,
                absorptance: 0.0,
                boundary_category: Some(BoundaryCategory::Wall),
                u_factor_w_m2_k: 0.0,
                h_out_w_m2_k: 5.0,
                sky_dome_factor: 1.0,
            }],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let mut env = env_for_temp(21.0, 5.0);
        env.time_res = chrono::Duration::seconds(dt_s as i64);
        let mut solver = ThermalSolver::new(model, wiring, config, dt_s, &env, 21.0).unwrap();
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: ZoneId(1),
                sensible_gain_w: 1_500.0,
                ..ThermalAccumulator::new(ZoneId(1))
            }],
            ..Default::default()
        };
        for _ in 0..4 {
            solver
                .resolve_new(&ports, &env, Duration::from_secs_f64(dt_s))
                .unwrap();
        }

        let (zone_row, zone_col, _) = solver.zone_wiring_debug();
        let t_prev = solver.rhs_buf[zone_row];
        let t_next = solver.x[zone_row];
        let u = solver.last_u.clone();
        let exchange = solver.active_zone_exchange_row();
        let mut exchange_w: f64 = exchange
            .row_w
            .iter()
            .zip(solver.rhs_buf.iter())
            .map(|(coefficient, temperature)| coefficient * temperature)
            .sum();
        for &(col, coefficient) in &exchange.env_col_coeffs {
            if col < u.len() {
                exchange_w += coefficient * u[col];
            }
        }
        let b_row = solver.model.b_eff().row(zone_row);
        let b_zz = b_row[zone_col];
        let committed_q = solver.woodbury_scratch.committed_q();
        let mut q_zone = 0.0;
        let mut q_other_exchange = 0.0;
        let mut surface_column = None;
        for (cc, &q_k) in solver.coupling_buf.iter().zip(committed_q) {
            if cc.input_col == zone_col {
                q_zone += q_k;
            } else if cc.input_col < b_row.len() {
                q_other_exchange += q_k * b_row[cc.input_col];
                if surface_column.is_none() {
                    surface_column = Some(cc.input_col);
                }
            }
        }
        let surface_column = surface_column.expect("the fixture must carry a surface coupling");

        let residual = woodbury_zone_air_balance_residual_w(
            c_zone,
            dt_s,
            t_prev,
            t_next,
            exchange_w,
            b_zz,
            u[zone_col],
            q_zone,
            q_other_exchange,
        );
        assert!(
            residual.abs() < 1e-10,
            "the coupled zone-air residual must close: {residual:.3e} W"
        );
        assert!(
            (residual - solver.component_gains().zone_air_balance_residual_w).abs() < 1e-12,
            "the helper must match the diagnostic: {} vs {}",
            residual,
            solver.component_gains().zone_air_balance_residual_w
        );

        let scale = c_zone / dt_s;
        let delta_t = 0.25;
        let shifted_t = woodbury_zone_air_balance_residual_w(
            c_zone,
            dt_s,
            t_prev,
            t_next + delta_t,
            exchange_w,
            b_zz,
            u[zone_col],
            q_zone,
            q_other_exchange,
        );
        let expected_t = scale * delta_t;
        assert!(
            ((shifted_t - residual) - expected_t).abs() < 1e-9,
            "a state perturbation must shift the residual by scale*dT: got {}, expected {expected_t}",
            shifted_t - residual
        );

        let delta_q_zone = 1.0;
        let shifted_zone = woodbury_zone_air_balance_residual_w(
            c_zone,
            dt_s,
            t_prev,
            t_next,
            exchange_w,
            b_zz,
            u[zone_col],
            q_zone + delta_q_zone,
            q_other_exchange,
        );
        let expected_zone = -scale * b_zz * delta_q_zone;
        assert!(
            expected_zone.abs() > 1e-3,
            "the zone perturbation must respond to b_zz: {expected_zone}"
        );
        assert!(
            ((shifted_zone - residual) - expected_zone).abs() < 1e-9,
            "a zone-column q perturbation must shift the residual by -scale*b_zz*dq: \
             got {}, expected {expected_zone}",
            shifted_zone - residual
        );

        let delta_q_surface = 1.0;
        let shifted_surface = woodbury_zone_air_balance_residual_w(
            c_zone,
            dt_s,
            t_prev,
            t_next,
            exchange_w,
            b_zz,
            u[zone_col],
            q_zone,
            q_other_exchange + b_row[surface_column] * delta_q_surface,
        );
        let expected_surface = -scale * b_row[surface_column] * delta_q_surface;
        assert!(
            expected_surface.abs() > 1e-3,
            "the surface perturbation must respond through the zone row: {expected_surface}"
        );
        assert!(
            ((shifted_surface - residual) - expected_surface).abs() < 1e-9,
            "a surface-column q perturbation must shift the residual by -scale*b_row*dq: \
             got {}, expected {expected_surface}",
            shifted_surface - residual
        );
    }

    #[test]
    fn failed_coupling_factorization_does_not_leave_stale_woodbury_cache_for_ideal_capacity() {
        let dt_s = 3600.0;
        let c_zone = 200_000.0;
        let ua = 100.0;
        let a_c = DMatrix::from_row_slice(1, 1, &[-ua / c_zone]);
        let b_c = DMatrix::from_row_slice(1, 2, &[ua / c_zone, 1.0 / c_zone]);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, dt_s, &mapping).unwrap();
        let b_zz = model.b_eff()[(0, 1)];

        let mut env = env_for_temp(20.0, 5.0);
        env.time_res = chrono::Duration::seconds(dt_s as i64);
        let scheduled_flow = 0.1;
        env.domains.schedule.payload_mut().push(scheduled_flow);
        let density = hares_physics::air_properties::moist_air_density_kg_m3(
            101_325.0,
            env.weather.outdoor_temp_c,
            env.weather.outdoor_humidity_ratio,
        );
        let h_forced = density * scheduled_flow * hares_physics::constants::CP_DRY_AIR_J_KG_K;
        // Choose the variant's declared baked conductance so that when
        // natural ventilation closes, the residual conductance `-1 / b_zz`
        // makes M = 1 + h_residual * b_zz == 0 (singular). When natural
        // ventilation is open, h_nv keeps M = h_nv * b_zz > 0 and valid.
        let g_singular_when_closed = h_forced + 1.0 / b_zz;

        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            c_zone_j_k: HashMap::from([(ZoneId(1), c_zone)]),
            ..Default::default()
        };
        let mut nv = NaturalVentilationConfig::from_window_area(2.0);
        nv.policy = NaturalVentilationPolicy::ForcedOpen {
            max_outdoor_humidity_ratio: None,
            min_outdoor_temp_c: None,
            max_outdoor_temp_c: None,
        };
        let mut config = ThermalSolverConfig::new(ZoneId(1));
        config.ventilation = MechanicalVentilationParams {
            flow_schedule_col: Some(0),
            flow_models: vec![VentilationFlowModel {
                flow_m3_s: scheduled_flow,
                forced_conductance_w_k: g_singular_when_closed,
                unrecovered_conductance_w_k: g_singular_when_closed,
                model: model.clone(),
            }],
            ..MechanicalVentilationParams::default()
        };
        config.natural_ventilation = vec![(ZoneId(1), nv)];

        let mut solver = ThermalSolver::new(model, wiring, config, dt_s, &env, 20.0).unwrap();
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };

        // Step 1: windows open -> valid Woodbury coupling, committed in last_coupling.
        solver.prepare_inputs(&ports, &env).unwrap();
        let mut out = DomainUpdate::empty(hares_types::THERMAL);
        solver.integrate(&ports, &env, &mut out).unwrap();
        assert!(
            !solver.snapshot_state().last_coupling.is_empty(),
            "step 1 must commit a nonempty column coupling"
        );
        let expected_capacity_w = solver.solve_ideal_capacity_for_target(ZoneId(1), 21.0);
        assert!(
            expected_capacity_w.is_finite() && expected_capacity_w.abs() > 10.0,
            "baseline ideal capacity must be finite and nonzero: {expected_capacity_w}"
        );

        // Step 2: closing windows triggers a singular coupling matrix inside
        // build_coupling, which invalidates WoodburyScratch and fails before
        // updating last_coupling.
        let closed_control = AirflowControl {
            close_windows_for_hvac: true,
            ..AirflowControl::default()
        };
        let err = solver
            .prepare_inputs_with_control(&ports, &env, closed_control)
            .expect_err("singular coupling matrix must fail prepare_inputs_with_control");
        assert!(
            err.to_string()
                .contains("woodbury coupling factorization failed"),
            "unexpected error: {err}"
        );

        // A subsequent ideal-capacity solve against the still-committed step 1
        // state and last_coupling must refactor and reproduce the baseline
        // capacity rather than accepting a stale cache key and degrading to 0 W.
        let recovered_capacity_w = solver.solve_ideal_capacity_for_target(ZoneId(1), 21.0);
        assert_eq!(
            recovered_capacity_w.to_bits(),
            expected_capacity_w.to_bits(),
            "ideal capacity after failed coupling build must recover the committed \
             coupling instead of degrading to 0 W: got {recovered_capacity_w}, \
             expected {expected_capacity_w}"
        );
    }

    #[test]
    fn failed_buoyancy_prepare_preserves_the_committed_capacity_inputs() {
        let base_model = discrete_floor_model();
        let alternate_model = StateSpaceModel::from_discrete(
            DMatrix::from_row_slice(2, 2, &[0.5, 0.0, 0.0, 1.0]),
            DMatrix::from_row_slice(2, 2, &[0.004, 0.0, 0.0, 0.0002]),
            DMatrix::from_row_slice(1, 2, &[1.0, 0.0]),
            DMatrix::zeros(1, 2),
        )
        .unwrap();
        let config = ThermalSolverConfig {
            infiltration: vec![(ZoneId(1), InfiltrationMethod::Ach { ach: 0.5 })],
            ventilation: MechanicalVentilationParams {
                flow_schedule_col: Some(0),
                flow_models: vec![
                    VentilationFlowModel {
                        flow_m3_s: 0.1,
                        forced_conductance_w_k: 1.0,
                        unrecovered_conductance_w_k: 1.0,
                        model: base_model.clone(),
                    },
                    VentilationFlowModel {
                        flow_m3_s: 0.2,
                        forced_conductance_w_k: 2.0,
                        unrecovered_conductance_w_k: 2.0,
                        model: alternate_model,
                    },
                ],
                ..MechanicalVentilationParams::default()
            },
            interior_solar_zones: vec![InteriorSolarZoneConfig {
                zone_id: ZoneId(1),
                surfaces: vec![InteriorSolarSurfaceInfo {
                    input_index: Some(1),
                    area_m2: 20.0,
                    solar_absorptance: 1.0,
                    radiation_frac: 1.0,
                    is_floor: true,
                    tilt_deg: 180.0,
                    azimuth_deg: 180.0,
                }],
            }],
            floor_buoyancy_surfaces: vec![discrete_floor_surface()],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let mut env = env_for_temp(24.0, 5.0);
        env.domains.schedule.payload_mut().push(0.1);
        let mut solver = ThermalSolver::new(
            base_model,
            discrete_floor_wiring(),
            config,
            60.0,
            &env,
            24.0,
        )
        .unwrap();
        solver.x = DVector::from_vec(vec![24.0, 30.0]);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator {
                zone: ZoneId(1),
                radiant_gain_w: 100.0,
                ..ThermalAccumulator::new(ZoneId(1))
            }],
            ..Default::default()
        };
        let mut out = DomainUpdate::empty(hares_types::THERMAL);
        solver.prepare_inputs(&ports, &env).unwrap();
        solver.integrate(&ports, &env, &mut out).unwrap();
        let expected_capacity_w = solver.solve_ideal_capacity_for_target(ZoneId(1), 26.0);
        assert!(expected_capacity_w.is_finite() && expected_capacity_w != 0.0);

        env.domains.schedule.payload_mut()[0] = 0.2;
        solver.config.floor_buoyancy_surfaces[0].temp_from_state = vec![(0, 10.0)];
        ports.thermal[0].radiant_gain_w = 5_000.0;
        solver
            .prepare_inputs(&ports, &env)
            .expect_err("the invalid buoyancy response must fail the prepare");

        solver.config.floor_buoyancy_surfaces[0] = discrete_floor_surface();
        let recovered_capacity_w = solver.solve_ideal_capacity_for_target(ZoneId(1), 26.0);
        assert_eq!(
            recovered_capacity_w.to_bits(),
            expected_capacity_w.to_bits(),
            "a failed prepare must leave the previous step's input vector, model variant, \
             and coupling committed for the next ideal-capacity solve: got \
             {recovered_capacity_w}, expected {expected_capacity_w}"
        );
    }

    /// `refresh_prepared_port_inputs` updates the floor-buoyancy pre-buoyancy
    /// background atomically, clears the stale late delta, and leaves the
    /// shared solve prefix to fill once on the next solve and reuse for the
    /// following target.
    #[test]
    fn refresh_prepared_port_inputs_updates_floor_buoyancy_background_and_reuses_solve_prefix() {
        let config = ThermalSolverConfig {
            floor_buoyancy_surfaces: vec![discrete_floor_surface()],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let env = env_for_temp(24.0, 24.0);
        let mut solver = ThermalSolver::new(
            discrete_floor_model(),
            discrete_floor_wiring(),
            config,
            60.0,
            &env,
            24.0,
        )
        .unwrap();
        solver.x = DVector::from_vec(vec![24.0, 20.0]);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut current_ports = ports.clone();
        current_ports.thermal[0].add(100.0, 0.0, 0.0, ThermalCategory::InternalGain);
        solver.prepare_inputs(&ports, &env).unwrap();
        let prepared_pre_u = solver.snapshot_state().floor_buoyancy_pre_u;
        solver.late_non_hvac_port_input_delta.fill(50.0);
        solver.shared_prefix_fills = 0;
        solver.solve_tail_calls = 0;

        assert!(
            solver
                .refresh_prepared_port_inputs(&current_ports, &env)
                .expect("the refresh returns"),
            "the floor-buoyancy refresh succeeds"
        );
        let refreshed = solver.snapshot_state();
        assert!(
            refreshed
                .late_non_hvac_port_input_delta
                .iter()
                .all(|&delta| delta == 0.0),
            "the refresh must clear the stale late delta"
        );
        assert_ne!(
            refreshed.floor_buoyancy_pre_u, prepared_pre_u,
            "the refresh must advance the pre-buoyancy background by the current gains"
        );
        let c1 = solver.solve_ideal_capacity_for_target(ZoneId(1), 23.5);
        let c2 = solver.solve_ideal_capacity_for_target(ZoneId(1), 24.5);
        assert!(c1.is_finite() && c2.is_finite());
        assert_eq!(
            solver.shared_prefix_fills, 1,
            "the first solve fills the new pre-buoyancy prefix once and the second reuses it"
        );
        assert_eq!(
            solver.solve_tail_calls, 2,
            "each target still runs its target-dependent tail"
        );
    }

    /// Two ideal-capacity solves in one prepared step with a refreshed
    /// background reuse the target-independent scalar-tail gain and
    /// single-surface floor-buoyancy response/fold coefficients, and the
    /// reused result is bitwise identical to clearing the caches and
    /// recomputing them.
    #[test]
    fn refreshed_ideal_solve_reuses_same_step_tail_and_floor_cache_bitwise() {
        let config = ThermalSolverConfig {
            floor_buoyancy_surfaces: vec![discrete_floor_surface()],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let env = env_for_temp(24.0, 24.0);
        let mut solver = ThermalSolver::new(
            discrete_floor_model(),
            discrete_floor_wiring(),
            config,
            60.0,
            &env,
            24.0,
        )
        .unwrap();
        solver.x = DVector::from_vec(vec![24.0, 20.0]);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        let mut current_ports = ports.clone();
        current_ports.thermal[0].add(100.0, 0.0, 0.0, ThermalCategory::InternalGain);
        solver.prepare_inputs(&ports, &env).unwrap();

        assert!(
            solver
                .refresh_prepared_port_inputs(&current_ports, &env)
                .expect("the refresh returns")
        );
        let first = solver.solve_ideal_capacity_for_target(ZoneId(1), 23.5);
        assert!(first.is_finite());

        current_ports.thermal[0].add(50.0, 0.0, 0.0, ThermalCategory::InternalGain);
        assert!(
            solver
                .refresh_prepared_port_inputs(&current_ports, &env)
                .expect("the refresh returns")
        );
        let gain_hits_before = solver.solve_scratch.gain_cache_hits();
        let response_misses_before = solver.floor_buoyancy_single_response_misses;
        let fold_misses_before = solver.floor_buoyancy_single_fold_misses;

        let reused = solver.solve_ideal_capacity_for_target(ZoneId(1), 23.5);
        assert_eq!(
            solver.solve_scratch.gain_cache_hits(),
            gain_hits_before + 1,
            "the second solve must reuse the cached scalar-tail gain"
        );
        assert_eq!(
            solver.floor_buoyancy_single_response_misses, response_misses_before,
            "the second solve must reuse the cached single-surface response"
        );
        assert_eq!(
            solver.floor_buoyancy_single_fold_misses, fold_misses_before,
            "the second solve must reuse the cached single-surface fold coefficients"
        );

        let mut reference = solver.clone();
        reference.shared_prefix_valid = false;
        reference.solve_scratch.invalidate_prefix();
        reference.invalidate_floor_buoyancy_solve_cache();
        let recomputed = reference.solve_ideal_capacity_for_target(ZoneId(1), 23.5);
        assert_eq!(
            reused.to_bits(),
            recomputed.to_bits(),
            "cached same-step reuse must be bitwise identical to recomputation: reused \
             {reused}, recomputed {recomputed}"
        );
    }

    /// The legacy pre-thermal refresh updates the prepared background to the
    /// current gains while retaining the previous thermal-stage late delta,
    /// returns false on a repeated unchanged refresh, and the clearing refresh
    /// still drops the retained delta.
    #[test]
    fn refresh_prepared_port_inputs_retaining_late_delta_keeps_it_across_recompute() {
        let config = ThermalSolverConfig {
            floor_buoyancy_surfaces: vec![discrete_floor_surface()],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let env = env_for_temp(24.0, 24.0);
        let mut solver = ThermalSolver::new(
            discrete_floor_model(),
            discrete_floor_wiring(),
            config,
            60.0,
            &env,
            24.0,
        )
        .unwrap();
        solver.x = DVector::from_vec(vec![24.0, 20.0]);
        let ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        solver.prepare_inputs(&ports, &env).unwrap();
        let prepared = solver.snapshot_state();
        solver.late_non_hvac_port_input_delta.fill(50.0);
        let mut current_ports = ports.clone();
        current_ports.thermal[0].add(100.0, 0.0, 0.0, ThermalCategory::InternalGain);

        assert!(
            solver
                .refresh_prepared_port_inputs_retaining_late_delta(&current_ports, &env)
                .expect("the refresh returns"),
            "changed pre-thermal ports must refresh the prepared background"
        );
        let refreshed = solver.snapshot_state();
        assert!(
            refreshed
                .late_non_hvac_port_input_delta
                .iter()
                .all(|&delta| delta == 50.0),
            "the retaining refresh must keep the previous thermal-stage late delta"
        );
        assert_ne!(
            refreshed.non_hvac_port_input_w, prepared.non_hvac_port_input_w,
            "the retaining refresh must publish the current non-HVAC port vector"
        );
        assert_ne!(
            refreshed.floor_buoyancy_pre_u, prepared.floor_buoyancy_pre_u,
            "the retaining refresh must advance the pre-buoyancy background by the current gains"
        );

        assert!(
            !solver
                .refresh_prepared_port_inputs_retaining_late_delta(&current_ports, &env)
                .expect("the refresh returns"),
            "an unchanged retained refresh must not re-solve"
        );
        assert_eq!(
            solver.snapshot_state(),
            refreshed,
            "the unchanged retaining refresh must preserve the retained delta and background"
        );

        assert!(
            solver
                .refresh_prepared_port_inputs(&current_ports, &env)
                .expect("the refresh returns"),
            "a nonzero retained late delta still triggers the clearing refresh"
        );
        assert!(
            solver
                .snapshot_state()
                .late_non_hvac_port_input_delta
                .iter()
                .all(|&delta| delta == 0.0),
            "the clearing refresh must drop the retained late delta"
        );
    }

    mod ideal_capacity;
}
