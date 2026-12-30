//! Longwave (thermal infrared) radiation exchange for building envelope surfaces.
//!
//! # Exterior longwave radiation (4-component EnergyPlus model)
//!
//! Each exterior surface exchanges radiation with four terms:
//!   - Ground hemisphere (T_ground = T_air per E+ standard), weighted by F_gnd
//!   - True sky radiance (cold), weighted by β × F_sky
//!   - Near-horizon air radiance (warm), weighted by (1 − β) × F_sky
//!
//! The net flux onto the surface is:
//!   Q_lw = ε·σ·A · [ F_gnd·(T_air⁴ − T_surf⁴)
//!                   + β·F_sky·(T_sky⁴ − T_surf⁴)
//!                   + (1−β)·F_sky·(T_air⁴ − T_surf⁴) ]
//!
//! View factors and β (EnergyPlus ERM 26.1 — Outside Surface Heat Balance: External Longwave Radiation):
//!   F_sky = 0.5·(1 + cos φ)          where φ is the surface tilt from horizontal
//!   F_gnd = 1 − F_sky = 0.5·(1 − cos φ)
//!   β     = √(0.5·(1 + cos φ)) = √(F_sky)
//!
//!   - Horizontal roof: φ = 0°  → F_sky = 1.0, β = 1.0
//!   - Vertical wall:   φ = 90° → F_sky = 0.5, β ≈ 0.707
//!
//! # Interior longwave radiation
//!
//! Within a zone, interior surfaces exchange radiation via area-weighted view
//! factors. For an N-surface zone the view-factor-weighted mean radiant
//! temperature T_mrt is computed, and each surface exchanging a net heat flux:
//!   Q_rad,i = h_r,i × A_i × (T_mrt - T_surf,i)
//!
//! where the linearised radiative heat transfer coefficient is:
//!   h_r = 4 × ε × σ × T_avg³    (W/(m²·K))
//!
//! This matches OCHRE's interior radiation model (area-weighted view factors,
//! iterative surface temperature update).
//!
//! # References
//! - EnergyPlus ERM 26.1 — Outside Surface Heat Balance: External Longwave Radiation
//! - ASHRAE HOF 2021, Ch. 25: "Heat, Air, and Moisture Control in Building Assemblies"
//! - OCHRE Envelope.py: `_solve_exterior_radiation`, `_solve_interior_radiation`

pub(crate) use hares_physics::constants::CELSIUS_TO_KELVIN;
pub use hares_physics::constants::STEFAN_BOLTZMANN;

/// Default emissivity for opaque building surfaces (walls, roof, floor).
/// EnergyPlus default; typical range 0.85–0.95.
pub const EMISSIVITY_DEFAULT: f64 = 0.90;

/// Emissivity for window glass (interior and exterior LWR).
/// Per OCHRE and EnergyPlus window module.
pub const EMISSIVITY_WINDOW: f64 = 0.84;

/// Emissivity for attic radiant barriers.
///
/// OCHRE overrides the default 0.90 emissivity to 0.05 for surfaces in the
/// attic zone when a radiant barrier is present. This matches reflective foil
/// products (aluminium facing), which have measured emissivities of 0.03–0.07.
pub const EMISSIVITY_RADIANT_BARRIER: f64 = 0.05;

/// Default solar absorptance for opaque building surfaces (exterior side).
///
/// EnergyPlus Material IDD default is 0.70 (the authoritative source).
/// OCHRE `Envelope.py:222` uses 0.60; we follow EnergyPlus here.
pub const SOLAR_ABSORPTANCE_DEFAULT: f64 = 0.70;

/// Default solar absorptance for interior-facing opaque surfaces.
///
/// EnergyPlus Material IDD default for `Solar_Absorptance` is 0.70
/// (the same value applies to both exterior and interior side).
/// Previously hardcoded to 0.6, which caused a 17% under-absorption of
/// interior solar for general HPXML simulations. BESTEST fixtures
/// explicitly set 0.6 so they are unaffected by this default change.
pub const INTERIOR_SOLAR_ABSORPTANCE_DEFAULT: f64 = 0.70;

/// Solar absorptance for attic radiant barriers.
///
/// Reflective foil has very low absorptance (high reflectivity).
/// Matches OCHRE `Envelope.py:222` for `radiant_barrier=True` in attic.
pub const SOLAR_ABSORPTANCE_RADIANT_BARRIER: f64 = 0.05;

/// `x^4` evaluated as a single explicit square-and-square. This keeps the
/// operation order deterministic instead of delegating it to `powi(4)`'s
/// target- and optimization-dependent LLVM lowering.
#[inline]
pub(crate) fn fourth_power(x: f64) -> f64 {
    let x2 = x * x;
    x2 * x2
}

// ─────────────────────────────────────────────────────────────────────────────
// Sky view factor
// ─────────────────────────────────────────────────────────────────────────────

/// Sky view factor for a surface tilted at `tilt_deg` from horizontal.
///
/// Uses the EnergyPlus Engineering Reference linear formula:
///   F_sky = 0.5 × (1 + cos φ)
///
/// # Arguments
/// * `tilt_deg` -- surface tilt from horizontal [°]; 0 = horizontal roof, 90 = vertical wall
///
/// # Returns
/// Sky view factor in `[0, 1]`.
///
/// # Examples
/// ```
/// use hares_envelope::longwave_radiation::sky_view_factor;
/// assert!((sky_view_factor(0.0) - 1.0).abs() < 1e-9);    // horizontal roof
/// assert!((sky_view_factor(90.0) - 0.5).abs() < 1e-9);   // vertical wall
/// ```
#[must_use]
pub fn sky_view_factor(tilt_deg: f64) -> f64 {
    debug_assert!(
        (-1e-6..=180.0 + 1e-6).contains(&tilt_deg),
        "sky_view_factor: tilt_deg={tilt_deg} outside [0°, 180°]"
    );
    let cos_phi = libm::cos(tilt_deg.to_radians());
    0.5 * (1.0 + cos_phi)
}

/// β factor separating true sky radiance from near-horizon air radiance.
///
/// β = √(F_sky) = √(0.5 × (1 + cos φ))
///
/// At β = 1 (horizontal roof), the entire sky hemisphere sees true sky radiance.
/// At β = 0 (inverted surface, φ = 180°), all sky radiance collapses to air temperature.
///
/// # Arguments
/// * `tilt_deg` -- surface tilt from horizontal [°]; 0 = horizontal roof, 90 = vertical wall
///
/// # Returns
/// β in `[0, 1]`.
#[must_use]
pub fn beta_factor(tilt_deg: f64) -> f64 {
    debug_assert!(
        (-1e-6..=180.0 + 1e-6).contains(&tilt_deg),
        "beta_factor: tilt_deg={tilt_deg} outside [0°, 180°]"
    );
    sky_view_factor(tilt_deg).sqrt()
}

// ─────────────────────────────────────────────────────────────────────────────
// Exterior longwave radiation
// ─────────────────────────────────────────────────────────────────────────────

/// Parameters for a single exterior surface.
#[derive(Debug, Clone, Copy)]
pub struct ExteriorSurface {
    /// Surface area (m²).
    pub area_m2: f64,
    /// Longwave emissivity [-], typically 0.90 for opaque, 0.84 for glass.
    pub emissivity: f64,
    /// Sky view factor [-]; use [`sky_view_factor`] or supply directly.
    pub sky_view_factor: f64,
    /// β factor splitting sky hemisphere into true-sky and near-horizon-air radiance.
    /// Use [`beta_factor`] or supply directly.
    pub beta: f64,
}

/// Net longwave radiation flux onto one exterior surface (W).
///
/// Positive = net heat gain onto the surface.
///
/// Implements the EnergyPlus 4-component model:
///   Q = ε·σ·A·[ F_gnd·(T_air⁴ − T_surf⁴)
///             + β·F_sky·(T_sky⁴ − T_surf⁴)
///             + (1−β)·F_sky·(T_air⁴ − T_surf⁴) ]
///
/// Ground temperature equals outdoor air temperature per E+ standard.
///
/// # Arguments
/// * `surface`     -- surface geometry and optical properties (including β)
/// * `t_sky_c`     -- effective sky temperature [°C]; if NaN (e.g. missing
///   EPW data), falls back to `t_air_c` so all terms collapse to air temperature
/// * `t_air_c`     -- outdoor air temperature [°C] (also used as ground temperature)
/// * `t_surface_c` -- actual exterior surface temperature [°C].  The caller
///   is responsible for converting RC-network node temperatures to true
///   surface temperatures by accounting for any film resistance; passing a
///   node temperature directly will introduce systematic error.
///
/// # Returns
/// Net longwave heat flux onto the surface (W). Negative means net emission.
#[must_use]
pub fn exterior_longwave_w(
    surface: &ExteriorSurface,
    t_sky_c: f64,
    t_air_c: f64,
    t_surface_c: f64,
) -> f64 {
    if surface.area_m2 == 0.0 {
        return 0.0;
    }
    debug_assert!(
        surface.area_m2 > 0.0,
        "exterior_longwave_w: area_m2={} must be positive",
        surface.area_m2
    );
    exterior_longwave_w_m2(surface, t_sky_c, t_air_c, t_surface_c) * surface.area_m2
}

/// Net longwave radiation flux density onto one exterior surface [W/m²].
///
/// Implements the EnergyPlus 4-component model per unit area:
///   q = ε·σ·[ F_gnd·(T⁴_air − T⁴_surf) + β·F_sky·(T⁴_sky − T⁴_surf)
///           + (1−β)·F_sky·(T⁴_air − T⁴_surf) ]
///
/// NaN handling for `t_sky_c` and the surface temperature contract are
/// identical to [`exterior_longwave_w`].
#[must_use]
pub fn exterior_longwave_w_m2(
    surface: &ExteriorSurface,
    t_sky_c: f64,
    t_air_c: f64,
    t_surface_c: f64,
) -> f64 {
    let t_sky_effective = if t_sky_c.is_nan() { t_air_c } else { t_sky_c };
    let f_sky = surface.sky_view_factor;
    let f_gnd = 1.0 - f_sky;
    let beta = surface.beta;
    let e = surface.emissivity * STEFAN_BOLTZMANN;
    let t_air_k4 = fourth_power(t_air_c + CELSIUS_TO_KELVIN);
    let t_sky_k4 = fourth_power(t_sky_effective + CELSIUS_TO_KELVIN);
    let t_surf_k4 = fourth_power(t_surface_c + CELSIUS_TO_KELVIN);
    e * ((f_gnd + (1.0 - beta) * f_sky) * (t_air_k4 - t_surf_k4)
        + beta * f_sky * (t_sky_k4 - t_surf_k4))
}

// ─────────────────────────────────────────────────────────────────────────────
// Interior longwave radiation
// ─────────────────────────────────────────────────────────────────────────────

/// Parameters for a single interior surface for zone radiation exchange.
#[derive(Debug, Clone, Copy)]
pub struct InteriorSurface {
    /// Surface area (m²).
    pub area_m2: f64,
    /// Longwave emissivity [-].
    pub emissivity: f64,
}

/// Linearised radiative heat transfer coefficient [W/(m²·K)].
///
/// h_r = 4 × ε × σ × T_avg³
///
/// where `t_avg_c` is a representative mean temperature of the participating
/// surfaces, usually close to the zone air temperature.
///
/// # Arguments
/// * `emissivity` -- surface emissivity [-]
/// * `t_avg_c`    -- representative average temperature [°C]
#[must_use]
pub fn linearised_h_r(emissivity: f64, t_avg_c: f64) -> f64 {
    hares_physics::constants::linearised_h_rad(emissivity, t_avg_c + CELSIUS_TO_KELVIN)
}

/// Net longwave radiation exchange for each interior surface in a zone (W).
///
/// Returns a `Vec<f64>` of net fluxes (positive = net gain, negative = net
/// loss) corresponding 1-to-1 with the input `surfaces` slice.
///
/// This uses the area-and-emissivity weighted mean radiant temperature
/// (MRT) approach with a linearised Stefan-Boltzmann coefficient, which
/// matches OCHRE's interior radiation model.
///
/// The view factor for surface i is:
///   F_i = A_i · ε_i / Σ(A_j · ε_j)
///
/// The MRT seen by surface i is the emissivity-area weighted mean of the
/// outgoing fluxes of all other surfaces (i.e. the total radiosity):
///   J_total = Σ_j (ε_j · σ · A_j · T_j⁴)
///   J_in,i  = J_total · F_i   (view-factor-weighted incoming radiation)
///   Q_net,i = J_in,i - ε_i · σ · A_i · T_surf,i⁴
///
/// # Arguments
/// * `surfaces`      -- slice of interior surface parameters
/// * `t_surfaces_c`  -- actual surface temperatures [°C], same length as
///   `surfaces`.  The caller must supply true surface temperatures
///   (accounting for any film resistance), not RC-network node temperatures.
///
/// # Returns
/// Net LW heat flux for each surface (W).  The sum is zero by energy conservation.
///
/// # Panics
/// Does not panic; returns all-zeros if `surfaces` is empty or total area is zero.
#[must_use]
pub fn interior_longwave_net_w(surfaces: &[InteriorSurface], t_surfaces_c: &[f64]) -> Vec<f64> {
    debug_assert_eq!(surfaces.len(), t_surfaces_c.len());
    let n = surfaces.len();
    if n == 0 {
        return Vec::new();
    }

    // Total emissivity-area factor (denominator of view factors)
    let total_ea: f64 = surfaces.iter().map(|s| s.area_m2 * s.emissivity).sum();
    if total_ea <= 0.0 {
        return vec![0.0; n];
    }

    // Outgoing radiosity per surface [W] = ε_i · σ · A_i · T_i⁴
    let out_w: Vec<f64> = surfaces
        .iter()
        .zip(t_surfaces_c.iter())
        .map(|(s, &t_c)| {
            s.emissivity * STEFAN_BOLTZMANN * s.area_m2 * fourth_power(t_c + CELSIUS_TO_KELVIN)
        })
        .collect();

    // Total outgoing radiosity [W]
    let total_out: f64 = out_w.iter().sum();

    // Net flux for each surface: incoming (view-factor-weighted total) minus outgoing
    surfaces
        .iter()
        .zip(out_w.iter())
        .map(|(s, &q_out)| {
            let view_factor = s.area_m2 * s.emissivity / total_ea;
            let q_in = total_out * view_factor;
            q_in - q_out
        })
        .collect()
}

/// Pre-computed interior LWR exchange coefficients for an N-surface enclosure.
///
/// Uses area-emissivity weighted view factors (`F_i = A_i·ε_i / Σ A_j·ε_j`)
/// with full T⁴ Stefan-Boltzmann radiation. Energy conservation guaranteed
/// by construction (Σ q_i = 0).
///
/// Pre-computes `total_ea` and per-surface `ε·σ·A` factors at init to avoid
/// redundant arithmetic per timestep. The expensive T⁴ evaluation runs per
/// timestep via `net_flux_w()`.
#[derive(Debug, Clone)]
pub struct ScriptFCoefficients {
    /// Per-surface emissivity × σ × area [W/K⁴].
    e_sigma_a: Vec<f64>,
    /// Per-surface radiosity weights: `(A_i·ε_i) / Σ(A_j·ε_j)`.
    radiosity_weights: Vec<f64>,
    /// Total emissivity-area factor: `Σ(A_i·ε_i)`.
    total_ea: f64,
}

impl ScriptFCoefficients {
    /// Pre-compute exchange coefficients from surface properties.
    ///
    /// Caches `ε·σ·A` factors and view factors to avoid per-timestep recomputation.
    #[must_use]
    pub fn compute(surfaces: &[InteriorSurface]) -> Self {
        let total_ea: f64 = surfaces.iter().map(|s| s.area_m2 * s.emissivity).sum();
        let radiosity_weights: Vec<f64> = if total_ea > 0.0 {
            surfaces
                .iter()
                .map(|s| s.area_m2 * s.emissivity / total_ea)
                .collect()
        } else {
            let n = surfaces.len().max(1) as f64;
            vec![1.0 / n; surfaces.len()]
        };
        let e_sigma_a: Vec<f64> = surfaces
            .iter()
            .map(|s| s.emissivity * STEFAN_BOLTZMANN * s.area_m2)
            .collect();
        Self {
            e_sigma_a,
            radiosity_weights,
            total_ea,
        }
    }

    /// Compute net interior LWR flux per surface (W) using exact T⁴ radiosity.
    ///
    /// Uses pre-computed radiosity weights with full Stefan-Boltzmann T⁴ radiation.
    /// Energy-conserving by construction (Σ q_i = 0).
    ///
    /// Returns vec of net fluxes (W). Positive = surface gains heat.
    #[must_use]
    pub fn net_flux_w(&self, t_surfaces_c: &[f64]) -> Vec<f64> {
        let n = self.e_sigma_a.len();
        debug_assert_eq!(
            n,
            t_surfaces_c.len(),
            "surface count mismatch in ScriptF: e_sigma_a.len()={n}, t_surfaces_c.len()={}",
            t_surfaces_c.len()
        );
        if n == 0 || t_surfaces_c.len() != n {
            return vec![0.0; t_surfaces_c.len()];
        }
        // Guard against NaN/Inf temperatures which would corrupt the T⁴ calculation.
        if t_surfaces_c.iter().any(|t| !t.is_finite()) {
            return vec![0.0; n];
        }
        if self.total_ea <= 0.0 {
            return vec![0.0; n];
        }

        // Two-pass: first compute J_total, then compute q_net in a single Vec.
        // J_out_i = ε_i·σ·A_i·T_i⁴; J_total = Σ J_out_i
        // q_i = J_total × weight_i - J_out_i
        //
        // Pass 1: compute J_out per surface into the output vec, accumulate total.
        let mut q_net = Vec::with_capacity(n);
        let mut total_out = 0.0_f64;
        for (&esa, &t_c) in self.e_sigma_a.iter().zip(t_surfaces_c.iter()) {
            let j_out = esa * fourth_power(t_c + CELSIUS_TO_KELVIN);
            q_net.push(j_out);
            total_out += j_out;
        }
        // Pass 2: transform J_out → net flux in-place (no second allocation).
        for (qi, &w) in q_net.iter_mut().zip(self.radiosity_weights.iter()) {
            *qi = total_out * w - *qi;
        }
        q_net
    }

    /// Like `net_flux_w` but writes into a caller-owned buffer.
    pub fn net_flux_w_into(&self, t_surfaces_c: &[f64], buf: &mut Vec<f64>) {
        buf.clear();
        buf.resize(t_surfaces_c.len(), 0.0);
        self.net_flux_w_into_slice(t_surfaces_c, buf);
    }

    /// Exact-minus-linearised interior longwave net-flux correction per
    /// surface (W), relative to the baked 293.15 K StarMesh linearisation.
    ///
    /// Uses the caller's precomputed `area_emissivity` (`A * eps`) and
    /// `linear_h_area` (`h_r(eps, 293.15 K) * A`) factors so the hot path
    /// computes the exact T^4 flux and its linearised reference in one
    /// allocation-free pass. Invalid shapes or non-finite temperatures write
    /// zeros.
    #[inline(always)]
    pub(crate) fn exact_correction_w_into_slice(
        &self,
        area_emissivity: &[f64],
        linear_h_area: &[f64],
        t_surfaces_c: &[f64],
        out: &mut [f64],
    ) {
        if self.e_sigma_a.len() == 6
            && area_emissivity.len() == 6
            && linear_h_area.len() == 6
            && t_surfaces_c.len() == 6
            && out.len() == 6
        {
            let area = area_emissivity.try_into().expect("length checked above");
            let linear = linear_h_area.try_into().expect("length checked above");
            let temps = t_surfaces_c.try_into().expect("length checked above");
            let out = out.try_into().expect("length checked above");
            self.exact_correction_fixed::<6>(area, linear, temps, out);
            return;
        }
        if self.e_sigma_a.len() == 13
            && area_emissivity.len() == 13
            && linear_h_area.len() == 13
            && t_surfaces_c.len() == 13
            && out.len() == 13
        {
            let area = area_emissivity.try_into().expect("length checked above");
            let linear = linear_h_area.try_into().expect("length checked above");
            let temps = t_surfaces_c.try_into().expect("length checked above");
            let out = out.try_into().expect("length checked above");
            self.exact_correction_fixed::<13>(area, linear, temps, out);
            return;
        }
        if self.e_sigma_a.len() == 14
            && area_emissivity.len() == 14
            && linear_h_area.len() == 14
            && t_surfaces_c.len() == 14
            && out.len() == 14
        {
            let area = area_emissivity.try_into().expect("length checked above");
            let linear = linear_h_area.try_into().expect("length checked above");
            let temps = t_surfaces_c.try_into().expect("length checked above");
            let out = out.try_into().expect("length checked above");
            self.exact_correction_fixed::<14>(area, linear, temps, out);
            return;
        }
        self.exact_correction_impl(area_emissivity, linear_h_area, t_surfaces_c, out);
    }

    /// Exact-minus-linearised interior longwave correction and its analytic
    /// Jacobian with respect to the surface temperatures, evaluated in one
    /// pass over the enclosure. `jacobian` is written row-major
    /// (`d correction_i / d temperature_j`); non-finite temperatures or
    /// invalid shapes write zeros to both outputs.
    #[cfg(test)]
    pub(crate) fn exact_correction_and_jacobian_w_into_slice(
        &self,
        area_emissivity: &[f64],
        linear_h_area: &[f64],
        t_surfaces_c: &[f64],
        out: &mut [f64],
        jacobian: &mut [f64],
    ) {
        let n = self.e_sigma_a.len();
        if n == 6
            && area_emissivity.len() == 6
            && linear_h_area.len() == 6
            && t_surfaces_c.len() == 6
            && out.len() == 6
            && jacobian.len() == 36
        {
            let area = area_emissivity.try_into().expect("length checked above");
            let linear = linear_h_area.try_into().expect("length checked above");
            let temps = t_surfaces_c.try_into().expect("length checked above");
            let out = out.try_into().expect("length checked above");
            self.exact_correction_and_jacobian_fixed::<6>(area, linear, temps, out, jacobian);
            return;
        }
        self.exact_correction_and_jacobian_impl(
            area_emissivity,
            linear_h_area,
            t_surfaces_c,
            out,
            jacobian,
        );
    }

    /// Exact-minus-linearised correction with the per-surface derivative row
    /// factors: `jacobian[i][j] = diag[i] * delta_ij + weight[i] * d_total[j]
    ///   - linear[i] * ea_weight[j]`. The caller can project this rank-two
    ///     Jacobian onto a response basis without materialising the full matrix.
    #[inline(always)]
    pub(crate) fn exact_correction_and_row_factors_w_into_slice(
        &self,
        area_emissivity: &[f64],
        linear_h_area: &[f64],
        t_surfaces_c: &[f64],
        out: &mut [f64],
        diag: &mut [f64],
        d_total: &mut [f64],
    ) {
        let n = self.e_sigma_a.len();
        if n == 6
            && area_emissivity.len() == 6
            && linear_h_area.len() == 6
            && t_surfaces_c.len() == 6
            && out.len() == 6
            && diag.len() == 6
            && d_total.len() == 6
        {
            let area = area_emissivity.try_into().expect("length checked above");
            let linear = linear_h_area.try_into().expect("length checked above");
            let temps = t_surfaces_c.try_into().expect("length checked above");
            let out = out.try_into().expect("length checked above");
            let diag = diag.try_into().expect("length checked above");
            let d_total = d_total.try_into().expect("length checked above");
            self.exact_correction_and_row_factors_fixed::<6>(
                area, linear, temps, out, diag, d_total,
            );
            return;
        }
        if n == 13
            && area_emissivity.len() == 13
            && linear_h_area.len() == 13
            && t_surfaces_c.len() == 13
            && out.len() == 13
            && diag.len() == 13
            && d_total.len() == 13
        {
            let area = area_emissivity.try_into().expect("length checked above");
            let linear = linear_h_area.try_into().expect("length checked above");
            let temps = t_surfaces_c.try_into().expect("length checked above");
            let out = out.try_into().expect("length checked above");
            let diag = diag.try_into().expect("length checked above");
            let d_total = d_total.try_into().expect("length checked above");
            self.exact_correction_and_row_factors_fixed::<13>(
                area, linear, temps, out, diag, d_total,
            );
            return;
        }
        if n == 14
            && area_emissivity.len() == 14
            && linear_h_area.len() == 14
            && t_surfaces_c.len() == 14
            && out.len() == 14
            && diag.len() == 14
            && d_total.len() == 14
        {
            let area = area_emissivity.try_into().expect("length checked above");
            let linear = linear_h_area.try_into().expect("length checked above");
            let temps = t_surfaces_c.try_into().expect("length checked above");
            let out = out.try_into().expect("length checked above");
            let diag = diag.try_into().expect("length checked above");
            let d_total = d_total.try_into().expect("length checked above");
            self.exact_correction_and_row_factors_fixed::<14>(
                area, linear, temps, out, diag, d_total,
            );
            return;
        }
        self.exact_correction_and_row_factors_impl(
            area_emissivity,
            linear_h_area,
            t_surfaces_c,
            out,
            diag,
            d_total,
        );
    }

    fn exact_correction_and_row_factors_fixed<const N: usize>(
        &self,
        area_emissivity: &[f64; N],
        linear_h_area: &[f64; N],
        t_surfaces_c: &[f64; N],
        out: &mut [f64; N],
        diag: &mut [f64; N],
        d_total: &mut [f64; N],
    ) {
        let esa: &[f64; N] = self
            .e_sigma_a
            .as_slice()
            .try_into()
            .expect("coefficient count matches enclosure");
        let weights: &[f64; N] = self
            .radiosity_weights
            .as_slice()
            .try_into()
            .expect("weight count matches enclosure");
        if self.total_ea <= 0.0 || t_surfaces_c.iter().any(|t| !t.is_finite()) {
            out.fill(0.0);
            diag.fill(0.0);
            d_total.fill(0.0);
            return;
        }
        let mut total_out = 0.0_f64;
        let mut weighted_temp = 0.0_f64;
        for i in 0..N {
            let t_c = t_surfaces_c[i];
            let j_out = esa[i] * fourth_power(t_c + CELSIUS_TO_KELVIN);
            out[i] = j_out;
            total_out += j_out;
            weighted_temp += area_emissivity[i] * t_c;
            let t_k = t_c + CELSIUS_TO_KELVIN;
            let t3 = t_k * t_k * t_k;
            let four_esa_t3 = 4.0 * esa[i] * t3;
            d_total[i] = four_esa_t3;
            diag[i] = linear_h_area[i] - four_esa_t3;
        }
        let t_mrt = weighted_temp / self.total_ea;
        for i in 0..N {
            let exact = total_out * weights[i] - out[i];
            let linear = linear_h_area[i] * (t_mrt - t_surfaces_c[i]);
            out[i] = exact - linear;
            let _ = diag[i];
        }
    }

    fn exact_correction_and_row_factors_impl(
        &self,
        area_emissivity: &[f64],
        linear_h_area: &[f64],
        t_surfaces_c: &[f64],
        out: &mut [f64],
        diag: &mut [f64],
        d_total: &mut [f64],
    ) {
        let n = self.e_sigma_a.len();
        let valid = n > 0
            && area_emissivity.len() == n
            && linear_h_area.len() == n
            && t_surfaces_c.len() == n
            && out.len() == n
            && diag.len() == n
            && d_total.len() == n
            && self.total_ea > 0.0
            && t_surfaces_c.iter().all(|t| t.is_finite());
        if !valid {
            out.fill(0.0);
            diag.fill(0.0);
            d_total.fill(0.0);
            return;
        }
        let mut total_out = 0.0_f64;
        let mut weighted_temp = 0.0_f64;
        for i in 0..n {
            let t_c = t_surfaces_c[i];
            let j_out = self.e_sigma_a[i] * fourth_power(t_c + CELSIUS_TO_KELVIN);
            out[i] = j_out;
            total_out += j_out;
            weighted_temp += area_emissivity[i] * t_c;
            let t_k = t_c + CELSIUS_TO_KELVIN;
            let t3 = t_k * t_k * t_k;
            let four_esa_t3 = 4.0 * self.e_sigma_a[i] * t3;
            d_total[i] = four_esa_t3;
            diag[i] = linear_h_area[i] - four_esa_t3;
        }
        let t_mrt = weighted_temp / self.total_ea;
        for i in 0..n {
            let exact = total_out * self.radiosity_weights[i] - out[i];
            let linear = linear_h_area[i] * (t_mrt - t_surfaces_c[i]);
            out[i] = exact - linear;
        }
    }

    /// Per-surface radiosity weights `A_i * eps_i / sum(A * eps)`.
    #[must_use]
    pub(crate) fn radiosity_weights(&self) -> &[f64] {
        &self.radiosity_weights
    }

    /// Total enclosure emissivity-area factor `sum(A * eps)`.
    #[must_use]
    pub(crate) fn total_ea(&self) -> f64 {
        self.total_ea
    }

    #[cfg(test)]
    fn exact_correction_and_jacobian_fixed<const N: usize>(
        &self,
        area_emissivity: &[f64; N],
        linear_h_area: &[f64; N],
        t_surfaces_c: &[f64; N],
        out: &mut [f64; N],
        jacobian: &mut [f64],
    ) {
        let esa: &[f64; N] = self
            .e_sigma_a
            .as_slice()
            .try_into()
            .expect("coefficient count matches enclosure");
        let weights: &[f64; N] = self
            .radiosity_weights
            .as_slice()
            .try_into()
            .expect("weight count matches enclosure");
        if self.total_ea <= 0.0 || t_surfaces_c.iter().any(|t| !t.is_finite()) {
            out.fill(0.0);
            jacobian[..N * N].fill(0.0);
            return;
        }
        let mut total_out = 0.0_f64;
        let mut weighted_temp = 0.0_f64;
        for i in 0..N {
            let t_c = t_surfaces_c[i];
            let j_out = esa[i] * fourth_power(t_c + CELSIUS_TO_KELVIN);
            out[i] = j_out;
            total_out += j_out;
            weighted_temp += area_emissivity[i] * t_c;
        }
        let t_mrt = weighted_temp / self.total_ea;
        let inv_total_ea = 1.0 / self.total_ea;
        for j in 0..N {
            let t_k = t_surfaces_c[j] + CELSIUS_TO_KELVIN;
            let t3 = t_k * t_k * t_k;
            let d_total_j = 4.0 * esa[j] * t3;
            let ea_weight = area_emissivity[j] * inv_total_ea;
            for i in 0..N {
                let mut derivative = d_total_j * weights[i] - linear_h_area[i] * ea_weight;
                if i == j {
                    derivative += linear_h_area[i] - 4.0 * esa[i] * t3;
                }
                jacobian[i * N + j] = derivative;
            }
        }
        for i in 0..N {
            let exact = total_out * weights[i] - out[i];
            let linear = linear_h_area[i] * (t_mrt - t_surfaces_c[i]);
            out[i] = exact - linear;
        }
    }

    #[cfg(test)]
    fn exact_correction_and_jacobian_impl(
        &self,
        area_emissivity: &[f64],
        linear_h_area: &[f64],
        t_surfaces_c: &[f64],
        out: &mut [f64],
        jacobian: &mut [f64],
    ) {
        let n = self.e_sigma_a.len();
        let valid = n > 0
            && area_emissivity.len() == n
            && linear_h_area.len() == n
            && t_surfaces_c.len() == n
            && out.len() == n
            && jacobian.len() == n * n
            && self.total_ea > 0.0
            && t_surfaces_c.iter().all(|t| t.is_finite());
        if !valid {
            out.fill(0.0);
            jacobian.fill(0.0);
            return;
        }
        let mut total_out = 0.0_f64;
        let mut weighted_temp = 0.0_f64;
        for i in 0..n {
            let t_c = t_surfaces_c[i];
            let j_out = self.e_sigma_a[i] * fourth_power(t_c + CELSIUS_TO_KELVIN);
            out[i] = j_out;
            total_out += j_out;
            weighted_temp += area_emissivity[i] * t_c;
        }
        let t_mrt = weighted_temp / self.total_ea;
        let inv_total_ea = 1.0 / self.total_ea;
        for j in 0..n {
            let t_k = t_surfaces_c[j] + CELSIUS_TO_KELVIN;
            let t3 = t_k * t_k * t_k;
            let d_total_j = 4.0 * self.e_sigma_a[j] * t3;
            let ea_weight = area_emissivity[j] * inv_total_ea;
            for i in 0..n {
                let mut derivative =
                    d_total_j * self.radiosity_weights[i] - linear_h_area[i] * ea_weight;
                if i == j {
                    derivative += linear_h_area[i] - 4.0 * self.e_sigma_a[i] * t3;
                }
                jacobian[i * n + j] = derivative;
            }
        }
        for i in 0..n {
            let exact = total_out * self.radiosity_weights[i] - out[i];
            let linear = linear_h_area[i] * (t_mrt - t_surfaces_c[i]);
            out[i] = exact - linear;
        }
    }

    fn exact_correction_fixed<const N: usize>(
        &self,
        area_emissivity: &[f64; N],
        linear_h_area: &[f64; N],
        t_surfaces_c: &[f64; N],
        out: &mut [f64; N],
    ) {
        let esa: &[f64; N] = self
            .e_sigma_a
            .as_slice()
            .try_into()
            .expect("coefficient count matches enclosure");
        let weights: &[f64; N] = self
            .radiosity_weights
            .as_slice()
            .try_into()
            .expect("weight count matches enclosure");
        if self.total_ea <= 0.0 || t_surfaces_c.iter().any(|t| !t.is_finite()) {
            out.fill(0.0);
            return;
        }
        let mut total_out = 0.0_f64;
        let mut weighted_temp = 0.0_f64;
        for i in 0..N {
            let t_c = t_surfaces_c[i];
            let j_out = esa[i] * fourth_power(t_c + CELSIUS_TO_KELVIN);
            out[i] = j_out;
            total_out += j_out;
            weighted_temp += area_emissivity[i] * t_c;
        }
        let t_mrt = weighted_temp / self.total_ea;
        for i in 0..N {
            let exact = total_out * weights[i] - out[i];
            let linear = linear_h_area[i] * (t_mrt - t_surfaces_c[i]);
            out[i] = exact - linear;
        }
    }

    fn exact_correction_impl(
        &self,
        area_emissivity: &[f64],
        linear_h_area: &[f64],
        t_surfaces_c: &[f64],
        out: &mut [f64],
    ) {
        let n = self.e_sigma_a.len();
        let valid = n > 0
            && area_emissivity.len() == n
            && linear_h_area.len() == n
            && t_surfaces_c.len() == n
            && out.len() == n
            && self.total_ea > 0.0
            && t_surfaces_c.iter().all(|t| t.is_finite());
        if !valid {
            out.fill(0.0);
            return;
        }

        let mut total_out = 0.0_f64;
        let mut weighted_temp = 0.0_f64;
        for i in 0..n {
            let t_c = t_surfaces_c[i];
            let j_out = self.e_sigma_a[i] * fourth_power(t_c + CELSIUS_TO_KELVIN);
            out[i] = j_out;
            total_out += j_out;
            weighted_temp += area_emissivity[i] * t_c;
        }
        let t_mrt = weighted_temp / self.total_ea;
        for i in 0..n {
            let exact = total_out * self.radiosity_weights[i] - out[i];
            let linear = linear_h_area[i] * (t_mrt - t_surfaces_c[i]);
            out[i] = exact - linear;
        }
    }

    /// Like [`Self::net_flux_w_into`] but writes into a fixed-size caller
    /// slice, so a preallocated hot-path scratch never changes length or
    /// allocates.
    pub fn net_flux_w_into_slice(&self, t_surfaces_c: &[f64], out: &mut [f64]) {
        let n = self.e_sigma_a.len();
        if n == 0 || t_surfaces_c.len() != n || out.len() != n {
            out.fill(0.0);
            return;
        }
        if self.total_ea <= 0.0 || t_surfaces_c.iter().any(|t| !t.is_finite()) {
            out.fill(0.0);
            return;
        }

        let mut total_out = 0.0_f64;
        for (slot, (&esa, &t_c)) in out
            .iter_mut()
            .zip(self.e_sigma_a.iter().zip(t_surfaces_c.iter()))
        {
            let j_out = esa * fourth_power(t_c + CELSIUS_TO_KELVIN);
            *slot = j_out;
            total_out += j_out;
        }
        for (qi, &w) in out.iter_mut().zip(self.radiosity_weights.iter()) {
            *qi = total_out * w - *qi;
        }
    }
}

/// Linearised net interior longwave radiation for each surface (W).
///
/// This is a faster, linear approximation that avoids T⁴ per timestep.
/// Useful when an analytic linearisation around an operating point is
/// acceptable (e.g. for embedding in the state-space matrix).
///
/// h_r is computed once at the zone air temperature, then:
///   Q_net,i = h_r × A_i × (T_mrt - T_surf,i)
///
/// where T_mrt is the area-weighted mean surface temperature.
///
/// # Arguments
/// * `surfaces`     -- interior surface parameters
/// * `t_surfaces_c` -- actual surface temperatures [°C].  The caller must
///   supply true surface temperatures (accounting for any film resistance),
///   not RC-network node temperatures.
/// * `t_zone_c`     -- zone air temperature used for h_r linearisation [°C]
#[must_use]
pub fn interior_longwave_linearised_w(
    surfaces: &[InteriorSurface],
    t_surfaces_c: &[f64],
    t_zone_c: f64,
) -> Vec<f64> {
    debug_assert_eq!(surfaces.len(), t_surfaces_c.len());
    let n = surfaces.len();
    if n == 0 {
        return Vec::new();
    }

    // Emissivity-area weighted mean radiant temperature [°C].
    // Matches OCHRE's interior radiation model: surfaces with higher ε·A
    // contribute proportionally more to the radiative environment seen by
    // other surfaces.
    let total_ea: f64 = surfaces.iter().map(|s| s.area_m2 * s.emissivity).sum();
    if total_ea <= 0.0 {
        return vec![0.0; n];
    }
    let t_mrt: f64 = surfaces
        .iter()
        .zip(t_surfaces_c.iter())
        .map(|(s, &t)| s.area_m2 * s.emissivity * t)
        .sum::<f64>()
        / total_ea;

    surfaces
        .iter()
        .zip(t_surfaces_c.iter())
        .map(|(s, &t_surf)| {
            let h_r = linearised_h_r(s.emissivity, t_zone_c);
            h_r * s.area_m2 * (t_mrt - t_surf)
        })
        .collect()
}

/// Like `interior_longwave_linearised_w` but writes into a caller-owned buffer.
pub fn interior_longwave_linearised_w_into(
    surfaces: &[InteriorSurface],
    t_surfaces_c: &[f64],
    t_zone_c: f64,
    buf: &mut Vec<f64>,
) {
    buf.clear();
    buf.resize(surfaces.len(), 0.0);
    interior_longwave_linearised_w_into_slice(surfaces, t_surfaces_c, t_zone_c, buf);
}

/// Like [`interior_longwave_linearised_w_into`] but writes into a fixed-size
/// caller slice, so a preallocated hot-path scratch never resizes or
/// allocates.
pub fn interior_longwave_linearised_w_into_slice(
    surfaces: &[InteriorSurface],
    t_surfaces_c: &[f64],
    t_zone_c: f64,
    out: &mut [f64],
) {
    let n = surfaces.len();
    if n == 0 || t_surfaces_c.len() != n || out.len() != n {
        out.fill(0.0);
        return;
    }

    let total_ea: f64 = surfaces.iter().map(|s| s.area_m2 * s.emissivity).sum();
    if !(total_ea.is_finite() && total_ea > 0.0) || t_surfaces_c.iter().any(|t| !t.is_finite()) {
        out.fill(0.0);
        return;
    }
    let t_mrt: f64 = surfaces
        .iter()
        .zip(t_surfaces_c.iter())
        .map(|(s, &t)| s.area_m2 * s.emissivity * t)
        .sum::<f64>()
        / total_ea;

    for ((slot, s), &t_surf) in out.iter_mut().zip(surfaces.iter()).zip(t_surfaces_c.iter()) {
        let h_r = linearised_h_r(s.emissivity, t_zone_c);
        *slot = h_r * s.area_m2 * (t_mrt - t_surf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fourth_power_preserves_legacy_powi_bits() {
        // The migration must not perturb radiation results, including at IEEE
        // underflow/overflow boundaries and inputs where square-and-square
        // (`(x * x) * (x * x)`) differs from left-associative
        // (`((x * x) * x) * x`).
        let order_sensitive = 4.328_810_333_824_956e31_f64;
        let left_assoc = order_sensitive * order_sensitive * order_sensitive * order_sensitive;
        assert_ne!(
            fourth_power(order_sensitive).to_bits(),
            left_assoc.to_bits(),
            "order_sensitive input must distinguish square-and-square from left-associative x^4"
        );

        for x in [
            0.0,
            -0.0,
            1.0,
            -1.0,
            293.15,
            -293.15,
            order_sensitive,
            -order_sensitive,
            f64::MIN_POSITIVE,
            1e-320,
            1e300,
            -1e300,
            f64::MAX,
        ] {
            assert_eq!(
                fourth_power(x).to_bits(),
                x.powi(4).to_bits(),
                "fourth_power({x:?}) changed the legacy result"
            );
        }
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Sky view factor
    // ─────────────────────────────────────────────────────────────────────────

    #[test]
    fn sky_view_factor_horizontal_is_one() {
        let f = sky_view_factor(0.0);
        assert!(
            (f - 1.0).abs() < 1e-9,
            "horizontal roof SVF should be 1.0, got {f}"
        );
    }

    #[test]
    fn sky_view_factor_vertical_matches_energyplus() {
        // EnergyPlus linear formula: 0.5 × (1 + cos(90°)) = 0.5
        let f = sky_view_factor(90.0);
        let expected = 0.5_f64;
        assert!(
            (f - expected).abs() < 1e-9,
            "vertical wall SVF: {f}, expected {expected}"
        );
    }

    #[test]
    fn sky_view_factor_45_degree_is_between_wall_and_roof() {
        let f_roof = sky_view_factor(0.0);
        let f_wall = sky_view_factor(90.0);
        let f_45 = sky_view_factor(45.0);
        assert!(
            f_45 > f_wall && f_45 < f_roof,
            "45° SVF {f_45} should be between wall ({f_wall}) and roof ({f_roof})"
        );
    }

    #[test]
    fn sky_view_factor_ranges_in_zero_to_one() {
        for tilt in [0.0_f64, 15.0, 30.0, 45.0, 60.0, 75.0, 90.0] {
            let f = sky_view_factor(tilt);
            assert!(
                (0.0..=1.0).contains(&f),
                "SVF {f} out of [0,1] at tilt={tilt}°"
            );
        }
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Exterior longwave radiation
    // ─────────────────────────────────────────────────────────────────────────

    fn roof_surface() -> ExteriorSurface {
        ExteriorSurface {
            area_m2: 48.0, // BESTEST Case 600 roof area
            emissivity: 0.90,
            sky_view_factor: sky_view_factor(0.0), // horizontal roof
            beta: beta_factor(0.0),
        }
    }

    #[test]
    fn zero_flux_when_sky_equals_surface() {
        let surf = roof_surface();
        let t = 20.0; // same sky, ground, and surface temp
        let q = exterior_longwave_w(&surf, t, t, t);
        assert!(
            q.abs() < 1e-6,
            "zero flux expected when T_sky=T_gnd=T_surf, got {q} W"
        );
    }

    #[test]
    fn cold_sky_produces_net_emission_from_surface() {
        // Clear night: surface at 20 °C, sky at -10 °C → surface emits (negative Q)
        let surf = roof_surface();
        let q = exterior_longwave_w(&surf, -10.0, 10.0, 20.0);
        assert!(q < 0.0, "surface should lose heat to cold sky, got Q={q} W");
    }

    #[test]
    fn warm_sky_produces_net_gain_to_surface() {
        // Uncommon but possible: hot sky temperature
        let surf = roof_surface();
        let q = exterior_longwave_w(&surf, 60.0, 20.0, 20.0);
        assert!(q > 0.0, "hot sky should heat surface, got Q={q} W");
    }

    #[test]
    fn exterior_lw_flux_magnitude_physically_reasonable() {
        // Clear night: surface at 20 °C, sky at -10 °C, air at 10 °C
        // Expected: ~50–150 W/m² net emission (negative flux)
        let surf = ExteriorSurface {
            area_m2: 1.0,
            emissivity: 0.90,
            sky_view_factor: sky_view_factor(0.0), // horizontal
            beta: beta_factor(0.0),
        };
        let q_m2 = exterior_longwave_w_m2(&surf, -10.0, 10.0, 20.0);
        assert!(
            q_m2 < -50.0 && q_m2 > -200.0,
            "exterior LW flux density {q_m2:.1} W/m² out of expected range -50 to -200 W/m²"
        );
    }

    #[test]
    fn exterior_lw_scales_linearly_with_area() {
        let base = ExteriorSurface {
            area_m2: 10.0,
            emissivity: 0.90,
            sky_view_factor: 0.5,
            beta: 0.5_f64.sqrt(),
        };
        let double = ExteriorSurface {
            area_m2: 20.0,
            ..base
        };
        let q_base = exterior_longwave_w(&base, -5.0, 10.0, 20.0);
        let q_double = exterior_longwave_w(&double, -5.0, 10.0, 20.0);
        assert!(
            (q_double - 2.0 * q_base).abs() < 1e-6,
            "LW flux must scale linearly with area: q_base={q_base:.4}, q_double={q_double:.4}"
        );
    }

    #[test]
    fn exterior_lw_scales_linearly_with_emissivity() {
        let base = ExteriorSurface {
            area_m2: 10.0,
            emissivity: 0.45,
            sky_view_factor: 0.5,
            beta: 0.5_f64.sqrt(),
        };
        let double_e = ExteriorSurface {
            emissivity: 0.90,
            ..base
        };
        let q_base = exterior_longwave_w(&base, -5.0, 10.0, 20.0);
        let q_double = exterior_longwave_w(&double_e, -5.0, 10.0, 20.0);
        assert!(
            (q_double - 2.0 * q_base).abs() < 1e-6,
            "LW flux must scale linearly with emissivity"
        );
    }

    #[test]
    fn hotter_surface_emits_more_than_cooler_surface() {
        let surf = ExteriorSurface {
            area_m2: 10.0,
            emissivity: 0.90,
            sky_view_factor: sky_view_factor(0.0),
            beta: beta_factor(0.0),
        };
        let t_sky = 0.0;
        let t_air = 5.0;
        let q_warm = exterior_longwave_w(&surf, t_sky, t_air, 40.0);
        let q_cool = exterior_longwave_w(&surf, t_sky, t_air, 20.0);
        // Warm surface emits more → more negative flux (larger magnitude loss)
        assert!(
            q_warm < q_cool,
            "hotter surface must have more negative flux: q_warm={q_warm:.2}, q_cool={q_cool:.2}"
        );
    }

    #[test]
    fn very_cold_sky_produces_large_cooling_flux() {
        // Extreme cold sky: -40 °C (radiative frost condition)
        let surf = ExteriorSurface {
            area_m2: 1.0,
            emissivity: 0.90,
            sky_view_factor: 1.0,
            beta: 1.0,
        };
        let q = exterior_longwave_w(&surf, -40.0, 0.0, 20.0);
        // Should be a sizeable cooling flux
        assert!(
            q < -100.0,
            "very cold sky should produce large cooling flux, got {q:.1} W/m²"
        );
    }

    #[test]
    fn roof_loses_more_to_sky_than_wall_at_equal_area() {
        // Roof (SVF=1) exchanges more with sky than vertical wall (SVF≈0.354)
        // with the same cold sky temperature
        let t_sky = -15.0;
        let t_gnd = 10.0;
        let t_surf = 20.0;
        let roof = ExteriorSurface {
            area_m2: 1.0,
            emissivity: 0.90,
            sky_view_factor: sky_view_factor(0.0),
            beta: beta_factor(0.0),
        };
        let wall = ExteriorSurface {
            area_m2: 1.0,
            emissivity: 0.90,
            sky_view_factor: sky_view_factor(90.0),
            beta: beta_factor(90.0),
        };
        let t_air = t_gnd; // ground = air per E+ standard
        let q_roof = exterior_longwave_w(&roof, t_sky, t_air, t_surf);
        let q_wall = exterior_longwave_w(&wall, t_sky, t_air, t_surf);
        // Roof sees a colder effective sky → more net emission (more negative)
        assert!(
            q_roof < q_wall,
            "roof (SVF=1) should lose more heat than wall (SVF=0.5): roof={q_roof:.1}, wall={q_wall:.1}"
        );
    }

    #[test]
    fn exterior_lw_clear_night_regression() {
        // Regression: known input → known output
        // Surface: 1 m², ε=0.90, horizontal (SVF=1.0, β=1.0, F_gnd=0)
        // T_surf=20°C, T_sky=-10°C, T_air=10°C
        // With β=1 and F_gnd=0: Q = 0.90 × σ × (T_sky⁴ − T_surf⁴)
        let surf = ExteriorSurface {
            area_m2: 1.0,
            emissivity: 0.90,
            sky_view_factor: 1.0,
            beta: 1.0,
        };
        let q = exterior_longwave_w(&surf, -10.0, 10.0, 20.0);
        let t_sky_k = 263.15_f64;
        let t_surf_k = 293.15_f64;
        let expected = 0.90 * STEFAN_BOLTZMANN * (t_sky_k.powi(4) - t_surf_k.powi(4));
        assert!(
            (q - expected).abs() < 1e-4,
            "regression failed: got {q:.4}, expected {expected:.4}"
        );
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Linearised h_r
    // ─────────────────────────────────────────────────────────────────────────

    #[test]
    fn linearised_h_r_at_20c_is_physically_reasonable() {
        // At 20°C: h_r = 4 × 0.90 × σ × 293.15³ ≈ 5.2 W/(m²·K)
        let h = linearised_h_r(0.90, 20.0);
        assert!(
            (4.0..=7.0).contains(&h),
            "h_r at 20°C should be ~5 W/(m²·K), got {h:.3}"
        );
    }

    #[test]
    fn linearised_h_r_increases_with_temperature() {
        let h_cold = linearised_h_r(0.90, -10.0);
        let h_hot = linearised_h_r(0.90, 60.0);
        assert!(
            h_hot > h_cold,
            "h_r should increase with temperature: h_cold={h_cold:.4}, h_hot={h_hot:.4}"
        );
    }

    // ─────────────────────────────────────────────────────────────────────────
    // σ consistency and linearised_h_r correctness
    // ─────────────────────────────────────────────────────────────────────────

    /// Regression: verifies that the σ constant used by
    /// `linearised_h_r` matches NIST CODATA 2018 (5.670374419×10⁻⁸ W·m⁻²·K⁻⁴)
    /// and that the formula produces the correct value at the canonical test
    /// point (ε=0.9, T=293.15 K / 20°C → h_r ≈ 5.143 W/(m²·K)).
    ///
    /// The original report incorrectly claimed ~5.79 W/(m²·K) at T=295 K; the correct
    /// value at that point is 5.241 W/(m²·K). This test uses the corrected
    /// expected value.
    #[test]
    fn linearised_h_r_value_and_sigma_correctness() {
        // Canonical NIST CODATA 2018 value (also in hares_physics::constants::STEFAN_BOLTZMANN)
        let sigma_nist: f64 = 5.670_374_419e-8;
        assert!(
            (STEFAN_BOLTZMANN - sigma_nist).abs() < 1e-18,
            "STEFAN_BOLTZMANN constant ({STEFAN_BOLTZMANN:e}) diverges from NIST CODATA 2018 ({sigma_nist:e})"
        );

        // At ε=0.9, T=20°C (293.15 K): h_r = 4·0.9·σ·293.15³ = 5.1426 W/(m²·K)
        let h_at_20c = linearised_h_r(0.90, 20.0);
        let expected_at_20c = 4.0 * 0.90 * sigma_nist * 293.15_f64.powi(3);
        assert!(
            (h_at_20c - expected_at_20c).abs() < 1e-6,
            "linearised_h_r(0.9, 20°C) = {h_at_20c:.6}, expected {expected_at_20c:.6}"
        );

        // At ε=0.9, T=295 K (21.85°C): correct value is 5.241, NOT ~5.79 as ticket claims.
        let h_at_295k = linearised_h_r(0.90, 295.0 - 273.15);
        let expected_at_295k = 4.0 * 0.90 * sigma_nist * 295.0_f64.powi(3);
        assert!(
            (h_at_295k - expected_at_295k).abs() < 1e-6,
            "linearised_h_r(0.9, 21.85°C) = {h_at_295k:.6}, expected {expected_at_295k:.6}"
        );
        assert!(
            (h_at_295k - 5.241).abs() < 0.001,
            "h_r at T=295K, ε=0.9 should be ~5.241 W/(m²·K), got {h_at_295k:.4}"
        );

        // The canonical σ constant is defined in hares-physics and used
        // throughout the codebase. All inline formulations have been
        // consolidated into linearised_h_rad / linearised_h_r.
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Interior longwave radiation (exact)
    // ─────────────────────────────────────────────────────────────────────────

    fn uniform_zone_surfaces(n: usize, area_m2: f64, emissivity: f64) -> Vec<InteriorSurface> {
        (0..n)
            .map(|_| InteriorSurface {
                area_m2,
                emissivity,
            })
            .collect()
    }

    #[test]
    fn interior_lw_conserves_energy_uniform_zone() {
        // All surfaces at different temps: sum of net fluxes must be zero.
        let surfaces = vec![
            InteriorSurface {
                area_m2: 40.0,
                emissivity: 0.90,
            }, // floor
            InteriorSurface {
                area_m2: 40.0,
                emissivity: 0.90,
            }, // ceiling
            InteriorSurface {
                area_m2: 30.0,
                emissivity: 0.90,
            }, // wall 1
            InteriorSurface {
                area_m2: 30.0,
                emissivity: 0.90,
            }, // wall 2
            InteriorSurface {
                area_m2: 20.0,
                emissivity: 0.90,
            }, // wall 3
            InteriorSurface {
                area_m2: 20.0,
                emissivity: 0.90,
            }, // wall 4
        ];
        let temps = vec![18.0, 22.0, 21.0, 20.0, 19.0, 21.5];
        let net = interior_longwave_net_w(&surfaces, &temps);
        let total: f64 = net.iter().sum();
        assert!(
            total.abs() < 1e-3,
            "interior LW must conserve energy: sum={total:.6} W"
        );
    }

    #[test]
    fn interior_lw_net_zero_when_isothermal() {
        // All surfaces at the same temperature → no net exchange.
        let surfaces = uniform_zone_surfaces(4, 20.0, 0.90);
        let temps = vec![20.0_f64; 4];
        let net = interior_longwave_net_w(&surfaces, &temps);
        for (i, &q) in net.iter().enumerate() {
            assert!(
                q.abs() < 1e-4,
                "isothermal: surface {i} net flux should be 0, got {q:.6}"
            );
        }
    }

    #[test]
    fn interior_lw_hot_surface_loses_heat_to_cold_surfaces() {
        // One hot surface surrounded by cold surfaces: it must emit (negative flux).
        let surfaces = vec![
            InteriorSurface {
                area_m2: 10.0,
                emissivity: 0.90,
            }, // hot
            InteriorSurface {
                area_m2: 90.0,
                emissivity: 0.90,
            }, // cold (combined)
        ];
        let temps = vec![50.0, 20.0];
        let net = interior_longwave_net_w(&surfaces, &temps);
        assert!(
            net[0] < 0.0,
            "hot surface must lose heat (negative net flux), got {:.3}",
            net[0]
        );
        assert!(
            net[1] > 0.0,
            "cold surface must gain heat (positive net flux), got {:.3}",
            net[1]
        );
    }

    #[test]
    fn interior_lw_energy_conservation_asymmetric_areas() {
        // Unequal areas -- energy must still balance.
        let surfaces = vec![
            InteriorSurface {
                area_m2: 5.0,
                emissivity: 0.85,
            },
            InteriorSurface {
                area_m2: 25.0,
                emissivity: 0.92,
            },
            InteriorSurface {
                area_m2: 15.0,
                emissivity: 0.88,
            },
        ];
        let temps = vec![30.0, 15.0, 22.0];
        let net = interior_longwave_net_w(&surfaces, &temps);
        let total: f64 = net.iter().sum();
        assert!(
            total.abs() < 1e-4,
            "energy conservation with asymmetric areas: sum={total:.8} W"
        );
    }

    #[test]
    fn interior_lw_returns_empty_for_no_surfaces() {
        let net = interior_longwave_net_w(&[], &[]);
        assert!(net.is_empty());
    }

    #[test]
    fn interior_lw_single_surface_net_zero() {
        // Single surface: it can only "see" itself (view factor = 1).
        // By definition net flux is J_in - J_out = J_out × 1 - J_out = 0.
        let surfaces = vec![InteriorSurface {
            area_m2: 10.0,
            emissivity: 0.90,
        }];
        let temps = vec![25.0];
        let net = interior_longwave_net_w(&surfaces, &temps);
        assert!(
            net[0].abs() < 1e-6,
            "single surface net flux must be zero, got {:.8}",
            net[0]
        );
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Interior longwave radiation (linearised)
    // ─────────────────────────────────────────────────────────────────────────

    #[test]
    fn linearised_interior_lw_hot_surface_loses_heat() {
        let surfaces = vec![
            InteriorSurface {
                area_m2: 10.0,
                emissivity: 0.90,
            }, // hot
            InteriorSurface {
                area_m2: 90.0,
                emissivity: 0.90,
            }, // cold
        ];
        let temps = vec![50.0, 20.0];
        let net = interior_longwave_linearised_w(&surfaces, &temps, 22.0);
        assert!(
            net[0] < 0.0,
            "hot surface should lose heat (linearised): {:.3}",
            net[0]
        );
        assert!(
            net[1] > 0.0,
            "cold surfaces should gain heat (linearised): {:.3}",
            net[1]
        );
    }

    #[test]
    fn linearised_interior_lw_isothermal_is_zero() {
        let surfaces = uniform_zone_surfaces(5, 20.0, 0.90);
        let temps = vec![22.0_f64; 5];
        let net = interior_longwave_linearised_w(&surfaces, &temps, 22.0);
        for (i, &q) in net.iter().enumerate() {
            assert!(
                q.abs() < 1e-10,
                "linearised isothermal: surface {i} net flux should be 0, got {q:.12}"
            );
        }
    }

    #[test]
    fn linearised_interior_lw_conserves_energy() {
        let surfaces = vec![
            InteriorSurface {
                area_m2: 40.0,
                emissivity: 0.90,
            },
            InteriorSurface {
                area_m2: 40.0,
                emissivity: 0.90,
            },
            InteriorSurface {
                area_m2: 60.0,
                emissivity: 0.90,
            },
        ];
        let temps = vec![18.0, 22.0, 21.0];
        let net = interior_longwave_linearised_w(&surfaces, &temps, 21.0);
        let total: f64 = net.iter().sum();
        assert!(
            total.abs() < 1e-8,
            "linearised interior LW must conserve energy: sum={total:.10}"
        );
    }

    #[test]
    fn linearised_interior_lw_conserves_energy_mixed_emissivity() {
        // Surfaces with different emissivities -- exercises the ε·A weighted MRT
        // path.  A pure area-weighted MRT produces a non-zero sum, so this test
        // would fail without the ε·A weighting.
        let surfaces = vec![
            InteriorSurface {
                area_m2: 40.0,
                emissivity: 0.85,
            }, // floor
            InteriorSurface {
                area_m2: 40.0,
                emissivity: 0.92,
            }, // ceiling
            InteriorSurface {
                area_m2: 60.0,
                emissivity: 0.88,
            }, // combined walls
        ];
        let temps = vec![18.0, 24.0, 21.0];
        let net = interior_longwave_linearised_w(&surfaces, &temps, 21.0);
        let total: f64 = net.iter().sum();
        assert!(
            total.abs() < 1e-8,
            "mixed-ε linearised interior LW must conserve energy: sum={total:.10} W"
        );
    }

    /// Randomized enclosure zero-sum: over randomized surface counts, areas,
    /// emissivities, and temperature spreads, the net LWR fluxes must sum to
    /// zero (a closed enclosure redistributes energy; it cannot create it).
    /// 256 deterministic pseudo-random cases (SplitMix64, no external deps).
    #[test]
    fn linearised_interior_lw_zero_sum_randomized() {
        let mut state = 0x2545F4914F6CDD1D_u64;
        let mut next_f64 = move || {
            state = state.wrapping_add(0x9E3779B97F4A7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
            z ^= z >> 31;
            (z >> 11) as f64 / (1u64 << 53) as f64
        };

        for case in 0..256 {
            let n = 2 + (next_f64() * 7.0) as usize;
            let surfaces: Vec<InteriorSurface> = (0..n)
                .map(|_| InteriorSurface {
                    area_m2: 1.0 + next_f64() * 99.0,
                    emissivity: 0.05 + next_f64() * 0.94,
                })
                .collect();
            // Physically spanning free-float extremes: −20 °C … 80 °C.
            let temps: Vec<f64> = (0..n).map(|_| -20.0 + next_f64() * 100.0).collect();
            let t_zone = -20.0 + next_f64() * 100.0;

            let net = interior_longwave_linearised_w(&surfaces, &temps, t_zone);
            let total: f64 = net.iter().sum();
            let scale: f64 = net.iter().map(|q| q.abs()).sum::<f64>().max(1.0);
            assert!(
                total.abs() <= 1e-9 * scale,
                "case {case}: enclosure zero-sum violated: Σq = {total:.6e} W \
                 (exchange scale {scale:.3e} W)"
            );
        }
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Sky view factor -- tilt > 90°
    // ─────────────────────────────────────────────────────────────────────────

    #[test]
    fn sky_view_factor_downward_floor_is_zero() {
        // A downward-facing floor (tilt = 180°) faces away from the sky entirely.
        // 0.5 × (1 + cos(180°)) = 0.5 × (1 − 1) = 0.0
        let f = sky_view_factor(180.0);
        assert!(
            f.abs() < 1e-9,
            "downward-facing floor SVF should be 0.0, got {f}"
        );
    }

    #[test]
    fn tilt_180_exterior_longwave_exchanges_with_ground_at_air_temperature() {
        // ASHRAE 140 raised floor: the downward-facing floor sees the
        // surrounding ground at the ambient/outdoor air temperature and no
        // sky. The 4-component model's F_sky(180) = 0 and beta(180) = 0
        // collapse the flux to the ground-at-air-temperature term.
        let t_air = 5.0_f64;
        let t_surface = 15.0_f64;
        let surface = ExteriorSurface {
            area_m2: 48.0,
            emissivity: 0.9,
            sky_view_factor: sky_view_factor(180.0),
            beta: beta_factor(180.0),
        };
        let expected = 0.9
            * STEFAN_BOLTZMANN
            * 48.0
            * ((t_air + CELSIUS_TO_KELVIN).powi(4) - (t_surface + CELSIUS_TO_KELVIN).powi(4));
        for t_sky in [-40.0_f64, 5.0, 30.0] {
            let q = exterior_longwave_w(&surface, t_sky, t_air, t_surface);
            assert!(
                (q - expected).abs() < 1e-9,
                "tilt-180 flux with sky {t_sky} C must equal the ground-at-air \
                 term {expected:.9} W, got {q:.9} W"
            );
        }
    }

    #[test]
    fn sky_view_factor_decreases_monotonically_from_90_to_180() {
        // Past 90° (tilted past vertical, facing downward), SVF must decrease
        // monotonically toward zero.
        let tilts = [90.0_f64, 120.0, 135.0, 150.0, 165.0, 180.0];
        let svfs: Vec<f64> = tilts.iter().map(|&t| sky_view_factor(t)).collect();
        for window in svfs.windows(2) {
            assert!(
                window[0] >= window[1],
                "SVF should decrease from 90° to 180°: got {:.6} then {:.6}",
                window[0],
                window[1]
            );
        }
    }

    // ─────────────────────────────────────────────────────────────────────────
    // β factor
    // ─────────────────────────────────────────────────────────────────────────

    #[test]
    fn test_beta_factor_horizontal() {
        // Horizontal roof: φ=0° → F_sky=1 → β=√1=1
        let b = beta_factor(0.0);
        assert!(
            (b - 1.0).abs() < 1e-9,
            "horizontal roof β should be 1.0, got {b}"
        );
    }

    #[test]
    fn test_beta_factor_vertical() {
        // Vertical wall: φ=90° → F_sky=0.5 → β=√0.5≈0.7071
        let b = beta_factor(90.0);
        let expected = 0.5_f64.sqrt();
        assert!(
            (b - expected).abs() < 1e-9,
            "vertical wall β should be √0.5≈{expected:.6}, got {b}"
        );
    }

    #[test]
    fn test_beta_factor_obtuse_tilt() {
        // Overhang/ceiling at 135°: F_sky=0.5*(1+cos135°)=0.5*(1-√2/2)≈0.1464 → β≈0.3827
        let b = beta_factor(135.0);
        let f_sky = 0.5 * (1.0 + 135.0_f64.to_radians().cos());
        let expected = f_sky.sqrt();
        assert!(
            (b - expected).abs() < 1e-9,
            "135° tilt β should be ≈{expected:.4}, got {b}"
        );
        assert!(b > 0.35 && b < 0.42, "135° β should be ≈0.38, got {b}");
    }

    #[test]
    fn test_beta_factor_inverted() {
        // Fully inverted (facing down, φ=180°): F_sky=0 → β=0
        let b = beta_factor(180.0);
        assert!(b.abs() < 1e-9, "inverted surface β should be 0.0, got {b}");
    }

    // ─────────────────────────────────────────────────────────────────────────
    // 4-component model
    // ─────────────────────────────────────────────────────────────────────────

    #[test]
    fn test_radiosity_weights_sum_to_one() {
        // The 4-component formula's outgoing-emission coefficient is:
        //   F_gnd + (1−β)·F_sky + β·F_sky = F_gnd + F_sky = 1.0
        // This ensures no energy leakage regardless of β.
        for tilt in [
            0.0_f64, 15.0, 30.0, 45.0, 60.0, 75.0, 90.0, 120.0, 135.0, 180.0,
        ] {
            let f_sky = sky_view_factor(tilt);
            let f_gnd = 1.0 - f_sky;
            let beta = beta_factor(tilt);
            let sum = f_gnd + (1.0 - beta) * f_sky + beta * f_sky;
            assert!(
                (sum - 1.0).abs() < 1e-12,
                "4-component coefficients must sum to 1 at tilt={tilt}°: got {sum:.15}",
            );
        }
    }

    #[test]
    fn test_4component_horizontal_degenerates() {
        // Horizontal roof: F_gnd=0, F_sky=1, β=1 → all exchange with sky only.
        // Q = ε·σ·A·(T_sky⁴ − T_surf⁴) regardless of T_air.
        let t_sky = -10.0_f64;
        let t_air = 15.0_f64;
        let t_surf = 20.0_f64;
        let surf = ExteriorSurface {
            area_m2: 1.0,
            emissivity: 0.90,
            sky_view_factor: 1.0,
            beta: 1.0,
        };
        let q = exterior_longwave_w(&surf, t_sky, t_air, t_surf);
        // With β=1, F_gnd=0: collapses to pure sky-only model
        let t_sky_k = (t_sky + CELSIUS_TO_KELVIN).powi(4);
        let t_surf_k = (t_surf + CELSIUS_TO_KELVIN).powi(4);
        let expected = 0.90 * STEFAN_BOLTZMANN * (t_sky_k - t_surf_k);
        assert!(
            (q - expected).abs() < 1e-6,
            "horizontal 4-component should match pure sky model: got {q:.6}, expected {expected:.6}"
        );
    }

    #[test]
    fn test_4component_matches_energyplus_reference() {
        // Vertical wall: φ=90°, F_sky=0.5, F_gnd=0.5, β=√0.5
        // T_air=10°C, T_sky=-5°C, T_surf=15°C, ε=0.90, A=1 m²
        let t_air = 10.0_f64;
        let t_sky = -5.0_f64;
        let t_surf = 15.0_f64;
        let f_sky = 0.5_f64;
        let f_gnd = 0.5_f64;
        let beta = f_sky.sqrt();
        let surf = ExteriorSurface {
            area_m2: 1.0,
            emissivity: 0.90,
            sky_view_factor: f_sky,
            beta,
        };
        let q = exterior_longwave_w(&surf, t_sky, t_air, t_surf);

        let e = 0.90 * STEFAN_BOLTZMANN;
        let t_air_k4 = (t_air + CELSIUS_TO_KELVIN).powi(4);
        let t_sky_k4 = (t_sky + CELSIUS_TO_KELVIN).powi(4);
        let t_surf_k4 = (t_surf + CELSIUS_TO_KELVIN).powi(4);
        let expected = e
            * ((f_gnd + (1.0 - beta) * f_sky) * (t_air_k4 - t_surf_k4)
                + beta * f_sky * (t_sky_k4 - t_surf_k4));
        assert!(
            (q - expected).abs() < 1e-9,
            "4-component formula mismatch: got {q:.9}, expected {expected:.9}"
        );
    }

    #[test]
    fn test_nan_sky_falls_back_to_air_temp() {
        // When sky temp is NaN, all terms collapse to ε·σ·A·(T_air⁴ − T_surf⁴).
        let t_air = 10.0_f64;
        let t_surf = 20.0_f64;
        let surf = ExteriorSurface {
            area_m2: 1.0,
            emissivity: 0.90,
            sky_view_factor: sky_view_factor(30.0),
            beta: beta_factor(30.0),
        };
        let q_nan = exterior_longwave_w(&surf, f64::NAN, t_air, t_surf);
        // NaN sky → all sky terms use T_air; ground also uses T_air → full collapse
        let e = surf.emissivity * STEFAN_BOLTZMANN * surf.area_m2;
        let t_air_k4 = (t_air + CELSIUS_TO_KELVIN).powi(4);
        let t_surf_k4 = (t_surf + CELSIUS_TO_KELVIN).powi(4);
        let expected = e * (t_air_k4 - t_surf_k4);
        assert!(
            (q_nan - expected).abs() < 1e-6,
            "NaN sky should collapse to air-temp model: got {q_nan:.6}, expected {expected:.6}"
        );
    }

    // ── ScriptF grey interchange tests ─────────────────────────────

    #[test]
    fn scriptf_isothermal_enclosure_zero_net_flux() {
        let surfaces = vec![
            InteriorSurface {
                area_m2: 40.0,
                emissivity: 0.9,
            },
            InteriorSurface {
                area_m2: 40.0,
                emissivity: 0.9,
            },
            InteriorSurface {
                area_m2: 30.0,
                emissivity: 0.9,
            },
            InteriorSurface {
                area_m2: 30.0,
                emissivity: 0.9,
            },
        ];
        let sf = ScriptFCoefficients::compute(&surfaces);
        let t = vec![20.0, 20.0, 20.0, 20.0];
        let q = sf.net_flux_w(&t);
        for (i, &qi) in q.iter().enumerate() {
            assert!(
                qi.abs() < 1e-6,
                "isothermal: surface {i} net flux should be ~0, got {qi}"
            );
        }
    }

    #[test]
    fn scriptf_energy_conservation() {
        let surfaces = vec![
            InteriorSurface {
                area_m2: 40.0,
                emissivity: 0.9,
            }, // floor
            InteriorSurface {
                area_m2: 40.0,
                emissivity: 0.9,
            }, // ceiling
            InteriorSurface {
                area_m2: 20.0,
                emissivity: 0.9,
            }, // wall 1
            InteriorSurface {
                area_m2: 20.0,
                emissivity: 0.9,
            }, // wall 2
        ];
        let sf = ScriptFCoefficients::compute(&surfaces);
        let t = vec![40.0, 20.0, 25.0, 30.0]; // different temperatures
        let q = sf.net_flux_w(&t);
        let total: f64 = q.iter().sum();
        assert!(
            total.abs() < 1e-6,
            "energy conservation: sum of all fluxes should be ~0, got {total}"
        );
    }

    #[test]
    fn scriptf_hot_surface_loses_heat() {
        let surfaces = vec![
            InteriorSurface {
                area_m2: 10.0,
                emissivity: 0.9,
            },
            InteriorSurface {
                area_m2: 10.0,
                emissivity: 0.9,
            },
        ];
        let sf = ScriptFCoefficients::compute(&surfaces);
        let t = vec![40.0, 20.0];
        let q = sf.net_flux_w(&t);
        assert!(q[0] < 0.0, "hot surface should lose heat, got {}", q[0]);
        assert!(q[1] > 0.0, "cold surface should gain heat, got {}", q[1]);
    }

    #[test]
    fn scriptf_mixed_emissivity_energy_conservation() {
        // Enclosure with mixed emissivities -- tests that the T⁴ method
        // conserves energy even when emissivities differ significantly.
        let surfaces = vec![
            InteriorSurface {
                area_m2: 40.0,
                emissivity: 0.9,
            },
            InteriorSurface {
                area_m2: 30.0,
                emissivity: 0.5,
            }, // low emissivity
            InteriorSurface {
                area_m2: 20.0,
                emissivity: 0.05,
            }, // radiant barrier
        ];
        let sf = ScriptFCoefficients::compute(&surfaces);
        let t = vec![30.0, 20.0, 25.0];
        let q = sf.net_flux_w(&t);
        let total: f64 = q.iter().sum();
        assert!(
            total.abs() < 1e-6,
            "mixed-ε enclosure: energy conservation violated, sum={total}"
        );
    }

    #[test]
    fn scriptf_diverges_from_linearized_for_large_delta_t() {
        let surfaces = vec![
            InteriorSurface {
                area_m2: 20.0,
                emissivity: 0.9,
            },
            InteriorSurface {
                area_m2: 20.0,
                emissivity: 0.9,
            },
        ];
        let sf = ScriptFCoefficients::compute(&surfaces);
        let t = vec![60.0, 0.0]; // 60°C delta -- large enough for T⁴ nonlinearity

        let q_scriptf = sf.net_flux_w(&t);
        let q_linear = interior_longwave_linearised_w(&surfaces, &t, 30.0);

        // Both should agree on direction (hot loses, cold gains)
        assert!(q_scriptf[0] < 0.0);
        assert!(q_linear[0] < 0.0);

        // But magnitudes should differ by >1% due to T⁴ nonlinearity
        let pct_diff = ((q_scriptf[0] - q_linear[0]) / q_scriptf[0]).abs();
        assert!(
            pct_diff >= 0.005,
            "ScriptF should diverge from linearized at 60°C delta, got {:.2}%",
            pct_diff * 100.0
        );
    }

    #[test]
    fn scriptf_empty_surfaces_returns_empty() {
        let sf = ScriptFCoefficients::compute(&[]);
        let q = sf.net_flux_w(&[]);
        assert!(q.is_empty());
    }

    #[test]
    fn scriptf_single_surface_net_zero() {
        let surfaces = vec![InteriorSurface {
            area_m2: 20.0,
            emissivity: 0.9,
        }];
        let sf = ScriptFCoefficients::compute(&surfaces);
        let q = sf.net_flux_w(&[25.0]);
        assert_eq!(q.len(), 1);
        assert!(
            q[0].abs() < 1e-6,
            "single surface should have zero net flux, got {}",
            q[0]
        );
    }

    #[test]
    fn scriptf_zero_emissivity_returns_zero() {
        let surfaces = vec![
            InteriorSurface {
                area_m2: 20.0,
                emissivity: 0.0,
            },
            InteriorSurface {
                area_m2: 20.0,
                emissivity: 0.0,
            },
        ];
        let sf = ScriptFCoefficients::compute(&surfaces);
        let q = sf.net_flux_w(&[30.0, 20.0]);
        for (i, &qi) in q.iter().enumerate() {
            assert!(
                qi.abs() < 1e-6,
                "zero-emissivity surface {i} should have zero flux, got {qi}"
            );
        }
    }
}
