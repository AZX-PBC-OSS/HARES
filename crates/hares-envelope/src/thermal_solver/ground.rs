//! Solver-owned 2D Kiva ground domains and their two-way interface coupling.

use std::collections::HashMap;
use std::sync::Arc;

use hares_physics::kiva_2d::{
    FoundationFace, GroundDomain2D, HarmonicWeather, InitializationMode, PreparedAdvance,
    StepOutcome, WeatherHistory, WeatherHistoryInitialization,
};
use hares_types::{EnvironmentState, HaresError};
use nalgebra::{DMatrix, DVector, LU};

use super::ThermalSolver;
use super::config::{
    GroundDomainInitialization, GroundInterface, KivaGroundDomainConfig, StateSpaceWiring,
    ThermalSolverConfig, ThermalSolverError,
};
use super::snapshot::GroundDomainSnapshot;
use crate::boundary_rc::GroundDriver;
use crate::state_space::StateSpaceModel;

/// One interface's exact discrete-step integral weights for a single model
/// variant: `integral T_state(t) dt = state_weights * x_k + input_weights * u`.
#[derive(Debug, Clone)]
struct InterfaceIntegralWeights {
    state_weights: Vec<f64>,
    input_weights: Vec<f64>,
}

/// Prepared exact discrete-step interface integral weights for the base model
/// and every configured ventilation flow-model variant. Installed into a live
/// [`GroundSystem`] when scheduled-flow discretization changes, without
/// replacing the domains' committed soil state.
#[derive(Debug, Clone)]
pub(super) struct GroundVariantWeights {
    per_variant: Vec<Vec<InterfaceIntegralWeights>>,
}

/// Compute the per-model interface integral weights in base-then-variant
/// order at construction, the single exact-integral formula for every
/// scheduled-flow variant.
pub(super) fn compute_model_variant_interface_weights(
    base_model: &StateSpaceModel,
    variant_models: &[&StateSpaceModel],
    interfaces: &[GroundInterface],
    dt_s: f64,
) -> Result<GroundVariantWeights, ThermalSolverError> {
    let mut models: Vec<&StateSpaceModel> = Vec::with_capacity(1 + variant_models.len());
    models.push(base_model);
    models.extend(variant_models.iter().copied());
    let mut per_variant: Vec<Vec<InterfaceIntegralWeights>> = Vec::with_capacity(models.len());
    for model in &models {
        per_variant.push(compute_variant_interface_weights(model, interfaces, dt_s)?);
    }
    Ok(GroundVariantWeights { per_variant })
}

/// A Kiva interface coupled to a HARES exterior-face path.
#[derive(Debug, Clone)]
struct GroundInterfaceRuntime {
    domain: usize,
    driver_input_col: usize,
    state_index: usize,
    conductance_w_k: f64,
    flux_slot: usize,
    reconstruction: Option<super::config::GroundInterfaceReconstruction>,
    /// One row per active model variant: index 0 is the base model, index
    /// `i + 1` is `ventilation.flow_models[i]`.
    variant_weights: Vec<InterfaceIntegralWeights>,
}

/// Work counters for the Kiva ground path, compiled only for unit tests and
/// the `profiling` feature so the default release layout is unchanged.
#[cfg(any(test, feature = "profiling"))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct KivaGroundCounters {
    /// Per-domain ADI advances committed by a stepped step (one per domain per
    /// successful step; a failed step commits none).
    pub domain_advances: usize,
    /// Complete coupled Kiva driver temperature re-solves (each re-solves
    /// every registered driver through the shared coupled system).
    pub coupled_driver_refreshes: usize,
}

/// Immutable post-construction lookup and weight tables shared by clones of a
/// [`GroundSystem`]; only the domains and runtime buffers are per-instance.
#[derive(Debug, Clone)]
struct GroundSystemShared {
    initialization_modes: Vec<InitializationMode>,
    local_wind_factor: Vec<f64>,
    interfaces: Vec<GroundInterfaceRuntime>,
    domain_face_offsets: Vec<usize>,
    face_flux_conductances_w_k: Vec<f64>,
    /// Interface indices grouped by ground-face flux slot, built once so the
    /// coupled-temperature hot loop does not rescan every interface per driver.
    face_interface_members: Vec<Vec<usize>>,
    /// Input-column to coupled-driver lookup; `None` for ordinary inputs.
    kiva_driver_by_input_col: Vec<Option<usize>>,
    /// Dense membership mask of input columns whose contents can affect the
    /// coupled Kiva driver RHS or carry a Kiva driver output. A refresh is
    /// required whenever any of these columns changes.
    coupled_refresh_column_mask: Vec<bool>,
    /// Sorted input columns selected by `coupled_refresh_column_mask`, built
    /// once at construction so change checks scan only relevant columns.
    coupled_refresh_columns: Vec<usize>,
    kiva_drivers: Vec<GroundDriver>,
    /// Input columns of the Kiva drivers, parallel to `kiva_drivers`.
    kiva_driver_input_cols: Vec<usize>,
    coupled_inverse: nalgebra::DMatrix<f64>,
}

impl Default for GroundSystemShared {
    fn default() -> Self {
        Self {
            initialization_modes: Vec::new(),
            local_wind_factor: Vec::new(),
            interfaces: Vec::new(),
            domain_face_offsets: Vec::new(),
            face_flux_conductances_w_k: Vec::new(),
            face_interface_members: Vec::new(),
            kiva_driver_by_input_col: Vec::new(),
            coupled_refresh_column_mask: Vec::new(),
            coupled_refresh_columns: Vec::new(),
            kiva_drivers: Vec::new(),
            kiva_driver_input_cols: Vec::new(),
            coupled_inverse: DMatrix::zeros(0, 0),
        }
    }
}

impl Default for GroundSystem {
    fn default() -> Self {
        Self {
            domains: Vec::new(),
            shared: Arc::new(GroundSystemShared::default()),
            face_flux_w: Vec::new(),
            prepared_advances: Vec::new(),
            last_outcomes: Vec::new(),
            has_cross_surface_sources: false,
            coupled_temperatures_buf: Vec::new(),
            coupled_rhs_buf: Vec::new(),
            #[cfg(any(test, feature = "profiling"))]
            counters: KivaGroundCounters::default(),
        }
    }
}

/// Solver-owned Kiva ground runtime: domains, interface weights, preallocated
/// flux and prepared-step scratch, and the last step's per-domain outcome.
#[derive(Debug)]
pub(crate) struct GroundSystem {
    domains: Vec<GroundDomain2D>,
    /// Shared immutable tables; `Arc` clone instead of deep-copying them.
    shared: Arc<GroundSystemShared>,
    face_flux_w: Vec<f64>,
    prepared_advances: Vec<PreparedAdvance>,
    last_outcomes: Vec<StepOutcome>,
    has_cross_surface_sources: bool,
    coupled_temperatures_buf: Vec<f64>,
    coupled_rhs_buf: Vec<f64>,
    /// Work counters, compiled only for unit tests and the `profiling`
    /// feature so the default release layout is unchanged.
    #[cfg(any(test, feature = "profiling"))]
    counters: KivaGroundCounters,
}

impl Clone for GroundSystem {
    fn clone(&self) -> Self {
        Self {
            domains: self.domains.clone(),
            shared: Arc::clone(&self.shared),
            face_flux_w: self.face_flux_w.clone(),
            // Prepared tokens live only inside one synchronous advance and are
            // always committed or discarded before returning, so a clone starts
            // with no staged tokens rather than duplicating one-shot scratch.
            prepared_advances: Vec::new(),
            last_outcomes: self.last_outcomes.clone(),
            has_cross_surface_sources: self.has_cross_surface_sources,
            coupled_temperatures_buf: self.coupled_temperatures_buf.clone(),
            coupled_rhs_buf: self.coupled_rhs_buf.clone(),
            #[cfg(any(test, feature = "profiling"))]
            counters: self.counters,
        }
    }
}

impl GroundSystem {
    /// Construct and initialize all configured domains and interface weights.
    pub(crate) fn new(
        config: &ThermalSolverConfig,
        wiring: &StateSpaceWiring,
        domains: Vec<GroundDomain2D>,
        initialization_modes: Vec<InitializationMode>,
        base_model: &StateSpaceModel,
        variant_models: &[&StateSpaceModel],
        dt_s: f64,
    ) -> Result<Self, ThermalSolverError> {
        let n_states = base_model.state_dim();
        let n_inputs = base_model.input_dim();
        validate_ground_mapping(
            &config.ground_domains,
            &config.ground_interfaces,
            wiring,
            &domains,
            n_states,
            n_inputs,
        )?;

        let mut domain_face_offsets = Vec::with_capacity(domains.len());
        let mut face_flux_conductances_w_k = Vec::new();
        let mut total_faces = 0usize;
        for (domain_idx, domain) in domains.iter().enumerate() {
            domain_face_offsets.push(total_faces);
            total_faces += domain.face_count();
            let floor_conductance = domain
                .face_flux_conductance_w_k(FoundationFace::Floor)
                .map_err(|err| {
                    ThermalSolverError::Configuration(format!(
                        "ground domain {domain_idx}: floor face conductance failed: {err}"
                    ))
                })?;
            face_flux_conductances_w_k.push(floor_conductance);
            if domain.face_exists(FoundationFace::Wall) {
                let wall_conductance = domain
                    .face_flux_conductance_w_k(FoundationFace::Wall)
                    .map_err(|err| {
                        ThermalSolverError::Configuration(format!(
                            "ground domain {domain_idx}: wall face conductance failed: {err}"
                        ))
                    })?;
                face_flux_conductances_w_k.push(wall_conductance);
            }
        }

        let model_variant_weights = compute_model_variant_interface_weights(
            base_model,
            variant_models,
            &config.ground_interfaces,
            dt_s,
        )?;

        let mut interfaces = Vec::with_capacity(config.ground_interfaces.len());
        for (interface_idx, interface) in config.ground_interfaces.iter().enumerate() {
            let GroundDriver::KivaInterface { domain, face } = interface.driver else {
                return Err(ThermalSolverError::Configuration(format!(
                    "ground interface {interface_idx}: driver {:?} is not a KivaInterface driver",
                    interface.driver
                )));
            };
            let driver_key = interface.driver.key();
            let driver_pos = wiring
                .ground_drivers
                .iter()
                .position(|driver| driver.key() == driver_key)
                .ok_or_else(|| {
                    ThermalSolverError::Configuration(format!(
                        "ground interface {interface_idx}: driver {:?} has no ground input column",
                        interface.driver
                    ))
                })?;
            let driver_input_col = wiring.ground_temp_input_indices[driver_pos];
            let face_index = match face {
                FoundationFace::Floor => 0,
                FoundationFace::Wall => 1,
            };
            let flux_slot = domain_face_offsets[domain] + face_index;
            let variant_weights = model_variant_weights
                .per_variant
                .iter()
                .map(|weights| weights[interface_idx].clone())
                .collect();
            interfaces.push(GroundInterfaceRuntime {
                domain,
                driver_input_col,
                state_index: interface.state_index,
                conductance_w_k: interface.conductance_w_k,
                flux_slot,
                reconstruction: interface.reconstruction.clone(),
                variant_weights,
            });
        }

        let prepared_advances = Vec::with_capacity(domains.len());
        let local_wind_factor = config
            .ground_domains
            .iter()
            .map(|setup| setup.local_wind_factor)
            .collect();
        let kiva_drivers: Vec<GroundDriver> = wiring
            .ground_drivers
            .iter()
            .copied()
            .filter(|driver| matches!(driver, GroundDriver::KivaInterface { .. }))
            .collect();
        let mut face_interface_members = Vec::with_capacity(total_faces);
        face_interface_members.resize_with(total_faces, Vec::new);
        for (interface_idx, interface) in interfaces.iter().enumerate() {
            face_interface_members[interface.flux_slot].push(interface_idx);
        }
        let mut kiva_driver_by_input_col = vec![None; n_inputs];
        let mut kiva_driver_input_cols = Vec::with_capacity(kiva_drivers.len());
        for (kiva_idx, driver) in kiva_drivers.iter().enumerate() {
            let wiring_idx = wiring
                .ground_drivers
                .iter()
                .position(|candidate| candidate.key() == driver.key())
                .ok_or_else(|| {
                    ThermalSolverError::Configuration(format!(
                        "Kiva driver {driver:?} has no wiring registry entry"
                    ))
                })?;
            let input_col = wiring.ground_temp_input_indices[wiring_idx];
            kiva_driver_input_cols.push(input_col);
            kiva_driver_by_input_col[input_col] = Some(kiva_idx);
        }
        let mut coupled_refresh_column_mask = vec![false; n_inputs];
        for interface in &interfaces {
            if let Some(reconstruction) = &interface.reconstruction {
                for &(col, _) in &reconstruction.cross_sources {
                    coupled_refresh_column_mask[col] = true;
                }
                for &(col, _) in &reconstruction.temp_from_ext {
                    if kiva_driver_by_input_col
                        .get(col)
                        .copied()
                        .flatten()
                        .is_none()
                    {
                        coupled_refresh_column_mask[col] = true;
                    }
                }
            }
        }
        for &col in &kiva_driver_input_cols {
            coupled_refresh_column_mask[col] = true;
        }
        let coupled_refresh_columns: Vec<usize> = coupled_refresh_column_mask
            .iter()
            .enumerate()
            .filter_map(|(col, &used)| used.then_some(col))
            .collect();
        let coupled_inverse = build_coupled_driver_inverse(
            &kiva_driver_input_cols,
            &kiva_drivers,
            &interfaces,
            &domain_face_offsets,
            &face_flux_conductances_w_k,
        )?;
        let coupled_temperatures_buf = vec![0.0; kiva_drivers.len()];
        let coupled_rhs_buf = vec![0.0; kiva_drivers.len()];
        let has_cross_surface_sources = interfaces.iter().any(|interface| {
            interface
                .reconstruction
                .as_ref()
                .is_some_and(|reconstruction| !reconstruction.cross_sources.is_empty())
        });
        Ok(Self {
            last_outcomes: vec![
                StepOutcome {
                    net_boundary_energy_j: 0.0,
                };
                domains.len()
            ],
            domains,
            shared: Arc::new(GroundSystemShared {
                initialization_modes,
                local_wind_factor,
                interfaces,
                domain_face_offsets,
                face_flux_conductances_w_k,
                face_interface_members,
                kiva_driver_by_input_col,
                coupled_refresh_column_mask,
                coupled_refresh_columns,
                kiva_drivers,
                kiva_driver_input_cols,
                coupled_inverse,
            }),
            face_flux_w: vec![0.0; total_faces],
            prepared_advances,
            has_cross_surface_sources,
            coupled_temperatures_buf,
            coupled_rhs_buf,
            #[cfg(any(test, feature = "profiling"))]
            counters: KivaGroundCounters::default(),
        })
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.domains.is_empty()
    }

    pub(crate) fn domains(&self) -> &[GroundDomain2D] {
        &self.domains
    }

    pub(crate) fn domain(&self, index: usize) -> Option<&GroundDomain2D> {
        self.domains.get(index)
    }

    pub(crate) fn kiva_driver_index_for_input_col(&self, input_col: usize) -> Option<usize> {
        self.shared
            .kiva_driver_by_input_col
            .get(input_col)
            .copied()
            .flatten()
    }

    pub(crate) fn kiva_driver_count(&self) -> usize {
        self.shared.kiva_drivers.len()
    }

    pub(crate) fn has_cross_surface_sources(&self) -> bool {
        self.has_cross_surface_sources
    }

    /// Whether any input column or Kiva driver output column participates in
    /// the coupled driver refresh.
    pub(crate) fn has_coupled_refresh_columns(&self) -> bool {
        !self.shared.coupled_refresh_columns.is_empty()
    }

    pub(crate) fn coupled_refresh_uses_column(&self, input_col: usize) -> bool {
        self.shared
            .coupled_refresh_column_mask
            .get(input_col)
            .copied()
            .unwrap_or(false)
    }

    /// Whether any coupled refresh column differs bitwise between `current`
    /// and the environment-half `reference` vector captured by the prepare
    /// build (`env_u`, or the stored fresh environment vector on a non-capture
    /// path). The reference may predate a later prepare-phase refresh, so a
    /// change after that refresh is still detected against the environment
    /// half's vector.
    pub(crate) fn coupled_refresh_inputs_changed(
        &self,
        current: &DVector<f64>,
        reference: &DVector<f64>,
    ) -> bool {
        for &col in &self.shared.coupled_refresh_columns {
            let (Some(&now), Some(&before)) = (current.get(col), reference.get(col)) else {
                return true;
            };
            if now.to_bits() != before.to_bits() {
                return true;
            }
        }
        false
    }

    /// Add a late-arrival delta onto `background` and report whether any
    /// coupled refresh column changed bitwise or carries a non-finite value.
    pub(crate) fn apply_late_delta_tracking_coupled_refresh(
        &self,
        background: &mut DVector<f64>,
        delta: &DVector<f64>,
    ) -> bool {
        let mut changed = false;
        for (col, (value, &late)) in background.iter_mut().zip(delta.iter()).enumerate() {
            let before_bits = value.to_bits();
            *value += late;
            if self.coupled_refresh_uses_column(col)
                && (value.to_bits() != before_bits || !value.is_finite())
            {
                changed = true;
            }
        }
        changed
    }

    /// Whether applying the port change from `previous` to `current` on top
    /// of `background` changes any coupled refresh column. Bitwise changes,
    /// non-finite inputs, and non-finite background columns force a refresh
    /// so the coupled solve fails closed identically to an unconditional one.
    pub(crate) fn port_delta_changes_coupled_refresh(
        &self,
        current: &DVector<f64>,
        previous: &DVector<f64>,
        background: &DVector<f64>,
    ) -> bool {
        for &col in &self.shared.coupled_refresh_columns {
            let (Some(&new), Some(&old), Some(&base)) =
                (current.get(col), previous.get(col), background.get(col))
            else {
                return true;
            };
            if !new.is_finite() || !old.is_finite() || !base.is_finite() {
                return true;
            }
            let mut after = base;
            after += new - old;
            if after.to_bits() != base.to_bits() || !after.is_finite() {
                return true;
            }
        }
        false
    }

    /// Whether the interior-exchange projection changed any coupled refresh
    /// column bitwise, or produced a non-finite referenced value. Non-finite
    /// inputs force the solve so the coupled path fails closed identically to
    /// an unconditional refresh.
    pub(crate) fn interior_projection_changes_coupled_refresh(
        &self,
        projected: &DVector<f64>,
        pre_projection: &DVector<f64>,
    ) -> bool {
        for &col in &self.shared.coupled_refresh_columns {
            let (Some(&after), Some(&before)) = (projected.get(col), pre_projection.get(col))
            else {
                return true;
            };
            if !after.is_finite() || !before.is_finite() || after.to_bits() != before.to_bits() {
                return true;
            }
        }
        false
    }

    /// Accumulated Kiva ground work counters. Available only to unit tests
    /// and `profiling` builds; the default release layout carries no counters.
    #[cfg(any(test, feature = "profiling"))]
    pub(crate) fn kiva_ground_counters(&self) -> KivaGroundCounters {
        self.counters
    }

    /// Zero every Kiva ground work counter after construction and from the
    /// solver's assembly-time reference reset beside the ideal-capacity counters.
    #[cfg(any(test, feature = "profiling"))]
    pub(crate) fn reset_kiva_ground_counters(&mut self) {
        self.counters = KivaGroundCounters::default();
    }

    /// Re-solve the coupled Kiva driver temperatures from `state` and the
    /// complete `inputs` vector, then write them into the driver input
    /// columns. Writes only after the full solve and finiteness check succeed;
    /// committed caches and diagnostics are untouched and the hot path is
    /// allocation-free.
    pub(crate) fn refresh_coupled_driver_columns(
        &mut self,
        state: &DVector<f64>,
        inputs: &mut DVector<f64>,
        out: &mut [f64],
    ) -> Result<(), HaresError> {
        if out.len() != self.shared.kiva_driver_input_cols.len() {
            return Err(HaresError::Envelope(format!(
                "coupled temperature output length {} does not match Kiva driver count {}",
                out.len(),
                self.shared.kiva_driver_input_cols.len()
            )));
        }
        if let Some(&col) = self
            .shared
            .kiva_driver_input_cols
            .iter()
            .find(|&&col| col >= inputs.len())
        {
            return Err(HaresError::Envelope(format!(
                "Kiva ground driver input column {col} is out of range ({} inputs)",
                inputs.len()
            )));
        }
        self.coupled_temperatures(state, inputs, out)
            .map_err(|err| {
                HaresError::Envelope(format!("coupled Kiva interface solve failed: {err}"))
            })?;
        for (kiva_idx, &input_col) in self.shared.kiva_driver_input_cols.iter().enumerate() {
            inputs[input_col] = out[kiva_idx];
        }
        Ok(())
    }

    pub(crate) fn initialization_mode(&self, index: usize) -> Option<InitializationMode> {
        self.shared.initialization_modes.get(index).copied()
    }

    pub(crate) fn last_outcome(&self, index: usize) -> Option<StepOutcome> {
        self.last_outcomes.get(index).copied()
    }

    fn discard_prepared_advances(&mut self) {
        for (domain, prepared) in self
            .domains
            .iter_mut()
            .zip(self.prepared_advances.drain(..))
        {
            domain.discard_advance(prepared);
        }
    }

    /// Advance every domain by `dt_s` using the equal-and-opposite interface
    /// flux computed from the HARES step's exact integrated exterior-face
    /// exchange. `x_prev` is the pre-step HARES state and `u` is the held
    /// input vector the raw ZOH step advanced against. Column coupling
    /// corrections are separate end-of-step external exchanges, so the
    /// ground-face integral remains exact for the raw step in every supported
    /// coupling configuration.
    pub(crate) fn advance(
        &mut self,
        x_prev: &DVector<f64>,
        u: &DVector<f64>,
        dt_s: f64,
        env: &EnvironmentState,
        variant_index: usize,
    ) -> Result<(), HaresError> {
        self.face_flux_w.fill(0.0);
        for (interface_idx, interface) in self.shared.interfaces.iter().enumerate() {
            let weights = interface
                .variant_weights
                .get(variant_index)
                .ok_or_else(|| {
                    HaresError::Envelope(format!(
                        "ground interface {interface_idx}: no integral weights for model variant \
                     {variant_index}"
                    ))
                })?;
            let mut integral_temperature_s = 0.0;
            for (&weight, &state) in weights.state_weights.iter().zip(x_prev.iter()) {
                integral_temperature_s += weight * state;
            }
            for (&weight, &input) in weights.input_weights.iter().zip(u.iter()) {
                integral_temperature_s += weight * input;
            }
            let driver_temp_c = *u.get(interface.driver_input_col).ok_or_else(|| {
                HaresError::Envelope(format!(
                    "ground interface {interface_idx}: driver input column {} is out of \
                     range (u has {} entries)",
                    interface.driver_input_col,
                    u.len()
                ))
            })?;
            let interface_energy_j =
                interface.conductance_w_k * (integral_temperature_s - dt_s * driver_temp_c);
            let interface_flux_w = interface_energy_j / dt_s;
            if !interface_flux_w.is_finite() {
                return Err(HaresError::Envelope(format!(
                    "ground interface {interface_idx}: non-finite Kiva interface heat flow \
                     ({interface_flux_w} W) from state row {}",
                    interface.state_index
                )));
            }
            self.face_flux_w[interface.flux_slot] += interface_flux_w;
        }

        self.advance_domains(dt_s, env)
    }

    /// Advance every domain against the interface fluxes computed by
    /// [`Self::advance`], recording each outcome. Preparation validates every
    /// domain's staged face fluxes, `dt_s`, forcing, and grade boundaries
    /// before any domain's committed face boundaries, soil temperatures,
    /// pending interface temperatures, or outcome are mutated; the commit
    /// loop then runs infallibly so a failed step leaves every domain
    /// unchanged.
    fn advance_domains(&mut self, dt_s: f64, env: &EnvironmentState) -> Result<(), HaresError> {
        self.prepared_advances.clear();
        for domain_idx in 0..self.domains.len() {
            let offset = self.shared.domain_face_offsets[domain_idx];
            let floor_flux_w = self.face_flux_w[offset];
            let wall_flux_w = if self.domains[domain_idx].face_exists(FoundationFace::Wall) {
                Some(self.face_flux_w[offset + 1])
            } else {
                None
            };
            let forcing = hares_physics::kiva_2d::GradeForcing {
                outdoor_air_temp_c: env.weather.outdoor_temp_c,
                sky_temp_c: env.weather.sky_temp_c,
                global_horizontal_solar_w_m2: env.weather.ghi_w_m2,
                local_wind_speed_m_s: env.weather.wind_speed_m_s
                    * self.shared.local_wind_factor[domain_idx],
            };
            let prepared = match self.domains[domain_idx].prepare_advance(
                dt_s,
                Some(floor_flux_w),
                wall_flux_w,
                &forcing,
            ) {
                Ok(prepared) => prepared,
                Err(err) => {
                    self.discard_prepared_advances();
                    return Err(HaresError::Envelope(format!(
                        "ground domain {domain_idx}: Kiva ADI advance failed: {err}"
                    )));
                }
            };
            self.prepared_advances.push(prepared);
        }
        for ((domain, prepared), outcome) in self
            .domains
            .iter_mut()
            .zip(self.prepared_advances.drain(..))
            .zip(self.last_outcomes.iter_mut())
        {
            *outcome = domain.commit_advance(prepared);
            #[cfg(any(test, feature = "profiling"))]
            {
                self.counters.domain_advances += 1;
            }
        }
        Ok(())
    }

    pub(crate) fn snapshot_states(&self) -> Vec<GroundDomainSnapshot> {
        self.domains
            .iter()
            .enumerate()
            .map(|(domain_index, domain)| GroundDomainSnapshot {
                domain_index,
                faces: domain_faces(domain).to_vec(),
                state: domain.export_state(),
            })
            .collect()
    }

    /// Validate a snapshot's ground domain identity and state against this
    /// solver's construction-order domain and face mapping without mutating
    /// state.
    pub(crate) fn validate_snapshot_states(
        &self,
        states: &[GroundDomainSnapshot],
    ) -> Result<(), String> {
        if states.len() != self.domains.len() {
            return Err(format!(
                "ground_domains length: got {}, expected {}",
                states.len(),
                self.domains.len()
            ));
        }
        for (domain_idx, (domain, entry)) in self.domains.iter().zip(states).enumerate() {
            if entry.domain_index != domain_idx {
                return Err(format!(
                    "ground_domains[{domain_idx}]: domain_index {} does not match \
                     construction-order domain {domain_idx}",
                    entry.domain_index
                ));
            }
            let expected_faces = domain_faces(domain);
            if entry.faces.as_slice() != expected_faces {
                return Err(format!(
                    "ground_domains[{domain_idx}]: faces {:?} do not match this domain's \
                     construction face map {:?}",
                    entry.faces, expected_faces
                ));
            }
            domain
                .validate_state_slices(
                    &entry.state.cell_temperatures_c,
                    &entry.state.pending_interface_temperatures_c,
                )
                .map_err(|err| format!("ground_domains[{domain_idx}]: {err}"))?;
        }
        for (interface_idx, interface) in self.shared.interfaces.iter().enumerate() {
            let Some(domain) = self.domains.get(interface.domain) else {
                return Err(format!(
                    "ground interface {interface_idx}: driver references missing domain {}",
                    interface.domain
                ));
            };
            let offset = self.shared.domain_face_offsets[interface.domain];
            if interface.flux_slot < offset || interface.flux_slot >= offset + domain.face_count() {
                return Err(format!(
                    "ground interface {interface_idx}: flux slot {} does not match domain {} \
                     face map",
                    interface.flux_slot, interface.domain
                ));
            }
        }
        Ok(())
    }

    /// Reserve the per-step prepared-token capacity that cloning an empty
    /// `Vec` drops, so the first advance after a restore does not grow it.
    pub(crate) fn ensure_restore_scratch_capacities(&mut self) {
        if self.prepared_advances.capacity() < self.domains.len() {
            self.prepared_advances
                .reserve_exact(self.domains.len() - self.prepared_advances.len());
        }
    }

    /// Restore ground domain states from a snapshot already validated by
    /// [`Self::validate_snapshot_states`].
    ///
    /// The caller (`ThermalSolver::restore_state`) runs full snapshot
    /// validation, including [`Self::validate_snapshot_states`], before any
    /// mutation. This keeps the domain count guard so a direct internal
    /// mismatch cannot be silently truncated by `zip`, and each
    /// `restore_state_slices` still validates slice lengths and finiteness
    /// before mutating a domain.
    pub(crate) fn restore_snapshot_states(
        &mut self,
        states: &[GroundDomainSnapshot],
    ) -> Result<(), String> {
        if states.len() != self.domains.len() {
            return Err(format!(
                "ground_domains length: got {}, expected {}",
                states.len(),
                self.domains.len()
            ));
        }
        for (domain_idx, (domain, entry)) in self.domains.iter_mut().zip(states.iter()).enumerate()
        {
            domain
                .restore_state_slices(
                    &entry.state.cell_temperatures_c,
                    &entry.state.pending_interface_temperatures_c,
                )
                .map_err(|err| format!("ground_domains[{domain_idx}]: {err}"))?;
        }
        self.last_outcomes.fill(StepOutcome {
            net_boundary_energy_j: 0.0,
        });
        Ok(())
    }

    /// Start-of-step interface temperature for a Kiva driver [deg C].
    ///
    /// The foundation face is a massless node between the HARES exterior-face
    /// paths and the Kiva soil face. The coupled temperature solves the full
    /// Schur-reconstructed surface system, including the ground column's own
    /// weight and any other Kiva ground columns in the same radiation star.
    pub(crate) fn coupled_interface_temperature(
        &mut self,
        domain: usize,
        face: FoundationFace,
        state: &DVector<f64>,
        inputs: &DVector<f64>,
    ) -> Result<f64, String> {
        let driver = GroundDriver::kiva_interface(domain, face);
        let driver_idx = self
            .shared
            .kiva_drivers
            .iter()
            .position(|candidate| candidate.key() == driver.key())
            .ok_or_else(|| format!("ground driver {driver:?} is not registered"))?;
        let mut out = std::mem::take(&mut self.coupled_temperatures_buf);
        let result = self.coupled_temperatures(state, inputs, &mut out);
        self.coupled_temperatures_buf = out;
        result?;
        Ok(self.coupled_temperatures_buf[driver_idx])
    }

    pub(crate) fn coupled_temperatures(
        &mut self,
        state: &DVector<f64>,
        inputs: &DVector<f64>,
        out: &mut [f64],
    ) -> Result<(), String> {
        if out.len() != self.shared.kiva_drivers.len() {
            return Err(format!(
                "coupled temperature output length {} does not match Kiva driver count {}",
                out.len(),
                self.shared.kiva_drivers.len()
            ));
        }
        let mut rhs = std::mem::take(&mut self.coupled_rhs_buf);
        rhs.fill(0.0);
        let result = (|| -> Result<(), String> {
            for (driver_idx, driver) in self.shared.kiva_drivers.iter().enumerate() {
                let GroundDriver::KivaInterface { domain, face } = *driver else {
                    continue;
                };
                let domain_ref = self
                    .domains
                    .get(domain)
                    .ok_or_else(|| format!("ground driver references missing domain {domain}"))?;
                let soil_temp_c = domain_ref
                    .face_cell_temperature_c(face)
                    .map_err(|err| format!("ground domain {domain} face {face:?}: {err}"))?;
                let face_index = match face {
                    FoundationFace::Floor => 0,
                    FoundationFace::Wall => 1,
                };
                let face_slot = self.shared.domain_face_offsets[domain] + face_index;
                let soil_conductance_w_k = *self
                    .shared
                    .face_flux_conductances_w_k
                    .get(face_slot)
                    .ok_or_else(|| {
                    format!(
                        "ground domain {domain} face {face:?}: missing precomputed soil conductance"
                    )
                })?;
                let mut driver_rhs = soil_conductance_w_k * soil_temp_c;
                let members = self
                    .shared
                    .face_interface_members
                    .get(face_slot)
                    .ok_or_else(|| {
                        format!("ground domain {domain} face {face:?}: missing interface members")
                    })?;
                for &interface_idx in members {
                    let interface = &self.shared.interfaces[interface_idx];
                    let base = if let Some(reconstruction) = &interface.reconstruction {
                        let mut base = 0.0;
                        for &(row, weight) in &reconstruction.temp_from_state {
                            let value = *state.get(row).ok_or_else(|| {
                                format!(
                                    "ground interface: reconstruction state row {row} is out of range ({} states)",
                                    state.len()
                                )
                            })?;
                            base += weight * value;
                        }
                        for &(col, weight) in &reconstruction.temp_from_ext {
                            // Kiva columns are the unknowns in the coupled solve;
                            // every other environmental input is already known.
                            let is_kiva_col = self
                                .shared
                                .kiva_driver_by_input_col
                                .get(col)
                                .copied()
                                .flatten()
                                .is_some();
                            if !is_kiva_col {
                                let value = *inputs.get(col).ok_or_else(|| {
                                    format!(
                                        "ground interface: reconstruction input column {col} is out of range ({} inputs)",
                                        inputs.len()
                                    )
                                })?;
                                base += weight * value;
                            }
                        }
                        for &(col, weight) in &reconstruction.cross_sources {
                            let value = *inputs.get(col).ok_or_else(|| {
                                format!(
                                    "ground interface: cross-source input column {col} is out of range ({} inputs)",
                                    inputs.len()
                                )
                            })?;
                            base += weight * value;
                        }
                        base
                    } else {
                        *state.get(interface.state_index).ok_or_else(|| {
                            format!(
                                "ground interface: state row {} is out of range ({} states)",
                                interface.state_index,
                                state.len()
                            )
                        })?
                    };
                    driver_rhs += interface.conductance_w_k * base;
                }
                rhs[driver_idx] = driver_rhs;
            }
            for (row, value) in out.iter_mut().enumerate() {
                let mut temperature = 0.0;
                for (col, rhs_value) in rhs.iter().enumerate() {
                    temperature += self.shared.coupled_inverse[(row, col)] * rhs_value;
                }
                if !temperature.is_finite() {
                    return Err(format!(
                        "coupled Kiva interface temperature at driver {row} is non-finite ({temperature})"
                    ));
                }
                *value = temperature;
            }
            Ok(())
        })();
        self.coupled_rhs_buf = rhs;
        result?;
        #[cfg(any(test, feature = "profiling"))]
        if !self.shared.kiva_drivers.is_empty() {
            self.counters.coupled_driver_refreshes += 1;
        }
        Ok(())
    }
}

/// Precompute the constant linear system for the coupled Kiva driving
/// temperatures. Each row is one Kiva driver; the right-hand side is rebuilt
/// from the current HARES state and non-Kiva inputs each step.
fn build_coupled_driver_inverse(
    kiva_driver_input_cols: &[usize],
    kiva_drivers: &[GroundDriver],
    interfaces: &[GroundInterfaceRuntime],
    domain_face_offsets: &[usize],
    face_flux_conductances_w_k: &[f64],
) -> Result<DMatrix<f64>, ThermalSolverError> {
    let n = kiva_drivers.len();
    if n == 0 {
        return Ok(DMatrix::zeros(0, 0));
    }
    let driver_index_by_input_col: HashMap<usize, usize> = kiva_driver_input_cols
        .iter()
        .enumerate()
        .map(|(kiva_idx, &input_col)| (input_col, kiva_idx))
        .collect();
    let mut matrix = DMatrix::zeros(n, n);
    for (driver_idx, driver) in kiva_drivers.iter().enumerate() {
        let GroundDriver::KivaInterface { domain, face } = *driver else {
            continue;
        };
        let face_index = match face {
            FoundationFace::Floor => 0,
            FoundationFace::Wall => 1,
        };
        let flux_slot = domain_face_offsets[domain] + face_index;
        matrix[(driver_idx, driver_idx)] += face_flux_conductances_w_k[flux_slot];
        for interface in interfaces
            .iter()
            .filter(|interface| interface.domain == domain && interface.flux_slot == flux_slot)
        {
            let conductance = interface.conductance_w_k;
            matrix[(driver_idx, driver_idx)] += conductance;
            if let Some(reconstruction) = &interface.reconstruction {
                for &(col, weight) in &reconstruction.temp_from_ext {
                    if let Some(&other_idx) = driver_index_by_input_col.get(&col) {
                        matrix[(driver_idx, other_idx)] -= conductance * weight;
                    }
                }
            }
        }
    }
    matrix.try_inverse().ok_or_else(|| {
        ThermalSolverError::Configuration(
            "Kiva coupled interface temperature matrix is singular".to_string(),
        )
    })
}

fn domain_faces(domain: &GroundDomain2D) -> &'static [FoundationFace] {
    const FLOOR: [FoundationFace; 1] = [FoundationFace::Floor];
    const FLOOR_AND_WALL: [FoundationFace; 2] = [FoundationFace::Floor, FoundationFace::Wall];
    if domain.face_exists(FoundationFace::Wall) {
        &FLOOR_AND_WALL
    } else {
        &FLOOR
    }
}

/// Build and initialize all configured domains. Uses the full annual weather
/// history when supplied and annual, otherwise the explicitly approximate
/// harmonic profile with a warning naming the domain.
pub(crate) fn build_ground_domains(
    configs: &[KivaGroundDomainConfig],
    env: &EnvironmentState,
    indoor_temp_c: f64,
) -> Result<(Vec<GroundDomain2D>, Vec<InitializationMode>), ThermalSolverError> {
    let mut domains = Vec::with_capacity(configs.len());
    let mut modes = Vec::with_capacity(configs.len());
    for (index, setup) in configs.iter().enumerate() {
        let mut domain = GroundDomain2D::new(&setup.domain).map_err(|err| {
            ThermalSolverError::Configuration(format!("ground domain {index}: {err}"))
        })?;
        let report = match &setup.initialization {
            GroundDomainInitialization::WeatherHistory {
                days,
                start_day_of_year,
            } => {
                let history = WeatherHistory { days };
                if history.is_annual() {
                    let options = WeatherHistoryInitialization {
                        start_day_of_year: *start_day_of_year,
                        indoor_temperature_c: indoor_temp_c,
                        floor_surface_resistance_m2_k_w: setup.floor_surface_resistance_m2_k_w,
                        wall_surface_resistance_m2_k_w: setup.wall_surface_resistance_m2_k_w,
                    };
                    domain
                        .initialize_from_weather_history(&history, options)
                        .map_err(|err| {
                            ThermalSolverError::Configuration(format!(
                                "ground domain {index}: weather-history initialization failed \
                             (start day {start_day_of_year}, {} daily samples): {err}",
                                days.len()
                            ))
                        })?
                } else {
                    tracing::warn!(
                        ground_domain = index,
                        days = days.len(),
                        "non-annual ground weather history; using the explicitly approximate \
                         harmonic initialization fallback"
                    );
                    let harmonic = HarmonicWeather {
                        mean_ground_temp_c: env.weather.ground_t_mean_c,
                        amplitude_c: env.weather.ground_t_amplitude_c,
                        phase_day: env.weather.ground_phase_day,
                        day_of_year: env.weather.day_of_year,
                    };
                    domain
                        .initialize_approximate_harmonic(&harmonic)
                        .map_err(|err| {
                            ThermalSolverError::Configuration(format!(
                                "ground domain {index}: approximate harmonic initialization \
                                 failed: {err}"
                            ))
                        })?
                }
            }
            GroundDomainInitialization::ApproximateHarmonic(harmonic) => domain
                .initialize_approximate_harmonic(harmonic)
                .map_err(|err| {
                    ThermalSolverError::Configuration(format!(
                        "ground domain {index}: approximate harmonic initialization failed: {err}"
                    ))
                })?,
        };
        modes.push(report.mode);
        domains.push(domain);
    }
    Ok((domains, modes))
}

/// Validate Kiva ground driver/interface wiring and domain/face mapping.
pub(crate) fn validate_ground_mapping(
    configs: &[KivaGroundDomainConfig],
    interfaces: &[GroundInterface],
    wiring: &StateSpaceWiring,
    domains: &[GroundDomain2D],
    n_states: usize,
    n_inputs: usize,
) -> Result<(), ThermalSolverError> {
    if configs.len() != domains.len() {
        return Err(ThermalSolverError::Configuration(format!(
            "ground domain setup count {} != built domain count {}",
            configs.len(),
            domains.len()
        )));
    }
    if wiring.ground_temp_input_indices.len() != wiring.ground_drivers.len() {
        return Err(ThermalSolverError::Configuration(format!(
            "ground input wiring is not parallel: {} indices vs {} drivers",
            wiring.ground_temp_input_indices.len(),
            wiring.ground_drivers.len()
        )));
    }
    let mut mapped_drivers = Vec::with_capacity(interfaces.len());
    for (idx, interface) in interfaces.iter().enumerate() {
        let GroundDriver::KivaInterface { domain, face } = interface.driver else {
            return Err(ThermalSolverError::Configuration(format!(
                "ground interface {idx}: driver {:?} is not a KivaInterface driver",
                interface.driver
            )));
        };
        let Some(domain_ref) = domains.get(domain) else {
            return Err(ThermalSolverError::Configuration(format!(
                "ground interface {idx}: driver domain {domain} is out of range ({} domains)",
                domains.len()
            )));
        };
        if !domain_ref.face_exists(face) {
            return Err(ThermalSolverError::Configuration(format!(
                "ground interface {idx}: ground domain {domain} has no {face:?} face"
            )));
        }
        if interface.state_index >= n_states {
            return Err(ThermalSolverError::Configuration(format!(
                "ground interface {idx}: state_index {} out of range (model has {n_states} states)",
                interface.state_index
            )));
        }
        if !interface.conductance_w_k.is_finite() || interface.conductance_w_k <= 0.0 {
            return Err(ThermalSolverError::Configuration(format!(
                "ground interface {idx}: conductance_w_k must be finite and positive, got {}",
                interface.conductance_w_k
            )));
        }
        let matches_driver = wiring
            .ground_drivers
            .iter()
            .any(|driver| driver.key() == interface.driver.key());
        if !matches_driver {
            return Err(ThermalSolverError::Configuration(format!(
                "ground interface {idx}: driver {:?} has no matching ground input column",
                interface.driver
            )));
        }
        mapped_drivers.push(interface.driver.key());
    }
    for (col_idx, driver) in wiring.ground_drivers.iter().enumerate() {
        if let GroundDriver::KivaInterface { domain, face } = driver {
            let Some(domain_ref) = domains.get(*domain) else {
                return Err(ThermalSolverError::Configuration(format!(
                    "ground input column {col_idx}: Kiva driver domain {domain} is out of range \
                     ({} domains)",
                    domains.len()
                )));
            };
            if !domain_ref.face_exists(*face) {
                return Err(ThermalSolverError::Configuration(format!(
                    "ground input column {col_idx}: ground domain {domain} has no {face:?} face"
                )));
            }
            if !mapped_drivers.contains(&driver.key()) {
                return Err(ThermalSolverError::Configuration(format!(
                    "ground input column {col_idx}: Kiva driver {:?} has no GroundInterface \
                     coupling; the domain would be driven one-way with no HARES flux",
                    driver
                )));
            }
        } else if let GroundDriver::LegacyKusuda { .. } = driver {
            // Legacy drivers are computed from the Kusuda-Achenbach model.
        }
    }
    for (col_idx, &input_col) in wiring.ground_temp_input_indices.iter().enumerate() {
        if input_col >= n_inputs {
            return Err(ThermalSolverError::Configuration(format!(
                "ground input column {input_col} for driver {:?} is out of range \
                 (model has {n_inputs} inputs)",
                wiring.ground_drivers[col_idx]
            )));
        }
    }
    Ok(())
}

fn compute_variant_interface_weights(
    model: &StateSpaceModel,
    interfaces: &[GroundInterface],
    dt_s: f64,
) -> Result<Vec<InterfaceIntegralWeights>, ThermalSolverError> {
    if interfaces.is_empty() {
        return Ok(Vec::new());
    }
    let Some(a_c) = model.a_c() else {
        return Err(ThermalSolverError::Configuration(
            "KivaInterface ground domains require a continuous-time state-space model to \
             compute exact interface energy exchange"
                .to_string(),
        ));
    };
    let Some(b_c) = model.b_c() else {
        return Err(ThermalSolverError::Configuration(
            "KivaInterface ground domains require continuous-time B_c matrix".to_string(),
        ));
    };
    let n = a_c.nrows();
    let m = b_c.ncols();
    let a_d = model.n_mat();
    let b_d = model.b_eff();
    if a_d.nrows() != n || a_d.ncols() != n || b_d.nrows() != n || b_d.ncols() != m {
        return Err(ThermalSolverError::Configuration(
            "state-space dimensions are inconsistent for Kiva ground interface weights".to_string(),
        ));
    }
    let a_transpose = a_c.transpose();
    let lu_t: LU<f64, nalgebra::Dyn, nalgebra::Dyn> = a_transpose.lu();
    let mut solved_rows: HashMap<usize, DVector<f64>> = HashMap::new();
    let mut out = Vec::with_capacity(interfaces.len());
    for (idx, interface) in interfaces.iter().enumerate() {
        if let Some(reconstruction) = &interface.reconstruction {
            // A floating StarMesh surface is not a single state row. Integrate
            // its Schur reconstruction so the soil receives the whole ground
            // edge flux, including the radiation-star's share.
            let mut state_weights = vec![0.0; n];
            let mut input_weights = vec![0.0; m];
            for &(state_index, weight) in &reconstruction.temp_from_state {
                let direct = direct_interface_integral_weights(
                    model,
                    idx,
                    state_index,
                    dt_s,
                    &lu_t,
                    &mut solved_rows,
                )?;
                for (target, source) in state_weights.iter_mut().zip(direct.state_weights) {
                    *target += weight * source;
                }
                for (target, source) in input_weights.iter_mut().zip(direct.input_weights) {
                    *target += weight * source;
                }
            }
            for &(col, weight) in reconstruction
                .temp_from_ext
                .iter()
                .chain(&reconstruction.cross_sources)
            {
                if col >= m {
                    return Err(ThermalSolverError::Configuration(format!(
                        "ground interface {idx}: reconstruction input column {col} out of range \
                         for model with {m} inputs"
                    )));
                }
                input_weights[col] += dt_s * weight;
            }
            if state_weights.iter().any(|v| !v.is_finite())
                || input_weights.iter().any(|v| !v.is_finite())
            {
                return Err(ThermalSolverError::Configuration(format!(
                    "ground interface {idx}: non-finite reconstructed interface integral weights"
                )));
            }
            out.push(InterfaceIntegralWeights {
                state_weights,
                input_weights,
            });
        } else {
            out.push(direct_interface_integral_weights(
                model,
                idx,
                interface.state_index,
                dt_s,
                &lu_t,
                &mut solved_rows,
            )?);
        }
    }
    Ok(out)
}

/// Exact discrete-step integral weights for one state row's temperature.
fn direct_interface_integral_weights(
    model: &StateSpaceModel,
    interface_idx: usize,
    state_index: usize,
    dt_s: f64,
    lu_t: &LU<f64, nalgebra::Dyn, nalgebra::Dyn>,
    solved_rows: &mut HashMap<usize, DVector<f64>>,
) -> Result<InterfaceIntegralWeights, ThermalSolverError> {
    let Some(a_c) = model.a_c() else {
        return Err(ThermalSolverError::Configuration(
            "KivaInterface ground domains require a continuous-time state-space model".to_string(),
        ));
    };
    let Some(b_c) = model.b_c() else {
        return Err(ThermalSolverError::Configuration(
            "KivaInterface ground domains require continuous-time B_c matrix".to_string(),
        ));
    };
    let n = a_c.nrows();
    let m = b_c.ncols();
    if state_index >= n {
        return Err(ThermalSolverError::Configuration(format!(
            "ground interface {interface_idx}: state_index {state_index} out of range for weight \
             computation (model has {n} states)"
        )));
    }
    let a_d = model.n_mat();
    let b_d = model.b_eff();
    let y = if let Some(y) = solved_rows.get(&state_index) {
        y.clone()
    } else {
        let mut rhs = DVector::<f64>::zeros(n);
        rhs[state_index] = 1.0;
        let y = lu_t.solve(&rhs).ok_or_else(|| {
            ThermalSolverError::Configuration(format!(
                "ground interface {interface_idx}: continuous A_c is singular; cannot compute exact \
                 interface energy integral"
            ))
        })?;
        if y.iter().any(|value| !value.is_finite()) {
            return Err(ThermalSolverError::Configuration(format!(
                "ground interface {interface_idx}: continuous A_c solve produced non-finite weights"
            )));
        }
        solved_rows.insert(state_index, y.clone());
        y
    };
    let mut state_weights = vec![0.0; n];
    for (j, weight) in state_weights.iter_mut().enumerate() {
        let mut sum = 0.0;
        for i in 0..n {
            let delta = if i == j { 1.0 } else { 0.0 };
            sum += y[i] * (a_d[(i, j)] - delta);
        }
        *weight = sum;
    }
    let mut input_weights = vec![0.0; m];
    for (j, weight) in input_weights.iter_mut().enumerate() {
        let mut sum = 0.0;
        for i in 0..n {
            sum += y[i] * (b_d[(i, j)] - dt_s * b_c[(i, j)]);
        }
        *weight = sum;
    }
    if state_weights.iter().any(|v| !v.is_finite()) || input_weights.iter().any(|v| !v.is_finite())
    {
        return Err(ThermalSolverError::Configuration(format!(
            "ground interface {interface_idx}: non-finite interface integral weights"
        )));
    }
    Ok(InterfaceIntegralWeights {
        state_weights,
        input_weights,
    })
}

impl ThermalSolver {
    /// Read-only access to a solver-owned Kiva ground domain.
    #[must_use]
    pub fn ground_domain(&self, index: usize) -> Option<&GroundDomain2D> {
        self.ground_system.domain(index)
    }

    /// Initialization mode used for a solver-owned Kiva ground domain.
    #[must_use]
    pub fn ground_domain_initialization_mode(&self, index: usize) -> Option<InitializationMode> {
        self.ground_system.initialization_mode(index)
    }

    /// Last committed ADI step outcome for a solver-owned Kiva ground domain.
    #[must_use]
    pub fn last_ground_domain_outcome(&self, index: usize) -> Option<StepOutcome> {
        self.ground_system.last_outcome(index)
    }
}

/// Helper used by tests and construction: resolve one ground driver's
/// temperature from domains and weather, failing on a missing Kiva mapping.
pub(crate) fn resolve_ground_driver_temperature(
    driver: GroundDriver,
    env: &EnvironmentState,
    soil_diffusivity_m2_per_day: f64,
    domains: &[GroundDomain2D],
) -> Result<f64, ThermalSolverError> {
    match driver {
        GroundDriver::LegacyKusuda { depth_m } => Ok(hares_physics::ground::kusuda_achenbach_temp(
            depth_m,
            env.weather.day_of_year,
            env.weather.ground_t_mean_c,
            env.weather.ground_t_amplitude_c,
            env.weather.ground_phase_day,
            soil_diffusivity_m2_per_day,
        )),
        GroundDriver::KivaInterface { domain, face } => {
            let domain_ref = domains.get(domain).ok_or_else(|| {
                ThermalSolverError::Configuration(format!(
                    "ground driver references missing domain {domain}"
                ))
            })?;
            domain_ref.face_temperature_c(face).map_err(|err| {
                ThermalSolverError::Configuration(format!(
                    "ground domain {domain} face {face:?}: {err}"
                ))
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thermal_solver::config::GroundInterfaceReconstruction;
    use chrono::{FixedOffset, TimeZone};
    use hares_physics::kiva_2d::{DailyWeather, GroundDomain2DConfig, SlabEdgeInsulation};
    use hares_types::{GridState, WeatherState, ZoneState};

    #[test]
    fn reconstructed_weights_reject_an_out_of_range_model_input() {
        let model = StateSpaceModel::from_continuous(
            &DMatrix::from_row_slice(1, 1, &[-1.0]),
            &DMatrix::from_row_slice(1, 1, &[1.0]),
            60.0,
            &crate::state_space::OutputMapping {
                output_count: 1,
                node_to_output: vec![(0, 0, 1.0)],
                input_to_output: Vec::new(),
            },
        )
        .expect("one-input continuous model");
        let interface = GroundInterface {
            driver: GroundDriver::kiva_interface(0, FoundationFace::Floor),
            state_index: 0,
            conductance_w_k: 1.0,
            reconstruction: Some(GroundInterfaceReconstruction {
                temp_from_state: vec![(0, 1.0)],
                temp_from_ext: vec![(1, 0.5)],
                cross_sources: Vec::new(),
            }),
        };
        let error = compute_variant_interface_weights(&model, &[interface], 60.0)
            .expect_err("an out-of-range reconstruction column must fail closed");
        assert!(
            error.to_string().contains("input column 1"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn coupled_temperatures_solve_multiple_kiva_drivers() {
        let first_driver = GroundDriver::kiva_interface(0, FoundationFace::Floor);
        let second_driver = GroundDriver::kiva_interface(1, FoundationFace::Floor);
        let reconstruction = || GroundInterfaceReconstruction {
            temp_from_state: vec![(0, 0.5)],
            temp_from_ext: vec![(1, 0.25), (2, 0.25)],
            cross_sources: Vec::new(),
        };
        let interfaces = vec![
            GroundInterfaceRuntime {
                domain: 0,
                driver_input_col: 1,
                state_index: 0,
                conductance_w_k: 2.0,
                flux_slot: 0,
                reconstruction: Some(reconstruction()),
                variant_weights: Vec::new(),
            },
            GroundInterfaceRuntime {
                domain: 1,
                driver_input_col: 2,
                state_index: 0,
                conductance_w_k: 3.0,
                flux_slot: 1,
                reconstruction: Some(reconstruction()),
                variant_weights: Vec::new(),
            },
        ];
        let inverse = build_coupled_driver_inverse(
            &[1, 2],
            &[first_driver, second_driver],
            &interfaces,
            &[0, 1],
            &[20.0, 30.0],
        )
        .expect("the two-driver system is invertible");
        let mut system = GroundSystem {
            domains: vec![
                GroundDomain2D::new(&GroundDomain2DConfig::new(48.0, 28.0, 0.0, 1.5, 0.05, 10.0))
                    .expect("first domain"),
                GroundDomain2D::new(&GroundDomain2DConfig::new(48.0, 28.0, 0.0, 1.5, 0.05, 20.0))
                    .expect("second domain"),
            ],
            shared: Arc::new(GroundSystemShared {
                interfaces,
                domain_face_offsets: vec![0, 1],
                face_flux_conductances_w_k: vec![20.0, 30.0],
                face_interface_members: vec![vec![0], vec![1]],
                kiva_driver_by_input_col: vec![None, Some(0), Some(1)],
                kiva_drivers: vec![first_driver, second_driver],
                coupled_inverse: inverse,
                ..Default::default()
            }),
            coupled_temperatures_buf: vec![0.0; 2],
            coupled_rhs_buf: vec![0.0; 2],
            ..Default::default()
        };
        let state = DVector::from_vec(vec![10.0]);
        let inputs = DVector::from_vec(vec![0.0, 5.0, 7.0]);
        let mut actual = vec![0.0; 2];
        system
            .coupled_temperatures(&state, &inputs, &mut actual)
            .expect("coupled temperatures solve");

        let expected = DMatrix::from_row_slice(2, 2, &[21.5, -0.5, -0.75, 32.25])
            .try_inverse()
            .expect("expected matrix is invertible")
            * DVector::from_vec(vec![210.0, 615.0]);
        assert!(
            (actual[0] - expected[0]).abs() < 1e-9,
            "{actual:?} != {expected:?}"
        );
        assert!(
            (actual[1] - expected[1]).abs() < 1e-9,
            "{actual:?} != {expected:?}"
        );
    }

    #[test]
    fn coupled_refresh_filtering_masks_columns_and_fails_closed() {
        let shared = GroundSystemShared {
            coupled_refresh_column_mask: vec![false, true, false, true],
            coupled_refresh_columns: vec![1, 3],
            ..GroundSystemShared::default()
        };
        let system = GroundSystem {
            shared: Arc::new(shared),
            ..GroundSystem::default()
        };
        assert!(!system.coupled_refresh_uses_column(0));
        assert!(system.coupled_refresh_uses_column(1));
        assert!(system.coupled_refresh_uses_column(3));
        assert!(
            !system.coupled_refresh_uses_column(9),
            "a missing mask entry must report false rather than panicking"
        );

        let reference = DVector::from_vec(vec![1.0, 2.0, 3.0, 4.0]);
        let same = DVector::from_vec(vec![9.0, 2.0, 9.0, 4.0]);
        let drifted = DVector::from_vec(vec![1.0, 2.0, 3.0, 4.5]);
        assert!(!system.coupled_refresh_inputs_changed(&same, &reference));
        assert!(system.coupled_refresh_inputs_changed(&drifted, &reference));
        assert!(
            system.coupled_refresh_inputs_changed(&DVector::from_vec(vec![1.0, 2.0]), &reference),
            "a current vector missing a refresh column must fail closed"
        );
        assert!(
            system.coupled_refresh_inputs_changed(&reference, &DVector::from_vec(vec![1.0])),
            "a reference vector missing a refresh column must fail closed"
        );

        let background = DVector::from_vec(vec![10.0, 20.0, 30.0, 40.0]);
        let previous = background.clone();
        let mut current = background.clone();
        assert!(!system.port_delta_changes_coupled_refresh(&current, &previous, &background));
        current[1] += 0.5;
        assert!(system.port_delta_changes_coupled_refresh(&current, &previous, &background));
        let mut non_finite_current = background.clone();
        non_finite_current[3] = f64::NAN;
        assert!(
            system.port_delta_changes_coupled_refresh(&non_finite_current, &previous, &background),
            "a non-finite referenced current value must fail closed"
        );
        let mut non_finite_background = background.clone();
        non_finite_background[1] = f64::INFINITY;
        assert!(
            system.port_delta_changes_coupled_refresh(&previous, &previous, &non_finite_background),
            "a non-finite referenced background value must fail closed"
        );
        assert!(
            system.port_delta_changes_coupled_refresh(
                &DVector::from_vec(vec![1.0]),
                &previous,
                &background
            ),
            "a short current vector must fail closed"
        );
        assert!(
            system.port_delta_changes_coupled_refresh(
                &previous,
                &DVector::from_vec(vec![1.0]),
                &background
            ),
            "a short previous vector must fail closed"
        );
        assert!(
            system.port_delta_changes_coupled_refresh(
                &previous,
                &previous,
                &DVector::from_vec(vec![1.0])
            ),
            "a short background vector must fail closed"
        );

        let mut late_background = DVector::from_vec(vec![0.0, 0.0, 0.0, 0.0]);
        let unreferenced_delta = DVector::from_vec(vec![2.0, 0.0, 3.0, 0.0]);
        assert!(
            !system.apply_late_delta_tracking_coupled_refresh(
                &mut late_background,
                &unreferenced_delta
            ),
            "an unreferenced late delta must not request a refresh"
        );
        let referenced_delta = DVector::from_vec(vec![0.0, 1.0, 0.0, 0.0]);
        assert!(
            system
                .apply_late_delta_tracking_coupled_refresh(&mut late_background, &referenced_delta),
            "a referenced late delta must request a refresh"
        );
        let non_finite_delta = DVector::from_vec(vec![0.0, 0.0, 0.0, f64::NAN]);
        assert!(
            system
                .apply_late_delta_tracking_coupled_refresh(&mut late_background, &non_finite_delta),
            "a non-finite late delta on a referenced column must fail closed"
        );
    }

    #[test]
    fn coupled_driver_refresh_fails_closed_on_missing_and_out_of_range_inputs() {
        let driver = GroundDriver::kiva_interface(0, FoundationFace::Floor);
        let make_system = |reconstruction: Option<GroundInterfaceReconstruction>| {
            let interfaces = vec![GroundInterfaceRuntime {
                domain: 0,
                driver_input_col: 1,
                state_index: 0,
                conductance_w_k: 2.0,
                flux_slot: 0,
                reconstruction,
                variant_weights: Vec::new(),
            }];
            let inverse = build_coupled_driver_inverse(&[1], &[driver], &interfaces, &[0], &[20.0])
                .expect("single-driver coupled system is invertible");
            GroundSystem {
                domains: vec![
                    GroundDomain2D::new(&GroundDomain2DConfig::new(
                        48.0, 28.0, 0.0, 1.5, 0.05, 10.0,
                    ))
                    .expect("domain"),
                ],
                shared: Arc::new(GroundSystemShared {
                    interfaces,
                    domain_face_offsets: vec![0],
                    face_flux_conductances_w_k: vec![20.0],
                    face_interface_members: vec![vec![0]],
                    kiva_driver_by_input_col: vec![None, Some(0)],
                    kiva_drivers: vec![driver],
                    kiva_driver_input_cols: vec![1],
                    coupled_inverse: inverse,
                    ..GroundSystemShared::default()
                }),
                coupled_temperatures_buf: vec![0.0; 1],
                coupled_rhs_buf: vec![0.0; 1],
                ..GroundSystem::default()
            }
        };
        let state = DVector::from_vec(vec![20.0]);
        let inputs = DVector::from_vec(vec![0.0, 0.0]);
        let mut out = [0.0; 1];

        let mut system = make_system(None);
        let err = system
            .coupled_temperatures(&state, &inputs, &mut [])
            .expect_err("a mismatched output length must fail closed");
        assert!(err.contains("output length"), "{err}");
        let err = system
            .refresh_coupled_driver_columns(&state, &mut DVector::from_vec(vec![0.0]), &mut out)
            .expect_err("an out-of-range driver input column must fail closed");
        assert!(err.to_string().contains("out of range"), "{err}");
        let mut refreshed_inputs = inputs.clone();
        system
            .refresh_coupled_driver_columns(&state, &mut refreshed_inputs, &mut out)
            .expect("the valid coupled refresh succeeds");

        let mut system = make_system(Some(GroundInterfaceReconstruction {
            temp_from_state: vec![(5, 1.0)],
            temp_from_ext: Vec::new(),
            cross_sources: Vec::new(),
        }));
        let err = system
            .coupled_temperatures(&state, &inputs, &mut out)
            .expect_err("an out-of-range state row must fail closed");
        assert!(err.contains("state row 5"), "{err}");

        let mut system = make_system(Some(GroundInterfaceReconstruction {
            temp_from_state: vec![(0, 1.0)],
            temp_from_ext: vec![(7, 0.5)],
            cross_sources: Vec::new(),
        }));
        let err = system
            .coupled_temperatures(&state, &inputs, &mut out)
            .expect_err("an out-of-range temp_from_ext column must fail closed");
        assert!(err.contains("input column 7"), "{err}");

        let mut system = make_system(Some(GroundInterfaceReconstruction {
            temp_from_state: vec![(0, 1.0)],
            temp_from_ext: Vec::new(),
            cross_sources: vec![(7, 0.5)],
        }));
        let err = system
            .coupled_temperatures(&state, &inputs, &mut out)
            .expect_err("an out-of-range cross-source column must fail closed");
        assert!(err.contains("input column 7"), "{err}");

        let mut system = make_system(None);
        system.domains.clear();
        let err = system
            .coupled_temperatures(&state, &inputs, &mut out)
            .expect_err("a missing driver domain must fail closed");
        assert!(err.contains("missing domain 0"), "{err}");
    }

    fn weather_history_config() -> GroundDomain2DConfig {
        let mut config = GroundDomain2DConfig::new(48.0, 28.0, 2.0, 1.5, 0.05, 0.0);
        config.insulation.vertical_edge_insulation = Some(SlabEdgeInsulation {
            extent_m: 0.6,
            r_m2_k_w: 1.2,
        });
        config
    }

    fn annual_weather_days() -> Vec<DailyWeather> {
        (0..365)
            .map(|day| DailyWeather {
                outdoor_air_temp_c: 10.0 + (day % 7) as f64 * 0.5,
                sky_temp_c: 4.0,
                local_wind_speed_m_s: 2.0,
            })
            .collect()
    }

    fn test_environment_state() -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: hares_types::ZoneId(1),
                temperature_c: 20.0,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: 10.0,
                outdoor_humidity_ratio: 0.004,
                outdoor_wet_bulb_c: 8.0,
                outdoor_enthalpy_j_kg: 20_000.0,
                wind_speed_m_s: 2.0,
                wind_dir_deg: 180.0,
                ground_temp_c: 10.0,
                sky_temp_c: 5.0,
                pressure_kpa: 101.325,
                solar_irradiance: Vec::new(),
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
            domains: hares_types::DomainSlots::default(),
            schedule_row: None,
            unavailable_periods: hares_types::UnavailablePeriodState::default(),
            equipment_telemetry: std::collections::HashMap::new(),
            equipment_core: std::collections::HashMap::new(),
            current_time: FixedOffset::east_opt(0)
                .expect("UTC offset")
                .with_ymd_and_hms(2026, 1, 15, 12, 0, 0)
                .single()
                .expect("valid timestamp"),
            dst_offset_secs: 0,
            time_res: chrono::Duration::seconds(300),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    #[test]
    fn build_ground_domains_selects_weather_history_and_approximate_harmonic_modes() {
        let env = test_environment_state();
        let config = weather_history_config();
        let days = annual_weather_days();
        let setup = KivaGroundDomainConfig {
            domain: config,
            initialization: GroundDomainInitialization::WeatherHistory {
                days: days.clone(),
                start_day_of_year: 1.0,
            },
            floor_surface_resistance_m2_k_w: 0.17,
            wall_surface_resistance_m2_k_w: 0.17,
            local_wind_factor: 1.0,
        };
        let (domains, modes) = build_ground_domains(std::slice::from_ref(&setup), &env, 20.0)
            .expect("annual weather-history initialization");
        assert_eq!(modes, vec![InitializationMode::WeatherHistory]);
        assert_eq!(domains.len(), 1);

        let non_annual = KivaGroundDomainConfig {
            initialization: GroundDomainInitialization::WeatherHistory {
                days: days[..30].to_vec(),
                start_day_of_year: 1.0,
            },
            ..setup
        };
        let (_harmonic, modes) =
            build_ground_domains(&[non_annual], &env, 20.0).expect("non-annual fallback");
        assert_eq!(modes, vec![InitializationMode::ApproximateHarmonic]);
    }
}
