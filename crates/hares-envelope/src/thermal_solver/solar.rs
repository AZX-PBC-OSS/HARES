use std::collections::HashMap;

use chrono::Datelike;
#[cfg(any(debug_assertions, feature = "observe_detailed"))]
use hares_physics::solar::OverhangGeometry;
use hares_physics::solar::{GlazingCurve, window_iam};
use hares_types::{EnvironmentState, ZoneId};
use nalgebra::DVector;

use super::ThermalSolver;
use super::config::{
    InteriorSolarSurfaceInfo, InteriorSurfaceInfo, ThermalSolverConfig, WindowDiffuseShare,
    WindowSolarProperties,
};

/// The winter months for the window optics (ANSI/RESNET 301): October
/// through April.
pub(crate) fn resnet_is_winter(month: u32) -> bool {
    month >= 10 || month <= 4
}

/// Cosine weight of the transmitted beam on an interior surface face
/// (parallel-flood approximation).
///
/// The beam is treated as a parallel flood entering through the zone's
/// glazing; each interior face is illuminated in proportion to
/// `max(0, u_sun · n_in)` where `u_sun` is the unit vector toward the sun
/// and `n_in` the face's into-room normal. In HARES tilt/azimuth
/// conventions (tilt 0 = ceiling, 90 = wall, 180 = floor; azimuth = outward
/// normal, clockwise from north) this reduces to
///
///   w = max(0, −cos α · sin τ · cos(φ − ψ) − sin α · cos τ)
///
/// Sanity limits: floor (τ=180) → sin α; ceiling (τ=0) → 0 (ceilings never
/// receive direct beam); wall opposite the sun azimuth (ψ = φ ± 180) →
/// cos α (maximal). At sunrise (α=0) the entire beam goes to vertical
/// surfaces, fixing the legacy sin-clamp heuristic's wrong-direction
/// behavior at low sun.
///
/// Geometrically exact for a convex zone with a point-aperture window,
/// agnostic to window position and shape (that is E+'s
/// FullInteriorAndExterior polygon projection, a possible later refinement).
///
/// Retained as the reference oracle for the prepared path's precomputed
/// `sin_tau`/`cos_tau` beam weights: the differential tests compare the two.
#[cfg(test)]
#[inline]
fn beam_cosine_factor(
    tilt_deg: f64,
    azimuth_deg: f64,
    altitude_deg: f64,
    sun_azimuth_deg: f64,
) -> f64 {
    let alpha = altitude_deg.to_radians();
    let tau = tilt_deg.to_radians();
    let delta = (sun_azimuth_deg - azimuth_deg).to_radians();
    (-libm::cos(alpha) * libm::sin(tau) * libm::cos(delta) - libm::sin(alpha) * libm::cos(tau))
        .max(0.0)
}

impl ThermalSolver {
    /// Applies window solar (transmitted + inward-flowing absorbed share) and
    /// returns the injection totals.
    ///
    /// `injected_w` is exact by construction: the distribution paths conserve
    /// the transmitted flux into `u` (beam + diffuse equals the absorbed sum
    /// plus the reflected remainder plus the windows' inward absorbed share;
    /// the transmittance share that leaves back out through the glazing is
    /// not injected). Callers use it for component-gains diagnostics instead
    /// of measuring a `u` delta. `through_glass_w` is the transmitted flux
    /// before that distribution, the reported "Window Transmitted Solar
    /// Gain (W)" quantity.
    pub(super) fn apply_solar_inputs(
        &mut self,
        u: &mut DVector<f64>,
        env: &EnvironmentState,
    ) -> super::config::WindowSolarTotals {
        self.ensure_zone_scratch(env);
        let mut total_w = 0.0;
        let mut through_glass_w = 0.0;
        // Without configured windows no irradiance slot can resolve to a
        // window, the per-zone buffers stay at their initialized zeros, and
        // the pass contributes nothing.
        if self.config.window_properties.is_empty() {
            return super::config::WindowSolarTotals {
                injected_w: 0.0,
                through_glass_w: 0.0,
            };
        }
        for (_, value) in &mut self.window_solar_by_zone_buf {
            *value = 0.0;
        }
        for (_, value) in &mut self.window_through_glass_by_zone_buf {
            *value = 0.0;
        }
        if !self.resolved_windows.iter().any(Option::is_some) {
            return super::config::WindowSolarTotals {
                injected_w: 0.0,
                through_glass_w: 0.0,
            };
        }
        let month = env.current_time.month();
        let is_winter = resnet_is_winter(month);

        // Stamp the per-zone beam weights for this step. Every window of a
        // zone shares the step's sun position, so the cosine pass runs once
        // per zone here and is reused across the zone's windows below.
        self.solar_beam_stamp = self.solar_beam_stamp.wrapping_add(1);
        let stamp = self.solar_beam_stamp;

        for (slot, irr) in env.weather.solar_irradiance.iter().enumerate() {
            let Some(win) = self.resolved_windows.get(slot).copied().flatten() else {
                continue;
            };
            if win.solar_input_index >= u.len() {
                continue;
            }

            let iam_beam = window_iam(irr.angle_of_incidence_rad, win.glazing_curve);
            let iam_diffuse = win.glazing_curve.diffuse_iam();

            let poa_beam = irr.direct_w_m2 * iam_beam;
            let poa_diffuse = (irr.diffuse_w_m2 + irr.reflected_w_m2) * iam_diffuse;
            let poa_w_m2 = poa_beam + poa_diffuse;

            let (transmittance, absorbed_inward) = if is_winter {
                (win.transmittance_winter, win.absorbed_inward_winter)
            } else {
                (win.transmittance_summer, win.absorbed_inward_summer)
            };

            let transmitted_beam_w = win.area_m2 * transmittance * poa_beam;
            let transmitted_diffuse_w = win.area_m2 * transmittance * poa_diffuse;
            let transmitted_total_w = transmitted_beam_w + transmitted_diffuse_w;
            through_glass_w += transmitted_total_w;

            // N_i: inward-flowing fraction of glass-absorbed solar (EnergyPlus window model).
            // Distinct from surface radiation_frac used for LWR exchange.
            // SHGC >= transmittance is validated at construction
            // (ThermalSolverConfig::validate), so the clamp in
            // `resolve_one_window` only guards arithmetic; an inverted pair
            // never reaches a step.
            let absorbed_zone_w = win.area_m2 * absorbed_inward * poa_w_m2;

            u[win.air_input_index] += absorbed_zone_w;
            total_w += absorbed_zone_w;

            let injected_transmitted_w = win.zone_slot.map(|zone_slot| {
                self.distribute_prepared_zone(
                    u,
                    zone_slot,
                    is_winter,
                    transmitted_beam_w,
                    transmitted_diffuse_w,
                    env.weather.solar_altitude_deg,
                    env.weather.solar_azimuth_deg,
                    stamp,
                )
            });

            let injected_window_w = match injected_transmitted_w {
                Some((w, _glazing_out_w)) => w,
                None => {
                    u[win.air_input_index] += transmitted_total_w;
                    transmitted_total_w
                }
            };
            total_w += injected_window_w;
            if let Some(zone_id) = win.zone_id {
                if let Ok(index) = self
                    .window_solar_by_zone_buf
                    .binary_search_by_key(&zone_id, |(zone, _)| *zone)
                {
                    self.window_solar_by_zone_buf[index].1 += absorbed_zone_w + injected_window_w;
                }
                if let Ok(index) = self
                    .window_through_glass_by_zone_buf
                    .binary_search_by_key(&zone_id, |(zone, _)| *zone)
                {
                    self.window_through_glass_by_zone_buf[index].1 += transmitted_total_w;
                }
            }

            #[cfg(any(debug_assertions, feature = "observe_detailed"))]
            self.window_solar_diag_buf
                .push(super::config::WindowSolarDiag {
                    surface_id: irr.surface_id,
                    poa_beam_w_m2: poa_beam,
                    poa_diffuse_w_m2: poa_diffuse,
                    iam_beam,
                    iam_diffuse,
                    transmitted_beam_w,
                    transmitted_diffuse_w,
                    absorbed_zone_w,
                    shgc: if is_winter {
                        win.shgc_winter
                    } else {
                        win.shgc_summer
                    },
                    f_beam: win.overhang.map_or(1.0, |overhang| {
                        overhang.beam_sunlit_fraction(
                            env.weather.solar_altitude_deg,
                            win.azimuth_deg,
                            env.weather.solar_azimuth_deg,
                        )
                    }),
                    f_sky_dome: win.overhang.map_or(1.0, OverhangGeometry::sky_dome_factor),
                });
        }
        super::config::WindowSolarTotals {
            injected_w: total_w,
            through_glass_w,
        }
    }

    /// Distributes transmitted window solar to interior surfaces and zone air.
    /// Returns `Some((total_injected_w, glazing_out_w))` when a distribution
    /// ran: `total_injected_w` is the exact watts added to `u`, and
    /// `glazing_out_w` is the pool's watts lost back out through the
    /// glazing. Returns `None` when the zone has no distribution surfaces
    /// (caller then injects the lump sum to zone air).
    ///
    /// The angles place the beam only; a diffuse-only call (short-wave
    /// internal gain) passes zero beam and any angles.
    ///
    /// The zone's window diffuse shares are precomputed per season on the
    /// prepared zone; the diffuse pool loses each window's
    /// transmittance-weighted share back out through the glazing
    /// (EnergyPlus `HeatBalanceSurfaceManager.cc` `solVMULT`, cited on
    /// [`DiffuseSplit`]); the lost watts are not injected.
    #[expect(
        clippy::too_many_arguments,
        reason = "the window-solar inputs are all scalar or borrowed; bundling them into a struct would add a one-use type"
    )]
    pub(super) fn distribute_transmitted_solar(
        &mut self,
        u: &mut DVector<f64>,
        zone_id: ZoneId,
        is_winter: bool,
        beam_w: f64,
        diffuse_w: f64,
        solar_altitude_deg: f64,
        solar_azimuth_deg: f64,
    ) -> Option<(f64, f64)> {
        let zone_slot = *self.prepared_solar_zone_index.get(&zone_id)?;
        Some(self.distribute_prepared_zone(
            u,
            zone_slot,
            is_winter,
            beam_w,
            diffuse_w,
            solar_altitude_deg,
            solar_azimuth_deg,
            self.solar_beam_stamp,
        ))
    }

    /// Pair form of [`Self::distribute_transmitted_solar`]: deposits the same
    /// distributed solar pool onto `u_full` and `u_non_hvac` in one traversal
    /// while returning the full vector's `(injected_w, glazing_out_w)`.
    #[expect(
        clippy::too_many_arguments,
        reason = "the distribution inputs are all scalar or borrowed slices; bundling them into a struct would add a one-use type"
    )]
    pub(super) fn distribute_transmitted_solar_pair(
        &mut self,
        u_full: &mut DVector<f64>,
        u_non_hvac: &mut DVector<f64>,
        zone_id: ZoneId,
        is_winter: bool,
        beam_w: f64,
        diffuse_w: f64,
        solar_altitude_deg: f64,
        solar_azimuth_deg: f64,
    ) -> Option<(f64, f64)> {
        let zone_slot = *self.prepared_solar_zone_index.get(&zone_id)?;
        Some(self.distribute_prepared_zone_pair(
            u_full,
            u_non_hvac,
            zone_slot,
            is_winter,
            beam_w,
            diffuse_w,
            solar_altitude_deg,
            solar_azimuth_deg,
            self.solar_beam_stamp,
        ))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the pair distribution mirrors distribute_prepared_zone with the second deposit target"
    )]
    fn distribute_prepared_zone_pair(
        &mut self,
        u_full: &mut DVector<f64>,
        u_non_hvac: &mut DVector<f64>,
        zone_slot: usize,
        is_winter: bool,
        beam_w: f64,
        diffuse_w: f64,
        solar_altitude_deg: f64,
        solar_azimuth_deg: f64,
        stamp: u64,
    ) -> (f64, f64) {
        if beam_w > 0.0 {
            self.prepared_solar_zones[zone_slot].stamp_beam_weights(
                solar_altitude_deg,
                solar_azimuth_deg,
                stamp,
            );
        }
        let zone = &self.prepared_solar_zones[zone_slot];
        let split = zone.distribute(is_winter, beam_w, diffuse_w, &mut self.solar_absorbed_buf);
        let (nodes_w, air_spillover) =
            zone.deposit_pair(&self.solar_absorbed_buf, u_full, u_non_hvac);
        let mut injected_w = nodes_w;
        if let Some(air_idx) = zone.air_input_index {
            let air_total = split.undistributed_w + air_spillover + split.window_air_w;
            if air_idx < u_full.len() && air_total > 0.0 {
                u_full[air_idx] += air_total;
                if air_idx < u_non_hvac.len() {
                    u_non_hvac[air_idx] += air_total;
                }
                injected_w += air_total;
            }
        }
        (injected_w, split.window_out_w)
    }

    /// Distributes a transmitted solar pool over one prepared zone's surfaces
    /// and windows, returning `(injected_w, glazing_out_w)`.
    ///
    /// `stamp` identifies the step whose sun position the zone's beam weights
    /// belong to; the first window of the zone in a step stamps them, later
    /// windows reuse the buffer.
    #[expect(
        clippy::too_many_arguments,
        reason = "the distribution inputs are all scalar or borrowed slices; bundling them into a struct would add a one-use type"
    )]
    fn distribute_prepared_zone(
        &mut self,
        u: &mut DVector<f64>,
        zone_slot: usize,
        is_winter: bool,
        beam_w: f64,
        diffuse_w: f64,
        solar_altitude_deg: f64,
        solar_azimuth_deg: f64,
        stamp: u64,
    ) -> (f64, f64) {
        if beam_w > 0.0 {
            self.prepared_solar_zones[zone_slot].stamp_beam_weights(
                solar_altitude_deg,
                solar_azimuth_deg,
                stamp,
            );
        }
        let zone = &self.prepared_solar_zones[zone_slot];
        let split = zone.distribute(is_winter, beam_w, diffuse_w, &mut self.solar_absorbed_buf);
        let (nodes_w, air_spillover) = zone.deposit(&self.solar_absorbed_buf, u);
        let mut injected_w = nodes_w;
        if let Some(air_idx) = zone.air_input_index {
            let air_total = split.undistributed_w + air_spillover + split.window_air_w;
            if air_idx < u.len() && air_total > 0.0 {
                u[air_idx] += air_total;
                injected_w += air_total;
            }
        }
        (injected_w, split.window_out_w)
    }

    /// Delivers opaque solar gain to exterior surfaces via [`ExteriorSurfaceInfo`].
    ///
    /// `u[input_index] += (direct + diffuse + reflected) × absorptance × area_m2`
    ///
    /// Skips surfaces that are windows (handled by [`apply_solar_inputs`] via SHGC)
    /// and surfaces with `rad_frac > 0` (handled by the iterative LWR path).
    ///
    /// Returns the total injected into `u` [W] (exact by construction).
    /// Irradiance goes through each surface's pre-resolved slot in
    /// `prepared_exterior_surfaces` (refreshed by `resolve_solar_windows`
    /// whenever the weather irradiance surface-id sequence changes) instead of
    /// rescanning the irradiance vec per surface: O(S) per step total, not O(S²).
    pub(super) fn apply_exterior_solar_inputs(
        &self,
        u: &mut DVector<f64>,
        env: &EnvironmentState,
    ) -> f64 {
        let mut total_w = 0.0;
        for (info, prep) in self
            .config
            .exterior_surfaces
            .iter()
            .zip(self.prepared_exterior_surfaces.iter())
        {
            if info.input_index >= u.len() {
                continue;
            }
            if info.rad_frac > 0.0 {
                continue;
            }
            if prep.is_window {
                continue;
            }
            let Some(slot) = prep.irr_slot() else {
                continue;
            };
            let Some(irr) = env.weather.solar_irradiance.get(slot) else {
                continue;
            };
            let poa_w_m2 = irr.direct_w_m2 + irr.diffuse_w_m2 + irr.reflected_w_m2;
            let q_w = info.absorptance * info.area_m2 * poa_w_m2;
            u[info.input_index] += q_w;
            total_w += q_w;
        }
        total_w
    }
}

/// One weather irradiance slot resolved to its configured window's static
/// solar optics, parallel to `env.weather.solar_irradiance`.
///
/// Built by [`ThermalSolver::resolve_solar_windows`] only when the surface-id
/// sequence changes, so the per-step solar pass performs no `HashMap`
/// lookups. `None` for a slot whose `surface_id` is not a configured window
/// with a solar input column.
#[derive(Debug, Clone, Copy)]
pub(super) struct ResolvedSolarWindow {
    /// Index into `u` for the window's own solar input column.
    solar_input_index: usize,
    /// Index into `u` of the zone air node (or `solar_input_index` when the
    /// window declares no zone).
    air_input_index: usize,
    /// Index into `ThermalSolver::prepared_solar_zones` when the window's zone
    /// has an interior distribution, else `None`.
    zone_slot: Option<usize>,
    /// Owning modelled zone of the window, when declared.
    zone_id: Option<ZoneId>,
    area_m2: f64,
    transmittance_summer: f64,
    transmittance_winter: f64,
    /// `(shgc − τ).max(0)` per season: the inward-flowing share of the
    /// glass-absorbed solar, `N_i · α_sol`, already carrying the window's
    /// inward fraction.
    absorbed_inward_summer: f64,
    absorbed_inward_winter: f64,
    /// Effective SHGC per season, retained for the window solar diagnostic.
    #[cfg(any(debug_assertions, feature = "observe_detailed"))]
    shgc_summer: f64,
    #[cfg(any(debug_assertions, feature = "observe_detailed"))]
    shgc_winter: f64,
    /// Surface azimuth [°] clockwise from north, retained for the diagnostic's
    /// declared beam sunlit fraction.
    #[cfg(any(debug_assertions, feature = "observe_detailed"))]
    azimuth_deg: f64,
    /// The effective geometric overhang, retained for the diagnostic's declared
    /// beam and sky-dome factors.
    #[cfg(any(debug_assertions, feature = "observe_detailed"))]
    overhang: Option<OverhangGeometry>,
    glazing_curve: GlazingCurve,
}

/// One interior distribution surface with its static geometry precomputed.
#[derive(Debug, Clone)]
struct PreparedSolarSurface {
    /// Index into `u` for the surface RC node; `None` when the source surface
    /// declares no input (StarMesh window surfaces).
    input_index: Option<usize>,
    radiation_frac: f64,
    /// Outward azimuth [°] for the per-step beam cosine.
    azimuth_deg: f64,
    /// `sin(tilt)` and `cos(tilt)`, precomputed from `tilt_deg`.
    sin_tau: f64,
    cos_tau: f64,
}

/// Solver-owned, construction-time preparation of one zone's interior solar
/// distribution: precomputed tilt trig, the zone's window diffuse shares per
/// season, and the per-step beam-weight buffer stamped once per zone per step.
#[derive(Debug, Clone)]
pub(super) struct PreparedSolarZone {
    surfaces: Vec<PreparedSolarSurface>,
    /// Zone-air input for surface spillover and the windows' inward share.
    air_input_index: Option<usize>,
    /// Per-surface area [m²] and solar absorptance [-], kept separate because
    /// the beam fallback's `beam_w · area · absorptance` association must stay
    /// exactly the reference's.
    area_m2: Vec<f64>,
    solar_absorptance: Vec<f64>,
    /// `Σ area × absorptance`.
    total_wa: f64,
    summer_windows: Vec<WindowDiffuseShare>,
    winter_windows: Vec<WindowDiffuseShare>,
    summer_window_weight: f64,
    winter_window_weight: f64,
    /// Per-surface beam cosine weights for the step identified by `beam_stamp`.
    beam_weights: Vec<f64>,
    beam_weight_sum: f64,
    beam_stamp: u64,
}

impl PreparedSolarZone {
    fn new(
        zone_id: ZoneId,
        surfaces: Vec<PreparedSolarSurface>,
        area_m2: Vec<f64>,
        solar_absorptance: Vec<f64>,
        config: &ThermalSolverConfig,
        air_input_index: Option<usize>,
    ) -> Self {
        let total_wa: f64 = area_m2
            .iter()
            .zip(solar_absorptance.iter())
            .map(|(area, absorptance)| area * absorptance)
            .sum();
        let (summer_windows, winter_windows) = build_zone_windows(config, zone_id);
        let summer_window_weight: f64 = summer_windows.iter().map(WindowDiffuseShare::weight).sum();
        let winter_window_weight: f64 = winter_windows.iter().map(WindowDiffuseShare::weight).sum();
        let beam_weights = vec![0.0; surfaces.len()];
        Self {
            surfaces,
            air_input_index,
            area_m2,
            solar_absorptance,
            total_wa,
            summer_windows,
            winter_windows,
            summer_window_weight,
            winter_window_weight,
            beam_weights,
            beam_weight_sum: 0.0,
            // `solar_beam_stamp` starts at 0 and the first
            // `apply_solar_inputs` stamps 1, so the first window of each zone
            // always computes its weights.
            beam_stamp: u64::MAX,
        }
    }

    /// Stamps the zone's per-surface beam cosine weights for `stamp`, reusing
    /// the buffer when the step's weights are already present.
    fn stamp_beam_weights(&mut self, altitude_deg: f64, azimuth_deg: f64, stamp: u64) {
        if self.beam_stamp == stamp {
            return;
        }
        let alpha = altitude_deg.to_radians();
        let cos_alpha = libm::cos(alpha);
        let sin_alpha = libm::sin(alpha);
        let mut sum = 0.0;
        for (i, surface) in self.surfaces.iter().enumerate() {
            let delta = (azimuth_deg - surface.azimuth_deg).to_radians();
            let factor = (-cos_alpha * surface.sin_tau * libm::cos(delta)
                - sin_alpha * surface.cos_tau)
                .max(0.0);
            let weight = self.area_m2[i] * self.solar_absorptance[i] * factor;
            self.beam_weights[i] = weight;
            sum += weight;
        }
        self.beam_weight_sum = sum;
        self.beam_stamp = stamp;
    }

    fn distribute(
        &self,
        is_winter: bool,
        beam_w: f64,
        diffuse_w: f64,
        absorbed: &mut Vec<f64>,
    ) -> DiffuseSplit {
        let (windows, window_weight) = if is_winter {
            (&self.winter_windows, self.winter_window_weight)
        } else {
            (&self.summer_windows, self.summer_window_weight)
        };
        distribute_solar_weights(
            &self.area_m2,
            &self.solar_absorptance,
            &self.beam_weights,
            self.beam_weight_sum,
            self.total_wa,
            windows,
            window_weight,
            beam_w,
            diffuse_w,
            absorbed,
        )
    }

    /// Deposit per-surface absorbed solar [W] into `u`, splitting each share
    /// via `radiation_frac`. Returns `(nodes_w, air_w)`.
    fn deposit(&self, absorbed: &[f64], u: &mut DVector<f64>) -> (f64, f64) {
        let mut nodes_w = 0.0;
        let mut air_total = 0.0;
        for (surface, &q) in self.surfaces.iter().zip(absorbed.iter()) {
            if q > 0.0 {
                if let Some(idx) = surface.input_index
                    && idx < u.len()
                {
                    let q_node = q * surface.radiation_frac;
                    u[idx] += q_node;
                    nodes_w += q_node;
                }
                air_total += q * (1.0 - surface.radiation_frac);
            }
        }
        (nodes_w, air_total)
    }

    fn deposit_pair(
        &self,
        absorbed: &[f64],
        u_full: &mut DVector<f64>,
        u_non_hvac: &mut DVector<f64>,
    ) -> (f64, f64) {
        let mut nodes_w = 0.0;
        let mut air_total = 0.0;
        for (surface, &q) in self.surfaces.iter().zip(absorbed.iter()) {
            if q > 0.0 {
                if let Some(idx) = surface.input_index
                    && idx < u_full.len()
                {
                    let q_node = q * surface.radiation_frac;
                    u_full[idx] += q_node;
                    if idx < u_non_hvac.len() {
                        u_non_hvac[idx] += q_node;
                    }
                    nodes_w += q_node;
                }
                air_total += q * (1.0 - surface.radiation_frac);
            }
        }
        (nodes_w, air_total)
    }
}

/// Builds the per-zone prepared solar structures and the zone -> slot index
/// used to resolve the port short-wave path. Zones with no interior
/// distribution surfaces are absent (their windows inject the lump sum to
/// zone air). `interior_lwr_zones` (ScriptF) take precedence over
/// `interior_solar_zones` (StarMesh), matching `distribute_transmitted_solar`.
pub(super) fn build_prepared_solar_zones(
    config: &ThermalSolverConfig,
    zone_sensible_input_indices: &HashMap<ZoneId, usize>,
) -> (Vec<PreparedSolarZone>, HashMap<ZoneId, usize>) {
    let mut zones: Vec<PreparedSolarZone> = Vec::new();
    let mut index: HashMap<ZoneId, usize> = HashMap::new();

    for zone_cfg in &config.interior_lwr_zones {
        if zone_cfg.surfaces.is_empty() || index.contains_key(&zone_cfg.zone_id) {
            continue;
        }
        let surfaces = zone_cfg.surfaces.iter().map(prepared_surface_lwr).collect();
        let area_m2 = zone_cfg.surfaces.iter().map(|s| s.area_m2).collect();
        let solar_absorptance = zone_cfg
            .surfaces
            .iter()
            .map(|s| s.solar_absorptance)
            .collect();
        let slot = zones.len();
        zones.push(PreparedSolarZone::new(
            zone_cfg.zone_id,
            surfaces,
            area_m2,
            solar_absorptance,
            config,
            zone_sensible_input_indices.get(&zone_cfg.zone_id).copied(),
        ));
        index.insert(zone_cfg.zone_id, slot);
    }
    for zone_cfg in &config.interior_solar_zones {
        if zone_cfg.surfaces.is_empty() || index.contains_key(&zone_cfg.zone_id) {
            continue;
        }
        let surfaces = zone_cfg
            .surfaces
            .iter()
            .map(prepared_surface_solar)
            .collect();
        let area_m2 = zone_cfg.surfaces.iter().map(|s| s.area_m2).collect();
        let solar_absorptance = zone_cfg
            .surfaces
            .iter()
            .map(|s| s.solar_absorptance)
            .collect();
        let slot = zones.len();
        zones.push(PreparedSolarZone::new(
            zone_cfg.zone_id,
            surfaces,
            area_m2,
            solar_absorptance,
            config,
            zone_sensible_input_indices.get(&zone_cfg.zone_id).copied(),
        ));
        index.insert(zone_cfg.zone_id, slot);
    }
    (zones, index)
}

fn prepared_surface_lwr(s: &InteriorSurfaceInfo) -> PreparedSolarSurface {
    let tau = s.tilt_deg.to_radians();
    PreparedSolarSurface {
        input_index: Some(s.input_index),
        radiation_frac: s.radiation_frac,
        azimuth_deg: s.azimuth_deg,
        sin_tau: libm::sin(tau),
        cos_tau: libm::cos(tau),
    }
}

fn prepared_surface_solar(s: &InteriorSolarSurfaceInfo) -> PreparedSolarSurface {
    let tau = s.tilt_deg.to_radians();
    PreparedSolarSurface {
        input_index: s.input_index,
        radiation_frac: s.radiation_frac,
        azimuth_deg: s.azimuth_deg,
        sin_tau: libm::sin(tau),
        cos_tau: libm::cos(tau),
    }
}

/// The zone's window diffuse shares for both seasons, in the sorted
/// `window_ids_sorted` order the per-step pass used before preparation.
fn build_zone_windows(
    config: &ThermalSolverConfig,
    zone_id: ZoneId,
) -> (Vec<WindowDiffuseShare>, Vec<WindowDiffuseShare>) {
    let mut summer = Vec::new();
    let mut winter = Vec::new();
    for &surface_id in &config.window_ids_sorted {
        if config.window_zone_ids.get(&surface_id) != Some(&zone_id) {
            continue;
        }
        let Some(win) = config.window_properties.get(&surface_id) else {
            continue;
        };
        summer.push(window_diffuse_share(win, false));
        winter.push(window_diffuse_share(win, true));
    }
    (summer, winter)
}

fn window_diffuse_share(win: &WindowSolarProperties, is_winter: bool) -> WindowDiffuseShare {
    let transmittance = if is_winter {
        win.winter_transmittance
    } else {
        win.transmittance
    };
    let shgc = if is_winter { win.winter_shgc } else { win.shgc };
    let tau_diff = transmittance * win.glazing_curve.diffuse_iam();
    // `SHGC = τ + N_i · α_sol`, so `SHGC - τ` is already the inward-flowing
    // absorbed fraction and the true glass absorptance is `(SHGC - τ) / N_i`.
    // The distribution applies `N_i` once more to reach zone air, so
    // `alpha_weight · n_i == area · (SHGC - τ)`. `radiation_frac` is validated
    // to a finite `(0, 1]` at construction, so the division is safe here.
    let alpha = (shgc - transmittance).max(0.0) / win.radiation_frac;
    WindowDiffuseShare {
        tau_weight: win.area_m2 * tau_diff,
        alpha_weight: win.area_m2 * alpha,
        n_i: win.radiation_frac,
    }
}

/// Shared solar distribution arithmetic over precomputed weights.
///
/// The prepared production path passes its stamped per-zone beam weights; the
/// reference oracle in tests derives them from tilt/azimuth. Keeping the
/// arithmetic in one place makes the differential test target the weight
/// precomputation (the only part that can diverge). `area` and `absorptance`
/// stay separate so the beam fallback's `beam_w · area · absorptance`
/// association matches the reference bit for bit.
#[expect(
    clippy::too_many_arguments,
    reason = "the distribution inputs are all scalar or borrowed slices; bundling them into a struct would add a one-use type"
)]
fn distribute_solar_weights(
    area: &[f64],
    absorptance: &[f64],
    beam_weights: &[f64],
    beam_weight_sum: f64,
    total_wa: f64,
    windows: &[WindowDiffuseShare],
    window_weight: f64,
    beam_w: f64,
    diffuse_w: f64,
    absorbed: &mut Vec<f64>,
) -> DiffuseSplit {
    absorbed.clear();
    absorbed.resize(area.len(), 0.0);
    let mut diffuse_split = DiffuseSplit::default();

    if beam_w > 0.0 {
        if beam_weight_sum > 0.0 {
            for (slot, &weight) in absorbed.iter_mut().zip(beam_weights.iter()) {
                *slot += beam_w * weight / beam_weight_sum;
            }
        } else if total_wa > 0.0 {
            for (i, slot) in absorbed.iter_mut().enumerate() {
                *slot += beam_w * area[i] * absorptance[i] / total_wa;
            }
        }
    }

    let sum1 = total_wa + window_weight;
    if diffuse_w > 0.0 && sum1 > 0.0 {
        for (i, slot) in absorbed.iter_mut().enumerate() {
            let factor = area[i] * absorptance[i] / sum1;
            *slot += diffuse_w * factor;
        }
        for w in windows {
            diffuse_split.window_out_w +=
                diffuse_w * (w.tau_weight + w.alpha_weight * (1.0 - w.n_i)) / sum1;
            diffuse_split.window_air_w += diffuse_w * w.alpha_weight * w.n_i / sum1;
        }
    }

    let total_distributed: f64 = absorbed.iter().sum();
    diffuse_split.undistributed_w =
        (beam_w + diffuse_w) - total_distributed - diffuse_split.total();
    diffuse_split
}

impl ThermalSolver {
    /// Resolves the static window solar optics for every weather irradiance
    /// slot, parallel to `env.weather.solar_irradiance`, and re-resolves the
    /// exterior surfaces' irradiance slots. Called from
    /// [`Self::refresh_solar_slot_map`] only when the surface-id sequence
    /// changes, so per-step irradiance resolution performs no `HashMap` lookups.
    pub(super) fn resolve_solar_windows(&mut self, env: &EnvironmentState) {
        self.resolved_windows.clear();
        self.resolved_windows
            .reserve(env.weather.solar_irradiance.len());
        for irr in &env.weather.solar_irradiance {
            self.resolved_windows
                .push(self.resolve_one_window(irr.surface_id));
        }
        for (prep, info) in self
            .prepared_exterior_surfaces
            .iter_mut()
            .zip(self.config.exterior_surfaces.iter())
        {
            prep.set_irr_slot(self.solar_irr_slot_buf.get(&info.surface_id).copied());
        }
    }

    fn resolve_one_window(&self, surface_id: u32) -> Option<ResolvedSolarWindow> {
        let solar_input_index = *self.wiring.solar_input_indices.get(&surface_id)?;
        let win = self.config.window_properties.get(&surface_id)?;
        let zone_id = self.config.window_zone_ids.get(&surface_id).copied();
        let air_input_index = zone_id
            .and_then(|zid| self.wiring.zone_sensible_input_indices.get(&zid).copied())
            .unwrap_or(solar_input_index);
        let zone_slot = zone_id.and_then(|zid| self.prepared_solar_zone_index.get(&zid).copied());
        Some(ResolvedSolarWindow {
            solar_input_index,
            air_input_index,
            zone_slot,
            zone_id,
            area_m2: win.area_m2,
            transmittance_summer: win.transmittance,
            transmittance_winter: win.winter_transmittance,
            absorbed_inward_summer: (win.shgc - win.transmittance).max(0.0),
            absorbed_inward_winter: (win.winter_shgc - win.winter_transmittance).max(0.0),
            #[cfg(any(debug_assertions, feature = "observe_detailed"))]
            shgc_summer: win.shgc,
            #[cfg(any(debug_assertions, feature = "observe_detailed"))]
            shgc_winter: win.winter_shgc,
            #[cfg(any(debug_assertions, feature = "observe_detailed"))]
            azimuth_deg: win.azimuth_deg,
            #[cfg(any(debug_assertions, feature = "observe_detailed"))]
            overhang: win.overhang,
            glazing_curve: win.glazing_curve,
        })
    }
}

/// Pure solar distribution calculation. Extracted for testability.
///
/// Distributes `beam_w` and `diffuse_w` to surfaces. Returns per-surface
/// absorbed [W] and the rest of the pool as [`DiffuseSplit`].
///
/// Energy conservation: `beam_w + diffuse_w == Σ absorbed + split.total()`
/// always holds.
#[cfg(test)]
pub(crate) fn compute_solar_distribution(
    surfaces: &[InteriorSurfaceInfo],
    windows: &[WindowDiffuseShare],
    beam_w: f64,
    diffuse_w: f64,
    solar_altitude_deg: f64,
    solar_azimuth_deg: f64,
) -> (Vec<f64>, DiffuseSplit) {
    let n = surfaces.len();
    let mut absorbed = vec![0.0_f64; n];
    let split = compute_solar_distribution_into(
        surfaces,
        windows,
        beam_w,
        diffuse_w,
        solar_altitude_deg,
        solar_azimuth_deg,
        &mut absorbed,
    );
    (absorbed, split)
}

/// Common interface for surface types in solar distribution calculations.
///
/// Both `InteriorSurfaceInfo` (ScriptF mode) and `InteriorSolarSurfaceInfo`
/// (StarMesh mode) implement this, enabling a single generic distribution
/// function that eliminates the ~60-line duplication between the two paths.
///
/// Retained as the reference oracle for the prepared production path.
#[cfg(test)]
pub(crate) trait SolarDistributableSurface {
    fn area_m2(&self) -> f64;
    fn solar_absorptance(&self) -> f64;
    fn tilt_deg(&self) -> f64;
    fn azimuth_deg(&self) -> f64;
}

#[cfg(test)]
impl SolarDistributableSurface for InteriorSurfaceInfo {
    #[inline]
    fn area_m2(&self) -> f64 {
        self.area_m2
    }
    #[inline]
    fn solar_absorptance(&self) -> f64 {
        self.solar_absorptance
    }
    #[inline]
    fn tilt_deg(&self) -> f64 {
        self.tilt_deg
    }
    #[inline]
    fn azimuth_deg(&self) -> f64 {
        self.azimuth_deg
    }
}

#[cfg(test)]
impl SolarDistributableSurface for InteriorSolarSurfaceInfo {
    #[inline]
    fn area_m2(&self) -> f64 {
        self.area_m2
    }
    #[inline]
    fn solar_absorptance(&self) -> f64 {
        self.solar_absorptance
    }
    #[inline]
    fn tilt_deg(&self) -> f64 {
        self.tilt_deg
    }
    #[inline]
    fn azimuth_deg(&self) -> f64 {
        self.azimuth_deg
    }
}

/// Where a diffuse short-wave pool ended up: the shares that are not
/// absorbed on the opaque interior surfaces.
///
/// EnergyPlus pools an enclosure's diffuse short-wave (transmitted diffuse
/// solar plus the lights' visible part) and distributes it over the opaque
/// surfaces AND the windows (`HeatBalanceSurfaceManager.cc:4206` opaque
/// `Area × AbsIntSurf`, `:4272` window `Area × (TransDiff + AbsDiffBack)`,
/// `:4315` `solVMULT = 1/SUM1`); each window's transmittance-weighted share
/// passes back out through the glazing and its absorptance-weighted share
/// is absorbed in the glass layers (`:3837-3892`), split by the window's
/// inward-flowing fraction between the zone and outward conduction.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct DiffuseSplit {
    /// Pool [W] neither the opaque surfaces nor the windows took: reflected
    /// back to zone air (zero-absorptance edge cases).
    pub undistributed_w: f64,
    /// Pool [W] that left back out through the glazing: each window's
    /// transmittance-weighted share plus the outward part of its absorbed
    /// share, `(1 - n_i) × α`-weighted.
    pub window_out_w: f64,
    /// Pool [W] absorbed in the glass that flows inward: each window's
    /// `n_i × α`-weighted share, delivered to zone air by the caller.
    pub window_air_w: f64,
}

impl DiffuseSplit {
    fn total(&self) -> f64 {
        self.undistributed_w + self.window_out_w + self.window_air_w
    }
}

/// Generic solar distribution into a caller-owned buffer.
///
/// Parameterised over `S: SolarDistributableSurface` so that both
/// [`InteriorSurfaceInfo`] (ScriptF) and [`InteriorSolarSurfaceInfo`] (StarMesh)
/// paths share a single implementation. Returns per-surface absorbed [W]
/// in `absorbed` and the diffuse pool's non-opaque split as [`DiffuseSplit`].
///
/// `absorbed_buf` is resized and zeroed as needed.
///
/// The beam normalizes over the opaque surfaces only (cosine-weighted
/// parallel-flood). The diffuse pool distributes over the opaque surfaces
/// AND the zone's windows (EnergyPlus's enclosure `SUM1`, cited above):
/// each window's transmittance-weighted share of the pool leaves back out
/// through the glazing and its absorptance-weighted share splits by the
/// window's inward-flowing fraction. When every weight is zero, all solar
/// is returned as reflected to zone air.
///
/// Reference oracle for the prepared production path: it derives the beam
/// weights from each surface's tilt/azimuth and delegates the shared
/// arithmetic to [`distribute_solar_weights`].
#[cfg(test)]
fn compute_solar_distribution_into_generic<S: SolarDistributableSurface>(
    surfaces: &[S],
    windows: &[WindowDiffuseShare],
    beam_w: f64,
    diffuse_w: f64,
    solar_altitude_deg: f64,
    solar_azimuth_deg: f64,
    absorbed: &mut Vec<f64>,
) -> DiffuseSplit {
    let area: Vec<f64> = surfaces.iter().map(|s| s.area_m2()).collect();
    let absorptance: Vec<f64> = surfaces.iter().map(|s| s.solar_absorptance()).collect();
    let total_wa: f64 = area
        .iter()
        .zip(absorptance.iter())
        .map(|(a, b)| a * b)
        .sum();
    let window_weight: f64 = windows.iter().map(WindowDiffuseShare::weight).sum();

    let mut beam_weights = vec![0.0; surfaces.len()];
    let mut beam_weight_sum = 0.0;
    if beam_w > 0.0 {
        for (i, s) in surfaces.iter().enumerate() {
            beam_weights[i] = area[i]
                * absorptance[i]
                * beam_cosine_factor(
                    s.tilt_deg(),
                    s.azimuth_deg(),
                    solar_altitude_deg,
                    solar_azimuth_deg,
                );
            beam_weight_sum += beam_weights[i];
        }
    }

    distribute_solar_weights(
        &area,
        &absorptance,
        &beam_weights,
        beam_weight_sum,
        total_wa,
        windows,
        window_weight,
        beam_w,
        diffuse_w,
        absorbed,
    )
}

/// Like `compute_solar_distribution` but writes into a caller-owned buffer.
///
/// Delegates to [`compute_solar_distribution_into_generic`] with
/// [`InteriorSurfaceInfo`] (ScriptF mode).
#[cfg(test)]
pub(crate) fn compute_solar_distribution_into(
    surfaces: &[InteriorSurfaceInfo],
    windows: &[WindowDiffuseShare],
    beam_w: f64,
    diffuse_w: f64,
    solar_altitude_deg: f64,
    solar_azimuth_deg: f64,
    absorbed: &mut Vec<f64>,
) -> DiffuseSplit {
    compute_solar_distribution_into_generic(
        surfaces,
        windows,
        beam_w,
        diffuse_w,
        solar_altitude_deg,
        solar_azimuth_deg,
        absorbed,
    )
}

/// Deposit per-surface absorbed solar [W] into the state-space input vector `u`.
///
/// Splits each surface's share via `radiation_frac` (the RC network voltage-divider
/// between film resistance and material half-resistance):
///
/// - `q * radiation_frac` → surface RC node
/// - `q * (1 - radiation_frac)` → returned as zone air contribution
///
/// Returns `(nodes_w, air_w)` — the watts deposited into surface nodes and
/// the watts destined for zone air (the caller applies the air share under
/// its own guards); `nodes_w + air_w == Σ absorbed` over deposited entries.
#[cfg(test)]
pub(crate) fn deposit_solar_to_surface_nodes(
    surfaces: &[InteriorSurfaceInfo],
    absorbed: &[f64],
    u: &mut DVector<f64>,
) -> (f64, f64) {
    let mut nodes_w = 0.0;
    let mut air_total = 0.0;
    for (s, &q) in surfaces.iter().zip(absorbed.iter()) {
        if q > 0.0 {
            if s.input_index < u.len() {
                let q_node = q * s.radiation_frac;
                u[s.input_index] += q_node;
                nodes_w += q_node;
            }
            air_total += q * (1.0 - s.radiation_frac);
        }
    }
    (nodes_w, air_total)
}

/// Solar distribution for [`InteriorSolarSurfaceInfo`] (StarMesh mode).
///
/// Delegates to [`compute_solar_distribution_into_generic`].
#[cfg(test)]
pub(crate) fn compute_solar_distribution_into_solar(
    surfaces: &[InteriorSolarSurfaceInfo],
    windows: &[WindowDiffuseShare],
    beam_w: f64,
    diffuse_w: f64,
    solar_altitude_deg: f64,
    solar_azimuth_deg: f64,
    absorbed: &mut Vec<f64>,
) -> DiffuseSplit {
    compute_solar_distribution_into_generic(
        surfaces,
        windows,
        beam_w,
        diffuse_w,
        solar_altitude_deg,
        solar_azimuth_deg,
        absorbed,
    )
}

/// Deposit per-surface absorbed solar into `u` for [`InteriorSolarSurfaceInfo`].
/// Returns `(nodes_w, air_w)` — `nodes_w + air_w == Σ absorbed` over
/// deposited entries.
#[cfg(test)]
fn deposit_solar_to_solar_surfaces(
    surfaces: &[InteriorSolarSurfaceInfo],
    absorbed: &[f64],
    u: &mut DVector<f64>,
) -> (f64, f64) {
    let mut nodes_w = 0.0;
    let mut air_total = 0.0;
    for (s, &q) in surfaces.iter().zip(absorbed.iter()) {
        if q > 0.0 {
            if let Some(idx) = s.input_index
                && idx < u.len()
            {
                let q_node = q * s.radiation_frac;
                u[idx] += q_node;
                nodes_w += q_node;
            }
            air_total += q * (1.0 - s.radiation_frac);
        }
    }
    (nodes_w, air_total)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Representative test sun: mid-altitude, due south — the floor is lit
    /// (sin 45°) and north-facing-interior walls (outward azimuth 0°) are
    /// lit, matching most assertions written for the legacy split.
    const TEST_ALT: f64 = 45.0;
    const TEST_AZ: f64 = 180.0;

    /// Distribution over `surfaces` with no windows: the pool is fully
    /// accounted by Σ absorbed + the split's undistributed share.
    fn distribute(
        surfaces: &[InteriorSurfaceInfo],
        beam: f64,
        diffuse: f64,
        altitude: f64,
        azimuth: f64,
    ) -> (Vec<f64>, DiffuseSplit) {
        compute_solar_distribution(surfaces, &[], beam, diffuse, altitude, azimuth)
    }

    /// `is_floor` maps to the tilt/azimuth of the canonical box:
    /// floor (tilt 180), everything else a north wall (tilt 90, azimuth 0).
    fn make_surface(area: f64, absorptance: f64, is_floor: bool) -> InteriorSurfaceInfo {
        make_surface_oriented(
            area,
            absorptance,
            is_floor,
            if is_floor { 180.0 } else { 90.0 },
            0.0,
        )
    }

    fn make_surface_oriented(
        area: f64,
        absorptance: f64,
        is_floor: bool,
        tilt_deg: f64,
        azimuth_deg: f64,
    ) -> InteriorSurfaceInfo {
        InteriorSurfaceInfo {
            state_index: 0,
            input_index: 0,
            area_m2: area,
            emissivity: 0.9,
            radiation_frac: 1.0,
            rad_res_k_w: 0.0,
            solar_absorptance: absorptance,
            is_floor,
            tilt_deg,
            azimuth_deg,
            driving_temp: None,
        }
    }

    #[test]
    fn solar_distribution_conserves_energy() {
        let surfaces = vec![
            make_surface(40.0, 0.6, true),  // floor
            make_surface(40.0, 0.5, false), // ceiling
            make_surface(20.0, 0.5, false), // wall 1
            make_surface(20.0, 0.5, false), // wall 2
        ];
        let beam = 500.0;
        let diffuse = 200.0;
        let (absorbed, split) = distribute(&surfaces, beam, diffuse, TEST_ALT, TEST_AZ);

        // Normalized view factors: all solar distributed to surfaces, reflected = 0.
        let total_absorbed: f64 = absorbed.iter().sum();
        assert!(
            (total_absorbed - (beam + diffuse)).abs() < 1e-6,
            "all solar should be absorbed: got {total_absorbed}, expected {}",
            beam + diffuse
        );
        assert!(
            split.undistributed_w.abs() < 1e-6,
            "no reflection with normalized view factors, got {}",
            split.undistributed_w
        );
    }

    /// Randomized conservation: `beam + diffuse == Σ absorbed + split.total()`
    /// must hold exactly for ANY surface set and flux split, not just the
    /// fixed point above. 256 deterministic pseudo-random cases (SplitMix64,
    /// no external deps) spanning 1–8 surfaces, areas 1–100 m², absorptances
    /// 0–1, floor fraction 0–0.9, and fluxes 0–5 kW (including all-zero),
    /// with 0–3 windows whose shares join the diffuse denominator.
    #[test]
    fn solar_distribution_conserves_energy_randomized() {
        let mut state = 0x9E3779B97F4A7C15_u64;
        let mut next_f64 = move || {
            // SplitMix64
            state = state.wrapping_add(0x9E3779B97F4A7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
            z ^= z >> 31;
            (z >> 11) as f64 / (1u64 << 53) as f64
        };

        for case in 0..256 {
            let n = 1 + (next_f64() * 8.0) as usize;
            let surfaces: Vec<_> = (0..n)
                .map(|i| {
                    make_surface(
                        1.0 + next_f64() * 99.0,
                        next_f64(),
                        i == 0 && next_f64() < 0.7, // floor first, usually
                    )
                })
                .collect();
            let windows: Vec<WindowDiffuseShare> = (0..(next_f64() * 4.0) as usize)
                .map(|_| {
                    let tau = next_f64() * 0.8;
                    WindowDiffuseShare {
                        tau_weight: (1.0 + next_f64() * 29.0) * tau,
                        alpha_weight: (1.0 + next_f64() * 29.0) * next_f64() * 0.5,
                        n_i: next_f64(),
                    }
                })
                .collect();
            let beam = next_f64() * 5000.0;
            let diffuse = next_f64() * 5000.0;
            let altitude = next_f64() * 90.0;
            let azimuth = next_f64() * 360.0;

            let (absorbed, split) =
                compute_solar_distribution(&surfaces, &windows, beam, diffuse, altitude, azimuth);
            let total: f64 = absorbed.iter().sum::<f64>() + split.total();
            let expected = beam + diffuse;
            let tol = 1e-9 * expected.max(1.0);
            assert!(
                (total - expected).abs() <= tol,
                "case {case}: conservation violated: got {total}, expected {expected} \
                 (residual {:.3e} W)",
                total - expected
            );
            assert!(
                split.undistributed_w >= -tol,
                "case {case}: reflected must be non-negative, got {}",
                split.undistributed_w
            );
        }
    }

    /// An enclosure with a known window fraction loses the EnergyPlus share
    /// of the diffuse short-wave through the glazing, and the energy balance
    /// closes.
    ///
    /// EnergyPlus v24.2.0 distributes the enclosure's diffuse pool over the
    /// opaque surfaces (`HeatBalanceSurfaceManager.cc:4206`) AND the windows
    /// (`:4272`, `Area × (TransDiff + AbsDiffBack)`), `solVMULT = 1/SUM1`
    /// (`:4315`); each window's transmittance-weighted share passes back out
    /// through the glazing and its absorptance-weighted share is absorbed in
    /// the glass layers (`:3837-3892`). HARES before this fix distributed
    /// over the opaque surfaces only, so all of it was absorbed indoors.
    #[test]
    fn diffuse_pool_leaves_back_out_through_the_windows() {
        // One opaque wall (10 m², α 0.5 → weight 5) and one window
        // (10 m², effective diffuse τ 0.4, glass α 0.3, N_i 0.7 → weight 7).
        let surfaces = vec![make_surface(10.0, 0.5, false)];
        let windows = vec![WindowDiffuseShare {
            tau_weight: 10.0 * 0.4,
            alpha_weight: 10.0 * 0.3,
            n_i: 0.7,
        }];
        let diffuse = 240.0;
        let (absorbed, split) =
            compute_solar_distribution(&surfaces, &windows, 0.0, diffuse, TEST_ALT, TEST_AZ);

        // SUM1 = 5 + 7 = 12: the opaque surface takes 240 × 5/12 = 100 W;
        // the window's τ share 240 × 4/12 = 80 W leaves; its α share
        // 240 × 3/12 = 60 W splits 42 W inward (N_i 0.7) and 18 W out.
        let total_absorbed: f64 = absorbed.iter().sum();
        assert!((total_absorbed - 100.0).abs() < 1e-9, "{total_absorbed}");
        assert!(
            (split.window_out_w - 98.0).abs() < 1e-9,
            "{}",
            split.window_out_w
        );
        assert!(
            (split.window_air_w - 42.0).abs() < 1e-9,
            "{}",
            split.window_air_w
        );
        assert!(
            split.undistributed_w.abs() < 1e-9,
            "{}",
            split.undistributed_w
        );
        // The balance closes: pool == opaque + out + inward.
        assert!(
            (total_absorbed + split.window_out_w + split.window_air_w - diffuse).abs() < 1e-9,
            "the diffuse pool must close across the glazing: {} + {} + {} != {diffuse}",
            total_absorbed,
            split.window_out_w,
            split.window_air_w
        );

        // The same enclosure with no windows distributes everything
        // indoors: the pre-fix behavior, kept for windowless zones.
        let (absorbed, split) =
            compute_solar_distribution(&surfaces, &[], 0.0, diffuse, TEST_ALT, TEST_AZ);
        let total_absorbed: f64 = absorbed.iter().sum();
        assert!((total_absorbed - diffuse).abs() < 1e-9);
        assert!(split.window_out_w.abs() < 1e-9);
        assert!(split.window_air_w.abs() < 1e-9);
    }

    #[test]
    fn floor_gets_majority_of_beam() {
        let surfaces = vec![
            make_surface(40.0, 0.6, true), // floor (tilt 180)
            // Ceiling must be tilt 0 — `make_surface(_, _, false)` gives
            // tilt 90 (a wall), which under the cosine model receives beam
            // a ceiling never can. Closed form at alt 45°/az 180°: floor
            // weight 40·0.6·sin(45°) = 16.97, ceiling 0, each wall
            // 20·0.5·cos(45°) = 7.07 → floor share 16.97/31.11 = 54.5%.
            make_surface_oriented(40.0, 0.5, false, 0.0, 0.0), // ceiling
            make_surface(20.0, 0.5, false),                    // wall 1
            make_surface(20.0, 0.5, false),                    // wall 2
        ];
        let beam = 1000.0;
        let diffuse = 0.0;
        let (absorbed, _) = distribute(&surfaces, beam, diffuse, TEST_ALT, TEST_AZ);

        assert!(
            absorbed[0] > absorbed[1],
            "floor should absorb more beam than ceiling: floor={}, ceiling={}",
            absorbed[0],
            absorbed[1]
        );
        // Floor fraction of total absorbed should be > 50%
        let total: f64 = absorbed.iter().sum();
        let floor_fraction = absorbed[0] / total;
        assert!(
            floor_fraction > 0.5,
            "floor should get >50% of absorbed beam, got {:.0}%",
            floor_fraction * 100.0
        );
    }

    #[test]
    fn zero_absorptance_means_zero_distributed() {
        let surfaces = vec![
            make_surface(40.0, 0.0, true),  // perfectly reflective floor
            make_surface(40.0, 0.0, false), // perfectly reflective ceiling
        ];
        let (absorbed, split) = distribute(&surfaces, 500.0, 200.0, TEST_ALT, TEST_AZ);
        let total_absorbed: f64 = absorbed.iter().sum();
        // With zero absorptance, no distribution occurs -- all energy reflected to zone air.
        assert!(
            total_absorbed.abs() < 1e-10,
            "zero absorptance should mean zero distribution, got {total_absorbed}"
        );
        assert!(
            (split.undistributed_w - 700.0).abs() < 1e-6,
            "all energy should be reflected when absorptance is zero, got {}",
            split.undistributed_w
        );
    }

    #[test]
    fn full_absorptance_means_no_reflection() {
        let surfaces = vec![
            make_surface(50.0, 1.0, true),  // blackbody floor
            make_surface(50.0, 1.0, false), // blackbody ceiling
        ];
        let (absorbed, split) = distribute(&surfaces, 500.0, 200.0, TEST_ALT, TEST_AZ);
        let total_absorbed: f64 = absorbed.iter().sum();
        assert!(
            (total_absorbed - 700.0).abs() < 1e-6,
            "full absorptance should absorb everything, got {total_absorbed}"
        );
        assert!(
            split.undistributed_w.abs() < 1e-6,
            "no reflection expected, got {}",
            split.undistributed_w
        );
    }

    #[test]
    fn diffuse_only_distributes_by_area() {
        let surfaces = vec![
            make_surface(30.0, 0.6, false), // wall A (30 m²)
            make_surface(10.0, 0.6, false), // wall B (10 m²)
        ];
        let (absorbed, _) = distribute(&surfaces, 0.0, 400.0, TEST_ALT, TEST_AZ);

        // Wall A gets 3× the incident of wall B (area ratio 30:10)
        // Both have same absorptance so absorbed ratio = area ratio
        assert!(
            (absorbed[0] / absorbed[1] - 3.0).abs() < 0.01,
            "diffuse should distribute by area: A/B = {:.2}, expected 3.0",
            absorbed[0] / absorbed[1]
        );
    }

    #[test]
    fn beam_with_no_floors_redirects_to_walls() {
        let surfaces = vec![
            make_surface(20.0, 0.5, false),
            make_surface(20.0, 0.5, false),
        ];
        let (absorbed, split) = distribute(&surfaces, 1000.0, 0.0, TEST_ALT, TEST_AZ);
        let total: f64 = absorbed.iter().sum();
        // No floors: full beam goes to walls. Normalized: each wall gets 500 W.
        assert!(
            (total - 1000.0).abs() < 1e-6,
            "all beam should be distributed to walls, got {total}"
        );
        assert!(
            split.undistributed_w.abs() < 1e-6,
            "no reflection with normalized view factors, got {}",
            split.undistributed_w
        );
    }

    #[test]
    fn window_solar_includes_ground_reflected() {
        use hares_physics::solar::{GlazingCurve, window_iam};

        let curve = GlazingCurve::E;
        let aoi_rad = 0.0_f64;
        let iam_beam = window_iam(aoi_rad, curve);
        let iam_diffuse = curve.diffuse_iam();

        let direct_w_m2 = 400.0;
        let diffuse_w_m2 = 100.0;
        let reflected_w_m2 = 50.0;
        let area_m2 = 2.0;
        let transmittance = 0.4;

        let poa_beam = direct_w_m2 * iam_beam;
        let poa_diffuse_with = (diffuse_w_m2 + reflected_w_m2) * iam_diffuse;
        let poa_diffuse_without = diffuse_w_m2 * iam_diffuse;

        let transmitted_with = area_m2 * transmittance * (poa_beam + poa_diffuse_with);
        let transmitted_without = area_m2 * transmittance * (poa_beam + poa_diffuse_without);

        let expected_extra = area_m2 * transmittance * reflected_w_m2 * iam_diffuse;
        assert!(
            (transmitted_with - transmitted_without - expected_extra).abs() < 1e-9,
            "ground-reflected contribution mismatch: extra={}, expected={}",
            transmitted_with - transmitted_without,
            expected_extra,
        );
        assert!(
            transmitted_with > transmitted_without,
            "transmitted solar with ground-reflected ({transmitted_with}) should exceed without ({transmitted_without})"
        );
    }

    #[test]
    fn zero_input_returns_zeros() {
        let surfaces = vec![
            make_surface(40.0, 0.6, true),
            make_surface(40.0, 0.5, false),
        ];
        let (absorbed, split) = distribute(&surfaces, 0.0, 0.0, TEST_ALT, TEST_AZ);
        assert!(absorbed.iter().all(|&q| q == 0.0));
        assert_eq!(split, DiffuseSplit::default());
    }

    #[test]
    fn single_surface_receives_all_solar() {
        let surfaces = vec![make_surface(20.0, 0.7, true)];
        let (absorbed, split) = distribute(&surfaces, 500.0, 200.0, TEST_ALT, TEST_AZ);
        // Single floor: sole surface gets all solar via normalized view factor.
        assert!(
            (absorbed[0] - 700.0).abs() < 1e-6,
            "single floor should absorb all solar, got {}",
            absorbed[0]
        );
        assert!(
            split.undistributed_w.abs() < 1e-6,
            "no reflection with normalized view factors, got {}",
            split.undistributed_w
        );
    }

    fn make_surface_with_rad_frac(
        area: f64,
        absorptance: f64,
        is_floor: bool,
        input_index: usize,
        radiation_frac: f64,
    ) -> InteriorSurfaceInfo {
        InteriorSurfaceInfo {
            state_index: 0,
            input_index,
            area_m2: area,
            azimuth_deg: 0.0,
            tilt_deg: if is_floor { 180.0 } else { 90.0 },
            emissivity: 0.9,
            radiation_frac,
            rad_res_k_w: 0.0,
            solar_absorptance: absorptance,
            is_floor,
            driving_temp: None,
        }
    }

    #[test]
    fn deposit_applies_radiation_frac_split() {
        let surfaces = vec![
            make_surface_with_rad_frac(40.0, 0.6, true, 0, 0.02),
            make_surface_with_rad_frac(30.0, 0.5, false, 1, 0.02),
        ];
        let beam = 600.0;
        let diffuse = 200.0;

        let mut absorbed = Vec::new();
        let split = compute_solar_distribution_into(
            &surfaces,
            &[],
            beam,
            diffuse,
            TEST_ALT,
            TEST_AZ,
            &mut absorbed,
        );

        let total_input = beam + diffuse;
        let total_absorbed: f64 = absorbed.iter().sum();
        assert!(
            (total_absorbed + split.total() - total_input).abs() < 1e-6,
            "energy conservation violated"
        );

        let mut u = DVector::zeros(3);
        let (_nodes_w, air_contribution) =
            deposit_solar_to_surface_nodes(&surfaces, &absorbed, &mut u);

        // With radiation_frac = 0.02, only 2% goes to surface nodes.
        assert!(
            (u[0] - absorbed[0] * 0.02).abs() < 1e-10,
            "floor surface node should receive radiation_frac share: u[0]={}, expected={}",
            u[0],
            absorbed[0] * 0.02
        );
        assert!(
            (u[1] - absorbed[1] * 0.02).abs() < 1e-10,
            "wall surface node should receive radiation_frac share: u[1]={}, expected={}",
            u[1],
            absorbed[1] * 0.02
        );

        // 98% goes to zone air.
        let expected_air = absorbed[0] * 0.98 + absorbed[1] * 0.98;
        assert!(
            (air_contribution - expected_air).abs() < 1e-10,
            "zone air should receive (1 - radiation_frac) share: got={}, expected={}",
            air_contribution,
            expected_air
        );

        // Energy conservation: surface deposits + air contribution = total absorbed.
        assert!(
            (u[0] + u[1] + air_contribution - total_absorbed).abs() < 1e-10,
            "energy conservation violated in deposition"
        );
    }

    #[test]
    fn only_floors_receive_full_beam_budget() {
        let surfaces = vec![make_surface(30.0, 0.6, true), make_surface(20.0, 0.6, true)];
        let (absorbed, split) = distribute(&surfaces, 1000.0, 0.0, TEST_ALT, TEST_AZ);
        // All surfaces are floors with same absorptance. Normalized: all beam distributed.
        let total_absorbed: f64 = absorbed.iter().sum();
        assert!(
            (total_absorbed - 1000.0).abs() < 1e-6,
            "only-floors: all beam should be distributed, got {total_absorbed}"
        );
        assert!(
            split.undistributed_w.abs() < 1e-6,
            "no reflection with normalized view factors, got {}",
            split.undistributed_w
        );
    }

    /// Cosine-model limits: floor at zenith, ceiling never, wall
    /// opposite the sun at the horizon, window-side wall never.
    #[test]
    fn beam_cosine_factor_limits() {
        // Floor (tilt 180): weight = sin(altitude): zenith → 1, horizon → 0,
        // below-horizon → clamped to 0 (never negative).
        assert!((beam_cosine_factor(180.0, 0.0, 90.0, 180.0) - 1.0).abs() < 1e-12);
        assert!(beam_cosine_factor(180.0, 0.0, 0.0, 180.0).abs() < 1e-12);
        assert_eq!(beam_cosine_factor(180.0, 0.0, -10.0, 180.0), 0.0);
        // Ceiling (tilt 0): never lit by direct beam.
        assert_eq!(beam_cosine_factor(0.0, 0.0, 45.0, 180.0), 0.0);
        // Wall opposite the sun at sunrise gets the full cos(0°) weight:
        // sun due east (azimuth 90°) → west wall (outward azimuth 270°).
        assert!((beam_cosine_factor(90.0, 270.0, 0.0, 90.0) - 1.0).abs() < 1e-12);
        // The wall the sun strikes from outside (east wall): interior face
        // in shadow → 0.
        assert_eq!(beam_cosine_factor(90.0, 90.0, 0.0, 90.0), 0.0);
        // At zenith, walls get nothing (all beam to the floor).
        assert_eq!(beam_cosine_factor(90.0, 0.0, 90.0, 180.0), 0.0);
    }

    /// Directional correctness through the full distribution. A south
    /// sun lands beam on the floor and the NORTH wall — never the ceiling
    /// or the south (window-side) wall. Guards the legacy sin-clamp's
    /// wrong-direction low-angle floor deposition.
    #[test]
    fn beam_lands_on_floor_and_opposite_wall() {
        let surfaces = vec![
            make_surface_oriented(48.0, 0.6, true, 180.0, 0.0), // floor
            make_surface_oriented(40.0, 0.5, false, 0.0, 0.0),  // ceiling
            make_surface_oriented(20.0, 0.5, false, 90.0, 0.0), // north wall
            make_surface_oriented(20.0, 0.5, false, 90.0, 180.0), // south wall
        ];
        let (absorbed, _) = distribute(&surfaces, 1000.0, 0.0, 60.0, 180.0);
        assert!(absorbed[0] > 0.0, "floor must receive beam at high sun");
        assert_eq!(absorbed[1], 0.0, "ceiling must never receive beam");
        assert!(absorbed[2] > 0.0, "north (opposite) wall must receive beam");
        assert_eq!(absorbed[3], 0.0, "south (window-side) wall gets no beam");
        let total: f64 = absorbed.iter().sum();
        assert!(absorbed[0] / total > 0.5, "floor dominates at high sun");

        // Sunrise (sun due east, altitude 5°): floor share collapses and the
        // WEST wall (opposite the sun) dominates — the case the legacy
        // sin-clamp got wrong-directionally.
        let surfaces2 = vec![
            make_surface_oriented(48.0, 0.6, true, 180.0, 0.0), // floor
            make_surface_oriented(20.0, 0.5, false, 90.0, 270.0), // west wall
            make_surface_oriented(20.0, 0.5, false, 90.0, 90.0), // east wall (window side)
        ];
        let (absorbed2, _) = distribute(&surfaces2, 1000.0, 0.0, 5.0, 90.0);
        let total2: f64 = absorbed2.iter().sum();
        assert!(
            // Geometric share at this fixture: west wall 20·0.5·cos(5°) =
            // 9.962 vs floor grazing 48·0.6·sin(5°) = 2.510 → 9.962/12.472
            // = 79.87% — the threshold must sit below the model's own exact
            // output for this geometry, with dominance margin.
            absorbed2[1] / total2 > 0.75,
            "west wall should dominate at eastern sunrise: share {:.0}%",
            absorbed2[1] / total2 * 100.0
        );
        assert_eq!(absorbed2[2], 0.0, "east (window-side) wall gets no beam");
        assert!(absorbed2[0] > 0.0, "floor still grazed at 5° altitude");
    }

    /// The zero-weight fallback (no face geometrically lit) must still
    /// conserve energy via the isotropic area×absorptance path.
    #[test]
    fn beam_no_lit_face_falls_back_isotropically_and_conserves() {
        // South-facing walls only (interiors face north); sun due north at
        // the horizon → nothing lit.
        let surfaces = vec![
            make_surface_oriented(30.0, 0.5, false, 90.0, 180.0),
            make_surface_oriented(30.0, 0.5, false, 90.0, 180.0),
        ];
        let (absorbed, split) = distribute(&surfaces, 800.0, 0.0, 0.0, 0.0);
        let total: f64 = absorbed.iter().sum();
        assert!(
            (total - 800.0).abs() < 1e-6,
            "fallback must still distribute the full beam (conservation), got {total}"
        );
        assert!(split.undistributed_w.abs() < 1e-6);
    }

    /// The zero-weight fallback must actually EXECUTE, and must put the beam
    /// on surfaces — not dump it to zone air as "reflected". The case above
    /// never reaches the fallback branch: a due-north sun at the horizon
    /// LIGHTS south-facing walls (cosine factor −cos0°·cos(180°) = +1), so
    /// it takes the normalized branch; and with equal areas the two branches
    /// give identical splits, so it cannot distinguish them. The
    /// discriminating input is a sun PARALLEL to every wall (cosine factor
    /// identically zero for all faces) with surfaces whose area×absorptance
    /// weights differ: the fallback's isotropic split is then the only
    /// outcome that both conserves energy and lands it on surface mass
    /// rather than instant zone-air gain. Dumping to air (absorbed = 0,
    /// reflected = beam) would pass every conservation assertion in the
    /// randomized suite and the test above.
    #[test]
    fn beam_parallel_to_all_walls_executes_fallback_and_lands_on_surfaces() {
        // Two north-outward walls (interior faces south), sun due east at
        // 45° altitude: the beam travels due west, grazing both faces —
        // cosine factor max(0, −cos45°·cos(90°) − sin45°·0) = 0 for each.
        let surfaces = vec![
            make_surface_oriented(30.0, 0.5, false, 90.0, 0.0),
            make_surface_oriented(10.0, 0.9, false, 90.0, 0.0),
        ];
        let (absorbed, split) = distribute(&surfaces, 800.0, 0.0, 45.0, 90.0);
        let total: f64 = absorbed.iter().sum();
        assert!(
            (total - 800.0).abs() < 1e-9,
            "the beam that entered must land on surface mass, got {total} W \
             absorbed (reflected {} W), dumping to zone air changes \
             window solar from mass-mediated to instant air gain",
            split.undistributed_w
        );
        assert!(
            split.undistributed_w.abs() < 1e-9,
            "fallback must not report the beam as reflected, got {} W",
            split.undistributed_w
        );
        // The fallback split is isotropic: area × absorptance share, NOT the
        // (all-zero) cosine weights. 30·0.5 = 15 vs 10·0.9 = 9 → 500 / 300.
        assert!(
            (absorbed[0] - 500.0).abs() < 1e-9 && (absorbed[1] - 300.0).abs() < 1e-9,
            "fallback split must be the area×absorptance share (500/300 W), \
             got {}/{} W",
            absorbed[0],
            absorbed[1]
        );
    }

    #[test]
    fn floor_absorbs_more_at_high_altitude() {
        let surfaces = vec![
            make_surface(40.0, 0.6, true),
            make_surface(40.0, 0.5, false),
            make_surface(20.0, 0.5, false),
        ];
        let beam = 1000.0;
        let (abs_high, _) = distribute(&surfaces, beam, 0.0, 70.0, TEST_AZ);
        let (abs_low, _) = distribute(&surfaces, beam, 0.0, 10.0, TEST_AZ);
        assert!(
            abs_high[0] > abs_low[0],
            "floor should absorb more at 70° ({}) than 10° ({})",
            abs_high[0],
            abs_low[0]
        );
        // At near-horizontal sun the floor share must collapse toward the
        // geometric sin limit: the legacy 0.3-clamp phantom-deposition
        // regression guard.
        let floor_low = abs_low[0] / abs_low.iter().sum::<f64>();
        assert!(
            floor_low < 0.35,
            "floor beam share at 10° altitude must stay near the geometric \
             limit, got {floor_low:.2}"
        );
    }

    // ---------------------------------------------------------------------------
    // Window absorbed-solar inward fraction
    // ---------------------------------------------------------------------------
    //
    // EnergyPlus SimpleGlazingSystem (Engineering Reference, Window Calculation
    // Module, Step 5) computes the inward-flowing fraction of glass-absorbed
    // solar via:
    //
    //   Fracinward = (Ro,s + 0.5 * Rl,w) / (Ro,s + Rl,w + Ri,s)
    //
    // where Ri,s and Ro,s are polynomial functions of `SHGC - Tsol` and
    // Rl,w = 1/U - Ri,w - Ro,w (glass resistance without film coefficients).
    // `hares_physics::solar::calculate_window_parameters` returns
    // `(transmittance, radiation_frac)`, and that `radiation_frac` is this
    // inward-flowing fraction `N_i`.

    /// A representative EnergyPlus Step 4/5 window recovers a physical glass
    /// absorptance: `α_sol = (SHGC - τ) / N_i` is finite and its diffuse-weighted
    /// back-absorption `τ_diffuse + α_sol` stays within 1. This is the bound
    /// `WindowSolarProperties::validate` enforces, checked here on optics produced
    /// by the real producer.
    #[test]
    fn representative_window_recovers_physical_glass_absorptance() {
        let shgc = 0.30_f64;
        let u = 1.8_f64;
        let r_glass = (1.0 / u - 0.17 - 0.03).max(0.0);
        let (transmittance, n_i) =
            hares_physics::solar::calculate_window_parameters(shgc, u, r_glass);
        assert!(n_i > 0.0 && n_i <= 1.0, "N_i must be in (0, 1], got {n_i}");
        let alpha_sol = (shgc - transmittance) / n_i;
        assert!(
            alpha_sol.is_finite() && alpha_sol >= 0.0,
            "α_sol={alpha_sol}"
        );
        let tau_diff = transmittance * GlazingCurve::from_u_shgc(u, shgc).diffuse_iam();
        assert!(
            tau_diff + alpha_sol <= 1.0 + 1e-12,
            "a real window must satisfy the diffuse realizability bound: \
             τ_diffuse {tau_diff} + α_sol {alpha_sol}"
        );
    }

    /// The window diffuse-share producer recovers the true glass absorptance
    /// `α_sol = (SHGC - τ) / N_i` from the SHGC decomposition. The distribution
    /// then applies `N_i` once, so the window's inward absorbed share is
    /// `area · (SHGC - τ)` and the enclosure's diffuse pool closes exactly.
    /// Multiplying by `N_i` twice would under-weight the back-absorption.
    #[test]
    fn window_diffuse_share_recovers_glass_absorptance_from_inward_fraction() {
        let area_m2 = 10.0;
        let shgc = 0.5;
        let transmittance = 0.3;
        let n_i = 0.5;
        let win = window_props(area_m2, shgc, shgc, transmittance, transmittance, n_i);
        let share = window_diffuse_share(&win, false);

        let alpha_sol = (shgc - transmittance) / n_i;
        let tau_diff = transmittance * win.glazing_curve.diffuse_iam();
        assert!(
            (share.alpha_weight - area_m2 * alpha_sol).abs() < 1e-12,
            "alpha_weight {} != area · (SHGC - τ) / N_i {}",
            share.alpha_weight,
            area_m2 * alpha_sol
        );
        assert!(
            (share.alpha_weight * share.n_i - area_m2 * (shgc - transmittance)).abs() < 1e-12,
            "alpha_weight · N_i {} != area · (SHGC - τ) {}",
            share.alpha_weight * share.n_i,
            area_m2 * (shgc - transmittance)
        );
        assert!((share.tau_weight - area_m2 * tau_diff).abs() < 1e-12);

        // One opaque surface of equal area closes the enclosure. The expected
        // opaque, leave-back-out and inward shares are closed-form from SUM1.
        let surfaces = vec![make_surface(area_m2, 0.5, false)];
        let diffuse = 240.0;
        let (absorbed, split) =
            compute_solar_distribution(&surfaces, &[share], 0.0, diffuse, TEST_ALT, TEST_AZ);
        let sum1 = area_m2 * 0.5 + share.weight();
        let expected_opaque = diffuse * area_m2 * 0.5 / sum1;
        let expected_out =
            diffuse * (share.tau_weight + share.alpha_weight * (1.0 - share.n_i)) / sum1;
        let expected_air = diffuse * share.alpha_weight * share.n_i / sum1;
        assert!(
            (absorbed[0] - expected_opaque).abs() < 1e-9,
            "{}",
            absorbed[0]
        );
        assert!(
            (split.window_out_w - expected_out).abs() < 1e-9,
            "{}",
            split.window_out_w
        );
        assert!(
            (split.window_air_w - expected_air).abs() < 1e-9,
            "{}",
            split.window_air_w
        );
        assert!(
            (absorbed[0] + split.window_out_w + split.window_air_w - diffuse).abs() < 1e-9,
            "the diffuse pool must close: {} + {} + {} != {diffuse}",
            absorbed[0],
            split.window_out_w,
            split.window_air_w
        );
    }

    /// A window that transmits all it absorbs (`SHGC == τ`) has zero glass
    /// absorptance, so its back-absorption weight is exactly zero even with a
    /// positive inward fraction.
    #[test]
    fn window_diffuse_share_is_zero_absorptance_when_shgc_equals_transmittance() {
        let win = window_props(8.0, 0.4, 0.4, 0.4, 0.4, 0.6);
        let share = window_diffuse_share(&win, false);
        assert_eq!(share.alpha_weight, 0.0);
        assert!(share.tau_weight > 0.0);
    }

    // ── Prepared-path differential tests ─────────────────────────────────────

    /// Builds a prepared zone from `InteriorSurfaceInfo` (ScriptF) surfaces.
    fn prepared_lwr_zone(
        surfaces: &[InteriorSurfaceInfo],
        config: &ThermalSolverConfig,
    ) -> PreparedSolarZone {
        let prepared = surfaces.iter().map(prepared_surface_lwr).collect();
        let area_m2 = surfaces.iter().map(|s| s.area_m2).collect();
        let solar_absorptance = surfaces.iter().map(|s| s.solar_absorptance).collect();
        PreparedSolarZone::new(
            ZoneId(1),
            prepared,
            area_m2,
            solar_absorptance,
            config,
            None,
        )
    }

    /// Builds a prepared zone from `InteriorSolarSurfaceInfo` (StarMesh).
    fn prepared_solar_zone(
        surfaces: &[InteriorSolarSurfaceInfo],
        config: &ThermalSolverConfig,
    ) -> PreparedSolarZone {
        let prepared = surfaces.iter().map(prepared_surface_solar).collect();
        let area_m2 = surfaces.iter().map(|s| s.area_m2).collect();
        let solar_absorptance = surfaces.iter().map(|s| s.solar_absorptance).collect();
        PreparedSolarZone::new(
            ZoneId(1),
            prepared,
            area_m2,
            solar_absorptance,
            config,
            None,
        )
    }

    /// The prepared path's precomputed `sin_tau`/`cos_tau` beam weights must
    /// reproduce `beam_cosine_factor` bit for bit across sun positions and
    /// surface orientations, including the clamped-to-zero low-sun cases.
    #[test]
    fn prepared_beam_weights_match_reference_bit_for_bit() {
        let surfaces = [
            make_surface(40.0, 0.6, true),                        // floor
            make_surface_oriented(20.0, 0.5, false, 90.0, 0.0),   // north wall
            make_surface_oriented(20.0, 0.5, false, 90.0, 180.0), // south wall
            make_surface_oriented(40.0, 0.5, false, 0.0, 0.0),    // ceiling
        ];
        let config = ThermalSolverConfig::new(ZoneId(1));
        let mut zone = prepared_lwr_zone(&surfaces, &config);

        let suns = [
            (45.0, 180.0),
            (5.0, 90.0),
            (0.0, 0.0),
            (90.0, 180.0),
            (70.0, 300.0),
            (-5.0, 180.0),
        ];
        for (stamp, &(alt, az)) in suns.iter().enumerate() {
            zone.stamp_beam_weights(alt, az, stamp as u64);
            let mut expected_sum = 0.0;
            for (i, s) in surfaces.iter().enumerate() {
                let expected = s.area_m2
                    * s.solar_absorptance
                    * beam_cosine_factor(s.tilt_deg, s.azimuth_deg, alt, az);
                assert_eq!(
                    zone.beam_weights[i].to_bits(),
                    expected.to_bits(),
                    "beam weight {i} at (alt={alt}, az={az}) diverged from the reference"
                );
                expected_sum += expected;
            }
            assert_eq!(
                zone.beam_weight_sum.to_bits(),
                expected_sum.to_bits(),
                "beam weight sum at (alt={alt}, az={az}) diverged"
            );
        }
    }

    /// The prepared distribution and deposit must reproduce the generic
    /// reference for `InteriorSurfaceInfo` (ScriptF) bit for bit, across
    /// beam-only, diffuse-only, mixed and zero pools.
    #[test]
    fn prepared_distribution_matches_reference_for_lwr_surfaces() {
        let surfaces = vec![
            make_surface_with_rad_frac(40.0, 0.6, true, 1, 0.2),
            make_surface_with_rad_frac(20.0, 0.5, false, 2, 0.35),
            make_surface_with_rad_frac(20.0, 0.7, false, 3, 0.5),
        ];
        let config = ThermalSolverConfig::new(ZoneId(1));
        let mut zone = prepared_lwr_zone(&surfaces, &config);

        let (alt, az) = (40.0, 200.0);
        zone.stamp_beam_weights(alt, az, 7);

        for &(beam, diffuse) in &[(800.0, 300.0), (0.0, 500.0), (500.0, 0.0), (0.0, 0.0)] {
            let mut prepared_absorbed = Vec::new();
            let prepared_split = zone.distribute(false, beam, diffuse, &mut prepared_absorbed);
            let mut reference_absorbed = Vec::new();
            let reference_split = compute_solar_distribution_into(
                &surfaces,
                &[],
                beam,
                diffuse,
                alt,
                az,
                &mut reference_absorbed,
            );
            assert_eq!(prepared_absorbed.len(), reference_absorbed.len());
            for (p, r) in prepared_absorbed.iter().zip(reference_absorbed.iter()) {
                assert_eq!(
                    p.to_bits(),
                    r.to_bits(),
                    "absorbed diverged at beam={beam}, diffuse={diffuse}"
                );
            }
            assert_eq!(
                prepared_split.undistributed_w.to_bits(),
                reference_split.undistributed_w.to_bits()
            );
            assert_eq!(
                prepared_split.window_out_w.to_bits(),
                reference_split.window_out_w.to_bits()
            );
            assert_eq!(
                prepared_split.window_air_w.to_bits(),
                reference_split.window_air_w.to_bits()
            );

            let mut u_prepared = DVector::zeros(5);
            let mut u_reference = DVector::zeros(5);
            let (nodes_p, air_p) = zone.deposit(&prepared_absorbed, &mut u_prepared);
            let (nodes_r, air_r) =
                deposit_solar_to_surface_nodes(&surfaces, &reference_absorbed, &mut u_reference);
            for i in 0..u_prepared.len() {
                assert_eq!(u_prepared[i].to_bits(), u_reference[i].to_bits());
            }
            assert_eq!(nodes_p.to_bits(), nodes_r.to_bits());
            assert_eq!(air_p.to_bits(), air_r.to_bits());
        }
    }

    /// The beam fallback (no face geometrically lit) must reproduce the
    /// reference's `beam_w · area · absorptance` association bit for bit: a
    /// precomputed `area × absorptance` product would associate differently
    /// and drift by a ULP.
    #[test]
    fn prepared_beam_fallback_matches_reference_bit_for_bit() {
        // All faces parallel to the beam (sun due east at 45°, walls facing
        // north): every cosine factor is zero, so the isotropic fallback runs.
        let surfaces = vec![
            make_surface_oriented(30.0, 0.5, false, 90.0, 0.0),
            make_surface_oriented(10.0, 0.9, false, 90.0, 0.0),
            make_surface_oriented(20.0, 0.7, false, 90.0, 0.0),
        ];
        let config = ThermalSolverConfig::new(ZoneId(1));
        let mut zone = prepared_lwr_zone(&surfaces, &config);
        let (alt, az) = (45.0, 90.0);
        zone.stamp_beam_weights(alt, az, 1);
        assert!(
            zone.beam_weight_sum <= 0.0,
            "the fixture must exercise the zero-weight fallback"
        );

        let mut prepared_absorbed = Vec::new();
        let prepared_split = zone.distribute(false, 800.0, 0.0, &mut prepared_absorbed);
        let mut reference_absorbed = Vec::new();
        let reference_split = compute_solar_distribution_into(
            &surfaces,
            &[],
            800.0,
            0.0,
            alt,
            az,
            &mut reference_absorbed,
        );
        for (p, r) in prepared_absorbed.iter().zip(reference_absorbed.iter()) {
            assert_eq!(
                p.to_bits(),
                r.to_bits(),
                "the beam fallback's area×absorptance association must match the reference"
            );
        }
        assert_eq!(
            prepared_split.undistributed_w.to_bits(),
            reference_split.undistributed_w.to_bits()
        );
    }

    /// The same differential for `InteriorSolarSurfaceInfo` (StarMesh), whose
    /// optional node index must deposit identically to the reference.
    #[test]
    fn prepared_distribution_matches_reference_for_solar_surfaces() {
        let surfaces = vec![
            InteriorSolarSurfaceInfo {
                input_index: Some(1),
                area_m2: 30.0,
                solar_absorptance: 0.6,
                radiation_frac: 0.25,
                is_floor: true,
                tilt_deg: 180.0,
                azimuth_deg: 0.0,
            },
            InteriorSolarSurfaceInfo {
                input_index: None,
                area_m2: 15.0,
                solar_absorptance: 0.5,
                radiation_frac: 0.4,
                is_floor: false,
                tilt_deg: 90.0,
                azimuth_deg: 90.0,
            },
        ];
        let config = ThermalSolverConfig::new(ZoneId(1));
        let mut zone = prepared_solar_zone(&surfaces, &config);

        let (alt, az) = (55.0, 250.0);
        zone.stamp_beam_weights(alt, az, 11);

        let mut prepared_absorbed = Vec::new();
        let prepared_split = zone.distribute(false, 600.0, 150.0, &mut prepared_absorbed);
        let mut reference_absorbed = Vec::new();
        let reference_split = compute_solar_distribution_into_solar(
            &surfaces,
            &[],
            600.0,
            150.0,
            alt,
            az,
            &mut reference_absorbed,
        );
        for (p, r) in prepared_absorbed.iter().zip(reference_absorbed.iter()) {
            assert_eq!(p.to_bits(), r.to_bits());
        }
        assert_eq!(
            prepared_split.undistributed_w.to_bits(),
            reference_split.undistributed_w.to_bits()
        );

        let mut u_prepared = DVector::zeros(4);
        let mut u_reference = DVector::zeros(4);
        let (nodes_p, air_p) = zone.deposit(&prepared_absorbed, &mut u_prepared);
        let (nodes_r, air_r) =
            deposit_solar_to_solar_surfaces(&surfaces, &reference_absorbed, &mut u_reference);
        for i in 0..u_prepared.len() {
            assert_eq!(u_prepared[i].to_bits(), u_reference[i].to_bits());
        }
        assert_eq!(nodes_p.to_bits(), nodes_r.to_bits());
        assert_eq!(air_p.to_bits(), air_r.to_bits());
    }

    /// A zone with two windows stores both seasons' shares, in sorted
    /// `window_ids_sorted` order, and `distribute` selects the requested
    /// season's set.
    #[test]
    fn prepared_seasonal_shares_match_reference() {
        let w1 = window_props(3.0, 0.5, 0.4, 0.42, 0.30, 0.45);
        let w2 = window_props(2.0, 0.6, 0.5, 0.55, 0.40, 0.30);
        let mut config = ThermalSolverConfig::new(ZoneId(1));
        config.window_properties.insert(10, w1);
        config.window_properties.insert(20, w2);
        config.window_zone_ids.insert(10, ZoneId(1));
        config.window_zone_ids.insert(20, ZoneId(1));
        config.window_ids_sorted = vec![10, 20];

        let surfaces = vec![
            make_surface_with_rad_frac(30.0, 0.5, true, 1, 0.2),
            make_surface_with_rad_frac(20.0, 0.6, false, 2, 0.3),
        ];
        let mut zone = prepared_lwr_zone(&surfaces, &config);

        let (alt, az) = (35.0, 150.0);
        zone.stamp_beam_weights(alt, az, 3);

        for is_winter in [false, true] {
            // Independent closed-form shares: `τ_diffuse = τ · diffuse_iam` and
            // `α_sol = (SHGC - τ) / N_i`. The reference must not call the
            // producer under test, or the comparison would be tautological.
            let windows: Vec<WindowDiffuseShare> = [&w1, &w2]
                .into_iter()
                .map(|w| {
                    let (shgc, transmittance) = if is_winter {
                        (w.winter_shgc, w.winter_transmittance)
                    } else {
                        (w.shgc, w.transmittance)
                    };
                    WindowDiffuseShare {
                        tau_weight: w.area_m2 * (transmittance * w.glazing_curve.diffuse_iam()),
                        alpha_weight: w.area_m2
                            * ((shgc - transmittance).max(0.0) / w.radiation_frac),
                        n_i: w.radiation_frac,
                    }
                })
                .collect();
            let mut prepared_absorbed = Vec::new();
            let prepared_split = zone.distribute(is_winter, 400.0, 250.0, &mut prepared_absorbed);
            let mut reference_absorbed = Vec::new();
            let reference_split = compute_solar_distribution_into(
                &surfaces,
                &windows,
                400.0,
                250.0,
                alt,
                az,
                &mut reference_absorbed,
            );
            for (p, r) in prepared_absorbed.iter().zip(reference_absorbed.iter()) {
                assert_eq!(p.to_bits(), r.to_bits(), "is_winter={is_winter}");
            }
            assert_eq!(
                prepared_split.window_out_w.to_bits(),
                reference_split.window_out_w.to_bits(),
                "is_winter={is_winter}"
            );
            assert_eq!(
                prepared_split.window_air_w.to_bits(),
                reference_split.window_air_w.to_bits(),
                "is_winter={is_winter}"
            );
            assert_eq!(
                prepared_split.undistributed_w.to_bits(),
                reference_split.undistributed_w.to_bits(),
                "is_winter={is_winter}"
            );
        }
    }

    fn window_props(
        area: f64,
        shgc: f64,
        winter_shgc: f64,
        transmittance: f64,
        winter_transmittance: f64,
        radiation_frac: f64,
    ) -> WindowSolarProperties {
        WindowSolarProperties {
            shgc,
            winter_shgc,
            u_factor_w_m2_k: 1.8,
            area_m2: area,
            transmittance,
            winter_transmittance,
            radiation_frac,
            glazing_curve: hares_physics::solar::GlazingCurve::from_u_shgc(1.8, shgc),
            tilt_deg: 90.0,
            azimuth_deg: 180.0,
            overhang: None,
        }
    }
}
