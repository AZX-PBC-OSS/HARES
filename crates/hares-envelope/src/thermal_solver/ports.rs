//! Port-to-input-vector aggregation for the thermal solver.
//!
//! Reads equipment thermal contributions from [`PortSlots`] and writes the
//! per-zone sensible and radiant gains into the state-space input vector.

use hares_types::PortSlots;
use nalgebra::DVector;

use super::ThermalSolver;

const HVAC_CATEGORIES: [hares_types::ThermalCategory; 4] = [
    hares_types::ThermalCategory::HvacHeating,
    hares_types::ThermalCategory::HvacCooling,
    hares_types::ThermalCategory::HvacDehumidification,
    hares_types::ThermalCategory::ResidualIdealHvac,
];

/// The port accumulator's non-HVAC sensible and radiant gains, using the same
/// category subtraction for prepare, refresh, and their change detector.
pub(super) fn non_hvac_sensible_radiant(thermal: &hares_types::ThermalAccumulator) -> (f64, f64) {
    let hvac_sensible: f64 = HVAC_CATEGORIES
        .iter()
        .map(|&category| thermal.sensible_for_category(category))
        .sum();
    let hvac_radiant: f64 = HVAC_CATEGORIES
        .iter()
        .map(|&category| thermal.radiant_for_category(category))
        .sum();
    (
        thermal.sensible_gain_w - hvac_sensible,
        (thermal.radiant_gain_w - hvac_radiant).max(0.0),
    )
}

impl ThermalSolver {
    /// Accumulates per-zone convective sensible heat gains from equipment ports
    /// into the input vector at the corresponding zone sensible input indices.
    ///
    /// The wiring check this loop used to run per step (each thermal zone has
    /// a sensible input index) moved to [`ThermalSolver::new`] as an
    /// unconditional construction error.
    pub(super) fn apply_port_convective_inputs(&self, u: &mut DVector<f64>, ports: &PortSlots) {
        for thermal in &ports.thermal {
            if let Some(&(_, _, idx)) = self
                .zone_coupling_indices
                .iter()
                .find(|(z, _, _)| *z == thermal.zone)
            {
                if idx < u.len() {
                    u[idx] += thermal.sensible_gain_w;
                }
            } else if let Some(&idx) = self.wiring.zone_sensible_input_indices.get(&thermal.zone) {
                if idx < u.len() {
                    u[idx] += thermal.sensible_gain_w;
                }
            } else {
                #[cfg(feature = "observe")]
                tracing::warn!(
                    zone = %thermal.zone,
                    sensible_w = thermal.sensible_gain_w,
                    "thermal contribution dropped: zone has no sensible input index in solver wiring"
                );
            }
        }
    }

    /// Distributes radiant sensible gains to interior surface nodes using
    /// thermal-absorptance-weighted area fractions (E+ Eng.Ref "Zone Internal
    /// Gains" TMULT method). Opaque surfaces: radiant × radiation_frac →
    /// surface node, radiant × (1-radiation_frac) → zone air. Window surfaces
    /// have `solar_absorptance = 0.0` set at construction (solver_builder.rs),
    /// so their weight is zero and all their portion flows to zone air.
    /// Kirchhoff's law: thermal absorptance ≈ emissivity for opaque surfaces
    /// in the LW band.
    ///
    /// Uses `interior_lwr_zones` surfaces when available (ScriptF mode),
    /// falls back to `interior_solar_zones` surfaces (StarMesh mode).
    /// Distributes radiant gains from all zones (not only the configured
    /// indoor zone). Equipment in non-indoor zones (basement, garage, attic)
    /// must have its radiant fraction delivered to the host zone's surfaces
    /// and air node, matching the zone-scoped distribution semantics of
    /// `apply_port_convective_inputs`.
    ///
    /// Per-entry distribution is correct because TMULT weighting is linear:
    /// distributing each entry's radiant gain independently and accumulating
    /// via `+=` into the surface and air-node inputs produces the same result
    /// as summing per-zone first.  This avoids a per-timestep `Vec` allocation
    /// for zone aggregation.
    ///
    /// EnergyPlus Eng. Ref. "Inside Heat Balance": *"The radiative part is
    /// then distributed over the surfaces within the zone in some prescribed
    /// manner."*  ASHRAE HoF 2021 Ch. 18 §2 confirms that both convective and
    /// radiant fractions of internal gains belong to the zone where the
    /// equipment resides.
    pub(super) fn apply_port_radiant_inputs(&mut self, u: &mut DVector<f64>, ports: &PortSlots) {
        for thermal in &ports.thermal {
            self.apply_port_radiant_gain(u, thermal.zone, thermal.radiant_gain_w);
        }
    }

    /// Distributes one zone's radiant port gain to its interior surfaces and
    /// air node. Shared by the full port pass and the non-HVAC port-only
    /// vector the ideal-capacity solve estimates late surface gains from.
    fn apply_port_radiant_gain(
        &mut self,
        u: &mut DVector<f64>,
        zone_id: hares_types::ZoneId,
        radiant_w: f64,
    ) {
        if radiant_w <= 0.0 {
            return;
        }
        let zone_air_idx = self
            .zone_coupling_indices
            .iter()
            .find(|(z, _, _)| *z == zone_id)
            .map(|&(_, _, idx)| idx)
            .or_else(|| {
                self.wiring
                    .zone_sensible_input_indices
                    .get(&zone_id)
                    .copied()
            });

        // Prefer interior_lwr_zones (ScriptF mode, has full surface info
        // with emissivity and driving_temp), fall back to
        // interior_solar_zones (StarMesh mode, has area/absorptance/
        // radiation_frac).
        if let Some(zone_cfg) = self
            .config
            .interior_lwr_zones
            .iter()
            .find(|z| z.zone_id == zone_id)
        {
            distribute_radiant_lwr_surfaces(
                u,
                radiant_w,
                zone_air_idx,
                &zone_cfg.surfaces,
                &mut self.radiant_weights_buf,
            );
            return;
        }

        if let Some(zone_cfg) = self
            .config
            .interior_solar_zones
            .iter()
            .find(|z| z.zone_id == zone_id)
        {
            distribute_radiant_solar_surfaces(
                u,
                radiant_w,
                zone_air_idx,
                &zone_cfg.surfaces,
                &mut self.radiant_weights_buf,
            );
            return;
        }

        // No surface info for this zone: dump all radiant gain to zone air.
        if let Some(idx) = zone_air_idx
            && idx < u.len()
        {
            u[idx] += radiant_w;
        }
    }
}

impl ThermalSolver {
    /// Distributes short-wave internal gains (the visible part of lighting)
    /// over each zone's interior surfaces through the transmitted-solar
    /// path, as diffuse: the pool joins the zone's diffuse distribution
    /// where the zone's windows take their EnergyPlus shares (the
    /// transmittance-weighted share of the lights' short-wave leaves back
    /// out through the glazing, the absorptance-weighted share splits by
    /// the window's inward-flowing fraction; `HeatBalanceSurfaceManager.cc`
    /// pools the lights' visible gain with the transmitted diffuse solar,
    /// `:3693`, and scales both by the same `solVMULT`, `:3749-3753`). The
    /// rest: area × inside solar absorptance, normalised, to the surfaces,
    /// the remainder to zone air. A zone with no interior surface list
    /// takes the gain at its air node. `is_winter` selects the season's
    /// window optics for the windows' shares.
    ///
    /// Returns `(injected_w, glazing_out_w)`. `injected_w` is the watts
    /// actually added to `u`; `glazing_out_w` is the watts the distribution
    /// legitimately lost back out through the zone's glazing (the windows'
    /// transmittance-weighted share, which never enters `u`). A port whose
    /// injection failed (no sensible-input index and no distribution)
    /// contributes to neither: the drop is not a glazing loss, so the
    /// reconciliation's exact pin keeps it in the unexplained residual.
    pub(super) fn apply_port_shortwave_inputs(
        &mut self,
        u: &mut DVector<f64>,
        ports: &PortSlots,
        is_winter: bool,
    ) -> (f64, f64) {
        let mut injected_w = 0.0;
        let mut glazing_out_w = 0.0;
        for thermal in &ports.thermal {
            let shortwave_w = thermal.shortwave_gain_w;
            if shortwave_w <= 0.0 {
                continue;
            }
            let distributed = self.distribute_transmitted_solar(
                u,
                thermal.zone,
                is_winter,
                0.0,
                shortwave_w,
                0.0,
                0.0,
            );
            match distributed {
                Some((injected, glazing_out)) => {
                    injected_w += injected;
                    glazing_out_w += glazing_out;
                }
                None => {
                    if let Some(&idx) = self.wiring.zone_sensible_input_indices.get(&thermal.zone)
                        && idx < u.len()
                    {
                        u[idx] += shortwave_w;
                        injected_w += shortwave_w;
                    }
                    // A joule whose injection failed (no sensible-input
                    // index for the port's zone) is NOT counted as
                    // injected and is NOT a glazing loss: the account
                    // carries only what happened, so the reconciliation's
                    // exact pin (meters minus receipt == the explained
                    // gap) goes red on the dropped joule instead of
                    // letting it hide inside the glazing back-out.
                }
            }
        }
        (injected_w, glazing_out_w)
    }
}

impl ThermalSolver {
    /// Applies the full thermal-port passes to `u` and, in the same traversal,
    /// builds the non-HVAC port-only input vector `non_hvac_u`. Every add per
    /// vector follows the same arithmetic order as the separate passes.
    #[inline(never)]
    pub(super) fn apply_port_inputs_and_non_hvac(
        &mut self,
        u: &mut DVector<f64>,
        non_hvac_u: &mut DVector<f64>,
        ports: &PortSlots,
        is_winter: bool,
    ) {
        if ports.thermal.is_empty() {
            return;
        }
        for thermal in &ports.thermal {
            let idx = self
                .zone_coupling_indices
                .iter()
                .find(|(z, _, _)| *z == thermal.zone)
                .map(|&(_, _, idx)| idx)
                .or_else(|| {
                    self.wiring
                        .zone_sensible_input_indices
                        .get(&thermal.zone)
                        .copied()
                });
            if let Some(idx) = idx
                && idx < u.len()
            {
                u[idx] += thermal.sensible_gain_w;
                non_hvac_u[idx] += non_hvac_sensible_radiant(thermal).0;
            } else {
                #[cfg(feature = "observe")]
                tracing::warn!(
                    zone = %thermal.zone,
                    sensible_w = thermal.sensible_gain_w,
                    "thermal contribution dropped: zone has no sensible input index in solver wiring"
                );
            }
        }
        for thermal in &ports.thermal {
            let full_w = thermal.radiant_gain_w;
            let non_hvac_w = non_hvac_sensible_radiant(thermal).1;
            self.apply_port_radiant_pair(u, non_hvac_u, thermal.zone, full_w, non_hvac_w);
        }
        self.apply_port_shortwave_inputs_pair(u, non_hvac_u, ports, is_winter);
    }

    fn apply_port_radiant_pair(
        &mut self,
        u_full: &mut DVector<f64>,
        u_non_hvac: &mut DVector<f64>,
        zone_id: hares_types::ZoneId,
        full_w: f64,
        non_hvac_w: f64,
    ) {
        let full_active = full_w > 0.0;
        let non_hvac_active = non_hvac_w > 0.0;
        if !full_active && !non_hvac_active {
            return;
        }
        let zone_air_idx = self
            .zone_coupling_indices
            .iter()
            .find(|(z, _, _)| *z == zone_id)
            .map(|&(_, _, idx)| idx)
            .or_else(|| {
                self.wiring
                    .zone_sensible_input_indices
                    .get(&zone_id)
                    .copied()
            });

        if let Some(zone_cfg) = self
            .config
            .interior_lwr_zones
            .iter()
            .find(|z| z.zone_id == zone_id)
        {
            self.radiant_weights_buf.clear();
            self.radiant_weights_buf
                .resize(zone_cfg.surfaces.len(), 0.0);
            let mut total_weight = 0.0;
            for (i, s) in zone_cfg.surfaces.iter().enumerate() {
                let w = if s.driving_temp.is_none() {
                    s.area_m2 * s.emissivity
                } else {
                    0.0
                };
                self.radiant_weights_buf[i] = w;
                total_weight += w;
            }
            let mut air_full = 0.0;
            let mut air_non_hvac = 0.0;
            let same_gain =
                full_active && non_hvac_active && full_w.to_bits() == non_hvac_w.to_bits();
            if total_weight > 0.0 {
                for (s, &w) in zone_cfg
                    .surfaces
                    .iter()
                    .zip(self.radiant_weights_buf.iter())
                {
                    if w > 0.0 {
                        if same_gain {
                            let q = full_w * w / total_weight;
                            if s.input_index < u_full.len() {
                                let contribution = q * s.radiation_frac;
                                u_full[s.input_index] += contribution;
                                if s.input_index < u_non_hvac.len() {
                                    u_non_hvac[s.input_index] += contribution;
                                }
                            }
                            let air = q * (1.0 - s.radiation_frac);
                            air_full += air;
                            air_non_hvac += air;
                        } else {
                            if full_active {
                                let q = full_w * w / total_weight;
                                if s.input_index < u_full.len() {
                                    u_full[s.input_index] += q * s.radiation_frac;
                                }
                                air_full += q * (1.0 - s.radiation_frac);
                            }
                            if non_hvac_active {
                                let q = non_hvac_w * w / total_weight;
                                if s.input_index < u_non_hvac.len() {
                                    u_non_hvac[s.input_index] += q * s.radiation_frac;
                                }
                                air_non_hvac += q * (1.0 - s.radiation_frac);
                            }
                        }
                    }
                }
            } else {
                if full_active {
                    air_full = full_w;
                }
                if non_hvac_active {
                    air_non_hvac = non_hvac_w;
                }
            }
            if let Some(idx) = zone_air_idx {
                if full_active && idx < u_full.len() {
                    u_full[idx] += air_full;
                }
                if non_hvac_active && idx < u_non_hvac.len() {
                    u_non_hvac[idx] += air_non_hvac;
                }
            }
            return;
        }

        if let Some(zone_cfg) = self
            .config
            .interior_solar_zones
            .iter()
            .find(|z| z.zone_id == zone_id)
        {
            self.radiant_weights_buf.clear();
            self.radiant_weights_buf
                .resize(zone_cfg.surfaces.len(), 0.0);
            let mut total_weight = 0.0;
            for (i, s) in zone_cfg.surfaces.iter().enumerate() {
                let w = if s.input_index.is_some() {
                    s.area_m2 * s.solar_absorptance
                } else {
                    0.0
                };
                self.radiant_weights_buf[i] = w;
                total_weight += w;
            }
            let mut air_full = 0.0;
            let mut air_non_hvac = 0.0;
            let same_gain =
                full_active && non_hvac_active && full_w.to_bits() == non_hvac_w.to_bits();
            if total_weight > 0.0 {
                for (s, &w) in zone_cfg
                    .surfaces
                    .iter()
                    .zip(self.radiant_weights_buf.iter())
                {
                    if w > 0.0 && s.input_index.is_some() {
                        if same_gain {
                            let q = full_w * w / total_weight;
                            let contribution = q * s.radiation_frac;
                            if let Some(idx) = s.input_index {
                                if idx < u_full.len() {
                                    u_full[idx] += contribution;
                                }
                                if idx < u_non_hvac.len() {
                                    u_non_hvac[idx] += contribution;
                                }
                            }
                            let air = q * (1.0 - s.radiation_frac);
                            air_full += air;
                            air_non_hvac += air;
                        } else {
                            if full_active {
                                let q = full_w * w / total_weight;
                                if let Some(idx) = s.input_index
                                    && idx < u_full.len()
                                {
                                    u_full[idx] += q * s.radiation_frac;
                                }
                                air_full += q * (1.0 - s.radiation_frac);
                            }
                            if non_hvac_active {
                                let q = non_hvac_w * w / total_weight;
                                if let Some(idx) = s.input_index
                                    && idx < u_non_hvac.len()
                                {
                                    u_non_hvac[idx] += q * s.radiation_frac;
                                }
                                air_non_hvac += q * (1.0 - s.radiation_frac);
                            }
                        }
                    }
                }
            } else {
                if full_active {
                    air_full = full_w;
                }
                if non_hvac_active {
                    air_non_hvac = non_hvac_w;
                }
            }
            if let Some(idx) = zone_air_idx {
                if full_active && idx < u_full.len() {
                    u_full[idx] += air_full;
                }
                if non_hvac_active && idx < u_non_hvac.len() {
                    u_non_hvac[idx] += air_non_hvac;
                }
            }
            return;
        }

        if let Some(idx) = zone_air_idx {
            if full_active && idx < u_full.len() {
                u_full[idx] += full_w;
            }
            if non_hvac_active && idx < u_non_hvac.len() {
                u_non_hvac[idx] += non_hvac_w;
            }
        }
    }

    fn apply_port_shortwave_inputs_pair(
        &mut self,
        u_full: &mut DVector<f64>,
        u_non_hvac: &mut DVector<f64>,
        ports: &PortSlots,
        is_winter: bool,
    ) -> (f64, f64) {
        let mut injected_w = 0.0;
        let mut glazing_out_w = 0.0;
        for thermal in &ports.thermal {
            let shortwave_w = thermal.shortwave_gain_w;
            if shortwave_w <= 0.0 {
                continue;
            }
            let distributed = self.distribute_transmitted_solar_pair(
                u_full,
                u_non_hvac,
                thermal.zone,
                is_winter,
                0.0,
                shortwave_w,
                0.0,
                0.0,
            );
            match distributed {
                Some((injected, glazing_out)) => {
                    injected_w += injected;
                    glazing_out_w += glazing_out;
                }
                None => {
                    if let Some(&idx) = self.wiring.zone_sensible_input_indices.get(&thermal.zone)
                        && idx < u_full.len()
                    {
                        u_full[idx] += shortwave_w;
                        if idx < u_non_hvac.len() {
                            u_non_hvac[idx] += shortwave_w;
                        }
                        injected_w += shortwave_w;
                    }
                }
            }
        }
        (injected_w, glazing_out_w)
    }
}

/// Distribute radiant gains using InteriorSurfaceInfo (ScriptF/LWR path).
fn distribute_radiant_lwr_surfaces(
    u: &mut DVector<f64>,
    total_radiant_w: f64,
    zone_air_idx: Option<usize>,
    surfaces: &[super::config::InteriorSurfaceInfo],
    buf: &mut Vec<f64>,
) {
    buf.clear();
    buf.resize(surfaces.len(), 0.0);

    let mut total_weight = 0.0;
    for (i, s) in surfaces.iter().enumerate() {
        let w = if s.driving_temp.is_none() {
            s.area_m2 * s.emissivity
        } else {
            0.0
        };
        buf[i] = w;
        total_weight += w;
    }

    let mut air_from_radiant = 0.0;
    if total_weight > 0.0 {
        for (s, &w) in surfaces.iter().zip(buf.iter()) {
            if w > 0.0 {
                let q = total_radiant_w * w / total_weight;
                if s.input_index < u.len() {
                    u[s.input_index] += q * s.radiation_frac;
                }
                air_from_radiant += q * (1.0 - s.radiation_frac);
            }
        }
    } else {
        air_from_radiant = total_radiant_w;
    }

    if let Some(idx) = zone_air_idx
        && idx < u.len()
    {
        u[idx] += air_from_radiant;
    }
}

/// Distribute radiant gains using InteriorSolarSurfaceInfo (StarMesh/solar path).
///
/// Uses solar_absorptance as a proxy for thermal absorptance (Kirchhoff's
/// law: α_thermal ≈ ε for opaque surfaces in the LW band). Windows have
/// solar_absorptance = 0.0 set at construction (see solver_builder.rs),
/// so they receive zero weight in the radiant distribution. The input_index
/// field is always Some(zone_air_idx); zero absorptance is the exclusion
/// mechanism, not a None index.
fn distribute_radiant_solar_surfaces(
    u: &mut DVector<f64>,
    total_radiant_w: f64,
    zone_air_idx: Option<usize>,
    surfaces: &[super::config::InteriorSolarSurfaceInfo],
    buf: &mut Vec<f64>,
) {
    buf.clear();
    buf.resize(surfaces.len(), 0.0);

    let mut total_weight = 0.0;
    for (i, s) in surfaces.iter().enumerate() {
        // Windows have solar_absorptance = 0.0 set at construction
        // (solver_builder.rs), producing zero weight. The input_index guard
        // is defensive — in production input_index is always Some(zone_air_idx)
        // — but is retained to avoid injecting into an out-of-range index if
        // the struct is ever constructed outside solver_builder.rs.
        let w = if s.input_index.is_some() {
            s.area_m2 * s.solar_absorptance
        } else {
            0.0
        };
        buf[i] = w;
        total_weight += w;
    }

    let mut air_from_radiant = 0.0;
    if total_weight > 0.0 {
        for (s, &w) in surfaces.iter().zip(buf.iter()) {
            if w > 0.0 && s.input_index.is_some() {
                let q = total_radiant_w * w / total_weight;
                if let Some(idx) = s.input_index
                    && idx < u.len()
                {
                    u[idx] += q * s.radiation_frac;
                }
                air_from_radiant += q * (1.0 - s.radiation_frac);
            }
        }
    } else {
        air_from_radiant = total_radiant_w;
    }

    if let Some(idx) = zone_air_idx
        && idx < u.len()
    {
        u[idx] += air_from_radiant;
    }
}
