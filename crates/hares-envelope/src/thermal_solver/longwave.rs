//! Interior and exterior longwave radiation application for the thermal solver.
//!
//! Extracts LWR methods from the `ThermalSolver` to keep `mod.rs` focused on
//! orchestration. Both methods operate on the shared input vector `u` and read
//! the current state vector `x` plus exterior surface temperature warm-starts.

use hares_types::{EnvironmentState, HaresError, SurfaceIrradiance};
use nalgebra::DVector;

use crate::longwave_radiation::{
    CELSIUS_TO_KELVIN, ExteriorSurface, InteriorSurface, STEFAN_BOLTZMANN, beta_factor,
    exterior_longwave_w, fourth_power, interior_longwave_linearised_w_into, sky_view_factor,
};

use hares_physics::film_coefficients::{
    ExteriorConvectionPrepared, H_OUT_ASHRAE_PEAK, doe2_is_horizontal_from_cos_tilt,
    doe2_live_forced_h_for_surface,
};
#[cfg(test)]
use hares_physics::film_coefficients::{
    doe2_exterior_convection_and_derivative, doe2_live_forced_h,
};
use hares_physics::scalar_solver::{
    ScalarSample, ScalarSolveError, ScalarSolveErrorWithContext,
    safeguarded_newton_with_stats_early_certification,
};
use hares_physics::solar::window_exterior_film_r_nfrc;

use super::ThermalSolver;

/// Exterior-skin safeguarded-Newton bracket lower bound [°C].
const SKIN_SOLVE_MIN_TEMP_C: f64 = -100.0;
/// Exterior-skin safeguarded-Newton bracket upper bound [°C].
const SKIN_SOLVE_MAX_TEMP_C: f64 = 200.0;
/// Certified bracket-width tolerance [K] for the exterior-skin solve.
const SKIN_SOLVE_X_TOL_K: f64 = 1e-10;
/// Iteration budget for the exterior-skin safeguarded-Newton solve.
// The full-bracket fallback works in y = cbrt(T_surface - T_air): a near-air
// root can need 45 bisections to reach skin_x_tol_y, and non-halving Newton
// attempts can consume the remainder before certification. Keep enough budget
// for that cold path while leaving the hot local path unchanged.
const SKIN_SOLVE_MAX_ITER: u32 = 128;
/// Maximum consecutive live-window solve iterations without a bracket halving
/// before forcing bisection, matching the shared safeguarded-Newton kernel.
const WINDOW_SKIN_MAX_NON_HALVING_ITERS: u32 = 10;
/// Magnitude bound under which live-window endpoint residuals cannot overflow:
/// outside it the solver evaluates both bracket endpoints eagerly so the
/// shared kernel's fail-closed non-finite endpoint behavior is preserved.
const WINDOW_SKIN_LAZY_ENDPOINT_LIMIT: f64 = 1e30;
/// Certified live-window skin temperature tolerance [K]. Strictly tighter than
/// the retired Picard `1e-12` step truncation.
const WINDOW_SKIN_TEMP_TOL_K: f64 = 1e-13;
/// Minimum dimensionless explicit feedback gain `H * b` (`H` in W/K, `b` the
/// active flow model's injection-column state response in K/W) at which the
/// semi-implicit damping coupling is materialized in `build_coupling`. Gains
/// below this are safely inside the explicit stability region; leaving them on
/// the explicit path avoids adding coupling work to ordinary surface solves.
pub(super) const SKIN_DAMPING_COUPLING_THRESHOLD: f64 = 0.15;

/// Exact per-solve input bits that determine a cached skin evaluation. Bit
/// equality means the cached flux, temperature, derivative, and outcome remain
/// bit-for-bit valid for the current solve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SkinPointEnvKey {
    air_temp_bits: u64,
    sky_temp_bits: u64,
    solar_w_bits: u64,
    wind_speed_bits: u64,
    wind_dir_bits: u64,
    t_node_bits: u64,
    warm_temp_bits: u64,
}

impl SkinPointEnvKey {
    /// Branchless exact key equality: any differing bit fails the match.
    #[inline(always)]
    fn matches(&self, other: &Self) -> bool {
        ((self.air_temp_bits ^ other.air_temp_bits)
            | (self.sky_temp_bits ^ other.sky_temp_bits)
            | (self.solar_w_bits ^ other.solar_w_bits)
            | (self.wind_speed_bits ^ other.wind_speed_bits)
            | (self.wind_dir_bits ^ other.wind_dir_bits)
            | (self.t_node_bits ^ other.t_node_bits)
            | (self.warm_temp_bits ^ other.warm_temp_bits))
            == 0
    }
}

/// Last solved skin point retained both as an exact-input memo (when every
/// environment, node, and warm-start bit matches) and as a starting-point
/// evaluation cache across consecutive transient steps whose weather, solar,
/// wind, and canonical seed coordinate `y_guess` match identically.
/// The solve result is bitwise identical whether the point is cached or fresh.
#[derive(Debug, Clone, Copy)]
struct SkinCachedPoint {
    env_key: SkinPointEnvKey,
    y: f64,
    injected_w: f64,
    t_surface_c: f64,
    qd_total_w: f64,
    q_lw_w: f64,
    derivative: f64,
    #[cfg(feature = "observe")]
    residual: f64,
    #[cfg(feature = "observe")]
    bracket_width_k: f64,
}

/// Exact-input per-surface acceleration memo. Eliminated-skin surfaces
/// (`rad_frac > 0`) retain their last solved skin balance point; direct-node
/// surfaces (`rad_frac <= 0`) retain their last linearised LWR and live
/// convection evaluation. Both arms match on the exact bit patterns of every
/// input that determines the cached output, so a hit returns the exact same
/// bits as recomputing and checkpoint restoration cannot observe whether the
/// memo is populated.
#[derive(Debug, Clone, Copy)]
enum ExteriorSurfaceMemo {
    Empty,
    Skin(SkinCachedPoint),
    DirectNode {
        air_temp_bits: u64,
        sky_temp_bits: u64,
        wind_speed_bits: u64,
        wind_dir_bits: u64,
        t_node_bits: u64,
        q_lw_full: f64,
        h_rad: f64,
        t_eff_c: f64,
        delta_q_conv_w: f64,
    },
    Window {
        air_temp_bits: u64,
        wind_speed_bits: u64,
        wind_dir_bits: u64,
        t_zone_bits: u64,
        t_surface_c: f64,
        h_out_live_w_m2_k: f64,
        delta_ua_w_k: f64,
        u_live_over_h_out: f64,
    },
}

/// Construction-time live-window constants for one outdoor window surface.
/// Kept in a sidecar table parallel to `config.exterior_surfaces` so the
/// per-step window branch does not recompute `1/U`, the NFRC exterior-film
/// correlation, or the baseline conductance, while
/// [`PreparedExteriorSurface`] stays within its 256-byte cache-line budget.
#[derive(Debug, Clone, Copy)]
pub(super) struct PreparedWindowSurface {
    pub(super) r_in_plus_glass: f64,
    pub(super) h_out_base: f64,
    pub(super) u_base: f64,
    pub(super) emissivity_sigma: f64,
    pub(super) h_out_fallback_triggered: bool,
}

impl PreparedWindowSurface {
    /// Prepares the construction-time constants for a valid outdoor window
    /// surface, emitting the sub-floor fallback warning once. Returns `None`
    /// for non-window or degenerate surfaces.
    pub(super) fn new(info: &super::config::ExteriorSurfaceInfo) -> Option<Self> {
        if info.boundary_category != Some(super::config::BoundaryCategory::Window)
            || info.u_factor_w_m2_k <= 0.0
            || info.area_m2 <= 0.0
        {
            return None;
        }
        let u_factor = info.u_factor_w_m2_k;
        let r_in_plus_glass = (1.0 / u_factor - window_exterior_film_r_nfrc(u_factor)).max(0.0);
        let h_out_fallback_triggered = info.h_out_w_m2_k < 1.0;
        let h_out_base = if info.h_out_w_m2_k >= 1.0 {
            info.h_out_w_m2_k
        } else {
            warn_window_h_out_fallback(info.surface_id, info.h_out_w_m2_k);
            H_OUT_ASHRAE_PEAK
        };
        let u_base = 1.0 / (r_in_plus_glass + 1.0 / h_out_base);
        Some(Self {
            r_in_plus_glass,
            h_out_base,
            u_base,
            emissivity_sigma: info.emissivity * STEFAN_BOLTZMANN,
            h_out_fallback_triggered,
        })
    }
}

/// Solver-owned, construction-time preparation of one exterior surface's
/// longwave view factors and live-convection scalars. Surface tilt and any
/// window overhang fix these at construction; `irr_slot` is refreshed with the
/// solar slot map by [`super::ThermalSolver::resolve_solar_windows`].
#[derive(Debug, Clone, Copy)]
pub(super) struct PreparedExteriorSurface {
    /// Unshaded sky view factor from tilt, consumed by the iterative exterior
    /// longwave full-flux diagnostic. The window sky correction folds the
    /// overhang's sky-dome factor into `window_sky_coeff` instead, so this stays
    /// the tilt-only factor.
    f_sky: f64,
    beta: f64,
    /// `β · F_sky`, the air/sky blend weight.
    beta_f_sky: f64,
    /// `ε · σ · A` for the opaque LWR branches.
    e_factor: f64,
    /// `ε · σ · β · (F_sky · sky_dome_factor)` for the window sky-correction
    /// branch: the overhang shrinks the sky dome the window sees, leaving the
    /// opaque branches' `f_sky`, `beta` and `beta_f_sky` untouched.
    window_sky_coeff: f64,
    /// Construction-time exterior-convection composition: precomputed
    /// natural-convection slopes and roughness factor, with the per-step
    /// forced term attached on use.
    convection_base: ExteriorConvectionPrepared,
    /// Surface azimuth [°] used with the wind direction for windward/leeward
    /// branch selection.
    azimuth_deg: f64,
    /// Terrain- and height-corrected local wind factor [-].
    local_wind_factor: f64,
    /// Whether `|cos(tilt)| >= 0.98`, the DOE-2 horizontal/windward branch.
    is_horizontal: bool,
    /// Baseline exterior film conductance `G_base` baked into the RC network
    /// [W/K]; live convection deltas are measured relative to it.
    baseline_conductance_w_k: f64,
    /// `info.absorptance * info.area_m2` [m²], precomputed for the per-step
    /// opaque solar gain multiplication without changing rounding order.
    solar_abs_area_m2: f64,
    /// Pre-resolved irradiance slot for the iterative branch; `u32::MAX` when
    /// the weather vector has no entry for this surface.
    irr_slot: u32,
    /// Pre-resolved sensible input column index for window sky-temperature LWR
    /// injection; `u32::MAX` when the window's zone has no sensible column.
    window_zone_input_idx: u32,
    /// Whether the surface is also a configured window (skipped by the opaque
    /// exterior-solar pass).
    pub(super) is_window: bool,
    /// Conservative upper-bound gate across the base model and every configured
    /// ventilation flow-model variant: `false` when even the maximum possible
    /// eliminated-skin damping `rad_frac^2 / rad_res_k_w` cannot exceed
    /// [`SKIN_DAMPING_COUPLING_THRESHOLD`] on any model variant, letting the
    /// hot loop skip damping evaluation and candidate queueing completely.
    can_damp_skin: bool,
    /// Wind key and smooth forced coefficient from the latest evaluated step;
    /// reused when the wind is unchanged so the MoWITT power law is not
    /// re-evaluated.
    forced_wind_speed_bits: u64,
    forced_wind_dir_bits: u64,
    forced_smooth_h: f64,
    /// Exact-input per-surface evaluation memo (solved skin point for
    /// eliminated-skin surfaces, live LWR + convection evaluation for
    /// direct-node surfaces). Reused only when every determining input's bits
    /// match identically.
    memo: ExteriorSurfaceMemo,
}

#[cfg(not(feature = "observe"))]
const _: () = assert!(
    std::mem::size_of::<PreparedExteriorSurface>() <= 256,
    "PreparedExteriorSurface must stay within four 64-byte cache lines"
);

fn can_damp_skin(info: &super::config::ExteriorSurfaceInfo, max_b_eff: f64) -> bool {
    info.rad_frac > 0.0
        && info.rad_res_k_w > 0.0
        && max_b_eff > 0.0
        && info.rad_frac * info.rad_frac * max_b_eff
            > SKIN_DAMPING_COUPLING_THRESHOLD * info.rad_res_k_w
}

impl PreparedExteriorSurface {
    pub(super) fn new(
        info: &super::config::ExteriorSurfaceInfo,
        is_window: bool,
        max_b_eff: f64,
        window_zone_input_idx: Option<usize>,
    ) -> Self {
        let f_sky = sky_view_factor(info.tilt_deg);
        let beta = beta_factor(info.tilt_deg);
        let f_sky_window = f_sky * info.sky_dome_factor;
        let cos_tilt = libm::cos(info.tilt_deg.to_radians());
        let is_horizontal = doe2_is_horizontal_from_cos_tilt(cos_tilt);
        let convection_base =
            ExteriorConvectionPrepared::new(info.tilt_deg, cos_tilt, 0.0, info.roughness_factor);
        let can_damp_skin = can_damp_skin(info, max_b_eff);
        Self {
            f_sky,
            beta,
            beta_f_sky: beta * f_sky,
            e_factor: info.emissivity * STEFAN_BOLTZMANN * info.area_m2,
            window_sky_coeff: info.emissivity * STEFAN_BOLTZMANN * beta * f_sky_window,
            convection_base,
            azimuth_deg: info.azimuth_deg,
            local_wind_factor: info.local_wind_factor,
            is_horizontal,
            baseline_conductance_w_k: info.baseline_conductance_w_k,
            solar_abs_area_m2: info.absorptance * info.area_m2,
            irr_slot: u32::MAX,
            window_zone_input_idx: window_zone_input_idx
                .and_then(|idx| u32::try_from(idx).ok())
                .unwrap_or(u32::MAX),
            is_window,
            can_damp_skin,
            forced_wind_speed_bits: u64::MAX,
            forced_wind_dir_bits: u64::MAX,
            forced_smooth_h: 0.0,
            memo: ExteriorSurfaceMemo::Empty,
        }
    }

    /// Pre-resolved irradiance slot index, if present in the weather vector.
    #[inline(always)]
    pub(super) fn irr_slot(&self) -> Option<usize> {
        (self.irr_slot != u32::MAX).then_some(self.irr_slot as usize)
    }

    /// Updates the pre-resolved irradiance slot index.
    #[inline(always)]
    pub(super) fn set_irr_slot(&mut self, slot: Option<usize>) {
        self.irr_slot = slot
            .and_then(|idx| u32::try_from(idx).ok())
            .filter(|&idx| idx != u32::MAX)
            .unwrap_or(u32::MAX);
    }

    /// Clears the per-surface exact-input evaluation memo so the next
    /// evaluation recomputes from scratch (used on checkpoint restore and
    /// cache-defeat test paths).
    pub(super) fn clear_memo(&mut self) {
        self.memo = ExteriorSurfaceMemo::Empty;
    }

    /// Live smooth forced convection coefficient for the current wind,
    /// memoized on the exact wind bits.
    fn live_forced_h(&mut self, wind_speed_m_s: f64, wind_dir_deg: f64) -> f64 {
        let wind_speed_bits = wind_speed_m_s.to_bits();
        let wind_dir_bits = wind_dir_deg.to_bits();
        if self.forced_wind_speed_bits == wind_speed_bits
            && self.forced_wind_dir_bits == wind_dir_bits
        {
            return self.forced_smooth_h;
        }
        let forced_smooth_h = doe2_live_forced_h_for_surface(
            self.is_horizontal,
            self.azimuth_deg,
            wind_dir_deg,
            wind_speed_m_s,
            self.local_wind_factor,
        );
        self.forced_wind_speed_bits = wind_speed_bits;
        self.forced_wind_dir_bits = wind_dir_bits;
        self.forced_smooth_h = forced_smooth_h;
        forced_smooth_h
    }
}

/// Exact steady-state exterior injection and its derivative with respect to
/// the RC node temperature [W/K].
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct SteadyStateExteriorInjection {
    pub injection_w: f64,
    pub derivative_w_k: f64,
}

/// Evaluates the steady-state live-convection delta `(G_live - G_base) *
/// (T_air - T_surface)` and its derivative with respect to the surface
/// temperature at zero wind, matching the runtime operator's explicit
/// direct-node injection and eliminated-skin balance.
fn steady_convection_evaluation(
    info: &super::config::ExteriorSurfaceInfo,
    prep: &PreparedExteriorSurface,
    t_ext_c: f64,
    t_surface_c: f64,
) -> Result<(f64, f64), HaresError> {
    let forced_smooth_h = doe2_live_forced_h_for_surface(
        prep.is_horizontal,
        prep.azimuth_deg,
        0.0,
        0.0,
        prep.local_wind_factor,
    );
    let convection = prep.convection_base.with_forced_smooth_h(forced_smooth_h);
    let delta_c = t_surface_c - t_ext_c;
    let y = if delta_c == 0.0 {
        0.0
    } else {
        libm::cbrt(delta_c)
    };
    let sample = convection.sample_at_delta_cuberoot(y);
    let g_live = sample.h_w_m2_k * info.area_m2;
    let delta_q_w = (g_live - prep.baseline_conductance_w_k) * (t_ext_c - t_surface_c);
    if !delta_q_w.is_finite() {
        return Err(HaresError::Envelope(format!(
            "exterior surface {}: non-finite steady-state convection delta",
            info.surface_id
        )));
    }
    let d_t_surface_d_y = 3.0 * y * y;
    let derivative = if d_t_surface_d_y > 0.0 && d_t_surface_d_y.is_finite() {
        let d_delta_q_dy =
            info.area_m2 * sample.dh_d_delta_cuberoot_w_m2_k4_3 * (t_ext_c - t_surface_c)
                - (g_live - prep.baseline_conductance_w_k) * d_t_surface_d_y;
        d_delta_q_dy / d_t_surface_d_y
    } else {
        -(g_live - prep.baseline_conductance_w_k)
    };
    Ok((
        delta_q_w,
        if derivative.is_finite() {
            derivative
        } else {
            0.0
        },
    ))
}

/// Evaluated exterior-skin balance point, carrying the net longwave and total
/// fluxes so a certified root reuses them without a second evaluation.
#[derive(Debug, Clone, Copy)]
struct SkinBalancePoint {
    residual: f64,
    derivative: f64,
    q_lw_w: f64,
    t_surface_c: f64,
    qd_total_w: f64,
}

/// Search bracket and certified Kelvin tolerance for one exterior-skin solve.
#[derive(Debug, Clone, Copy)]
struct SkinSolveBounds {
    y_lo: f64,
    y_hi: f64,
    x_tol_k: f64,
}

/// Closed exterior-skin balance inputs: environment, geometry, and the
/// prepared convection composition. Provides residual-only and
/// residual-plus-derivative evaluations without duplicating arithmetic.
#[derive(Debug, Clone, Copy)]
struct SkinBalance {
    h_lwr_inj: f64,
    e_factor: f64,
    solar_w: f64,
    rad_frac: f64,
    rad_res_k_w: f64,
    area_m2: f64,
    g_base: f64,
    air_temp_c: f64,
    t_surf_init: f64,
    convection: ExteriorConvectionPrepared,
}

impl SkinBalance {
    #[inline(always)]
    fn point<const WITH_DERIVATIVE: bool>(&self, y: f64) -> SkinBalancePoint {
        let y2 = y * y;
        let y3 = y2 * y;
        let t_surface_c = self.air_temp_c + y3;
        let t_surface_k = t_surface_c + CELSIUS_TO_KELVIN;
        let t_surface_k2 = t_surface_k * t_surface_k;
        let q_lw_w = self.h_lwr_inj - self.e_factor * (t_surface_k2 * t_surface_k2);
        let (h_w_m2_k, dh_d_delta) = if WITH_DERIVATIVE {
            let sample = self.convection.sample_at_delta_cuberoot(y);
            (sample.h_w_m2_k, sample.dh_d_delta_cuberoot_w_m2_k4_3)
        } else {
            (self.convection.h_at_delta_cuberoot(y), 0.0)
        };
        let g_live = h_w_m2_k * self.area_m2;
        let delta_q_conv = (g_live - self.g_base) * (self.air_temp_c - t_surface_c);
        let qd_total_w = self.solar_w + q_lw_w + delta_q_conv;
        let residual = t_surface_c - self.t_surf_init - qd_total_w * self.rad_res_k_w;
        let derivative = if WITH_DERIVATIVE {
            let d_t_surface_d_y = 3.0 * y2;
            let dq_lwr_dt = -4.0 * self.e_factor * (t_surface_k2 * t_surface_k);
            let d_delta_q_conv_dy = self.area_m2 * dh_d_delta * (self.air_temp_c - t_surface_c)
                - (g_live - self.g_base) * d_t_surface_d_y;
            d_t_surface_d_y - (dq_lwr_dt * d_t_surface_d_y + d_delta_q_conv_dy) * self.rad_res_k_w
        } else {
            f64::NAN
        };
        SkinBalancePoint {
            residual,
            derivative,
            q_lw_w,
            t_surface_c,
            qd_total_w,
        }
    }

    #[inline(always)]
    fn residual(&self, y: f64) -> SkinBalancePoint {
        self.point::<false>(y)
    }

    #[inline(always)]
    fn sample(&self, y: f64) -> SkinBalancePoint {
        self.point::<true>(y)
    }
}

/// True when two residuals lie on opposite sides of zero (inclusive),
/// independent of endpoint order.
#[inline]
fn bracket_straddles_zero(residual_a: f64, residual_b: f64) -> bool {
    let opposite_signs = ((residual_a.to_bits() ^ residual_b.to_bits()) & (1_u64 << 63)) != 0;
    opposite_signs | (residual_a == 0.0) | (residual_b == 0.0)
}

/// Exact-balance samples already evaluated by the local fast path, keyed by
/// their `y` bits. The early-certified continuation reuses them so its
/// trajectory matches the full-bracket kernel without recomputing points the
/// caller already evaluated.
#[derive(Debug, Clone, Copy, Default)]
struct SkinSampleCache {
    first: Option<(u64, SkinBalancePoint)>,
    second: Option<(u64, SkinBalancePoint)>,
}

impl SkinSampleCache {
    #[inline(always)]
    fn record(&mut self, y: f64, point: SkinBalancePoint) {
        let entry = Some((y.to_bits(), point));
        if self.first.is_none() {
            self.first = entry;
        } else {
            self.second = entry;
        }
    }

    #[inline(always)]
    fn lookup(&self, y_bits: u64) -> Option<SkinBalancePoint> {
        if let Some((bits, point)) = self.first
            && bits == y_bits
        {
            return Some(point);
        }
        if let Some((bits, point)) = self.second
            && bits == y_bits
        {
            return Some(point);
        }
        None
    }
}

/// Damping conductance `-dF_injected/dT_node` [W/K] of the eliminated-skin
/// flux at the solved skin temperature, recovered from the residual derivative
/// with respect to the cube-root coordinate (no extra balance evaluation).
/// Linearising the injected flux into this conductance keeps the exterior-skin
/// feedback linearly implicit, so a small-capacitance outer node cannot
/// oscillate at long timesteps. Returns zero when the derivative is singular
/// (for example at the zero-difference cube-root crossing). The dimensionless
/// feedback-gain threshold [`SKIN_DAMPING_COUPLING_THRESHOLD`] is evaluated in
/// `build_coupling` against the step's active flow model `B_eff`.
#[inline(always)]
fn skin_flux_damping(y: f64, residual_derivative: f64, rad_frac: f64, rad_res_k_w: f64) -> f64 {
    if rad_frac <= 0.0 || rad_res_k_w <= 0.0 {
        return 0.0;
    }
    let d_t_surface_d_y = 3.0 * y * y;
    if d_t_surface_d_y <= 0.0
        || residual_derivative <= d_t_surface_d_y
        || !residual_derivative.is_finite()
    {
        return 0.0;
    }
    let numerator = rad_frac * rad_frac * (residual_derivative - d_t_surface_d_y);
    let denominator = rad_res_k_w * residual_derivative;
    let damping = numerator / denominator;
    if damping.is_finite() && damping > 0.0 {
        damping
    } else {
        0.0
    }
}

/// Certified exterior-skin solve outcome, with the bracket width carried in
/// Kelvin so local and full-bracket paths report the same physical bound.
#[cfg_attr(
    not(feature = "observe"),
    allow(
        dead_code,
        reason = "the outcome carries observe-gated solver diagnostics; non-observe builds consume only the root and fluxes"
    )
)]
#[derive(Debug, Clone, Copy)]
struct SkinSolveOutcome {
    root: f64,
    iterations: u32,
    bracket_width_k: f64,
    residual: f64,
    t_surface_c: f64,
    injected_w: f64,
    q_lw_w: f64,
    point: SkinBalancePoint,
    #[cfg(feature = "observe")]
    used_full_bracket: bool,
}

/// Attempts to certify the unique root inside a local tolerance-width
/// bracket around `y` in two evaluations: the already-evaluated sample at `y`
/// plus one endpoint 0.99 of the Kelvin tolerance toward the root. Returns
/// `None` when `y == 0` (singular `dT/dy`), the guess is not already close
/// enough, or the bracket does not straddle zero.
#[inline(always)]
fn try_local_tolerance_bracket(
    balance: &SkinBalance,
    y: f64,
    f_y: SkinBalancePoint,
    slope_hint: f64,
    bounds: SkinSolveBounds,
    iterations: &mut u32,
) -> Option<SkinSolveOutcome> {
    let SkinSolveBounds {
        y_lo,
        y_hi,
        x_tol_k,
    } = bounds;
    if !f_y.residual.is_finite() || !slope_hint.is_finite() || slope_hint == 0.0 {
        return None;
    }
    let t_slope = 3.0 * y * y;
    if !t_slope.is_finite() || t_slope <= 0.0 {
        return None;
    }
    let delta_y = (0.99 * x_tol_k) / t_slope;
    let other_y = y - delta_y.copysign(f_y.residual / slope_hint);
    if !(other_y > y_lo && other_y < y_hi) {
        return None;
    }
    *iterations += 1;
    let f_other = balance.residual(other_y);
    if !f_other.residual.is_finite() {
        return None;
    }
    if !bracket_straddles_zero(f_other.residual, f_y.residual) {
        return None;
    }
    let bracket_width_k = (f_y.t_surface_c - f_other.t_surface_c).abs();
    if bracket_width_k > x_tol_k {
        return None;
    }
    Some(SkinSolveOutcome {
        root: y,
        iterations: *iterations,
        bracket_width_k,
        residual: f_y.residual,
        t_surface_c: f_y.t_surface_c,
        injected_w: f_y.qd_total_w * balance.rad_frac,
        q_lw_w: f_y.q_lw_w,
        point: f_y,
        #[cfg(feature = "observe")]
        used_full_bracket: false,
    })
}

/// Exact monotonic local certified Newton fast path over the signed cube-root
/// skin coordinate. Returns `None` whenever the local attempts cannot certify
/// promptly, leaving the early-certified continuation and full bracketed kernel
/// to run.
#[inline(always)]
fn try_local_skin_certified_solve(
    balance: &SkinBalance,
    bounds: SkinSolveBounds,
    y_guess: f64,
    cached_guess_point: Option<SkinBalancePoint>,
    guess_sample_out: &mut Option<SkinBalancePoint>,
    samples_out: &mut SkinSampleCache,
    iterations: &mut u32,
) -> Option<SkinSolveOutcome> {
    let SkinSolveBounds {
        y_lo,
        y_hi,
        x_tol_k,
    } = bounds;
    if !(y_guess > y_lo && y_guess < y_hi) {
        return None;
    }
    *iterations += 1;
    let f_guess = cached_guess_point.unwrap_or_else(|| balance.sample(y_guess));
    *guess_sample_out = Some(f_guess);
    if !f_guess.residual.is_finite() {
        return None;
    }
    if f_guess.residual == 0.0 {
        return Some(SkinSolveOutcome {
            root: y_guess,
            iterations: *iterations,
            bracket_width_k: 0.0,
            residual: 0.0,
            t_surface_c: f_guess.t_surface_c,
            injected_w: f_guess.qd_total_w * balance.rad_frac,
            q_lw_w: f_guess.q_lw_w,
            point: f_guess,
            #[cfg(feature = "observe")]
            used_full_bracket: false,
        });
    }
    if !f_guess.derivative.is_finite() || f_guess.derivative == 0.0 {
        return None;
    }
    let step = f_guess.residual / f_guess.derivative;
    if !step.is_finite() {
        return None;
    }
    let next_y = y_guess - step;
    if !(next_y > y_lo && next_y < y_hi) {
        return None;
    }
    *iterations += 1;
    let f_next = balance.sample(next_y);
    samples_out.record(next_y, f_next);
    if !f_next.residual.is_finite() {
        return None;
    }
    if f_next.residual == 0.0 {
        return Some(SkinSolveOutcome {
            root: next_y,
            iterations: *iterations,
            bracket_width_k: 0.0,
            residual: 0.0,
            t_surface_c: f_next.t_surface_c,
            injected_w: f_next.qd_total_w * balance.rad_frac,
            q_lw_w: f_next.q_lw_w,
            point: f_next,
            #[cfg(feature = "observe")]
            used_full_bracket: false,
        });
    }
    if bracket_straddles_zero(f_guess.residual, f_next.residual) {
        let bracket_width_k = (f_next.t_surface_c - f_guess.t_surface_c).abs();
        if bracket_width_k <= x_tol_k {
            return Some(SkinSolveOutcome {
                root: y_guess,
                iterations: *iterations,
                bracket_width_k,
                residual: f_guess.residual,
                t_surface_c: f_guess.t_surface_c,
                injected_w: f_guess.qd_total_w * balance.rad_frac,
                q_lw_w: f_guess.q_lw_w,
                point: f_guess,
                #[cfg(feature = "observe")]
                used_full_bracket: false,
            });
        }
    }
    let (closer_y, closer_f) = if f_next.residual.abs() <= f_guess.residual.abs() {
        (next_y, f_next)
    } else {
        (y_guess, f_guess)
    };
    let slope_hint = if closer_f.derivative.is_finite() && closer_f.derivative != 0.0 {
        closer_f.derivative
    } else {
        f_guess.derivative
    };
    if let Some(outcome) =
        try_local_tolerance_bracket(balance, closer_y, closer_f, slope_hint, bounds, iterations)
    {
        return Some(outcome);
    }
    if !closer_f.derivative.is_finite() || closer_f.derivative == 0.0 {
        return None;
    }
    let step2 = closer_f.residual / closer_f.derivative;
    if !step2.is_finite() {
        return None;
    }
    let next2_y = closer_y - step2;
    if !(next2_y > y_lo && next2_y < y_hi) {
        return None;
    }
    *iterations += 1;
    let f_next2 = balance.sample(next2_y);
    samples_out.record(next2_y, f_next2);
    if !f_next2.residual.is_finite() {
        return None;
    }
    if bracket_straddles_zero(closer_f.residual, f_next2.residual) {
        let width_k = (closer_f.t_surface_c - f_next2.t_surface_c).abs();
        if width_k <= x_tol_k {
            return Some(SkinSolveOutcome {
                root: closer_y,
                iterations: *iterations,
                bracket_width_k: width_k,
                residual: closer_f.residual,
                t_surface_c: closer_f.t_surface_c,
                injected_w: closer_f.qd_total_w * balance.rad_frac,
                q_lw_w: closer_f.q_lw_w,
                point: closer_f,
                #[cfg(feature = "observe")]
                used_full_bracket: false,
            });
        }
    }
    let (c2_y, c2_f) = if f_next2.residual.abs() <= closer_f.residual.abs() {
        (next2_y, f_next2)
    } else {
        (closer_y, closer_f)
    };
    try_local_tolerance_bracket(balance, c2_y, c2_f, c2_f.derivative, bounds, iterations)
}

/// Rare full-bracket safeguarded-Newton fallback for the exterior-skin solve.
/// Kept out of line and cold so the local certified fast path stays compact
/// for the transient hot path.
#[cold]
#[inline(never)]
fn full_bracket_skin_solve<const NATURAL: bool>(
    balance: &SkinBalance,
    step: &SkinStepEnv,
    y_guess: f64,
    initial_guess_sample: Option<SkinBalancePoint>,
    prior_iterations: u32,
) -> Result<SkinSolveOutcome, hares_physics::scalar_solver::ScalarSolveError> {
    let skin_y_lo = step.skin_y_lo;
    let skin_y_hi = step.skin_y_hi;
    let lo_bits = skin_y_lo.to_bits();
    let hi_bits = skin_y_hi.to_bits();
    let guess_bits = y_guess.to_bits();
    let last_a = std::cell::Cell::new((u64::MAX, None::<SkinBalancePoint>));
    let last_b = std::cell::Cell::new((u64::MAX, None::<SkinBalancePoint>));
    let eval_full = |y: f64| -> ScalarSample {
        let y_bits = y.to_bits();
        // `safeguarded_newton_with_stats_early_certification` reads only the
        // residual at the initial bracket endpoints `skin_y_lo` / `skin_y_hi`.
        if y_bits == lo_bits || y_bits == hi_bits {
            let point = if NATURAL {
                balance.natural_residual(y)
            } else {
                balance.residual(y)
            };
            return ScalarSample {
                residual: point.residual,
                derivative: f64::NAN,
            };
        }
        let point = if y_bits == guess_bits
            && let Some(cached) = initial_guess_sample
        {
            cached
        } else if NATURAL {
            balance.natural_sample(y)
        } else {
            balance.sample(y)
        };
        last_b.set(last_a.get());
        last_a.set((y_bits, Some(point)));
        ScalarSample {
            residual: point.residual,
            derivative: point.derivative,
        }
    };
    let outcome = safeguarded_newton_with_stats_early_certification(
        skin_y_lo,
        skin_y_hi,
        y_guess,
        step.skin_x_tol_y,
        SKIN_SOLVE_MAX_ITER,
        eval_full,
    )?;
    let root_bits = outcome.root.to_bits();
    let point = if let (b, Some(p)) = last_a.get()
        && b == root_bits
    {
        p
    } else if let (b, Some(p)) = last_b.get()
        && b == root_bits
    {
        p
    } else if NATURAL {
        balance.natural_sample(outcome.root)
    } else {
        balance.sample(outcome.root)
    };
    Ok(SkinSolveOutcome {
        root: outcome.root,
        iterations: prior_iterations + outcome.iterations,
        bracket_width_k: outcome.bracket_width * step.skin_max_slope,
        residual: outcome.residual,
        t_surface_c: point.t_surface_c,
        injected_w: point.qd_total_w * balance.rad_frac,
        q_lw_w: point.q_lw_w,
        point,
        #[cfg(feature = "observe")]
        used_full_bracket: true,
    })
}

/// Solves the exterior-skin balance with the local certified fast path first,
/// then the early-certified Newton continuation that reuses the local
/// samples and mirrors the full-bracket trajectory, and finally the full
/// bracketed safeguarded-Newton kernel on any miss.
#[inline(always)]
fn solve_exterior_skin(
    balance: &SkinBalance,
    step: &SkinStepEnv,
    y_guess: f64,
    cached_guess_point: Option<SkinBalancePoint>,
) -> Result<SkinSolveOutcome, hares_physics::scalar_solver::ScalarSolveError> {
    let mut iterations = 0u32;
    let mut guess_sample = None;
    let mut local_samples = SkinSampleCache::default();
    let bounds = SkinSolveBounds {
        y_lo: step.skin_y_lo,
        y_hi: step.skin_y_hi,
        x_tol_k: SKIN_SOLVE_X_TOL_K,
    };
    if let Some(outcome) = try_local_skin_certified_solve(
        balance,
        bounds,
        y_guess,
        cached_guess_point,
        &mut guess_sample,
        &mut local_samples,
        &mut iterations,
    ) {
        return Ok(outcome);
    }
    if let Some(mut outcome) =
        try_local_bracketed_newton::<false>(balance, step, y_guess, guess_sample, &local_samples)
    {
        outcome.iterations = outcome.iterations.saturating_add(iterations);
        return Ok(outcome);
    }
    full_bracket_skin_solve::<false>(balance, step, y_guess, guess_sample, iterations)
}

/// Cold error constructor for a non-finite wind input on the exterior
/// longwave pass; kept out of line so the hot surface loop stays compact.
#[cold]
#[inline(never)]
fn non_finite_wind_error(
    rad_frac: f64,
    surface_id: u32,
    wind_speed_m_s: f64,
    wind_dir_deg: f64,
) -> HaresError {
    let (surface_label, solve_path) = if rad_frac > 0.0 {
        ("exterior skin", "safeguarded-Newton skin")
    } else {
        ("exterior surface", "direct-node")
    };
    HaresError::Envelope(format!(
        "{surface_label} {surface_id} {solve_path} live convection received non-finite \
         wind input (wind_speed={wind_speed_m_s} m/s, wind_dir={wind_dir_deg} deg)"
    ))
}

/// Cold error constructor for a non-finite direct-node convection delta;
/// kept out of line so the hot surface loop stays compact.
#[cold]
#[inline(never)]
fn non_finite_convection_error(
    surface_id: u32,
    wind_speed_m_s: f64,
    wind_dir_deg: f64,
    t_node_c: f64,
    t_ext: f64,
    h_live: f64,
    baseline_conductance_w_k: f64,
) -> HaresError {
    HaresError::Envelope(format!(
        "exterior surface {surface_id} live convection produced non-finite heat input \
         (wind_speed={wind_speed_m_s} m/s, wind_dir={wind_dir_deg} deg, t_node={t_node_c} C, \
         t_air={t_ext} C, h_live={h_live} W/(m2 K), \
         baseline_conductance={baseline_conductance_w_k} W/K)"
    ))
}

/// Evaluates one direct-node (`rad_frac <= 0`) exterior surface's full T^4
/// LWR diagnostic, linearised radiative coupling (`h_rad`, `t_eff_c`), and
/// live DOE-2 convection delta on a memo miss. Outlined so the external
/// `libm::cbrt` and `exterior_longwave_w` calls stay off the hot surface
/// loop's instruction footprint and register frame.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn evaluate_direct_node_miss(
    info: &super::config::ExteriorSurfaceInfo,
    prep: &mut PreparedExteriorSurface,
    t_sky_raw: f64,
    t_ext: f64,
    t_air_k4: f64,
    t_sky_eff_k4: f64,
    wind_speed_m_s: f64,
    wind_dir_deg: f64,
    t_node_c: f64,
) -> Result<(f64, f64, f64, f64), HaresError> {
    let surface = ExteriorSurface {
        area_m2: info.area_m2,
        emissivity: info.emissivity,
        sky_view_factor: prep.f_sky,
        beta: prep.beta,
    };
    let q_lw_full = exterior_longwave_w(&surface, t_sky_raw, t_ext, t_node_c);

    let e_factor = prep.e_factor;
    let t_surf_k = t_node_c + CELSIUS_TO_KELVIN;
    let h_lwr_inj =
        e_factor * ((1.0 - prep.beta_f_sky) * t_air_k4 + prep.beta_f_sky * t_sky_eff_k4);
    let h_rad = 4.0 * e_factor * (t_surf_k * t_surf_k * t_surf_k);
    let t_eff_c = if h_rad > 1e-15 {
        (h_lwr_inj / h_rad + 0.75 * t_surf_k) - CELSIUS_TO_KELVIN
    } else {
        t_node_c
    };

    let forced_smooth_h = prep.live_forced_h(wind_speed_m_s, wind_dir_deg);
    let delta_t_node_air = t_node_c - t_ext;
    let node_delta_cuberoot = libm::cbrt(delta_t_node_air);
    let h_live = prep
        .convection_base
        .with_forced_smooth_h(forced_smooth_h)
        .h_at_delta_cuberoot(node_delta_cuberoot);
    let delta_g = h_live * info.area_m2 - prep.baseline_conductance_w_k;
    let delta_q_conv_w = delta_g * (t_ext - t_node_c);
    if !delta_q_conv_w.is_finite() {
        return Err(non_finite_convection_error(
            info.surface_id,
            wind_speed_m_s,
            wind_dir_deg,
            t_node_c,
            t_ext,
            h_live,
            prep.baseline_conductance_w_k,
        ));
    }
    Ok((q_lw_full, h_rad, t_eff_c, delta_q_conv_w))
}

/// Cold warning for a window exterior film below the natural-convection floor.
#[cold]
#[inline(never)]
fn warn_window_h_out_fallback(surface_id: u32, h_out_w_m2_k: f64) {
    tracing::warn!(
        surface_id,
        h_out_w_m2_k,
        "window exterior film coefficient {h_out_w_m2_k:?} is below the \
         1.0 W/(m²·K) natural convection floor; using ASHRAE conventional fallback \
         ({H_OUT_ASHRAE_PEAK} W/(m²·K))."
    );
}

/// Cold error for a failed live window exterior-skin solve.
#[cold]
#[inline(never)]
fn window_skin_solve_error(
    surface_id: u32,
    detail: &str,
    t_ext: f64,
    t_zone_c: f64,
    wind_speed_m_s: f64,
    wind_dir_deg: f64,
    solved: (f64, f64),
) -> HaresError {
    let (t_surface_c, h_out_live_w_m2_k) = solved;
    HaresError::Envelope(format!(
        "window surface {surface_id} live exterior-skin solve failed to converge or \
         produced non-finite values ({detail}; t_air={t_ext} C, t_zone={t_zone_c} C, \
         wind_speed={wind_speed_m_s} m/s, \
         wind_dir={wind_dir_deg} deg, t_surface={t_surface_c} C, \
         h_out={h_out_live_w_m2_k} W/(m2 K))"
    ))
}

/// Cold error for a broken parallel-table invariant between the window sidecar
/// and the exterior surface list.
#[cold]
#[inline(never)]
fn prepared_window_sidecar_length_error(expected: usize, actual: usize) -> HaresError {
    HaresError::Envelope(format!(
        "prepared_window_surfaces length {actual} does not match the configured \
         exterior surface count {expected}"
    ))
}

/// Evaluation state for one live-window exterior skin balance in the signed
/// cube-root coordinate `y = cbrt(T_s - T_ext)`.
#[derive(Debug, Clone, Copy)]
struct LiveWindowSkinEval {
    t_ext: f64,
    t_air_k: f64,
    t_air_k_sq: f64,
    delta_t: f64,
    r_in_plus_glass: f64,
    emissivity_sigma: f64,
    convection: ExteriorConvectionPrepared,
}

/// Residual and solved state at one live-window skin evaluation point.
#[derive(Debug, Clone, Copy)]
struct LiveWindowSkinPoint {
    residual: f64,
    t_surface_c: f64,
    h_out: f64,
}

type LiveWindowSkinSolveResult =
    Result<(f64, LiveWindowSkinPoint), ScalarSolveErrorWithContext<(f64, f64)>>;

impl LiveWindowSkinEval {
    /// Residual-only evaluation without derivative arithmetic. Its residual
    /// and solved state are bit-identical to the derivative-carrying sample
    /// at the same coordinate.
    #[inline(always)]
    fn point_at(&self, y: f64) -> LiveWindowSkinPoint {
        let y2 = y * y;
        let y3 = y2 * y;
        let t_surface_c = self.t_ext + y3;
        let t_surface_k = t_surface_c + CELSIUS_TO_KELVIN;
        let h_rad = self.emissivity_sigma
            * (t_surface_k * t_surface_k + self.t_air_k_sq)
            * (t_surface_k + self.t_air_k);
        let h_out = (self.convection.h_at_delta_cuberoot(y) + h_rad).max(1.0);
        let residual = y3 * (1.0 + self.r_in_plus_glass * h_out) - self.delta_t;
        LiveWindowSkinPoint {
            residual,
            t_surface_c,
            h_out,
        }
    }

    /// Interior safeguarded-Newton evaluation with its analytic derivative.
    #[inline(always)]
    fn sample_at(&self, y: f64) -> (LiveWindowSkinPoint, f64) {
        let y2 = y * y;
        let y3 = y2 * y;
        let t_surface_c = self.t_ext + y3;
        let t_surface_k = t_surface_c + CELSIUS_TO_KELVIN;
        let h_rad = self.emissivity_sigma
            * (t_surface_k * t_surface_k + self.t_air_k_sq)
            * (t_surface_k + self.t_air_k);
        let convection_sample = self.convection.sample_at_delta_cuberoot(y);
        let h_total = convection_sample.h_w_m2_k + h_rad;
        let h_out = h_total.max(1.0);
        let one_plus_rh = 1.0 + self.r_in_plus_glass * h_out;
        let residual = y3 * one_plus_rh - self.delta_t;
        let derivative = if h_total > 1.0 {
            let d_t_surface_d_y = 3.0 * y2;
            let d_h_rad_d_t = self.emissivity_sigma
                * (3.0 * t_surface_k * t_surface_k
                    + 2.0 * t_surface_k * self.t_air_k
                    + self.t_air_k_sq);
            d_t_surface_d_y * one_plus_rh
                + y3 * self.r_in_plus_glass
                    * (convection_sample.dh_d_delta_cuberoot_w_m2_k4_3
                        + d_h_rad_d_t * d_t_surface_d_y)
        } else {
            3.0 * y2 * (1.0 + self.r_in_plus_glass)
        };
        (
            LiveWindowSkinPoint {
                residual,
                t_surface_c,
                h_out,
            },
            derivative,
        )
    }
}

#[inline(always)]
fn live_window_bracket_midpoint(lo: f64, hi: f64) -> f64 {
    let sum = lo + hi;
    if sum.is_finite() {
        0.5 * sum
    } else {
        lo.midpoint(hi)
    }
}

/// Next representable float above a finite coordinate, matching `f64::next_up`
/// without its NaN/infinity classification branches.
#[inline(always)]
fn next_up_finite(value: f64) -> f64 {
    let bits = value.to_bits();
    if value == 0.0 {
        return f64::from_bits(1);
    }
    if bits & (1_u64 << 63) == 0 {
        f64::from_bits(bits + 1)
    } else {
        f64::from_bits(bits - 1)
    }
}

/// Next representable float below a finite coordinate, matching
/// `f64::next_down` without its NaN/infinity classification branches.
#[inline(always)]
fn next_down_finite(value: f64) -> f64 {
    let bits = value.to_bits();
    if value == 0.0 {
        return f64::from_bits((1_u64 << 63) | 1);
    }
    if bits & (1_u64 << 63) == 0 {
        f64::from_bits(bits - 1)
    } else {
        f64::from_bits(bits + 1)
    }
}

#[inline(always)]
fn live_window_non_finite_error(
    point: LiveWindowSkinPoint,
) -> ScalarSolveErrorWithContext<(f64, f64)> {
    ScalarSolveErrorWithContext {
        error: ScalarSolveError::NonFiniteEvaluation,
        last_context: Some((point.t_surface_c, point.h_out)),
    }
}

/// Resolves a certified live-window bracket, evaluating any endpoint whose
/// sample was deferred until the root or error context needed it.
#[inline(always)]
fn finish_live_window_skin_bracket(
    eval: &LiveWindowSkinEval,
    lo: f64,
    lo_point: LiveWindowSkinPoint,
    hi: f64,
    hi_point: LiveWindowSkinPoint,
) -> LiveWindowSkinSolveResult {
    let lo_point = if lo_point.residual.is_nan() {
        eval.point_at(lo)
    } else {
        lo_point
    };
    if !lo_point.residual.is_finite() {
        return Err(live_window_non_finite_error(lo_point));
    }
    let hi_point = if hi_point.residual.is_nan() {
        eval.point_at(hi)
    } else {
        hi_point
    };
    if !hi_point.residual.is_finite() {
        return Err(live_window_non_finite_error(hi_point));
    }
    if (lo_point.residual < 0.0) == (hi_point.residual < 0.0) {
        let last_context = if lo_point.residual.abs() <= hi_point.residual.abs() {
            (lo_point.t_surface_c, lo_point.h_out)
        } else {
            (hi_point.t_surface_c, hi_point.h_out)
        };
        return Err(ScalarSolveErrorWithContext {
            error: ScalarSolveError::NoSignChange,
            last_context: Some(last_context),
        });
    }
    if lo_point.residual.abs() <= hi_point.residual.abs() {
        Ok((lo, lo_point))
    } else {
        Ok((hi, hi_point))
    }
}

/// Specialized live-window safeguarded-Newton solve with the shared kernel's
/// early certification, slow/linear/stagnation bisection backoff, finite
/// checks, and certification order. Bracket endpoints are evaluated lazily
/// while the input bounds prove their signs finite; otherwise they are
/// validated eagerly to preserve the shared kernel's fail-closed behavior.
/// Callers must pass `y_lo` at the negative-residual endpoint: the production
/// bracket places `0` and `cbrt(delta_t)` with strict opposite signs, and
/// deferred endpoints are guaranteed nonzero, so the interior loop may update
/// `lo`/`hi` directly from the residual sign.
#[inline(always)]
fn solve_live_window_skin(
    eval: &LiveWindowSkinEval,
    y_lo: f64,
    y_hi: f64,
    y_bound: f64,
    x_tol_y: f64,
    lazy_endpoints: bool,
) -> LiveWindowSkinSolveResult {
    if !y_lo.is_finite()
        || !y_hi.is_finite()
        || y_lo > y_hi
        || !x_tol_y.is_finite()
        || x_tol_y <= 0.0
    {
        return Err(ScalarSolveErrorWithContext {
            error: ScalarSolveError::InvalidBracket,
            last_context: None,
        });
    }
    let mut lo = y_lo;
    let mut hi = y_hi;
    let mut lo_point = if lazy_endpoints {
        LiveWindowSkinPoint {
            residual: f64::NAN,
            t_surface_c: 0.0,
            h_out: 0.0,
        }
    } else {
        let ep_lo = eval.point_at(lo);
        if !ep_lo.residual.is_finite() {
            return Err(live_window_non_finite_error(ep_lo));
        }
        ep_lo
    };
    let mut hi_point = if lazy_endpoints {
        LiveWindowSkinPoint {
            residual: f64::NAN,
            t_surface_c: 0.0,
            h_out: 0.0,
        }
    } else {
        let ep_hi = eval.point_at(hi);
        if !ep_hi.residual.is_finite() {
            return Err(live_window_non_finite_error(ep_hi));
        }
        ep_hi
    };
    if !lazy_endpoints {
        if lo_point.residual == 0.0 {
            return Ok((lo, lo_point));
        }
        if hi_point.residual == 0.0 {
            return Ok((hi, hi_point));
        }
        if (lo_point.residual < 0.0) == (hi_point.residual < 0.0) {
            let last_context = if lo_point.residual.abs() <= hi_point.residual.abs() {
                (lo_point.t_surface_c, lo_point.h_out)
            } else {
                (hi_point.t_surface_c, hi_point.h_out)
            };
            return Err(ScalarSolveErrorWithContext {
                error: ScalarSolveError::NoSignChange,
                last_context: Some(last_context),
            });
        }
    }

    let initial = 0.5 * y_bound;
    let mut x = if initial.is_finite() && initial > lo && initial < hi {
        initial
    } else {
        live_window_bracket_midpoint(lo, hi)
    };
    if hi - lo <= x_tol_y || hi <= next_up_finite(lo) {
        return finish_live_window_skin_bracket(eval, lo, lo_point, hi, hi_point);
    }
    let half_tol = 0.5 * x_tol_y;
    let mut prev_half = f64::INFINITY;
    let mut prev_prev_half = f64::INFINITY;
    let mut slow_steps: u32 = 0;
    let mut linear_steps: u32 = 0;
    let mut last_was_cert_step = false;
    let mut last_was_forced_bisect = false;
    let mut stagnations: u32 = 0;
    let mut bisect_remaining: u32 = 0;
    let mut half_ref_width = 0.5 * (hi - lo);
    let mut iters_since_halving: u32 = 0;

    for _ in 0..SKIN_SOLVE_MAX_ITER {
        let point: LiveWindowSkinPoint;
        let derivative: f64;
        if last_was_cert_step || bisect_remaining > 0 {
            point = eval.point_at(x);
            derivative = 0.0;
        } else {
            let (sample_point, sample_derivative) = eval.sample_at(x);
            point = sample_point;
            derivative = sample_derivative;
        }
        let residual = point.residual;
        if !residual.is_finite() {
            return Err(live_window_non_finite_error(point));
        }
        if residual == 0.0 {
            return Ok((x, point));
        }
        let updated_lo = residual < 0.0;
        if updated_lo {
            lo = x;
            lo_point = point;
        } else {
            hi = x;
            hi_point = point;
        }
        let width = hi - lo;
        if width <= x_tol_y || hi <= next_up_finite(lo) {
            return finish_live_window_skin_bracket(eval, lo, lo_point, hi, hi_point);
        }
        if width <= half_ref_width {
            half_ref_width = 0.5 * width;
            iters_since_halving = 0;
            if !last_was_forced_bisect && slow_steps == 0 && linear_steps == 0 {
                stagnations = 0;
            }
        } else {
            iters_since_halving += 1;
        }
        if bisect_remaining > 0 {
            bisect_remaining -= 1;
            last_was_cert_step = false;
            last_was_forced_bisect = true;
            prev_prev_half = f64::INFINITY;
            prev_half = f64::INFINITY;
            slow_steps = 0;
            linear_steps = 0;
            x = live_window_bracket_midpoint(lo, hi);
            continue;
        }
        if last_was_cert_step {
            last_was_cert_step = false;
            last_was_forced_bisect = true;
            stagnations = stagnations.saturating_add(1);
            bisect_remaining = 1_u32 << (stagnations + 1).min(4);
            prev_prev_half = f64::INFINITY;
            prev_half = f64::INFINITY;
            slow_steps = 0;
            linear_steps = 0;
            x = live_window_bracket_midpoint(lo, hi);
            continue;
        }
        let step = if derivative.is_finite() && derivative != 0.0 {
            residual / derivative
        } else {
            f64::NAN
        };
        let newton = x - step;
        let abs_step = step.abs();
        if abs_step > prev_prev_half {
            slow_steps += 1;
        } else {
            slow_steps = 0;
        }
        if abs_step > half_tol && abs_step >= prev_half {
            linear_steps += 1;
        } else {
            linear_steps = 0;
        }
        if abs_step <= half_tol
            && step.is_finite()
            && if updated_lo { step <= 0.0 } else { step >= 0.0 }
        {
            let cert_x = if updated_lo {
                (lo + half_tol).max(next_up_finite(lo))
            } else {
                (hi - half_tol).min(next_down_finite(hi))
            };
            if cert_x > lo && cert_x < hi {
                last_was_cert_step = true;
                last_was_forced_bisect = false;
                prev_prev_half = prev_half;
                prev_half = 0.5 * abs_step;
                x = cert_x;
            } else {
                last_was_cert_step = false;
                last_was_forced_bisect = false;
                prev_prev_half = f64::INFINITY;
                prev_half = f64::INFINITY;
                slow_steps = 0;
                linear_steps = 0;
                x = live_window_bracket_midpoint(lo, hi);
            }
            continue;
        }
        if !newton.is_finite() || newton <= lo || newton >= hi {
            last_was_cert_step = false;
            last_was_forced_bisect = false;
            prev_prev_half = f64::INFINITY;
            prev_half = f64::INFINITY;
            slow_steps = 0;
            linear_steps = 0;
            x = live_window_bracket_midpoint(lo, hi);
        } else {
            let stalled =
                slow_steps >= 3 || iters_since_halving >= WINDOW_SKIN_MAX_NON_HALVING_ITERS;
            if stalled || linear_steps >= 3 {
                last_was_cert_step = false;
                last_was_forced_bisect = true;
                stagnations = stagnations.saturating_add(1);
                bisect_remaining = 1_u32 << (stagnations + 1).min(4);
                prev_prev_half = f64::INFINITY;
                prev_half = f64::INFINITY;
                slow_steps = 0;
                linear_steps = 0;
                x = live_window_bracket_midpoint(lo, hi);
            } else {
                last_was_cert_step = false;
                last_was_forced_bisect = false;
                prev_prev_half = prev_half;
                prev_half = 0.5 * abs_step;
                x = newton;
            }
        }
    }

    let lo_point = if lo_point.residual.is_nan() {
        eval.point_at(lo)
    } else {
        lo_point
    };
    let hi_point = if hi_point.residual.is_nan() {
        eval.point_at(hi)
    } else {
        hi_point
    };
    let last_context = if lo_point.residual.abs() <= hi_point.residual.abs() {
        (lo_point.t_surface_c, lo_point.h_out)
    } else {
        (hi_point.t_surface_c, hi_point.h_out)
    };
    Err(ScalarSolveErrorWithContext {
        error: ScalarSolveError::IterationLimit,
        last_context: Some(last_context),
    })
}

/// Solves the live outdoor window exterior skin on a memo miss in the signed
/// cube-root coordinate `y = cbrt(T_s - T_ext)`, where the series balance
/// `y^3 * (1 + R * h_out(y)) - (T_z - T_ext) = 0` is strictly monotone and
/// needs no per-iteration cube root. Converges to a certified `<= 1e-13 K`
/// temperature bracket with DOE-2 convection at the live local wind and the
/// exact linearised glass longwave conductance.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn evaluate_live_window_skin(
    info: &super::config::ExteriorSurfaceInfo,
    prep: &mut PreparedExteriorSurface,
    window: &PreparedWindowSurface,
    t_ext: f64,
    wind_speed_m_s: f64,
    wind_dir_deg: f64,
    t_zone_c: f64,
) -> Result<(f64, f64), HaresError> {
    let forced_smooth_h = prep.live_forced_h(wind_speed_m_s, wind_dir_deg);
    let convection = prep.convection_base.with_forced_smooth_h(forced_smooth_h);
    let emissivity_sigma = window.emissivity_sigma;
    let r_in_plus_glass = window.r_in_plus_glass;
    let t_air_k = t_ext + CELSIUS_TO_KELVIN;
    let delta_t = t_zone_c - t_ext;
    if !delta_t.is_finite() || !t_ext.is_finite() {
        return Err(window_skin_solve_error(
            info.surface_id,
            "non-finite outdoor or zone temperature",
            t_ext,
            t_zone_c,
            wind_speed_m_s,
            wind_dir_deg,
            (f64::NAN, f64::NAN),
        ));
    }
    let t_air_k_sq = t_air_k * t_air_k;
    if delta_t == 0.0 {
        let h_conv = convection.h_at_delta_cuberoot(0.0);
        let h_rad = emissivity_sigma * (t_air_k_sq + t_air_k_sq) * (t_air_k + t_air_k);
        let h_out_live = (h_conv + h_rad).max(1.0);
        if !h_out_live.is_finite() {
            return Err(window_skin_solve_error(
                info.surface_id,
                "non-finite zero-difference film coefficient",
                t_ext,
                t_zone_c,
                wind_speed_m_s,
                wind_dir_deg,
                (t_ext, h_out_live),
            ));
        }
        return Ok((t_ext, h_out_live));
    }

    if r_in_plus_glass == 0.0 {
        // With no zone-side resistance the series balance fixes the skin at
        // the zone temperature exactly; solving for `cbrt(T_zone - T_ext)`
        // would only re-round the endpoint residual sign.
        let t_surface_k = t_zone_c + CELSIUS_TO_KELVIN;
        let h_conv = convection.h_at_delta_cuberoot(libm::cbrt(delta_t));
        let h_rad =
            emissivity_sigma * (t_surface_k * t_surface_k + t_air_k_sq) * (t_surface_k + t_air_k);
        let h_out_live = (h_conv + h_rad).max(1.0);
        if !h_out_live.is_finite() {
            return Err(window_skin_solve_error(
                info.surface_id,
                "non-finite zero-resistance film coefficient",
                t_ext,
                t_zone_c,
                wind_speed_m_s,
                wind_dir_deg,
                (t_zone_c, h_out_live),
            ));
        }
        return Ok((t_zone_c, h_out_live));
    }

    // `h_out >= 1` bounds the monotone root between `0` and
    // `cbrt(T_zone - T_ext)`.
    let y_bound = libm::cbrt(delta_t);
    if !y_bound.is_finite() {
        return Err(window_skin_solve_error(
            info.surface_id,
            "non-finite cube-root bracket",
            t_ext,
            t_zone_c,
            wind_speed_m_s,
            wind_dir_deg,
            (f64::NAN, f64::NAN),
        ));
    }
    let (y_lo, y_hi) = if delta_t > 0.0 {
        (0.0, y_bound)
    } else {
        (y_bound, 0.0)
    };
    let bracket_width_y = y_hi - y_lo;
    let max_slope = 3.0 * y_bound * y_bound;
    let x_tol_y = if max_slope > 0.0 && max_slope.is_finite() {
        (WINDOW_SKIN_TEMP_TOL_K / max_slope).min(bracket_width_y)
    } else {
        bracket_width_y
    }
    .max(f64::MIN_POSITIVE);
    let eval = LiveWindowSkinEval {
        t_ext,
        t_air_k,
        t_air_k_sq,
        delta_t,
        r_in_plus_glass,
        emissivity_sigma,
        convection,
    };
    // The bounded inputs and the `h_out >= 1` lower bound prove the bracket
    // endpoints have finite opposite signs, so deferring their evaluation
    // cannot skip the shared kernel's early zero, sign, or non-finite checks.
    let endpoint_inputs_bounded = t_ext.abs() <= WINDOW_SKIN_LAZY_ENDPOINT_LIMIT
        && t_zone_c.abs() <= WINDOW_SKIN_LAZY_ENDPOINT_LIMIT
        && (0.0..=WINDOW_SKIN_LAZY_ENDPOINT_LIMIT).contains(&r_in_plus_glass)
        && emissivity_sigma.abs() <= WINDOW_SKIN_LAZY_ENDPOINT_LIMIT
        && forced_smooth_h.abs() <= WINDOW_SKIN_LAZY_ENDPOINT_LIMIT
        && info.roughness_factor.abs() <= WINDOW_SKIN_LAZY_ENDPOINT_LIMIT;
    let lazy_endpoints = endpoint_inputs_bounded && {
        let y3_bound = y_bound * y_bound * y_bound;
        let bound = y3_bound * (1.0 + r_in_plus_glass) - delta_t;
        if delta_t > 0.0 {
            bound > 0.0
        } else {
            bound < 0.0
        }
    };
    // The canonical input-determined seed keeps checkpoint restore independent
    // of memo state.
    let solved = solve_live_window_skin(&eval, y_lo, y_hi, y_bound, x_tol_y, lazy_endpoints)
        .map_err(|err| {
            window_skin_solve_error(
                info.surface_id,
                &err.error.to_string(),
                t_ext,
                t_zone_c,
                wind_speed_m_s,
                wind_dir_deg,
                err.last_context.unwrap_or((f64::NAN, f64::NAN)),
            )
        })?;
    let (root, point) = solved;
    let (t_surface_c, h_out_live) = (point.t_surface_c, point.h_out);
    if root.is_finite() && t_surface_c.is_finite() && h_out_live.is_finite() {
        Ok((t_surface_c, h_out_live))
    } else {
        Err(window_skin_solve_error(
            info.surface_id,
            "non-finite solved skin state",
            t_ext,
            t_zone_c,
            wind_speed_m_s,
            wind_dir_deg,
            (t_surface_c, h_out_live),
        ))
    }
}

/// Resolved eliminated-skin point used by the per-surface pass: the cached
/// point on a hit, or the fresh solve on a miss, with the observe-gated
/// diagnostics the caller folds into its per-step maxima.
#[derive(Debug, Clone, Copy)]
struct EliminatedSkinPoint {
    root: f64,
    t_surface_c: f64,
    injected_w: f64,
    q_lw_w: f64,
    derivative: f64,
    #[cfg(feature = "observe")]
    iterations: u32,
    #[cfg(feature = "observe")]
    memo_hit: bool,
    #[cfg(feature = "observe")]
    used_full_bracket: bool,
    #[cfg(feature = "observe")]
    bracket_width_k: f64,
    #[cfg(feature = "observe")]
    residual: f64,
}

/// Per-step environment and solve-bracket scalars shared by every
/// eliminated-skin surface in one exterior longwave pass.
#[derive(Debug, Clone, Copy)]
struct SkinStepEnv {
    t_ext_c: f64,
    t_sky_valid: bool,
    t_air_k4: f64,
    t_sky_eff_k4: f64,
    wind_speed_m_s: f64,
    wind_dir_deg: f64,
    skin_y_lo: f64,
    skin_y_hi: f64,
    skin_x_tol_y: f64,
    skin_max_slope: f64,
}

/// Cold error constructor for an exterior-skin safeguarded-Newton failure;
/// kept out of line so `solve_eliminated_skin_miss` does not carry `format!`
/// argument formatting inside its hot code footprint.
#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn skin_solve_failed_error(
    surface_id: u32,
    err: hares_physics::scalar_solver::ScalarSolveError,
    t_node_c: f64,
    air_temp_c: f64,
    wind_speed_m_s: f64,
    wind_dir_deg: f64,
    t_surf_init: f64,
    solar_w: f64,
    rad_res_k_w: f64,
    area_m2: f64,
) -> HaresError {
    HaresError::Envelope(format!(
        "exterior skin {surface_id} safeguarded-Newton solve failed: {err} \
         (bracket [{SKIN_SOLVE_MIN_TEMP_C}, {SKIN_SOLVE_MAX_TEMP_C}] C, \
         x_tol={SKIN_SOLVE_X_TOL_K} K, max_iter={SKIN_SOLVE_MAX_ITER}, \
         t_node={t_node_c:.3} C, t_air={air_temp_c:.3} C, \
         wind_speed={wind_speed_m_s} m/s, wind_dir={wind_dir_deg} deg, \
         t_init={t_surf_init:.3} C, solar={solar_w:.3} W, \
         rad_res={rad_res_k_w:.6} K/W, area={area_m2:.3} m2)"
    ))
}

/// Solves one eliminated-skin surface from scratch when its cached point does
/// not match the current environment, then records the fresh cache entry.
/// Kept out of line so the per-surface cache-hit loop stays compact inside
/// `build_input_vector`; only the cache-miss path pays the call.
#[inline(never)]
fn solve_eliminated_skin_miss(
    info: &super::config::ExteriorSurfaceInfo,
    prep: &mut PreparedExteriorSurface,
    env_key: &SkinPointEnvKey,
    step: &SkinStepEnv,
    solar_w: f64,
    t_node_c: f64,
    warm_surface_temp_c: f64,
) -> Result<EliminatedSkinPoint, HaresError> {
    let e_factor = prep.e_factor;
    let air_temp_c = step.t_ext_c;
    // Incoming LWR (environment -> surface), independent of surface temp.
    let h_lwr_inj = if !step.t_sky_valid {
        e_factor * step.t_air_k4
    } else {
        e_factor * ((1.0 - prep.beta_f_sky) * step.t_air_k4 + prep.beta_f_sky * step.t_sky_eff_k4)
    };

    // Initial surface temperature estimate from linear interpolation.
    let t_surf_init = info.rad_frac * t_node_c + (1.0 - info.rad_frac) * air_temp_c;

    // Live DOE-2 convection recomputed at the solved skin temperature.
    // The elevated exterior-skin balance is
    //
    //   f(T_s) = T_s - t_surf_init
    //            - (Q_solar + Q_lwr(T_s) + DeltaQ_conv(T_s)) * rad_res
    //
    // with DeltaQ_conv(T_s) = (G_live(T_s) - G_base) * (T_air - T_s),
    // which corrects the static baseline film already in the A-matrix
    // without rebuilding any matrix. Solving in the signed cube-root
    // coordinate `y = cbrt(T_s - T_air)` keeps the same balance while
    // removing the per-iteration cube root from the hot loop.
    let rad_res_k_w = info.rad_res_k_w;
    let area_m2 = info.area_m2;
    let g_base = prep.baseline_conductance_w_k;
    let forced_smooth_h = prep.live_forced_h(step.wind_speed_m_s, step.wind_dir_deg);
    let convection = prep.convection_base.with_forced_smooth_h(forced_smooth_h);
    let delta_warm = warm_surface_temp_c - air_temp_c;
    let y_guess = if delta_warm == 0.0 {
        delta_warm
    } else {
        libm::cbrt(delta_warm)
    };
    let cached_guess_point = match &prep.memo {
        ExteriorSurfaceMemo::Skin(cached)
            if ((cached.env_key.air_temp_bits ^ env_key.air_temp_bits)
                | (cached.env_key.sky_temp_bits ^ env_key.sky_temp_bits)
                | (cached.env_key.solar_w_bits ^ env_key.solar_w_bits)
                | (cached.env_key.wind_speed_bits ^ env_key.wind_speed_bits)
                | (cached.env_key.wind_dir_bits ^ env_key.wind_dir_bits)
                | (cached.y.to_bits() ^ y_guess.to_bits()))
                == 0 =>
        {
            let residual = cached.t_surface_c - t_surf_init - cached.qd_total_w * rad_res_k_w;
            Some(SkinBalancePoint {
                residual,
                derivative: cached.derivative,
                q_lw_w: cached.q_lw_w,
                t_surface_c: cached.t_surface_c,
                qd_total_w: cached.qd_total_w,
            })
        }
        _ => None,
    };
    let balance = SkinBalance {
        h_lwr_inj,
        e_factor,
        solar_w,
        rad_frac: info.rad_frac,
        rad_res_k_w,
        area_m2,
        g_base,
        air_temp_c,
        t_surf_init,
        convection,
    };
    let outcome =
        solve_exterior_skin(&balance, step, y_guess, cached_guess_point).map_err(|err| {
            skin_solve_failed_error(
                info.surface_id,
                err,
                t_node_c,
                air_temp_c,
                step.wind_speed_m_s,
                step.wind_dir_deg,
                t_surf_init,
                solar_w,
                rad_res_k_w,
                area_m2,
            )
        })?;
    prep.memo = if outcome.point.derivative.is_finite() && outcome.point.derivative != 0.0 {
        ExteriorSurfaceMemo::Skin(SkinCachedPoint {
            env_key: *env_key,
            y: outcome.root,
            injected_w: outcome.injected_w,
            t_surface_c: outcome.point.t_surface_c,
            qd_total_w: outcome.point.qd_total_w,
            q_lw_w: outcome.point.q_lw_w,
            derivative: outcome.point.derivative,
            #[cfg(feature = "observe")]
            residual: outcome.residual,
            #[cfg(feature = "observe")]
            bracket_width_k: outcome.bracket_width_k,
        })
    } else {
        ExteriorSurfaceMemo::Empty
    };
    Ok(EliminatedSkinPoint {
        root: outcome.root,
        t_surface_c: outcome.t_surface_c,
        injected_w: outcome.injected_w,
        q_lw_w: outcome.q_lw_w,
        derivative: outcome.point.derivative,
        #[cfg(feature = "observe")]
        iterations: outcome.iterations,
        #[cfg(feature = "observe")]
        memo_hit: false,
        #[cfg(feature = "observe")]
        used_full_bracket: outcome.used_full_bracket,
        #[cfg(feature = "observe")]
        bracket_width_k: outcome.bracket_width_k,
        #[cfg(feature = "observe")]
        residual: outcome.residual,
    })
}

impl ThermalSolver {
    /// Exact steady-state exterior injection for one configured surface at a
    /// given RC node temperature, with its analytic derivative with respect to
    /// that node temperature [W/K].
    ///
    /// For `rad_frac > 0` this solves the skin balance to tight tolerance and
    /// returns the `rad_frac` share of net solar, longwave, and live
    /// convection; for `rad_frac <= 0` it returns the exact nonlinear
    /// longwave flux plus the live-convection delta at the node. Windows are
    /// handled by their U-factor branch and return no state-dependent
    /// injection; synthetic sizing runs with `T_sky = T_air` and zero wind.
    pub(super) fn steady_state_exterior_injection(
        &self,
        surface_index: usize,
        t_node_c: f64,
        t_ext_c: f64,
        solar_irradiance: &[SurfaceIrradiance],
    ) -> Result<SteadyStateExteriorInjection, HaresError> {
        let info = &self.config.exterior_surfaces[surface_index];
        let prep = &self.prepared_exterior_surfaces[surface_index];
        if info.boundary_category == Some(super::config::BoundaryCategory::Window) {
            return Ok(SteadyStateExteriorInjection::default());
        }
        if !t_ext_c.is_finite() || !t_node_c.is_finite() {
            return Err(HaresError::Envelope(format!(
                "exterior surface {}: non-finite steady-state temperature (node={t_node_c}, outdoor={t_ext_c})",
                info.surface_id
            )));
        }
        if t_ext_c <= -CELSIUS_TO_KELVIN {
            return Err(HaresError::Envelope(format!(
                "exterior surface {}: steady-state outdoor temperature {t_ext_c} C is at or below absolute zero",
                info.surface_id
            )));
        }
        if info.area_m2 <= 0.0 {
            return Ok(SteadyStateExteriorInjection::default());
        }
        let surface = ExteriorSurface {
            area_m2: info.area_m2,
            emissivity: info.emissivity,
            sky_view_factor: prep.f_sky,
            beta: prep.beta,
        };
        if info.rad_frac <= 0.0 {
            let q_lw_w = exterior_longwave_w(&surface, t_ext_c, t_ext_c, t_node_c);
            let t_k = t_node_c + CELSIUS_TO_KELVIN;
            let dq_lw_dt = -4.0 * prep.e_factor * (t_k * t_k * t_k);
            let (delta_q_conv_w, d_delta_q_conv_dt) =
                steady_convection_evaluation(info, prep, t_ext_c, t_node_c)?;
            return Ok(SteadyStateExteriorInjection {
                injection_w: q_lw_w + delta_q_conv_w,
                derivative_w_k: dq_lw_dt + d_delta_q_conv_dt,
            });
        }
        let solar_w = prep
            .irr_slot()
            .and_then(|slot| solar_irradiance.get(slot))
            .map(|irr| {
                prep.solar_abs_area_m2 * (irr.direct_w_m2 + irr.diffuse_w_m2 + irr.reflected_w_m2)
            })
            .unwrap_or(0.0);
        let t_surf_init = info.rad_frac * t_node_c + (1.0 - info.rad_frac) * t_ext_c;
        if t_surf_init <= -CELSIUS_TO_KELVIN {
            return Err(HaresError::Envelope(format!(
                "exterior skin {}: steady-state initial temperature {t_surf_init:.3} C is at or below absolute zero",
                info.surface_id
            )));
        }
        let t_k = t_surf_init + CELSIUS_TO_KELVIN;
        let mut qd_prime = -4.0 * prep.e_factor * (t_k * t_k * t_k);
        if info.rad_res_k_w == 0.0 {
            let q_lw_w = exterior_longwave_w(&surface, t_ext_c, t_ext_c, t_surf_init);
            let (delta_q_conv_w, d_delta_q_conv_dt) =
                steady_convection_evaluation(info, prep, t_ext_c, t_surf_init)?;
            qd_prime += d_delta_q_conv_dt;
            return Ok(SteadyStateExteriorInjection {
                injection_w: (solar_w + q_lw_w + delta_q_conv_w) * info.rad_frac,
                derivative_w_k: qd_prime * info.rad_frac * info.rad_frac,
            });
        }
        let t_air_k4 = fourth_power(t_ext_c + CELSIUS_TO_KELVIN);
        let h_lwr_inj =
            prep.e_factor * ((1.0 - prep.beta_f_sky) * t_air_k4 + prep.beta_f_sky * t_air_k4);
        let forced_smooth_h = doe2_live_forced_h_for_surface(
            prep.is_horizontal,
            prep.azimuth_deg,
            0.0,
            0.0,
            prep.local_wind_factor,
        );
        let balance = SkinBalance {
            h_lwr_inj,
            e_factor: prep.e_factor,
            solar_w,
            rad_frac: info.rad_frac,
            rad_res_k_w: info.rad_res_k_w,
            area_m2: info.area_m2,
            g_base: prep.baseline_conductance_w_k,
            air_temp_c: t_ext_c,
            t_surf_init,
            convection: prep.convection_base.with_forced_smooth_h(forced_smooth_h),
        };
        let skin_y_lo = libm::cbrt(SKIN_SOLVE_MIN_TEMP_C - t_ext_c);
        let skin_y_hi = libm::cbrt(SKIN_SOLVE_MAX_TEMP_C - t_ext_c);
        let skin_max_abs_y = skin_y_lo.abs().max(skin_y_hi.abs());
        let skin_max_slope = 3.0 * skin_max_abs_y * skin_max_abs_y;
        let step = SkinStepEnv {
            t_ext_c,
            t_sky_valid: true,
            t_air_k4,
            t_sky_eff_k4: t_air_k4,
            wind_speed_m_s: 0.0,
            wind_dir_deg: 0.0,
            skin_y_lo,
            skin_y_hi,
            skin_x_tol_y: SKIN_SOLVE_X_TOL_K / (2.0 * skin_max_slope),
            skin_max_slope,
        };
        let delta_warm = t_surf_init - t_ext_c;
        let y_guess = if delta_warm == 0.0 {
            0.0
        } else {
            libm::cbrt(delta_warm)
        };
        let outcome = solve_exterior_skin(&balance, &step, y_guess, None).map_err(|err| {
            skin_solve_failed_error(
                info.surface_id,
                err,
                t_node_c,
                t_ext_c,
                0.0,
                0.0,
                t_surf_init,
                solar_w,
                info.rad_res_k_w,
                info.area_m2,
            )
        })?;
        let (_, d_delta_q_conv_dt) =
            steady_convection_evaluation(info, prep, t_ext_c, outcome.t_surface_c)?;
        let t_skin_k = outcome.t_surface_c + CELSIUS_TO_KELVIN;
        if t_skin_k <= 0.0 {
            return Err(HaresError::Envelope(format!(
                "exterior skin {}: steady-state skin temperature below absolute zero",
                info.surface_id
            )));
        }
        qd_prime = -4.0 * prep.e_factor * (t_skin_k * t_skin_k * t_skin_k) + d_delta_q_conv_dt;
        let d_balance_dt_surface = 1.0 - qd_prime * info.rad_res_k_w;
        let derivative_w_k =
            if d_balance_dt_surface.is_finite() && d_balance_dt_surface.abs() > f64::EPSILON {
                qd_prime * info.rad_frac * info.rad_frac / d_balance_dt_surface
            } else {
                0.0
            };
        Ok(SteadyStateExteriorInjection {
            injection_w: outcome.injected_w,
            derivative_w_k,
        })
    }

    /// Recomputes the signed cube-root bracket endpoints for `[-100, 200] C`
    /// when `outdoor_temp_c` changes. Outlined so the cold `libm::cbrt` calls
    /// stay off the hot exterior-surface pass's instruction footprint.
    #[cold]
    #[inline(never)]
    fn refresh_skin_bracket(&mut self, t_ext: f64, air_temp_bits: u64) {
        let skin_y_lo = libm::cbrt(SKIN_SOLVE_MIN_TEMP_C - t_ext);
        let skin_y_hi = libm::cbrt(SKIN_SOLVE_MAX_TEMP_C - t_ext);
        let skin_max_abs_y = skin_y_lo.abs().max(skin_y_hi.abs());
        let skin_max_slope = 3.0 * skin_max_abs_y * skin_max_abs_y;
        self.skin_bracket_air_bits = air_temp_bits;
        self.skin_y_lo = skin_y_lo;
        self.skin_y_hi = skin_y_hi;
        self.skin_max_slope = skin_max_slope;
        self.skin_x_tol_y = SKIN_SOLVE_X_TOL_K / (2.0 * skin_max_slope);
    }

    /// Exterior longwave radiation and live convection solver.
    ///
    /// For each exterior surface, solves the true exterior surface temperature
    /// against the RC node temperature, absorbed solar, longwave exchange, and
    /// live DOE-2 exterior convection, then injects the fraction of the net
    /// flux that reaches the RC node. Eliminated-skin opaque surfaces close
    /// the balance with the allocation-free safeguarded-Newton kernel; direct
    /// node surfaces inject the live convection delta explicitly and route
    /// linearised longwave exchange through the semi-implicit coupling.
    ///
    /// `rad_res_k_w` is the exact parallel (Thévenin) form, not OCHRE's bare
    /// film; see docs/alignment/DIVERGENCES.md.
    #[inline(never)]
    pub(super) fn apply_exterior_longwave_inputs_iterative(
        &mut self,
        u: &mut DVector<f64>,
        env: &EnvironmentState,
    ) -> std::result::Result<(), HaresError> {
        self.apply_exterior_longwave_forcing_with_wind::<false>(
            u,
            env.weather.outdoor_temp_c,
            env.weather.sky_temp_c,
            &env.weather.solar_irradiance,
            env.weather.wind_speed_m_s,
            env.weather.wind_dir_deg,
        )
    }

    /// Exterior longwave forcing with explicit boundary weather: the shared
    /// mechanism behind runtime stepping and synthetic design-day sizing.
    /// A missing sky temperature collapses onto air temperature through the
    /// same `t_sky_valid` branch the runtime environment uses. Synthetic
    /// design-day weather carries zero wind.
    pub(super) fn apply_exterior_longwave_forcing(
        &mut self,
        u: &mut DVector<f64>,
        t_ext: f64,
        t_sky_raw: f64,
        solar_irradiance: &[SurfaceIrradiance],
    ) -> std::result::Result<(), HaresError> {
        self.apply_exterior_longwave_forcing_with_wind::<true>(
            u,
            t_ext,
            t_sky_raw,
            solar_irradiance,
            0.0,
            0.0,
        )
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn apply_exterior_longwave_forcing_with_wind<const DESIGN_DAY: bool>(
        &mut self,
        u: &mut DVector<f64>,
        t_ext: f64,
        t_sky_raw: f64,
        solar_irradiance: &[SurfaceIrradiance],
        wind_speed_m_s: f64,
        wind_dir_deg: f64,
    ) -> std::result::Result<(), HaresError> {
        let t_sky_valid = !t_sky_raw.is_nan();

        // Hoisted per-step constants (env-derived, surface-independent).
        // When T_sky is invalid the effective sky temperature is T_air, which
        // collapses the sky term onto the air term in every branch below.
        let t_air_k4 = fourth_power(t_ext + CELSIUS_TO_KELVIN);
        let t_sky_eff_k4 = if t_sky_valid {
            fourth_power(t_sky_raw + CELSIUS_TO_KELVIN)
        } else {
            t_air_k4
        };

        self.window_exterior_lwr_w = 0.0;
        self.opaque_exterior_lwr_w = 0.0;
        self.opaque_exterior_solar_w = 0.0;
        self.lwr_coupling_buf.clear();
        self.window_live_delta_ua_buf.clear();
        self.skin_damping_buf.clear();
        if self.prepared_window_surfaces.len() != self.config.exterior_surfaces.len() {
            return Err(prepared_window_sidecar_length_error(
                self.config.exterior_surfaces.len(),
                self.prepared_window_surfaces.len(),
            ));
        }
        if self.config.exterior_surfaces.is_empty() {
            #[cfg(feature = "observe")]
            {
                self.skin_solver_iterations = 0;
                self.skin_solver_memo_hits = 0;
                self.skin_solver_full_bracket_fallbacks = 0;
                self.max_skin_bracket_k = 0.0;
                self.max_skin_residual_k = 0.0;
            }
            return Ok(());
        }
        let wind_valid = wind_speed_m_s.is_finite() && wind_dir_deg.is_finite();
        let wind_speed_bits = wind_speed_m_s.to_bits();
        let wind_dir_bits = wind_dir_deg.to_bits();
        let air_temp_bits = t_ext.to_bits();
        let sky_temp_bits = t_sky_raw.to_bits();
        // Skin temperatures solve in the signed cube-root coordinate
        // `y = cbrt(T_s - T_air)`, where the TARP natural term is linear in
        // `|y|` and no cube root is needed inside the Newton loop. The two
        // bracket cube roots depend only on the outdoor air temperature and
        // are memoized on its exact bits for the whole solver lifetime.
        if self.skin_bracket_air_bits != air_temp_bits {
            self.refresh_skin_bracket(t_ext, air_temp_bits);
        }
        #[cfg(feature = "observe")]
        {
            // Per-step solver diagnostics describe THIS step's skin solves.
            self.skin_solver_iterations = 0;
            self.skin_solver_memo_hits = 0;
            self.skin_solver_full_bracket_fallbacks = 0;
            self.max_skin_bracket_k = 0.0;
            self.max_skin_residual_k = 0.0;
        }

        let skin_step_env = SkinStepEnv {
            t_ext_c: t_ext,
            t_sky_valid,
            t_air_k4,
            t_sky_eff_k4,
            wind_speed_m_s,
            wind_dir_deg,
            skin_y_lo: self.skin_y_lo,
            skin_y_hi: self.skin_y_hi,
            skin_x_tol_y: self.skin_x_tol_y,
            skin_max_slope: self.skin_max_slope,
        };

        for i in 0..self.config.exterior_surfaces.len() {
            let info = &self.config.exterior_surfaces[i];
            if info.input_index >= u.len() || info.state_index >= self.x.len() {
                continue;
            }
            let prep = &mut self.prepared_exterior_surfaces[i];

            if !wind_valid {
                return Err(non_finite_wind_error(
                    info.rad_frac,
                    info.surface_id,
                    wind_speed_m_s,
                    wind_dir_deg,
                ));
            }

            // -- Window branch: live exterior skin and sky-temperature correction --
            //
            // The boundary A-matrix carries the site-average combined exterior
            // film r_film_ext. Per step the exterior glass temperature and live
            // combined film are solved from the series balance between the
            // zone-side resistance (interior film plus glass) and the outdoor
            // convection plus linearised longwave film, and the conductance
            // residual (U_live - U_base) * A enters the full-column Woodbury
            // coupling on the window's zone column. The sky-temperature
            // correction is scaled by the live U / h_out so the T^4 exchange
            // stays consistent with the solved film:
            //
            //   dQ = (U_live / h_out_live) * eps*sigma*beta*F_sky*(T_sky^4 - T_air^4) * A
            //
            // Walton (1983) tilted-sky model; EnergyPlus Eng. Ref. "External
            // Longwave Radiation"; ASHRAE HoF 2021 Ch. 15 Table 1 (h_out
            // fallback = 34 W/(m²·K)).
            if info.boundary_category == Some(super::config::BoundaryCategory::Window) {
                let Some(window) = self.prepared_window_surfaces[i] else {
                    #[cfg(any(debug_assertions, feature = "observe_detailed"))]
                    self.ext_surface_diag_buf
                        .push(super::config::ExtSurfaceDiag {
                            surface_id: info.surface_id,
                            category: info.boundary_category,
                            solar_absorbed_w: 0.0,
                            lwr_gain_w: 0.0,
                            surface_temp_c: t_ext,
                            injected_w: 0.0,
                            h_out_computed_w_m2_k: info.h_out_w_m2_k,
                            h_out_effective_w_m2_k: 0.0,
                            h_out_fallback_triggered: false,
                        });
                    continue;
                };

                #[cfg_attr(
                    not(any(debug_assertions, feature = "observe_detailed")),
                    expect(unused_variables, reason = "read only by the diagnostics capture")
                )]
                let h_out_fallback_triggered = window.h_out_fallback_triggered;

                #[cfg_attr(
                    not(any(debug_assertions, feature = "observe_detailed")),
                    expect(unused_variables, reason = "read only by the diagnostics capture")
                )]
                let (t_surface_c, h_out_live, delta_ua, u_live_over_h_out) = if DESIGN_DAY {
                    (
                        t_ext,
                        window.h_out_base,
                        0.0,
                        window.u_base / window.h_out_base,
                    )
                } else {
                    let t_zone_c = self.x[info.state_index];
                    let t_zone_bits = t_zone_c.to_bits();
                    match prep.memo {
                        ExteriorSurfaceMemo::Window {
                            air_temp_bits: cached_air,
                            wind_speed_bits: cached_ws,
                            wind_dir_bits: cached_wd,
                            t_zone_bits: cached_zone,
                            t_surface_c,
                            h_out_live_w_m2_k,
                            delta_ua_w_k,
                            u_live_over_h_out,
                        } if ((cached_air ^ air_temp_bits)
                            | (cached_ws ^ wind_speed_bits)
                            | (cached_wd ^ wind_dir_bits)
                            | (cached_zone ^ t_zone_bits))
                            == 0 =>
                        {
                            (
                                t_surface_c,
                                h_out_live_w_m2_k,
                                delta_ua_w_k,
                                u_live_over_h_out,
                            )
                        }
                        _ => {
                            let (t_surface_c, h_out_live) = evaluate_live_window_skin(
                                info,
                                prep,
                                &window,
                                t_ext,
                                wind_speed_m_s,
                                wind_dir_deg,
                                t_zone_c,
                            )?;
                            let u_live = 1.0 / (window.r_in_plus_glass + 1.0 / h_out_live);
                            let delta_ua = (u_live - window.u_base) * info.area_m2;
                            let u_live_over_h_out = u_live / h_out_live;
                            prep.memo = ExteriorSurfaceMemo::Window {
                                air_temp_bits,
                                wind_speed_bits,
                                wind_dir_bits,
                                t_zone_bits,
                                t_surface_c,
                                h_out_live_w_m2_k: h_out_live,
                                delta_ua_w_k: delta_ua,
                                u_live_over_h_out,
                            };
                            (t_surface_c, h_out_live, delta_ua, u_live_over_h_out)
                        }
                    }
                };

                if !DESIGN_DAY && delta_ua.abs() >= 1e-15 {
                    self.lwr_coupling_buf.push((
                        info.state_index,
                        info.input_index,
                        delta_ua,
                        t_ext,
                    ));
                    self.window_live_delta_ua_buf.push((
                        info.surface_id,
                        info.state_index,
                        delta_ua,
                    ));
                }

                let delta_q_w_m2 = prep.window_sky_coeff * (t_sky_eff_k4 - t_air_k4);
                let delta_q_w = u_live_over_h_out * delta_q_w_m2 * info.area_m2;

                if prep.window_zone_input_idx != u32::MAX {
                    let idx = prep.window_zone_input_idx as usize;
                    if idx < u.len() {
                        u[idx] += delta_q_w;
                    }
                }

                self.window_exterior_lwr_w += delta_q_w;

                #[cfg(any(debug_assertions, feature = "observe_detailed"))]
                self.ext_surface_diag_buf
                    .push(super::config::ExtSurfaceDiag {
                        surface_id: info.surface_id,
                        category: info.boundary_category,
                        solar_absorbed_w: 0.0,
                        lwr_gain_w: delta_q_w,
                        surface_temp_c: t_surface_c,
                        injected_w: delta_q_w,
                        h_out_computed_w_m2_k: info.h_out_w_m2_k,
                        h_out_effective_w_m2_k: h_out_live,
                        h_out_fallback_triggered,
                    });
                continue;
            }

            // ── Simple (non-iterative) branch: rad_frac == 0 ────────────────
            //
            // These surfaces have no separate RC node for the exterior film
            // resistance. The A-matrix uses convection-only film (TARP/DOE-2,
            // no h_rad — see film_coefficients.rs test
            // `exterior_film_resistance_is_convection_only_no_h_rad`).
            //
            // The full T⁴ LWR flux is linearised around the current surface
            // temperature and split into:
            // - **Forcing** `h_rad · T_eff` (sky/air temperature, external) ->
            //   handled through the coupling driving temperature.
            // - **Conductance** `h_rad · T_surf` (state-dependent) ->
            //   handled through the full-column Woodbury coupling.
            //
            // This makes the scheme unconditionally stable regardless of
            // timestep, matching EnergyPlus's linearised `HRad` approach
            // (ConvectionCoefficients.cc:661-678; HeatBalanceSurfaceManager
            // .cc:9575-9592) and the concept of OCHRE's `linearize_ext_
            // radiation` mode (Envelope.py:242-249), but applied per-timestep
            // through the coupling mechanism rather than baked into the
            // A-matrix at construction time.
            //
            // Linearisation derivation:
            //   q_lw = h_lwr_inj − ε·σ·A·T_surf⁴
            //   h_rad = 4·ε·σ·A·T_surf³          [W/K]
            //   T_eff = (h_lwr_inj + 3·ε·σ·A·T_surf⁴) / h_rad   [K]
            //   q_lw ≈ h_rad · (T_eff − T_surf)
            //
            // References:
            // - Walton, G. N. 1983. TARP Reference Manual, NBSSIR 83-2655.
            // - EnergyPlus Engineering Reference: "External Longwave Radiation".
            // - ASHRAE HoF 2021 Ch.4 §4.2 (linearised radiation coefficient).
            if info.rad_frac <= 0.0 {
                let t_node_c = self.x[info.state_index];
                if !t_node_c.is_finite() || info.area_m2 <= 0.0 {
                    #[cfg(any(debug_assertions, feature = "observe_detailed"))]
                    self.ext_surface_diag_buf
                        .push(super::config::ExtSurfaceDiag {
                            surface_id: info.surface_id,
                            category: info.boundary_category,
                            solar_absorbed_w: 0.0,
                            lwr_gain_w: 0.0,
                            surface_temp_c: t_node_c,
                            injected_w: 0.0,
                            h_out_computed_w_m2_k: info.h_out_w_m2_k,
                            h_out_effective_w_m2_k: info.h_out_w_m2_k,
                            h_out_fallback_triggered: false,
                        });
                    continue;
                }

                // Full T⁴ diagnostic, linearised radiative coupling, and live
                // DOE-2 convection delta against the static baseline baked
                // into the RC network. Exact-bit reuse on the five determining
                // inputs avoids repeating `exterior_longwave_w`, the radiative
                // division, and `libm::cbrt` across identical prepare/step or
                // steady-state evaluations while preserving bit identity.
                let t_node_bits = t_node_c.to_bits();
                let (q_lw_full, h_rad, t_eff_c, delta_q_conv_w) = match prep.memo {
                    ExteriorSurfaceMemo::DirectNode {
                        air_temp_bits: cached_air,
                        sky_temp_bits: cached_sky,
                        wind_speed_bits: cached_ws,
                        wind_dir_bits: cached_wd,
                        t_node_bits: cached_node,
                        q_lw_full,
                        h_rad,
                        t_eff_c,
                        delta_q_conv_w,
                    } if ((cached_air ^ air_temp_bits)
                        | (cached_sky ^ sky_temp_bits)
                        | (cached_ws ^ wind_speed_bits)
                        | (cached_wd ^ wind_dir_bits)
                        | (cached_node ^ t_node_bits))
                        == 0 =>
                    {
                        (q_lw_full, h_rad, t_eff_c, delta_q_conv_w)
                    }
                    _ => {
                        let (q_lw_full, h_rad, t_eff_c, delta_q_conv_w) =
                            evaluate_direct_node_miss(
                                info,
                                prep,
                                t_sky_raw,
                                t_ext,
                                t_air_k4,
                                t_sky_eff_k4,
                                wind_speed_m_s,
                                wind_dir_deg,
                                t_node_c,
                            )?;
                        prep.memo = ExteriorSurfaceMemo::DirectNode {
                            air_temp_bits,
                            sky_temp_bits,
                            wind_speed_bits,
                            wind_dir_bits,
                            t_node_bits,
                            q_lw_full,
                            h_rad,
                            t_eff_c,
                            delta_q_conv_w,
                        };
                        (q_lw_full, h_rad, t_eff_c, delta_q_conv_w)
                    }
                };
                u[info.input_index] += delta_q_conv_w;

                // Push coupling data for build_coupling. The full-column
                // Woodbury operator applies this state-index conductance on
                // the surface input column and carries T_eff as its driving
                // temperature; in the single-state scalar case it reduces to
                // x_next = (rhs + h_rad·T_eff·b) / (1 + h_rad·b).
                self.lwr_coupling_buf
                    .push((info.state_index, info.input_index, h_rad, t_eff_c));

                // Track total opaque LWR for diagnostics. This flux is NOT
                // in `u` (it goes through the coupling mechanism), so the
                // `u.iter().sum()` delta cannot capture it.
                self.opaque_exterior_lwr_w += q_lw_full;

                #[cfg(any(debug_assertions, feature = "observe_detailed"))]
                self.ext_surface_diag_buf
                    .push(super::config::ExtSurfaceDiag {
                        surface_id: info.surface_id,
                        category: info.boundary_category,
                        solar_absorbed_w: 0.0,
                        lwr_gain_w: q_lw_full,
                        surface_temp_c: t_node_c,
                        injected_w: h_rad * (t_eff_c - t_node_c) + delta_q_conv_w,
                        h_out_computed_w_m2_k: info.h_out_w_m2_k,
                        h_out_effective_w_m2_k: info.h_out_w_m2_k,
                        h_out_fallback_triggered: false,
                    });
                continue;
            }

            // ── Eliminated-skin branch: rad_frac > 0 ────────────────────────
            //
            // Closes the exterior skin temperature against the live solar,
            // T⁴ longwave, and dynamic DOE-2 convection balance, then injects
            // the fraction of the net flux that reaches the RC node. `rad_res`
            // is the exact parallel form, deliberately divergent from OCHRE's
            // bare film (docs/alignment/DIVERGENCES.md).
            let t_node_c = self.x[info.state_index];

            if !t_node_c.is_finite() {
                continue;
            }

            // Per-surface solar gain [W] for the iteration (no allocation).
            // Indexed through the surface's pre-resolved slot: no per-surface
            // rescan of the irradiance vec and no `HashMap` lookup.
            let solar_w = prep
                .irr_slot()
                .and_then(|slot| solar_irradiance.get(slot))
                .map(|irr| {
                    prep.solar_abs_area_m2
                        * (irr.direct_w_m2 + irr.diffuse_w_m2 + irr.reflected_w_m2)
                })
                .unwrap_or(0.0);
            let warm_surface_temp_c = self.exterior_surface_temps[i];
            let point = if DESIGN_DAY {
                solve_eliminated_skin_miss_design_day(
                    info,
                    prep,
                    &skin_step_env,
                    solar_w,
                    t_node_c,
                    warm_surface_temp_c,
                )?
            } else {
                let env_key = SkinPointEnvKey {
                    air_temp_bits,
                    sky_temp_bits,
                    solar_w_bits: solar_w.to_bits(),
                    wind_speed_bits,
                    wind_dir_bits,
                    t_node_bits: t_node_c.to_bits(),
                    warm_temp_bits: warm_surface_temp_c.to_bits(),
                };
                match &prep.memo {
                    ExteriorSurfaceMemo::Skin(cached) if cached.env_key.matches(&env_key) => {
                        EliminatedSkinPoint {
                            root: cached.y,
                            t_surface_c: cached.t_surface_c,
                            injected_w: cached.injected_w,
                            q_lw_w: cached.q_lw_w,
                            derivative: cached.derivative,
                            #[cfg(feature = "observe")]
                            iterations: 0,
                            #[cfg(feature = "observe")]
                            memo_hit: true,
                            #[cfg(feature = "observe")]
                            used_full_bracket: false,
                            #[cfg(feature = "observe")]
                            bracket_width_k: cached.bracket_width_k,
                            #[cfg(feature = "observe")]
                            residual: cached.residual,
                        }
                    }
                    _ => solve_eliminated_skin_miss(
                        info,
                        prep,
                        &env_key,
                        &skin_step_env,
                        solar_w,
                        t_node_c,
                        warm_surface_temp_c,
                    )?,
                }
            };

            self.exterior_surface_temps[i] = point.t_surface_c;
            u[info.input_index] += point.injected_w;

            // Queue positive eliminated-skin damping candidates only for
            // surfaces that can exceed the 0.15 feedback-gain threshold on at
            // least one configured model variant. `build_coupling` applies the
            // exact 0.15 test against the active flow model's `B_eff`.
            if prep.can_damp_skin {
                let skin_damping = skin_flux_damping(
                    point.root,
                    point.derivative,
                    info.rad_frac,
                    info.rad_res_k_w,
                );
                if skin_damping > 0.0 {
                    self.skin_damping_buf.push((
                        info.state_index,
                        info.input_index,
                        skin_damping,
                        t_node_c,
                    ));
                }
            }

            #[cfg(feature = "observe")]
            {
                self.skin_solver_iterations = self
                    .skin_solver_iterations
                    .saturating_add(u64::from(point.iterations));
                if point.memo_hit {
                    self.skin_solver_memo_hits = self.skin_solver_memo_hits.saturating_add(1);
                }
                if point.used_full_bracket {
                    self.skin_solver_full_bracket_fallbacks =
                        self.skin_solver_full_bracket_fallbacks.saturating_add(1);
                }
                if point.bracket_width_k > self.max_skin_bracket_k {
                    self.max_skin_bracket_k = point.bracket_width_k;
                }
                let residual_k = point.residual.abs();
                if residual_k > self.max_skin_residual_k {
                    self.max_skin_residual_k = residual_k;
                }
            }

            // Diagnostic split at skin-level semantics (OCHRE "Ext. Solar
            // Gain" / "Ext. LWR Gain"): the absorbed solar and the net LWR
            // at the skin, not the rad_frac-scaled injected share.
            self.opaque_exterior_solar_w += solar_w;
            self.opaque_exterior_lwr_w += point.q_lw_w;

            #[cfg(any(debug_assertions, feature = "observe_detailed"))]
            self.ext_surface_diag_buf
                .push(super::config::ExtSurfaceDiag {
                    surface_id: info.surface_id,
                    category: info.boundary_category,
                    solar_absorbed_w: solar_w,
                    lwr_gain_w: point.q_lw_w,
                    surface_temp_c: point.t_surface_c,
                    injected_w: point.injected_w,
                    h_out_computed_w_m2_k: 0.0,
                    h_out_effective_w_m2_k: 0.0,
                    h_out_fallback_triggered: false,
                });
        }
        Ok(())
    }

    /// Interior longwave radiation exchange.
    ///
    /// Uses ScriptF grey interchange (Gebhart factors) when pre-computed at init,
    /// falling back to linearized h_r approximation otherwise. The ScriptF path
    /// computes exact T⁴ radiation with all inter-reflections accounted for.
    ///
    /// Returns per-zone net interior LWR heat gains [W] for diagnostics output.
    pub(super) fn apply_interior_longwave_inputs(
        &mut self,
        u: &mut DVector<f64>,
        env: &EnvironmentState,
    ) -> Result<(), HaresError> {
        self.lwr_by_zone_buf.clear();
        // The Kusuda registry is refreshed once per build by
        // `apply_outdoor_inputs`; refresh here too so a direct caller (a test,
        // the debug breakdown path) reads current temperatures. The weather
        // check makes a repeat refresh a no-op.
        self.ground_temp_cache.refresh(env);
        for (zone_idx, zone_cfg) in self.config.interior_lwr_zones.iter().enumerate() {
            if zone_cfg.surfaces.len() < 2 {
                continue;
            }
            let t_zone_c = env
                .zones
                .iter()
                .find(|z| z.id == zone_cfg.zone_id)
                .map(|z| z.temperature_c)
                .expect(
                    "interior LWR zone must be present in env.zones — \
                         validated at ThermalSolver construction",
                );

            // Emit zone temperature change telemetry to make the LWR lag observable.
            // t_zone_c is the prior-step committed value from env.zones, which lags
            // the current-step zone temperature by one full timestep. The ScriptF
            // (primary) path does not use t_zone_c, so the lag only affects the
            // linearised fallback path at sub-watt magnitude. The bookkeeping is
            // gated behind DEBUG so a production step pays nothing for telemetry
            // no subscriber consumes.
            if tracing::enabled!(tracing::Level::DEBUG) {
                if let Some(&prev) = self.prev_zone_temps_c.get(&zone_cfg.zone_id) {
                    let delta = (t_zone_c - prev).abs();
                    if delta > 1e-6 {
                        tracing::debug!(
                            zone_id = ?zone_cfg.zone_id,
                            t_zone_c = t_zone_c,
                            prev_t_zone_c = prev,
                            delta_c = t_zone_c - prev,
                            "interior LWR: using prior-step committed zone temperature (lag observable)"
                        );
                    }
                }
                self.prev_zone_temps_c.insert(zone_cfg.zone_id, t_zone_c);
            }

            tracing::trace!(
                zone_id = ?zone_cfg.zone_id,
                n_surfaces = zone_cfg.surfaces.len(),
                t_zone_c = t_zone_c,
                "interior LWR: starting calculation"
            );

            // Reuse pre-allocated buffers for iterative interior surface temperatures.
            // Borrow the ground caches as disjoint fields so the interior LWR
            // loop can resolve ground-driven surfaces while holding `buf`.
            let ground_cache = &self.ground_temp_cache;
            let ground_system = &mut self.ground_system;
            let state_x = &self.x;
            let buf = &mut self.interior_surf_temps_buf;
            let base_buf = &mut self.interior_surf_base_buf;
            let prev_buf = &mut self.interior_surf_prev_buf;
            buf.clear();
            base_buf.clear();
            prev_buf.clear();
            for s in &zone_cfg.surfaces {
                let t_node = if let Some(dt) = s.driving_temp {
                    // Window/fallback boundary: use environmental driving temp
                    // instead of state vector node.
                    match dt {
                        super::config::DrivingTemp::Outdoor => env.weather.outdoor_temp_c,
                        super::config::DrivingTemp::Zone(driving_zone) => env
                            .zones
                            .iter()
                            .find(|zone| zone.id == driving_zone)
                            .map(|zone| zone.temperature_c)
                            .expect(
                                "interior LWR driving zone must be present in env.zones; \
                                 validated at ThermalSolver construction",
                            ),
                        super::config::DrivingTemp::Ground(driver) => match driver {
                            crate::boundary_rc::GroundDriver::LegacyKusuda { depth_m } => {
                                ground_cache.temp_at(depth_m)
                            }
                            crate::boundary_rc::GroundDriver::KivaInterface { domain, face } => {
                                ground_system
                                    .coupled_interface_temperature(domain, face, state_x, u)
                                    .map_err(|err| {
                                        HaresError::Envelope(format!(
                                            "interior LWR zone {:?} Kiva ground interface at \
                                             domain {domain} face {face:?}: {err}",
                                            zone_cfg.zone_id
                                        ))
                                    })?
                            }
                        },
                    }
                } else if s.state_index < self.x.len() {
                    self.x[s.state_index]
                } else {
                    t_zone_c
                };
                let t_surf = s.radiation_frac * t_node + (1.0 - s.radiation_frac) * t_zone_c;
                buf.push(t_surf);
            }
            base_buf.extend_from_slice(buf);
            if let Some(saved) = self.interior_surface_temps.get(zone_idx)
                && saved.len() == buf.len()
            {
                buf.copy_from_slice(saved);
            }
            if let Some(saved_prev) = self.interior_surface_prev_temps.get(zone_idx)
                && saved_prev.len() == buf.len()
            {
                prev_buf.extend_from_slice(saved_prev);
            } else {
                prev_buf.extend_from_slice(buf);
            }
            let t_surf_min = base_buf.iter().copied().fold(f64::INFINITY, f64::min);
            let t_surf_max = base_buf.iter().copied().fold(f64::NEG_INFINITY, f64::max);

            // Build the InteriorSurface list once outside the convergence loop
            // when ScriptF factors are not available (surface geometry does not
            // change between iterations). Eliminates (n_iter − 1) redundant
            // clear+extend allocations per timestep.
            if zone_cfg.scriptf.is_none() {
                // Emit a one-time warning per zone when the linearised h_r ≈ 4εσT³
                // fallback engages. The construction-time guard in ThermalSolver::new
                // rejects this for the normal code path, so this fires only for
                // unusual construction paths (e.g. from_discrete).
                // Linearisation error grows as (ΔT/2T_mean)²: ~0.12 % at ΔT = 20 K,
                // ~0.5 % at ΔT = 40 K (Siegel & Howell 4th ed. Ch. 4).
                if !self.lwr_linearised_warned_zones.contains(&zone_cfg.zone_id) {
                    self.lwr_linearised_warned_zones.insert(zone_cfg.zone_id);
                    tracing::warn!(
                        zone_id = ?zone_cfg.zone_id,
                        "interior LWR: ScriptF factors not available — \
                         falling back to linearised h_r ≈ 4εσT³; \
                         reduced physics fidelity (~0.1–0.5 % error depending on ΔT)"
                    );
                }
                self.lwr_surfaces_buf.clear();
                self.lwr_surfaces_buf
                    .extend(zone_cfg.surfaces.iter().map(|s| InteriorSurface {
                        area_m2: s.area_m2,
                        emissivity: s.emissivity,
                    }));
            }

            let n_iter = (self.dt_s / 300.0_f64).floor() as u32 + 3;
            // Clear previous-iteration flux buffer for this zone
            self.lwr_net_flux_prev_buf.clear();
            for iter_idx in 0..n_iter {
                // Use ScriptF (exact T⁴ radiosity) when pre-computed at init,
                // linearized h_r approximation as fallback.
                if let Some(ref scriptf) = zone_cfg.scriptf {
                    scriptf.net_flux_w_into(buf, &mut self.lwr_net_flux_buf);
                } else {
                    interior_longwave_linearised_w_into(
                        &self.lwr_surfaces_buf,
                        buf,
                        t_zone_c,
                        &mut self.lwr_net_flux_buf,
                    );
                };

                // Check flux-residual convergence (skip on first iteration
                // when no previous flux exists for comparison). The relative
                // flux residual |q_new − q_old| / (|q_old| + ε) directly
                // reflects whether the surface temperature iteration has
                // closed the energy balance. ε = 1e-6 guards against
                // division by zero for near-zero starting fluxes.
                if iter_idx > 0 && !self.lwr_net_flux_prev_buf.is_empty() {
                    let mut converged = true;
                    for j in 0..zone_cfg.surfaces.len() {
                        let old_q = self.lwr_net_flux_prev_buf[j];
                        let new_q = self.lwr_net_flux_buf[j];
                        if (new_q - old_q).abs() / (old_q.abs() + 1e-6) >= 1e-4 {
                            converged = false;
                            break;
                        }
                    }
                    if converged {
                        // Final flux stored in lwr_net_flux_buf by the
                        // most recent net_flux_w_into call — no extra copy
                        // needed; break and use current values below.
                        break;
                    }
                }

                // Save current flux for next iteration's convergence comparison
                self.lwr_net_flux_prev_buf.clear();
                self.lwr_net_flux_prev_buf
                    .extend_from_slice(&self.lwr_net_flux_buf);

                // Update surface temperatures with heavy-ball damping.
                // OCHRE `_solve_interior_radiation` uses the same damping:
                // 0.3 × Gauss-Seidel update + 0.2 × momentum.
                for (j, info) in zone_cfg.surfaces.iter().enumerate() {
                    let t_new = base_buf[j] + self.lwr_net_flux_buf[j] * info.rad_res_k_w;
                    let t_new = t_new.clamp(t_surf_min, t_surf_max);
                    let t_next = buf[j] + 0.3 * (t_new - buf[j]) + 0.2 * (buf[j] - prev_buf[j]);
                    prev_buf[j] = buf[j];
                    buf[j] = t_next;
                }
            }

            // Final net flux at converged interior surface temperatures.
            if let Some(ref scriptf) = zone_cfg.scriptf {
                scriptf.net_flux_w_into(buf, &mut self.lwr_net_flux_buf);
            } else {
                interior_longwave_linearised_w_into(
                    &self.lwr_surfaces_buf,
                    buf,
                    t_zone_c,
                    &mut self.lwr_net_flux_buf,
                );
            };
            if let Some(saved) = self.interior_surface_temps.get_mut(zone_idx)
                && saved.len() == buf.len()
            {
                saved.copy_from_slice(buf);
            }
            if let Some(saved_prev) = self.interior_surface_prev_temps.get_mut(zone_idx)
                && saved_prev.len() == prev_buf.len()
            {
                saved_prev.copy_from_slice(prev_buf);
            }

            let air_idx = self
                .wiring
                .zone_sensible_input_indices
                .get(&zone_cfg.zone_id)
                .copied();
            // Accumulate Σ|q_i|/2 as the total LWR exchange diagnostic.
            // By energy conservation, Σ q_i = 0 (net is always zero), so the
            // sum of signed fluxes is useless as a diagnostic. Instead, summing
            // absolute values and dividing by 2 (to avoid double-counting each
            // radiative pair) yields the total LWR energy being exchanged between
            // surfaces — a physically meaningful, non-zero indicator of how active
            // the interior radiation exchange is.
            let mut zone_exchange = 0.0_f64;
            for (info, &q) in zone_cfg.surfaces.iter().zip(self.lwr_net_flux_buf.iter()) {
                zone_exchange += q.abs();

                if info.driving_temp.is_none() && info.input_index < u.len() {
                    // Opaque surfaces (with RC nodes): R_film is convection-only.
                    // Full ScriptF T⁴ LWR flux injected via radiation_frac split.
                    // OCHRE `_solve_interior_radiation` lines 1187-1195:
                    //   surface.lwr_gain * surface.radiation_frac → surface h_idx
                    //   surface.lwr_gain * (1 - radiation_frac) → zone radiation_heat
                    u[info.input_index] += q * info.radiation_frac;
                    if let Some(ai) = air_idx
                        && ai < u.len()
                    {
                        u[ai] += q * (1.0 - info.radiation_frac);
                    }
                } else if info.driving_temp.is_some() {
                    // Window surfaces (no RC node, t_idx=None): OCHRE skips
                    // lwr_gain * radiation_frac injection (no h_idx to inject to).
                    // Only lwr_gain * (1 - radiation_frac) goes to zone air.
                    // The radiation_frac portion is carried by the window's
                    // U-factor conduction path (boundary temp already reflects
                    // the LWR exchange). OCHRE `_solve_interior_radiation`
                    // lines 1187-1195: `if surface.t_idx is not None` guards
                    // the h_idx injection; windows always skip it.
                    let q_inject = q * (1.0 - info.radiation_frac);
                    if let Some(ai) = air_idx
                        && ai < u.len()
                    {
                        u[ai] += q_inject;
                    }
                }
            }
            #[cfg(any(debug_assertions, feature = "observe_detailed"))]
            for (&surface_temp_c, &lwr_flux_w) in buf
                .iter()
                .zip(self.lwr_net_flux_buf.iter())
                .take(zone_cfg.surfaces.len())
            {
                self.int_surface_diag_buf
                    .push(super::config::IntSurfaceDiag {
                        surface_temp_c,
                        lwr_flux_w,
                    });
            }
            self.lwr_by_zone_buf
                .push((zone_cfg.zone_id, zone_exchange / 2.0));
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../../../tests/support/tracing_capture.rs"]
mod tracing_capture;

// Design-day exterior-skin solver additions, kept after the runtime hot path
// so the runtime functions retain their source order and code layout.
impl SkinBalance {
    #[inline(always)]
    fn natural_point<const WITH_DERIVATIVE: bool>(&self, y: f64) -> SkinBalancePoint {
        let y2 = y * y;
        let y3 = y2 * y;
        let t_surface_c = self.air_temp_c + y3;
        let t_surface_k = t_surface_c + CELSIUS_TO_KELVIN;
        let t_surface_k2 = t_surface_k * t_surface_k;
        let q_lw_w = self.h_lwr_inj - self.e_factor * (t_surface_k2 * t_surface_k2);
        let (slope_pos, slope_neg) = self.convection.natural_slopes();
        let (h_w_m2_k, dh_d_delta) = if y > 0.0 {
            let h = slope_pos * y;
            let dh = if WITH_DERIVATIVE {
                if h > 0.0 { slope_pos } else { f64::NAN }
            } else {
                0.0
            };
            (h, dh)
        } else if y < 0.0 {
            let h = slope_neg * -y;
            let dh = if WITH_DERIVATIVE {
                if h > 0.0 { -slope_neg } else { f64::NAN }
            } else {
                0.0
            };
            (h, dh)
        } else {
            (0.0, if WITH_DERIVATIVE { f64::NAN } else { 0.0 })
        };
        let g_live = h_w_m2_k * self.area_m2;
        let delta_q_conv = (g_live - self.g_base) * (self.air_temp_c - t_surface_c);
        let qd_total_w = self.solar_w + q_lw_w + delta_q_conv;
        let residual = t_surface_c - self.t_surf_init - qd_total_w * self.rad_res_k_w;
        let derivative = if WITH_DERIVATIVE {
            let d_t_surface_d_y = 3.0 * y2;
            let dq_lwr_dt = -4.0 * self.e_factor * (t_surface_k2 * t_surface_k);
            let d_delta_q_conv_dy = self.area_m2 * dh_d_delta * (self.air_temp_c - t_surface_c)
                - (g_live - self.g_base) * d_t_surface_d_y;
            d_t_surface_d_y - (dq_lwr_dt * d_t_surface_d_y + d_delta_q_conv_dy) * self.rad_res_k_w
        } else {
            f64::NAN
        };
        SkinBalancePoint {
            residual,
            derivative,
            q_lw_w,
            t_surface_c,
            qd_total_w,
        }
    }

    #[inline(always)]
    fn natural_residual(&self, y: f64) -> SkinBalancePoint {
        self.natural_point::<false>(y)
    }

    #[inline(always)]
    fn natural_sample(&self, y: f64) -> SkinBalancePoint {
        self.natural_point::<true>(y)
    }

    #[inline(always)]
    fn natural_only(&self) -> bool {
        self.convection.natural_slopes_if_unforced().is_some()
    }
}

/// Completes the interior bracket certificate for an iterate whose Newton
/// step lies within half the tolerance. Kept out of line so the main Newton
/// loop does not speculate the next-representable-float bracketing work on
/// every iteration; returning `None` defers to the full-bracket kernel.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn certify_skin_solve<const NATURAL: bool>(
    balance: &SkinBalance,
    step: &SkinStepEnv,
    x: f64,
    f_x: SkinBalancePoint,
    updated_lo: bool,
    lo: f64,
    hi: f64,
    half_tol: f64,
    x_tol: f64,
    iterations: u32,
) -> Option<SkinSolveOutcome> {
    let cert_x = if updated_lo {
        (lo + half_tol).max(lo.next_up())
    } else {
        (hi - half_tol).min(hi.next_down())
    };
    if !(cert_x > lo && cert_x < hi) {
        return None;
    }
    let f_cert = if NATURAL {
        balance.natural_sample(cert_x)
    } else {
        balance.sample(cert_x)
    };
    if !f_cert.residual.is_finite() {
        return None;
    }
    if f_cert.residual == 0.0 {
        return Some(SkinSolveOutcome {
            root: cert_x,
            iterations,
            bracket_width_k: 0.0,
            residual: 0.0,
            t_surface_c: f_cert.t_surface_c,
            injected_w: f_cert.qd_total_w * balance.rad_frac,
            q_lw_w: f_cert.q_lw_w,
            point: f_cert,
            #[cfg(feature = "observe")]
            used_full_bracket: false,
        });
    }
    if !bracket_straddles_zero(f_x.residual, f_cert.residual) {
        // The full solver would enter its forced-bisection branch.
        return None;
    }
    let width = if updated_lo { cert_x - x } else { x - cert_x };
    if width > x_tol {
        return None;
    }
    let choose_x = if updated_lo {
        f_x.residual.abs() <= f_cert.residual.abs()
    } else {
        f_cert.residual.abs() > f_x.residual.abs()
    };
    let (root, point) = if choose_x { (x, f_x) } else { (cert_x, f_cert) };
    Some(SkinSolveOutcome {
        root,
        iterations,
        bracket_width_k: width * step.skin_max_slope,
        residual: point.residual,
        t_surface_c: point.t_surface_c,
        injected_w: point.qd_total_w * balance.rad_frac,
        q_lw_w: point.q_lw_w,
        point,
        #[cfg(feature = "observe")]
        used_full_bracket: false,
    })
}

/// Early-certified Newton continuation for a warm start whose residual needs
/// more than the two local fast-path iterations before it can certify.
///
/// This mirrors the full-bracket safeguarded-Newton early-certification path
/// on the plain Newton/certification sequence, evaluating only the lower
/// bracket endpoint to establish the bracket side while skipping the upper
/// endpoint and reusing the exact-balance samples the local fast path already
/// evaluated. It returns `None` whenever the trajectory leaves that sequence
/// or certification cannot close, so callers fall back to the full-bracket
/// kernel and preserve the same result bits. Runtime eliminated skin passes
/// forced convection (`NATURAL = false`); synthetic design-day runs use the
/// unforced natural-convection evaluation (`NATURAL = true`).
#[inline(never)]
fn try_local_bracketed_newton<const NATURAL: bool>(
    balance: &SkinBalance,
    step: &SkinStepEnv,
    y_guess: f64,
    initial_guess_sample: Option<SkinBalancePoint>,
    cached_samples: &SkinSampleCache,
) -> Option<SkinSolveOutcome> {
    let x_tol = step.skin_x_tol_y;
    let half_tol = 0.5 * x_tol;
    let mut lo = step.skin_y_lo;
    let mut hi = step.skin_y_hi;
    if !(y_guess > lo && y_guess < hi) {
        return None;
    }
    let f_lo = if NATURAL {
        balance.natural_residual(lo)
    } else {
        balance.residual(lo)
    };
    if !f_lo.residual.is_finite() || f_lo.residual == 0.0 {
        return None;
    }
    let lo_negative = f_lo.residual < 0.0;
    let guess_bits = y_guess.to_bits();
    let mut x = y_guess;
    let mut prev_step = f64::INFINITY;
    let mut prev_prev_step = f64::INFINITY;
    let mut slow_steps: u32 = 0;
    let mut linear_steps: u32 = 0;
    let mut loop_iterations = 0u32;
    // The full kernel forces bisection after ten iterations without halving;
    // deferring longer trajectories keeps this loop short while the fallback
    // reproduces the full kernel exactly.
    for _ in 0..10 {
        loop_iterations = loop_iterations.saturating_add(1);
        let x_bits = x.to_bits();
        let f_x = if x_bits == guess_bits
            && let Some(cached) = initial_guess_sample
        {
            cached
        } else if let Some(cached) = cached_samples.lookup(x_bits) {
            cached
        } else if NATURAL {
            balance.natural_sample(x)
        } else {
            balance.sample(x)
        };
        if !f_x.residual.is_finite() {
            return None;
        }
        if f_x.residual == 0.0 {
            return Some(SkinSolveOutcome {
                root: x,
                iterations: loop_iterations,
                bracket_width_k: 0.0,
                residual: 0.0,
                t_surface_c: f_x.t_surface_c,
                injected_w: f_x.qd_total_w * balance.rad_frac,
                q_lw_w: f_x.q_lw_w,
                point: f_x,
                #[cfg(feature = "observe")]
                used_full_bracket: false,
            });
        }
        let updated_lo = (f_x.residual < 0.0) == lo_negative;
        if updated_lo {
            lo = x;
        } else {
            hi = x;
        }
        let width = hi - lo;
        if width <= x_tol || hi <= lo.next_up() {
            // The full kernel would bracket these two iterates directly; leave
            // that uncommon early stop to it.
            return None;
        }
        let delta = if f_x.derivative.is_finite() && f_x.derivative != 0.0 {
            f_x.residual / f_x.derivative
        } else {
            f64::NAN
        };
        if delta == 0.0 {
            return None;
        }
        let abs_step = delta.abs();
        let points_inward = delta.is_finite()
            && if updated_lo {
                delta <= 0.0
            } else {
                delta >= 0.0
            };
        if abs_step > 0.5 * prev_prev_step {
            slow_steps += 1;
        } else {
            slow_steps = 0;
        }
        if abs_step > half_tol && abs_step >= 0.5 * prev_step {
            linear_steps += 1;
        } else {
            linear_steps = 0;
        }
        if points_inward && abs_step <= half_tol {
            return certify_skin_solve::<NATURAL>(
                balance,
                step,
                x,
                f_x,
                updated_lo,
                lo,
                hi,
                half_tol,
                x_tol,
                loop_iterations.saturating_add(1),
            );
        }
        if slow_steps >= 3 || linear_steps >= 3 {
            return None;
        }
        let newton = x - delta;
        if !(newton > lo && newton < hi) {
            return None;
        }
        prev_prev_step = prev_step;
        prev_step = abs_step;
        x = newton;
    }
    None
}

/// Solves the synthetic design-day exterior-skin balance directly through the
/// natural-convection early-certified continuation, falling back to the same
/// bracketed kernel when the plain Newton sequence cannot certify.
#[inline(always)]
fn solve_design_day_skin(
    balance: &SkinBalance,
    step: &SkinStepEnv,
    y_guess: f64,
) -> Result<SkinSolveOutcome, hares_physics::scalar_solver::ScalarSolveError> {
    if let Some(outcome) = try_local_bracketed_newton::<true>(
        balance,
        step,
        y_guess,
        None,
        &SkinSampleCache::default(),
    ) {
        return Ok(outcome);
    }
    full_bracket_skin_solve::<true>(balance, step, y_guess, None, 0)
}

/// Solves one eliminated-skin surface during synthetic design-day sizing,
/// where forced convection is absent and no per-step cache is needed.
#[inline(never)]
fn solve_eliminated_skin_miss_design_day(
    info: &super::config::ExteriorSurfaceInfo,
    prep: &mut PreparedExteriorSurface,
    step: &SkinStepEnv,
    solar_w: f64,
    t_node_c: f64,
    warm_surface_temp_c: f64,
) -> Result<EliminatedSkinPoint, HaresError> {
    let e_factor = prep.e_factor;
    let air_temp_c = step.t_ext_c;
    let h_lwr_inj = if !step.t_sky_valid {
        e_factor * step.t_air_k4
    } else {
        e_factor * ((1.0 - prep.beta_f_sky) * step.t_air_k4 + prep.beta_f_sky * step.t_sky_eff_k4)
    };
    let t_surf_init = info.rad_frac * t_node_c + (1.0 - info.rad_frac) * air_temp_c;
    let rad_res_k_w = info.rad_res_k_w;
    let area_m2 = info.area_m2;
    let g_base = prep.baseline_conductance_w_k;
    let forced_smooth_h = prep.live_forced_h(step.wind_speed_m_s, step.wind_dir_deg);
    let convection = prep.convection_base.with_forced_smooth_h(forced_smooth_h);
    let delta_warm = warm_surface_temp_c - air_temp_c;
    let y_guess = if delta_warm == 0.0 {
        delta_warm
    } else {
        libm::cbrt(delta_warm)
    };
    let balance = SkinBalance {
        h_lwr_inj,
        e_factor,
        solar_w,
        rad_frac: info.rad_frac,
        rad_res_k_w,
        area_m2,
        g_base,
        air_temp_c,
        t_surf_init,
        convection,
    };
    let outcome = if balance.natural_only() {
        solve_design_day_skin(&balance, step, y_guess)
    } else {
        solve_exterior_skin(&balance, step, y_guess, None)
    }
    .map_err(|err| {
        skin_solve_failed_error(
            info.surface_id,
            err,
            t_node_c,
            air_temp_c,
            step.wind_speed_m_s,
            step.wind_dir_deg,
            t_surf_init,
            solar_w,
            rad_res_k_w,
            area_m2,
        )
    })?;
    Ok(EliminatedSkinPoint {
        root: outcome.root,
        t_surface_c: outcome.t_surface_c,
        injected_w: outcome.injected_w,
        q_lw_w: outcome.q_lw_w,
        derivative: outcome.point.derivative,
        #[cfg(feature = "observe")]
        iterations: outcome.iterations,
        #[cfg(feature = "observe")]
        memo_hit: false,
        #[cfg(feature = "observe")]
        used_full_bracket: outcome.used_full_bracket,
        #[cfg(feature = "observe")]
        bracket_width_k: outcome.bracket_width_k,
        #[cfg(feature = "observe")]
        residual: outcome.residual,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::longwave_radiation::{
        CELSIUS_TO_KELVIN, STEFAN_BOLTZMANN, beta_factor, sky_view_factor,
    };
    use hares_types::{DomainSolver, EnvironmentState};
    use nalgebra::DVector;

    use super::tracing_capture::WarningCapture;

    /// Verify: when T_sky < T_air (clear winter night), the window LWR delta is
    /// negative (additional cooling) and scaled by U/h_out per the T_eff approach.
    ///
    /// Physics: vertical south-facing window in Denver winter.
    ///   ε=0.84, tilt=90°, f_sky=0.5, β=√0.5≈0.707, U=3.0 W/(m²·K), A=12 m²
    ///   T_sky=-30°C, T_air=-15°C
    ///
    /// Δq_m2 = 0.84 × σ × 0.707 × 0.5 × (243.15⁴ − 258.15⁴) ≈ −16 W/m²
    /// ΔQ_zone = (U/h_out) × Δq_m2 × A = (3/34) × (−16) × 12 ≈ −17 W
    #[test]
    fn window_exterior_lwr_clear_night_is_cooling() {
        let epsilon = 0.84_f64;
        let tilt_deg = 90.0_f64;
        let f_sky = sky_view_factor(tilt_deg);
        let beta = beta_factor(tilt_deg);
        let u_factor = 3.0_f64;
        let area_m2 = 12.0_f64;

        let t_sky_c = -30.0_f64;
        let t_air_c = -15.0_f64;
        let t_sky_k = t_sky_c + CELSIUS_TO_KELVIN;
        let t_air_k = t_air_c + CELSIUS_TO_KELVIN;

        let delta_q_w_m2 =
            epsilon * STEFAN_BOLTZMANN * beta * f_sky * (t_sky_k.powi(4) - t_air_k.powi(4));
        let delta_q_w = (u_factor / H_OUT_ASHRAE_PEAK) * delta_q_w_m2 * area_m2;

        assert!(
            delta_q_w_m2 < 0.0,
            "per-m² delta must be negative (cooling), got {delta_q_w_m2}"
        );
        assert!(
            delta_q_w_m2 > -30.0,
            "per-m² delta should be ~-16 W/m², got {delta_q_w_m2}"
        );
        assert!(
            delta_q_w < 0.0,
            "total delta must be negative (cooling), got {delta_q_w}"
        );
        assert!(
            delta_q_w > -30.0,
            "total delta should be ~-17 W, got {delta_q_w}"
        );
    }

    /// Verify: when T_sky = T_air (overcast), delta = 0.
    /// The U-factor already accounts for this case — no additional cooling.
    #[test]
    fn window_exterior_lwr_zero_when_sky_equals_air() {
        let epsilon = 0.84_f64;
        let tilt_deg = 90.0_f64;
        let f_sky = sky_view_factor(tilt_deg);
        let beta = beta_factor(tilt_deg);
        let u_factor = 3.0_f64;
        let area_m2 = 12.0_f64;

        let t_sky_c = -15.0_f64;
        let t_air_c = -15.0_f64;
        let t_sky_k = t_sky_c + CELSIUS_TO_KELVIN;
        let t_air_k = t_air_c + CELSIUS_TO_KELVIN;

        let delta_q_w_m2 =
            epsilon * STEFAN_BOLTZMANN * beta * f_sky * (t_sky_k.powi(4) - t_air_k.powi(4));
        let delta_q_w = (u_factor / H_OUT_ASHRAE_PEAK) * delta_q_w_m2 * area_m2;

        assert!(
            delta_q_w.abs() < 1e-6,
            "delta must be zero when T_sky = T_air, got {delta_q_w}"
        );
    }

    /// Verify: the T_eff scaling factor U/h_out reduces the raw LWR delta.
    /// Without scaling, delta ≈ -192 W; with scaling (U=3, h_out=34), delta ≈ -17 W.
    /// The ratio should be U/h_out = 3/34 ≈ 0.088.
    #[test]
    fn window_exterior_lwr_teff_scaling_reduces_raw_delta() {
        let epsilon = 0.84_f64;
        let tilt_deg = 90.0_f64;
        let f_sky = sky_view_factor(tilt_deg);
        let beta = beta_factor(tilt_deg);
        let u_factor = 3.0_f64;
        let area_m2 = 12.0_f64;

        let t_sky_c = -30.0_f64;
        let t_air_c = -15.0_f64;
        let t_sky_k = t_sky_c + CELSIUS_TO_KELVIN;
        let t_air_k = t_air_c + CELSIUS_TO_KELVIN;

        let delta_q_w_m2 =
            epsilon * STEFAN_BOLTZMANN * beta * f_sky * (t_sky_k.powi(4) - t_air_k.powi(4));
        let raw_delta = delta_q_w_m2 * area_m2;
        let scaled_delta = (u_factor / H_OUT_ASHRAE_PEAK) * delta_q_w_m2 * area_m2;

        let ratio = scaled_delta / raw_delta;
        let expected_ratio = u_factor / H_OUT_ASHRAE_PEAK;
        assert!(
            (ratio - expected_ratio).abs() < 1e-9,
            "scaling ratio should be U/h_out = {expected_ratio:.6}, got {ratio:.6}"
        );
        assert!(
            raw_delta.abs() > scaled_delta.abs(),
            "scaled delta ({scaled_delta:.1}) must be smaller than raw ({raw_delta:.1})"
        );
    }

    /// Verify: when h_out_w_m2_k is provided (actual film coefficient), it's used
    /// instead of the NFRC fallback. Higher h_out → smaller correction.
    #[test]
    fn window_exterior_lwr_uses_actual_h_out_when_available() {
        let epsilon = 0.84_f64;
        let tilt_deg = 90.0_f64;
        let f_sky = sky_view_factor(tilt_deg);
        let beta = beta_factor(tilt_deg);
        let u_factor = 3.0_f64;
        let area_m2 = 12.0_f64;
        let t_sky_c = -30.0_f64;
        let t_air_c = -15.0_f64;
        let t_sky_k = t_sky_c + CELSIUS_TO_KELVIN;
        let t_air_k = t_air_c + CELSIUS_TO_KELVIN;

        let delta_q_w_m2 =
            epsilon * STEFAN_BOLTZMANN * beta * f_sky * (t_sky_k.powi(4) - t_air_k.powi(4));

        let delta_nfrc = (u_factor / H_OUT_ASHRAE_PEAK) * delta_q_w_m2 * area_m2;
        let h_out_actual = 50.0_f64;
        let delta_actual = (u_factor / h_out_actual) * delta_q_w_m2 * area_m2;

        assert!(
            delta_actual.abs() < delta_nfrc.abs(),
            "higher h_out should give smaller correction: actual={delta_actual:.2}, nfrc={delta_nfrc:.2}"
        );
    }

    /// Verify: horizontal window (skylight) has larger LWR delta than vertical
    /// because f_sky=1.0, β=1.0 (full sky exposure).
    #[test]
    fn window_exterior_lwr_horizontal_sees_more_sky_than_vertical() {
        let epsilon = 0.84_f64;
        let u_factor = 3.0_f64;
        let area_m2 = 12.0_f64;
        let t_sky_c = -30.0_f64;
        let t_air_c = -15.0_f64;
        let t_sky_k = t_sky_c + CELSIUS_TO_KELVIN;
        let t_air_k = t_air_c + CELSIUS_TO_KELVIN;

        let f_sky_v = sky_view_factor(90.0);
        let beta_v = beta_factor(90.0);
        let delta_v = (u_factor / H_OUT_ASHRAE_PEAK)
            * epsilon
            * STEFAN_BOLTZMANN
            * beta_v
            * f_sky_v
            * (t_sky_k.powi(4) - t_air_k.powi(4))
            * area_m2;

        let f_sky_h = sky_view_factor(0.0);
        let beta_h = beta_factor(0.0);
        let delta_h = (u_factor / H_OUT_ASHRAE_PEAK)
            * epsilon
            * STEFAN_BOLTZMANN
            * beta_h
            * f_sky_h
            * (t_sky_k.powi(4) - t_air_k.powi(4))
            * area_m2;

        assert!(
            delta_h < delta_v,
            "horizontal skylight should cool more than vertical window: h={delta_h:.1}, v={delta_v:.1}"
        );
    }

    /// Verify: H_OUT_ASHRAE_PEAK matches the ASHRAE conventional combined exterior
    /// film coefficient for peak heating load calculations.
    /// ASHRAE HoF 2021 Ch. 15, Table 1; Engineers Edge (citing ASHRAE).
    #[test]
    fn h_out_ashrae_matches_standard() {
        assert!(
            (H_OUT_ASHRAE_PEAK - 34.0).abs() < 1e-9,
            "H_OUT_ASHRAE_PEAK should be 34.0 W/(m²·K) per ASHRAE conventional peak-load value"
        );
    }

    /// Verify: window interior LWR injection uses OCHRE "full" mode —
    /// only q × (1 − radiation_frac) goes to zone air. The radiation_frac
    /// portion is carried by the window's U-factor conduction path
    /// (boundary temp already reflects LWR exchange).
    ///
    /// Physics: window at T_out=-15°C in a zone at T_zone=20°C, U=3.0 W/(m²·K).
    ///   R_film_int (E+ window decomposition) = 0.120 m²·K/W
    ///   radiation_frac ≈ 0.360
    ///   Window interior surface T_surf ≈ 7.4°C
    ///   Full net LWR gain q ≈ 669 W (cold window gains from warm surfaces)
    ///   Zone-air injection = q × (1 − 0.36) ≈ 428 W
    ///   The remaining q × 0.36 ≈ 241 W is carried by the window conduction
    ///   path (already captured by the U-factor boundary in the RC network).
    ///   OCHRE `_solve_interior_radiation` lines 1187-1195: windows skip
    ///   h_idx injection when t_idx is None.
    #[test]
    fn window_interior_lwr_uses_ochre_full_mode() {
        let radiation_frac = 0.36_f64;
        let q_windows = 669.0_f64;
        let zone_air_injection = q_windows * (1.0 - radiation_frac);
        let to_cond_path = q_windows * radiation_frac;

        assert!(
            (zone_air_injection - 428.0).abs() < 5.0,
            "zone-air injection should be ~428 W, got {zone_air_injection:.1}"
        );
        assert!(
            (to_cond_path - 241.0).abs() < 2.0,
            "to-conduction fraction should be ~241 W, got {to_cond_path:.1}"
        );
        assert!(
            zone_air_injection < q_windows,
            "zone-air injection must be less than full q"
        );
        assert!(
            zone_air_injection > 0.0,
            "zone-air injection must be positive for cold window (net LWR gain)"
        );
        assert!(
            (zone_air_injection + to_cond_path - q_windows).abs() < 1e-9,
            "zone-air + conduction-path must equal full q"
        );
    }

    /// Verify: when radiation_frac = 0 (all LWR stays in zone), the full
    /// q goes to zone air.
    #[test]
    fn window_interior_lwr_full_flux_when_no_conduction() {
        let radiation_frac = 0.0_f64;
        let q = 100.0_f64;
        let zone_air_injection = q * (1.0 - radiation_frac);
        assert!(
            (zone_air_injection - q).abs() < 1e-9,
            "with radiation_frac=0, full q should go to zone air"
        );
    }

    /// Verify: when radiation_frac = 1 (window is infinitely conductive),
    /// all LWR flows through the conduction path — zero zone-air injection.
    #[test]
    fn window_interior_lwr_zero_flux_when_fully_conductive() {
        let radiation_frac = 1.0_f64;
        let q = 100.0_f64;
        let zone_air_injection = q * (1.0 - radiation_frac);
        assert!(
            zone_air_injection.abs() < 1e-9,
            "with radiation_frac=1, all LWR goes to conduction path, zero to zone air"
        );
    }

    // ── Regression: window exterior LWR guard threshold at 1.0 W/(m²·K) ──
    //
    // The guard uses `>= 1.0` — the natural convection floor for a vertical
    // surface at ΔT ≈ 0.4°C (ASHRAE HoF 2021 Ch. 4 §4.2). Values below 1.0
    // produce correction factors >34× relative to the ASHRAE fallback and are
    // physically implausible (the DOE-2 model approaches zero at zero wind and
    // ΔT → 0, creating an unphysical divisor in the T_eff correction).

    /// Build a minimal one-zone `ThermalSolver` with a single vertical window
    /// exterior surface having the specified film coefficient [W/(m²·K)].
    /// Uses clear-winter-night conditions: T_air = −15°C, T_sky = −30°C.
    fn window_lwr_solver(
        h_out_w_m2_k: f64,
        env: &EnvironmentState,
    ) -> crate::thermal_solver::ThermalSolver {
        window_lwr_solver_at_dt(h_out_w_m2_k, env, 60.0)
    }

    fn window_lwr_solver_at_dt(
        h_out_w_m2_k: f64,
        env: &EnvironmentState,
        dt_s: f64,
    ) -> crate::thermal_solver::ThermalSolver {
        windows_lwr_solver_at_dt(&[(h_out_w_m2_k, 12.0)], env, dt_s)
    }

    fn windows_lwr_solver_at_dt(
        windows: &[(f64, f64)],
        env: &EnvironmentState,
        dt_s: f64,
    ) -> crate::thermal_solver::ThermalSolver {
        windows_lwr_solver_with_tilt_at_dt(windows, 90.0, env, dt_s)
    }

    fn windows_lwr_solver_with_tilt_at_dt(
        windows: &[(f64, f64)],
        tilt_deg: f64,
        env: &EnvironmentState,
        dt_s: f64,
    ) -> crate::thermal_solver::ThermalSolver {
        use std::collections::HashMap;

        use crate::state_space::{OutputMapping, StateSpaceModel};
        use crate::thermal_solver::{
            BoundaryCategory, BoundaryDiagnosticInfo, DrivingTemp, ExteriorSurfaceInfo,
            StateSpaceWiring, ThermalSolverConfig,
        };
        use hares_types::ZoneId;
        use nalgebra::DMatrix;

        let u_factor = 3.0;
        let r_in_plus_glass = 1.0 / u_factor - window_exterior_film_r_nfrc(u_factor);
        let u_base = |h_out: f64| {
            let h_out_base = if h_out >= 1.0 {
                h_out
            } else {
                H_OUT_ASHRAE_PEAK
            };
            1.0 / (r_in_plus_glass + 1.0 / h_out_base)
        };
        let ua_base: f64 = windows
            .iter()
            .map(|&(h_out, area_m2)| u_base(h_out) * area_m2)
            .sum();
        let r = 1.0 / ua_base;
        let c = 50_000.0;
        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (r * c)]);
        let b_c = DMatrix::from_row_slice(1, 2, &[1.0 / (r * c), 1.0 / c]);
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
            ..Default::default()
        };
        let exterior_surfaces: Vec<ExteriorSurfaceInfo> = windows
            .iter()
            .enumerate()
            .map(|(index, &(h_out_w_m2_k, area_m2))| ExteriorSurfaceInfo {
                surface_id: 100 + index as u32,
                state_index: 0,
                input_index: 1,
                area_m2,
                emissivity: 0.84,
                tilt_deg,
                azimuth_deg: 180.0,
                rad_frac: 0.0,
                rad_res_k_w: 0.0,
                local_wind_factor: 1.0,
                roughness_factor: 1.67,
                baseline_conductance_w_k: 0.0,
                absorptance: 0.0,
                boundary_category: Some(BoundaryCategory::Window),
                u_factor_w_m2_k: u_factor,
                h_out_w_m2_k,
                sky_dome_factor: 1.0,
            })
            .collect();
        let window_zone_ids = exterior_surfaces
            .iter()
            .map(|info| (info.surface_id, ZoneId(1)))
            .collect();
        let boundary_diagnostics = exterior_surfaces
            .iter()
            .map(|info| BoundaryDiagnosticInfo::SteadyState {
                zone_id: ZoneId(1),
                ua_w_k: u_base(info.h_out_w_m2_k) * info.area_m2,
                driving_temp: DrivingTemp::Outdoor,
                category: BoundaryCategory::Window,
                surface_id: Some(info.surface_id),
            })
            .collect();
        let window_config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            window_zone_ids,
            exterior_surfaces,
            boundary_diagnostics,
            ..ThermalSolverConfig::new(ZoneId(1))
        };

        crate::thermal_solver::ThermalSolver::new(model, wiring, window_config, dt_s, env, 22.0)
            .unwrap()
    }

    /// Build a one-zone solver carrying both a window and an opaque wall on
    /// the exterior LWR path, so one call exercises the window sky correction
    /// and the opaque coupling. The caller picks both surfaces'
    /// `sky_dome_factor`.
    fn mixed_lwr_solver(
        sky_dome_factor: f64,
        env: &EnvironmentState,
    ) -> crate::thermal_solver::ThermalSolver {
        use std::collections::HashMap;

        use crate::state_space::{OutputMapping, StateSpaceModel};
        use crate::thermal_solver::{
            BoundaryCategory, ExteriorSurfaceInfo, StateSpaceWiring, ThermalSolverConfig,
        };
        use hares_types::ZoneId;
        use nalgebra::DMatrix;

        let r = 2.0;
        let c = 50_000.0;
        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (r * c)]);
        let b_c = DMatrix::from_row_slice(1, 3, &[1.0 / (r * c), 1.0 / c, 1.0 / c]);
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
            ..Default::default()
        };

        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            window_zone_ids: HashMap::from([(100, ZoneId(1))]),
            exterior_surfaces: vec![
                ExteriorSurfaceInfo {
                    surface_id: 100,
                    state_index: 0,
                    input_index: 1,
                    area_m2: 12.0,
                    emissivity: 0.84,
                    tilt_deg: 90.0,
                    azimuth_deg: 180.0,
                    rad_frac: 0.0,
                    rad_res_k_w: 0.0,
                    local_wind_factor: 1.0,
                    roughness_factor: 1.67,
                    baseline_conductance_w_k: 0.0,
                    absorptance: 0.0,
                    boundary_category: Some(BoundaryCategory::Window),
                    u_factor_w_m2_k: 3.0,
                    h_out_w_m2_k: 25.0,
                    sky_dome_factor,
                },
                ExteriorSurfaceInfo {
                    surface_id: 200,
                    state_index: 0,
                    input_index: 2,
                    area_m2: 20.0,
                    emissivity: 0.9,
                    tilt_deg: 90.0,
                    azimuth_deg: 180.0,
                    rad_frac: 0.0,
                    rad_res_k_w: 0.0,
                    local_wind_factor: 1.0,
                    roughness_factor: 1.67,
                    baseline_conductance_w_k: 0.0,
                    absorptance: 0.0,
                    boundary_category: Some(BoundaryCategory::Wall),
                    u_factor_w_m2_k: 0.0,
                    h_out_w_m2_k: 0.0,
                    sky_dome_factor,
                },
            ],
            ..ThermalSolverConfig::new(ZoneId(1))
        };

        crate::thermal_solver::ThermalSolver::new(model, wiring, config, 60.0, env, 22.0).unwrap()
    }

    /// A geometric overhang shrinks the sky dome a window sees, so the
    /// window's exterior LWR correction scales by exactly its sky-dome factor
    /// while the opaque surface's LWR exchange is bit-for-bit unchanged.
    #[test]
    fn window_exterior_lwr_scales_by_sky_dome_factor_and_leaves_opaque_unchanged() {
        let env = window_lwr_env();
        let mut unshaded = mixed_lwr_solver(1.0, &env);
        let mut shaded = mixed_lwr_solver(0.5, &env);
        let mut u_unshaded = DVector::zeros(unshaded.model.input_dim());
        let mut u_shaded = DVector::zeros(shaded.model.input_dim());
        unshaded
            .apply_exterior_longwave_inputs_iterative(&mut u_unshaded, &env)
            .unwrap();
        shaded
            .apply_exterior_longwave_inputs_iterative(&mut u_shaded, &env)
            .unwrap();

        let window_unshaded = u_unshaded[1];
        let window_shaded = u_shaded[1];
        assert!(
            window_unshaded.abs() > 1.0,
            "the clear-night window correction must be nonzero, or the scaling is vacuous"
        );
        assert!(
            (window_shaded / window_unshaded - 0.5).abs() < 1e-12,
            "the window LWR correction must scale by the sky-dome factor: \
             unshaded {window_unshaded}, shaded {window_shaded}"
        );
        assert_eq!(
            unshaded.opaque_exterior_lwr_w.to_bits(),
            shaded.opaque_exterior_lwr_w.to_bits(),
            "an overhang on a window must not change the opaque surface's LWR exchange"
        );
    }

    /// Build an `EnvironmentState` for clear-winter-night window LWR testing.
    fn window_lwr_env() -> EnvironmentState {
        use std::collections::HashMap;

        use chrono::{FixedOffset, TimeZone};
        use hares_types::{GridState, WeatherState, ZoneId, ZoneState};

        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: 22.0,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: -15.0,
                outdoor_humidity_ratio: 0.004,
                wind_speed_m_s: 0.0,
                wind_dir_deg: 180.0,
                ground_temp_c: -15.0,
                sky_temp_c: -30.0,
                pressure_kpa: 101.325,
                solar_irradiance: vec![],
                outdoor_wet_bulb_c: 0.0,
                outdoor_enthalpy_j_kg: 0.0,
                ghi_w_m2: 0.0,
                dni_w_m2: 0.0,
                dhi_w_m2: 0.0,
                solar_altitude_deg: 0.0,
                solar_azimuth_deg: 0.0,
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
            equipment_telemetry: HashMap::new(),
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

    /// Solves the expected live window exterior skin independently for a
    /// fixture: returns `(t_surface_c, h_out_live, u_live)`.
    fn expected_live_window_skin(
        info: &crate::thermal_solver::ExteriorSurfaceInfo,
        t_air_c: f64,
        t_zone_c: f64,
        wind_speed_m_s: f64,
        wind_dir_deg: f64,
    ) -> (f64, f64, f64) {
        let r_in_plus_glass = (1.0 / info.u_factor_w_m2_k
            - window_exterior_film_r_nfrc(info.u_factor_w_m2_k))
        .max(0.0);
        let forced = doe2_live_forced_h(
            info.tilt_deg,
            info.azimuth_deg,
            wind_dir_deg,
            wind_speed_m_s,
            info.local_wind_factor,
        );
        let cos_tilt = libm::cos(info.tilt_deg.to_radians());
        let t_air_k = t_air_c + CELSIUS_TO_KELVIN;
        let mut t_surface_c =
            t_air_c + (t_zone_c - t_air_c) / (1.0 + r_in_plus_glass * info.h_out_w_m2_k.max(1.0));
        let mut h_out_live = 1.0;
        for _ in 0..128 {
            let h_conv = doe2_exterior_convection_and_derivative(
                info.tilt_deg,
                cos_tilt,
                forced,
                info.roughness_factor,
                t_surface_c,
                t_air_c,
            )
            .h_w_m2_k;
            let t_surface_k = t_surface_c + CELSIUS_TO_KELVIN;
            let h_rad = info.emissivity
                * STEFAN_BOLTZMANN
                * (t_surface_k * t_surface_k + t_air_k * t_air_k)
                * (t_surface_k + t_air_k);
            h_out_live = (h_conv + h_rad).max(1.0);
            let next = t_air_c + (t_zone_c - t_air_c) / (1.0 + r_in_plus_glass * h_out_live);
            if (next - t_surface_c).abs() < 1e-14 {
                t_surface_c = next;
                break;
            }
            t_surface_c = next;
        }
        let u_live = 1.0 / (r_in_plus_glass + 1.0 / h_out_live);
        (t_surface_c, h_out_live, u_live)
    }

    fn expected_window_sky_w(
        info: &crate::thermal_solver::ExteriorSurfaceInfo,
        env: &EnvironmentState,
        u_used: f64,
        h_out_used: f64,
    ) -> f64 {
        let f_sky = sky_view_factor(info.tilt_deg);
        let beta = beta_factor(info.tilt_deg);
        let t_sky_k = env.weather.sky_temp_c + CELSIUS_TO_KELVIN;
        let t_air_k = env.weather.outdoor_temp_c + CELSIUS_TO_KELVIN;
        let delta_q_w_m2 = info.emissivity
            * STEFAN_BOLTZMANN
            * beta
            * f_sky
            * (fourth_power(t_sky_k) - fourth_power(t_air_k));
        (u_used / h_out_used) * delta_q_w_m2 * info.area_m2
    }

    /// The live window skin solve must close the series balance to a
    /// certified `<= 1e-13 K` across calm, low-wind, windy, heating, cooling,
    /// clamped-floor, and extreme-delta regimes, including high-U glazing,
    /// horizontal skylights, and the near-zero temperature-difference
    /// singularity.
    #[test]
    fn live_window_skin_converges_across_supported_glazing_and_weather() {
        for (u_factor, tilt_deg, t_ext, t_zone, wind_speed_m_s, emissivity, regime) in [
            (1.0, 90.0, -40.0, 20.0, 0.0, 0.84, "extreme-delta calm"),
            (2.0, 90.0, 5.0, 21.0, 0.3, 0.84, "low-wind heating"),
            (3.0, 90.0, 34.0, 24.0, 3.0, 0.84, "moderate-wind cooling"),
            (9.5, 90.0, -40.0, 20.0, 25.0, 0.84, "extreme high-U windy"),
            (
                9.5,
                0.0,
                45.0,
                20.0,
                25.0,
                0.84,
                "horizontal skylight windy",
            ),
            (3.0, 45.0, -15.0, 70.0, 8.0, 0.84, "extreme heating windy"),
            (
                3.0,
                90.0,
                20.0,
                20.0 + 1e-9,
                0.0,
                0.05,
                "clamped-floor heating",
            ),
            (
                3.0,
                0.0,
                20.0,
                20.0 - 1e-9,
                0.0,
                0.05,
                "clamped-floor cooling",
            ),
            (3.0, 90.0, 20.0, 20.0, 0.0, 0.84, "isothermal calm"),
            (
                3.0,
                90.0,
                20.0,
                20.0 + 1e-12,
                0.0,
                0.84,
                "near-isothermal heating",
            ),
            (
                3.0,
                180.0,
                20.0,
                20.0 - 1e-12,
                0.0,
                0.84,
                "near-isothermal cooling",
            ),
            (
                1.0,
                180.0,
                -20.0,
                -20.0 - 1e-6,
                0.3,
                0.05,
                "floor-side low-wind cooling with low emissivity",
            ),
        ] {
            let info = crate::thermal_solver::ExteriorSurfaceInfo {
                surface_id: 100,
                state_index: 0,
                input_index: 1,
                area_m2: 12.0,
                emissivity,
                tilt_deg,
                azimuth_deg: 180.0,
                rad_frac: 0.0,
                rad_res_k_w: 0.0,
                local_wind_factor: 1.0,
                roughness_factor: 1.0,
                baseline_conductance_w_k: 0.0,
                absorptance: 0.0,
                boundary_category: Some(super::super::config::BoundaryCategory::Window),
                u_factor_w_m2_k: u_factor,
                h_out_w_m2_k: 12.0,
                sky_dome_factor: 1.0,
            };
            let mut prep = PreparedExteriorSurface::new(&info, true, 0.0, Some(1));
            let window = PreparedWindowSurface::new(&info)
                .expect("valid window surface prepares its constants");
            let (t_surface, h_out) = evaluate_live_window_skin(
                &info,
                &mut prep,
                &window,
                t_ext,
                wind_speed_m_s,
                180.0,
                t_zone,
            )
            .unwrap_or_else(|err| {
                panic!(
                    "{regime}: U={u_factor}, tilt={tilt_deg}, air={t_ext}, \
                     zone={t_zone}, wind={wind_speed_m_s}: {err}"
                )
            });
            assert!(
                t_surface.is_finite() && h_out.is_finite() && h_out >= 1.0,
                "{regime}: U={u_factor}, tilt={tilt_deg}: surface {t_surface} C and \
                 h_out {h_out} must be finite with h_out >= 1"
            );
            let (expected_surface, expected_h_out, _) =
                expected_live_window_skin(&info, t_ext, t_zone, wind_speed_m_s, 180.0);
            assert!(
                (t_surface - expected_surface).abs() <= 5e-13,
                "{regime}: U={u_factor}, tilt={tilt_deg}: surface {t_surface} C differs from \
                 the independent Picard solve {expected_surface} C by {:.3e} K",
                (t_surface - expected_surface).abs()
            );
            // Recompute DOE-2 convection and linearised glass longwave at the
            // returned surface temperature, then close the series balance with
            // that independently derived film. On sub-pico-Kelvin delta rows
            // `t_surface - t_air` loses mantissa bits, so bound the film by
            // evaluating at the adjacent representable surface temperatures.
            let forced = doe2_live_forced_h(
                info.tilt_deg,
                info.azimuth_deg,
                180.0,
                wind_speed_m_s,
                info.local_wind_factor,
            );
            let cos_tilt = libm::cos(info.tilt_deg.to_radians());
            let independent_film_at = |surface_c: f64| {
                let h_conv = doe2_exterior_convection_and_derivative(
                    info.tilt_deg,
                    cos_tilt,
                    forced,
                    info.roughness_factor,
                    surface_c,
                    t_ext,
                )
                .h_w_m2_k;
                let t_surface_k = surface_c + CELSIUS_TO_KELVIN;
                let t_air_k = t_ext + CELSIUS_TO_KELVIN;
                let h_rad = info.emissivity
                    * STEFAN_BOLTZMANN
                    * (t_surface_k * t_surface_k + t_air_k * t_air_k)
                    * (t_surface_k + t_air_k);
                (h_conv + h_rad).max(1.0)
            };
            let independent_h = independent_film_at(t_surface);
            let film_down = independent_film_at(t_surface.next_down());
            let film_up = independent_film_at(t_surface.next_up());
            let film_lo = independent_h.min(film_down).min(film_up);
            let film_hi = independent_h.max(film_down).max(film_up);
            assert!(
                h_out >= film_lo - 1e-9 && h_out <= film_hi + 1e-9,
                "{regime}: returned h_out {h_out} is outside the independent \
                 DOE-2 + longwave film interval [{film_lo}, {film_hi}] W/(m2 K) \
                 (nominal {independent_h})"
            );
            assert!(
                (h_out - expected_h_out).abs() <= 1e-9
                    || (expected_h_out >= film_lo - 1e-9 && expected_h_out <= film_hi + 1e-9),
                "{regime}: U={u_factor}, tilt={tilt_deg}: h_out {h_out} and the \
                 independent Picard film {expected_h_out} W/(m2 K) disagree outside \
                 the cancellation interval [{film_lo}, {film_hi}]"
            );
            let independent_surface =
                t_ext + (t_zone - t_ext) / (1.0 + window.r_in_plus_glass * independent_h);
            assert!(
                (t_surface - independent_surface).abs() <= 5e-13,
                "{regime}: returned surface {t_surface} C does not close the series \
                 balance with the independent film (expected {independent_surface} C, \
                 residual {:.3e} K)",
                (t_surface - independent_surface).abs()
            );
        }
    }

    /// The specialized live-window solver must return bit-identical roots and
    /// solved skin states to the shared safeguarded-Newton kernel for both its
    /// deferred-endpoint and eager-endpoint paths across typical,
    /// near-isothermal, and steep-radiative inputs.
    #[test]
    fn live_window_skin_specialized_solver_matches_shared_kernel_bits() {
        use hares_physics::scalar_solver::{
            ScalarEndpointSample, ScalarSampleWithContext,
            safeguarded_newton_with_context_early_certification,
        };

        let info = crate::thermal_solver::ExteriorSurfaceInfo {
            surface_id: 100,
            state_index: 0,
            input_index: 1,
            area_m2: 12.0,
            emissivity: 0.84,
            tilt_deg: 90.0,
            azimuth_deg: 180.0,
            rad_frac: 0.0,
            rad_res_k_w: 0.0,
            local_wind_factor: 1.0,
            roughness_factor: 1.0,
            baseline_conductance_w_k: 0.0,
            absorptance: 0.0,
            boundary_category: Some(super::super::config::BoundaryCategory::Window),
            u_factor_w_m2_k: 3.0,
            h_out_w_m2_k: 12.0,
            sky_dome_factor: 1.0,
        };
        let window =
            PreparedWindowSurface::new(&info).expect("valid window surface prepares its constants");
        for (t_ext, t_zone, wind_speed_m_s) in [
            (-15.0, 21.0, 3.5),
            (33.0, 24.0, 3.5),
            (20.0, 20.0 + 1e-12, 0.0),
            (20.0, 20.0 - 1e-12, 0.0),
            (20.0, 1.0e15, 3.0),
            (5.0, 21.0, 0.3),
        ] {
            let mut prep = PreparedExteriorSurface::new(&info, true, 0.0, Some(1));
            let forced_smooth_h = prep.live_forced_h(wind_speed_m_s, 180.0);
            let convection = prep.convection_base.with_forced_smooth_h(forced_smooth_h);
            let delta_t = t_zone - t_ext;
            let t_air_k = t_ext + CELSIUS_TO_KELVIN;
            let eval = LiveWindowSkinEval {
                t_ext,
                t_air_k,
                t_air_k_sq: t_air_k * t_air_k,
                delta_t,
                r_in_plus_glass: window.r_in_plus_glass,
                emissivity_sigma: window.emissivity_sigma,
                convection,
            };
            let y_bound = libm::cbrt(delta_t);
            let (y_lo, y_hi) = if delta_t > 0.0 {
                (0.0, y_bound)
            } else {
                (y_bound, 0.0)
            };
            let bracket_width_y = y_hi - y_lo;
            let max_slope = 3.0 * y_bound * y_bound;
            let x_tol_y = if max_slope > 0.0 && max_slope.is_finite() {
                (WINDOW_SKIN_TEMP_TOL_K / max_slope).min(bracket_width_y)
            } else {
                bracket_width_y
            }
            .max(f64::MIN_POSITIVE);
            let shared = safeguarded_newton_with_context_early_certification(
                y_lo,
                y_hi,
                0.5 * y_bound,
                x_tol_y,
                SKIN_SOLVE_MAX_ITER,
                |y| {
                    let point = eval.point_at(y);
                    ScalarEndpointSample {
                        residual: point.residual,
                        context: (point.t_surface_c, point.h_out),
                    }
                },
                |y| {
                    let (point, derivative) = eval.sample_at(y);
                    ScalarSampleWithContext {
                        residual: point.residual,
                        derivative,
                        context: (point.t_surface_c, point.h_out),
                    }
                },
            )
            .unwrap_or_else(|err| {
                panic!("shared kernel must solve {t_ext}/{t_zone}/{wind_speed_m_s}: {err:?}")
            });
            let shared_context = shared.context;
            for lazy_endpoints in [true, false] {
                let (root, point) =
                    solve_live_window_skin(&eval, y_lo, y_hi, y_bound, x_tol_y, lazy_endpoints)
                        .unwrap_or_else(|err| {
                            panic!(
                                "specialized solver failed for {t_ext}/{t_zone}/{wind_speed_m_s} \
                                 lazy={lazy_endpoints}: {}",
                                err.error
                            )
                        });
                assert_eq!(
                    root.to_bits(),
                    shared.outcome.root.to_bits(),
                    "root changed for {t_ext}/{t_zone}/{wind_speed_m_s} lazy={lazy_endpoints}"
                );
                assert_eq!(
                    point.t_surface_c.to_bits(),
                    shared_context.0.to_bits(),
                    "surface temperature changed for {t_ext}/{t_zone}/{wind_speed_m_s} \
                     lazy={lazy_endpoints}"
                );
                assert_eq!(
                    point.h_out.to_bits(),
                    shared_context.1.to_bits(),
                    "skin film coefficient changed for {t_ext}/{t_zone}/{wind_speed_m_s} \
                     lazy={lazy_endpoints}"
                );
            }
        }
    }

    /// The finite-coordinate next-float helpers must match the standard
    /// `next_up`/`next_down` bit patterns at zero, normal, subnormal, and
    /// extreme magnitudes.
    #[test]
    fn live_window_skin_finite_next_float_matches_std() {
        for value in [
            f64::MIN,
            -1.0,
            -f64::MIN_POSITIVE,
            -f64::from_bits(1),
            -0.0,
            0.0,
            f64::from_bits(1),
            f64::MIN_POSITIVE,
            1.0,
            f64::MAX,
        ] {
            assert_eq!(
                next_up_finite(value).to_bits(),
                value.next_up().to_bits(),
                "next_up mismatch for {value:?}"
            );
            assert_eq!(
                next_down_finite(value).to_bits(),
                value.next_down().to_bits(),
                "next_down mismatch for {value:?}"
            );
        }
    }

    /// When the upper bracket starts far in the steep `y^12` radiative tail,
    /// pure Newton contracts linearly at ~11/12 per step and stalls across
    /// dozens of iterations without halving the bracket. The shared
    /// safeguarded-Newton contract detects slow/linear contraction and forces
    /// bisection backoff so the solve still certifies within the 64-iteration
    /// budget.
    #[test]
    fn live_window_skin_recovers_from_steep_radiative_linear_contraction_within_budget() {
        let info = crate::thermal_solver::ExteriorSurfaceInfo {
            surface_id: 100,
            state_index: 0,
            input_index: 1,
            area_m2: 12.0,
            emissivity: 0.84,
            tilt_deg: 90.0,
            azimuth_deg: 180.0,
            rad_frac: 0.0,
            rad_res_k_w: 0.0,
            local_wind_factor: 1.0,
            roughness_factor: 1.0,
            baseline_conductance_w_k: 0.0,
            absorptance: 0.0,
            boundary_category: Some(super::super::config::BoundaryCategory::Window),
            u_factor_w_m2_k: 3.0,
            h_out_w_m2_k: 12.0,
            sky_dome_factor: 1.0,
        };
        let mut prep = PreparedExteriorSurface::new(&info, true, 0.0, Some(1));
        let window =
            PreparedWindowSurface::new(&info).expect("valid window surface prepares its constants");
        let t_ext = 20.0;
        let t_zone = 1.0e15;
        let (t_surface, h_out) =
            evaluate_live_window_skin(&info, &mut prep, &window, t_ext, 3.0, 180.0, t_zone).expect(
                "valid monotone bracket with finite endpoints must certify within the \
                     64-iteration budget via forced-bisection backoff",
            );
        assert!(t_surface.is_finite() && h_out.is_finite() && h_out >= 1.0);
        let balance_lhs = (t_surface - t_ext) * (1.0 + window.r_in_plus_glass * h_out);
        let rel_err = (balance_lhs - (t_zone - t_ext)).abs() / (t_zone - t_ext).abs();
        assert!(
            rel_err <= 1e-12,
            "solved window skin must close the series balance (rel_err={rel_err:.3e})"
        );
    }

    /// A non-finite bracket endpoint evaluation must fail closed through the
    /// shared kernel with the failing sample's surface context instead of
    /// iterating on a non-finite residual.
    #[test]
    fn live_window_skin_rejects_non_finite_bracket_endpoint() {
        let info = crate::thermal_solver::ExteriorSurfaceInfo {
            surface_id: 100,
            state_index: 0,
            input_index: 1,
            area_m2: 12.0,
            emissivity: 0.84,
            tilt_deg: 90.0,
            azimuth_deg: 180.0,
            rad_frac: 0.0,
            rad_res_k_w: 0.0,
            local_wind_factor: 1.0,
            roughness_factor: 1.0,
            baseline_conductance_w_k: 0.0,
            absorptance: 0.0,
            boundary_category: Some(super::super::config::BoundaryCategory::Window),
            u_factor_w_m2_k: 3.0,
            h_out_w_m2_k: 12.0,
            sky_dome_factor: 1.0,
        };
        let mut prep = PreparedExteriorSurface::new(&info, true, 0.0, Some(1));
        let window =
            PreparedWindowSurface::new(&info).expect("valid window surface prepares its constants");
        let err = evaluate_live_window_skin(&info, &mut prep, &window, 20.0, 3.0, 180.0, 1.0e300)
            .expect_err("non-finite endpoint residual must fail closed");
        let message = err.to_string();
        assert!(
            message.contains("window surface 100") && message.contains("non-finite residual"),
            "non-finite endpoint failure must carry surface and residual context, got: {message}"
        );
    }

    /// A non-finite input must report the unknown solved surface as NaN rather
    /// than mislabeling the finite zone temperature in the `t_surface` slot.
    #[test]
    fn live_window_skin_non_finite_input_diagnostic_reports_unknown_surface() {
        let info = crate::thermal_solver::ExteriorSurfaceInfo {
            surface_id: 100,
            state_index: 0,
            input_index: 1,
            area_m2: 12.0,
            emissivity: 0.84,
            tilt_deg: 90.0,
            azimuth_deg: 180.0,
            rad_frac: 0.0,
            rad_res_k_w: 0.0,
            local_wind_factor: 1.0,
            roughness_factor: 1.0,
            baseline_conductance_w_k: 0.0,
            absorptance: 0.0,
            boundary_category: Some(super::super::config::BoundaryCategory::Window),
            u_factor_w_m2_k: 3.0,
            h_out_w_m2_k: 12.0,
            sky_dome_factor: 1.0,
        };
        let mut prep = PreparedExteriorSurface::new(&info, true, 0.0, Some(1));
        let window =
            PreparedWindowSurface::new(&info).expect("valid window surface prepares its constants");
        let err = evaluate_live_window_skin(&info, &mut prep, &window, f64::NAN, 3.0, 180.0, 21.0)
            .expect_err("non-finite input temperature must fail closed");
        let message = err.to_string();
        assert!(
            message.contains("non-finite outdoor or zone temperature")
                && message.contains("t_zone=21 C")
                && message.contains("t_surface=NaN C"),
            "non-finite input failure must keep t_zone and mark t_surface unknown, got: {message}"
        );
    }

    /// When the U-factor decomposition leaves no zone-side resistance, the
    /// series balance fixes the skin at the zone temperature exactly instead
    /// of solving for a cube-root endpoint that one-ULP rounding could push
    /// off the bracket.
    #[test]
    fn live_window_skin_zero_zone_side_resistance_fixes_surface_at_zone_temperature() {
        let info = crate::thermal_solver::ExteriorSurfaceInfo {
            surface_id: 100,
            state_index: 0,
            input_index: 1,
            area_m2: 12.0,
            emissivity: 0.84,
            tilt_deg: 90.0,
            azimuth_deg: 180.0,
            rad_frac: 0.0,
            rad_res_k_w: 0.0,
            local_wind_factor: 1.0,
            roughness_factor: 1.0,
            baseline_conductance_w_k: 0.0,
            absorptance: 0.0,
            boundary_category: Some(super::super::config::BoundaryCategory::Window),
            u_factor_w_m2_k: 100.0,
            h_out_w_m2_k: 12.0,
            sky_dome_factor: 1.0,
        };
        let mut prep = PreparedExteriorSurface::new(&info, true, 0.0, Some(1));
        let window =
            PreparedWindowSurface::new(&info).expect("valid window surface prepares its constants");
        assert_eq!(window.r_in_plus_glass, 0.0);
        let (t_surface, h_out) =
            evaluate_live_window_skin(&info, &mut prep, &window, 5.0, 3.0, 180.0, 21.0)
                .expect("zero-resistance window skin must return the exact zone temperature");
        assert_eq!(t_surface.to_bits(), 21.0_f64.to_bits());
        assert!(h_out.is_finite() && h_out >= 1.0);
    }

    /// The live window residual and sky forcing must compose into an exact
    /// continuous steady state at every supported timestep, not merely emit a
    /// plausible conductance delta. The expected point is computed from the
    /// independent film balance before driving the real Woodbury step.
    #[test]
    fn live_window_coupling_is_exact_dc_fixed_point_across_timesteps() {
        use crate::state_space::WoodburyScratch;

        let mut env = window_lwr_env();
        env.weather.wind_speed_m_s = 4.0;
        env.weather.wind_dir_deg = 210.0;
        for dt_s in [60.0_f64, 900.0, 3600.0] {
            let mut solver = window_lwr_solver_at_dt(2.0, &env, dt_s);
            let info = solver.config.exterior_surfaces[0];
            let t_out = env.weather.outdoor_temp_c;
            let balance = |t_zone_c: f64| {
                let (_, h_out_live, u_live) = expected_live_window_skin(
                    &info,
                    t_out,
                    t_zone_c,
                    env.weather.wind_speed_m_s,
                    env.weather.wind_dir_deg,
                );
                let sky_w = expected_window_sky_w(&info, &env, u_live, h_out_live);
                t_zone_c - t_out - sky_w / (u_live * info.area_m2)
            };
            let mut lo = -50.0_f64;
            let mut hi = 50.0_f64;
            assert!(balance(lo) * balance(hi) < 0.0);
            for _ in 0..200 {
                let mid = 0.5 * (lo + hi);
                if balance(lo) * balance(mid) <= 0.0 {
                    hi = mid;
                } else {
                    lo = mid;
                }
            }
            let t_exact = 0.5 * (lo + hi);
            solver.x[0] = t_exact;

            let mut u = DVector::from_vec(vec![t_out, 0.0]);
            solver
                .apply_exterior_longwave_inputs_iterative(&mut u, &env)
                .unwrap();
            solver.build_coupling().unwrap();
            let mut scratch = WoodburyScratch::new(1, solver.coupling_buf.len());
            let mut next = DVector::zeros(1);
            solver
                .model
                .step_with_column_coupling_into(
                    &solver.x,
                    &u,
                    &solver.coupling_buf,
                    &mut scratch,
                    &mut next,
                )
                .unwrap();

            assert!(
                (next[0] - t_exact).abs() < 1e-10,
                "dt={dt_s}s: live window step moved the exact steady state {t_exact:.12} C \
                 to {:.12} C (error {:.3e} K)",
                next[0],
                (next[0] - t_exact).abs()
            );
        }
    }

    /// Horizontal fenestration follows the same live balance through the
    /// DOE-2 horizontal/forced-convection branch, rather than merely changing
    /// its sky view factor.
    #[test]
    fn skylight_heat_loss_responds_to_live_exterior_wind_speed() {
        let run = |wind_speed_m_s: f64| {
            let mut env = window_lwr_env();
            env.weather.sky_temp_c = env.weather.outdoor_temp_c;
            env.weather.wind_speed_m_s = wind_speed_m_s;
            env.weather.wind_dir_deg = 180.0;
            let mut solver = windows_lwr_solver_with_tilt_at_dt(&[(2.0, 12.0)], 0.0, &env, 60.0);
            solver
                .resolve_new(
                    &hares_types::PortSlots::default(),
                    &env,
                    std::time::Duration::from_secs(60),
                )
                .unwrap()
                .zone_temperatures_c[0]
                .1
        };
        let calm = run(0.5);
        let windy = run(10.0);
        assert!(
            calm > windy,
            "a calm skylight must retain more heat than a windy one: calm {calm} C, windy {windy} C"
        );
    }

    /// Each outdoor window contributes its own baseline and live residual to
    /// the zone's conduction diagnostic. Sharing a zone column must not drop
    /// or duplicate either window's correction.
    #[test]
    fn window_conduction_diagnostic_sums_live_deltas_for_each_window() {
        let mut env = window_lwr_env();
        env.weather.wind_speed_m_s = 4.0;
        env.weather.wind_dir_deg = 210.0;
        let mut solver = windows_lwr_solver_at_dt(&[(1.5, 4.0), (2.0, 8.0)], &env, 60.0);
        let update = solver
            .resolve_new(
                &hares_types::PortSlots::default(),
                &env,
                std::time::Duration::from_secs(60),
            )
            .unwrap();
        let t_zone = update.zone_temperatures_c[0].1;
        let t_out = env.weather.outdoor_temp_c;
        let mut expected_w = 0.0;
        for info in &solver.config.exterior_surfaces {
            let (_, _, u_live) = expected_live_window_skin(
                info,
                t_out,
                env.zones[0].temperature_c,
                env.weather.wind_speed_m_s,
                env.weather.wind_dir_deg,
            );
            expected_w += u_live * info.area_m2 * (t_out - t_zone);
            let r_in_plus_glass =
                1.0 / info.u_factor_w_m2_k - window_exterior_film_r_nfrc(info.u_factor_w_m2_k);
            let h_out_base = if info.h_out_w_m2_k >= 1.0 {
                info.h_out_w_m2_k
            } else {
                H_OUT_ASHRAE_PEAK
            };
            let u_base = 1.0 / (r_in_plus_glass + 1.0 / h_out_base);
            let delta_ua = (u_live - u_base) * info.area_m2;
            assert!(
                solver
                    .window_live_delta_ua_buf
                    .iter()
                    .any(|(_, _, delta)| (delta - delta_ua).abs() < 1e-9),
                "window {} is missing its own live conductance residual {delta_ua}",
                info.surface_id
            );
        }
        assert!(
            (solver.component_gains().window_heat_gain_w - expected_w).abs() < 1e-6,
            "two windows must report their summed live conduction {expected_w:.6} W, got {:.6} W",
            solver.component_gains().window_heat_gain_w
        );
    }

    /// A configured boundary diagnostic owns only its own window's live
    /// residual. Another window on the same zone may still participate in the
    /// solve without being folded into the diagnosed boundary's flux.
    #[test]
    fn window_conduction_diagnostic_excludes_undiagnosed_windows() {
        let mut env = window_lwr_env();
        env.weather.wind_speed_m_s = 4.0;
        env.weather.wind_dir_deg = 210.0;
        let template = windows_lwr_solver_at_dt(&[(1.5, 4.0), (2.0, 8.0)], &env, 60.0);
        let mut config = template.config.clone();
        config.boundary_diagnostics.truncate(1);
        let mut solver = crate::thermal_solver::ThermalSolver::new(
            template.model.clone(),
            template.wiring.clone(),
            config,
            60.0,
            &env,
            22.0,
        )
        .unwrap();
        let update = solver
            .resolve_new(
                &hares_types::PortSlots::default(),
                &env,
                std::time::Duration::from_secs(60),
            )
            .unwrap();
        let t_zone = update.zone_temperatures_c[0].1;
        let info = &solver.config.exterior_surfaces[0];
        let (_, _, u_live) = expected_live_window_skin(
            info,
            env.weather.outdoor_temp_c,
            env.zones[0].temperature_c,
            env.weather.wind_speed_m_s,
            env.weather.wind_dir_deg,
        );
        let expected_w = u_live * info.area_m2 * (env.weather.outdoor_temp_c - t_zone);
        assert!(
            (solver.component_gains().window_heat_gain_w - expected_w).abs() < 1e-6,
            "only the diagnosed window should contribute {expected_w:.6} W, got {:.6} W",
            solver.component_gains().window_heat_gain_w
        );
    }

    /// A diagnostic in a live-window zone must name its owning surface.
    /// Accepting `None` here would silently report only the static baseline.
    #[test]
    fn window_diagnostic_requires_surface_identity_for_live_window() {
        let env = window_lwr_env();
        let template = windows_lwr_solver_at_dt(&[(1.5, 4.0), (2.0, 8.0)], &env, 60.0);
        let mut config = template.config.clone();
        config.boundary_diagnostics.truncate(1);
        let crate::thermal_solver::BoundaryDiagnosticInfo::SteadyState { surface_id, .. } =
            &mut config.boundary_diagnostics[0]
        else {
            unreachable!("the fixture creates steady-state diagnostics")
        };
        *surface_id = None;

        let result = crate::thermal_solver::ThermalSolver::new(
            template.model.clone(),
            template.wiring.clone(),
            config,
            60.0,
            &env,
            22.0,
        );
        let Err(err) = result else {
            panic!("a live-window diagnostic without surface identity must be rejected");
        };
        let message = err.to_string();
        assert!(
            message.contains("zone 1") && message.contains("surface_id"),
            "the rejection must identify the missing surface identity, got: {message}"
        );
    }

    /// Build two independently solved zones, each with one live outdoor
    /// window and its surface-owned conduction diagnostic.
    fn two_zone_windows_lwr_solver(
        mut env: EnvironmentState,
    ) -> (EnvironmentState, crate::thermal_solver::ThermalSolver) {
        use std::collections::HashMap;

        use crate::state_space::{OutputMapping, StateSpaceModel};
        use crate::thermal_solver::{
            BoundaryCategory, BoundaryDiagnosticInfo, DrivingTemp, ExteriorSurfaceInfo,
            StateSpaceWiring, ThermalSolverConfig,
        };
        use hares_types::ZoneId;
        use nalgebra::DMatrix;

        env.zones.push(hares_types::ZoneState {
            id: ZoneId(2),
            temperature_c: 8.0,
            humidity_ratio: 0.004,
            volume_m3: 200.0,
        });
        let u_factor = 3.0;
        let r_in_plus_glass = 1.0 / u_factor - window_exterior_film_r_nfrc(u_factor);
        let u_base = |h_out: f64| 1.0 / (r_in_plus_glass + 1.0 / h_out);
        let c = 50_000.0;
        let areas = [4.0, 8.0];
        let h_outs = [1.5, 2.0];
        let a_c = DMatrix::from_row_slice(
            2,
            2,
            &[
                -u_base(h_outs[0]) * areas[0] / c,
                0.0,
                0.0,
                -u_base(h_outs[1]) * areas[1] / c,
            ],
        );
        let b_c = DMatrix::from_row_slice(
            2,
            3,
            &[
                u_base(h_outs[0]) * areas[0] / c,
                1.0 / c,
                0.0,
                u_base(h_outs[1]) * areas[1] / c,
                0.0,
                1.0 / c,
            ],
        );
        let model = StateSpaceModel::from_continuous(
            &a_c,
            &b_c,
            60.0,
            &OutputMapping {
                output_count: 2,
                node_to_output: vec![(0, 0, 1.0), (1, 1, 1.0)],
                input_to_output: vec![],
            },
        )
        .unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0), (ZoneId(2), 1)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0), (ZoneId(2), 1)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1), (ZoneId(2), 2)]),
            outdoor_temp_input_indices: vec![0],
            ..Default::default()
        };
        let exterior_surfaces = (0..2)
            .map(|index| ExteriorSurfaceInfo {
                surface_id: 100 + index as u32,
                state_index: index,
                input_index: index + 1,
                area_m2: areas[index],
                emissivity: 0.84,
                tilt_deg: 90.0,
                azimuth_deg: 180.0,
                rad_frac: 0.0,
                rad_res_k_w: 0.0,
                local_wind_factor: 1.0,
                roughness_factor: 1.67,
                baseline_conductance_w_k: 0.0,
                absorptance: 0.0,
                boundary_category: Some(BoundaryCategory::Window),
                u_factor_w_m2_k: u_factor,
                h_out_w_m2_k: h_outs[index],
                sky_dome_factor: 1.0,
            })
            .collect::<Vec<_>>();
        let boundary_diagnostics = exterior_surfaces
            .iter()
            .map(|info| BoundaryDiagnosticInfo::SteadyState {
                zone_id: ZoneId((info.state_index + 1) as u16),
                ua_w_k: u_base(info.h_out_w_m2_k) * info.area_m2,
                driving_temp: DrivingTemp::Outdoor,
                category: BoundaryCategory::Window,
                surface_id: Some(info.surface_id),
            })
            .collect();
        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            window_zone_ids: HashMap::from([(100, ZoneId(1)), (101, ZoneId(2))]),
            exterior_surfaces,
            boundary_diagnostics,
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let solver =
            crate::thermal_solver::ThermalSolver::new(model, wiring, config, 60.0, &env, 22.0)
                .unwrap();
        (env, solver)
    }

    /// The builder represents a non-exterior inter-zone window by a
    /// steady-state diagnostic without a live exterior surface. Once every
    /// outdoor window owns its diagnostic, that extra static diagnostic must
    /// neither block construction nor absorb either window's live residual.
    #[test]
    fn interzone_window_diagnostic_preserves_owned_live_window_deltas() {
        let mut env = window_lwr_env();
        env.weather.wind_speed_m_s = 4.0;
        env.weather.wind_dir_deg = 210.0;
        let (env, template) = two_zone_windows_lwr_solver(env);
        let mut config = template.config.clone();
        let mut interzone = config.boundary_diagnostics[0].clone();
        let crate::thermal_solver::BoundaryDiagnosticInfo::SteadyState {
            ua_w_k,
            driving_temp,
            surface_id,
            ..
        } = &mut interzone
        else {
            unreachable!("the fixture creates steady-state diagnostics")
        };
        let interzone_ua_w_k = 3.0;
        *ua_w_k = interzone_ua_w_k;
        *driving_temp = crate::thermal_solver::DrivingTemp::Zone(hares_types::ZoneId(2));
        *surface_id = None;
        config.boundary_diagnostics.push(interzone);

        let mut solver = crate::thermal_solver::ThermalSolver::new(
            template.model.clone(),
            template.wiring.clone(),
            config,
            60.0,
            &env,
            22.0,
        )
        .expect("an unowned inter-zone diagnostic coexists with owned outdoor diagnostics");
        let pre_step_zone_c = [solver.x[0], solver.x[1]];
        let update = solver
            .resolve_new(
                &hares_types::PortSlots::default(),
                &env,
                std::time::Duration::from_secs(60),
            )
            .unwrap();
        let zone_temp = |zone_id| {
            update
                .zone_temperatures_c
                .iter()
                .find(|(id, _)| *id == zone_id)
                .map(|(_, temp)| *temp)
                .expect("the zone has a solved temperature")
        };
        let t_zone_1 = zone_temp(hares_types::ZoneId(1));
        let t_zone_2 = zone_temp(hares_types::ZoneId(2));
        let t_out = env.weather.outdoor_temp_c;
        let mut expected_w = interzone_ua_w_k * (t_zone_2 - t_zone_1);
        #[cfg(any(debug_assertions, feature = "observe_detailed"))]
        {
            let surface_diagnostics = &solver.component_gains().ext_surface_diag;
            assert_eq!(surface_diagnostics.len(), 2);
        }
        for info in &solver.config.exterior_surfaces {
            let (_, _, u_live) = expected_live_window_skin(
                info,
                t_out,
                pre_step_zone_c[info.state_index],
                env.weather.wind_speed_m_s,
                env.weather.wind_dir_deg,
            );
            let t_zone = zone_temp(hares_types::ZoneId((info.state_index + 1) as u16));
            expected_w += u_live * info.area_m2 * (t_out - t_zone);
        }
        assert!(
            (solver.component_gains().window_heat_gain_w - expected_w).abs() < 1e-6,
            "owned live windows plus the static inter-zone diagnostic should report \
             {expected_w:.6} W, got {:.6} W",
            solver.component_gains().window_heat_gain_w
        );
    }

    /// A surface-owned diagnostic must also belong to that surface's zone.
    /// Otherwise the live residual for one window is evaluated against a
    /// different zone's air temperature and silently corrupts both reports.
    #[test]
    fn window_diagnostic_rejects_surface_zone_mismatch() {
        let (env, template) = two_zone_windows_lwr_solver(window_lwr_env());
        let mut config = template.config.clone();
        let crate::thermal_solver::BoundaryDiagnosticInfo::SteadyState { zone_id, .. } =
            &mut config.boundary_diagnostics[0]
        else {
            unreachable!("the fixture creates steady-state diagnostics")
        };
        *zone_id = hares_types::ZoneId(2);

        let result = crate::thermal_solver::ThermalSolver::new(
            template.model.clone(),
            template.wiring.clone(),
            config,
            60.0,
            &env,
            22.0,
        );
        let Err(err) = result else {
            panic!("a diagnostic for window 100 must not use zone 2's temperature");
        };
        let message = err.to_string();
        assert!(
            message.contains("window surface 100") && message.contains("zone 2"),
            "the rejection must identify the surface/zone mismatch, got: {message}"
        );
    }

    /// The live runtime window branch solves the live exterior skin film and
    /// conductance, scales the sky correction by live `U / h_out`, and routes
    /// the conductance residual `(U_live - U_base) * A` through the Woodbury
    /// coupling against the baseline film from `info.h_out_w_m2_k`.
    #[test]
    fn window_lwr_uses_computed_h_out_not_fallback() {
        let env = window_lwr_env();

        let mut solver_1_5 = window_lwr_solver(1.5, &env);
        let mut solver_0 = window_lwr_solver(0.0, &env);
        let mut u_1_5 = DVector::zeros(solver_1_5.model.input_dim());
        let mut u_0 = DVector::zeros(solver_0.model.input_dim());

        solver_1_5
            .apply_exterior_longwave_inputs_iterative(&mut u_1_5, &env)
            .unwrap();
        solver_0
            .apply_exterior_longwave_inputs_iterative(&mut u_0, &env)
            .unwrap();

        let info = solver_1_5.config.exterior_surfaces[0];
        let t_zone_c = solver_1_5.x[0];
        let (_t_surface, h_out_live, u_live) = expected_live_window_skin(
            &info,
            env.weather.outdoor_temp_c,
            t_zone_c,
            env.weather.wind_speed_m_s,
            env.weather.wind_dir_deg,
        );
        assert!(
            (h_out_live - 1.5).abs() > 0.5 && (h_out_live - H_OUT_ASHRAE_PEAK).abs() > 1.0,
            "the solved live h_out {h_out_live:.4} must come from the exterior skin balance"
        );

        let expected_sky = expected_window_sky_w(&info, &env, u_live, h_out_live);
        assert!(
            (u_1_5[1] - expected_sky).abs() < 1e-6,
            "live window sky correction should be {expected_sky:.6} W, got {:.6} W",
            u_1_5[1]
        );
        assert!(
            (u_0[1] - u_1_5[1]).abs() < 1e-9,
            "the live sky correction is independent of the static baseline film"
        );

        let r_in_plus_glass =
            1.0 / info.u_factor_w_m2_k - window_exterior_film_r_nfrc(info.u_factor_w_m2_k);
        let u_base_1_5 = 1.0 / (r_in_plus_glass + 1.0 / 1.5);
        let u_base_floored = 1.0 / (r_in_plus_glass + 1.0 / H_OUT_ASHRAE_PEAK);
        let expected_delta_1_5 = (u_live - u_base_1_5) * info.area_m2;
        let expected_delta_0 = (u_live - u_base_floored) * info.area_m2;
        assert_eq!(solver_1_5.lwr_coupling_buf.len(), 1);
        assert_eq!(solver_0.lwr_coupling_buf.len(), 1);
        let (state_idx, input_idx, delta_1_5, driving_1_5) = solver_1_5.lwr_coupling_buf[0];
        assert_eq!((state_idx, input_idx), (info.state_index, info.input_index));
        assert_eq!(driving_1_5.to_bits(), env.weather.outdoor_temp_c.to_bits());
        assert!(
            (delta_1_5 - expected_delta_1_5).abs() < 1e-9,
            "computed-baseline Woodbury delta should be {expected_delta_1_5:.6} W/K, got {delta_1_5:.6}"
        );
        let delta_0 = solver_0.lwr_coupling_buf[0].2;
        assert!(
            (delta_0 - expected_delta_0).abs() < 1e-9,
            "fallback-baseline Woodbury delta should be {expected_delta_0:.6} W/K, got {delta_0:.6}"
        );
        assert_eq!(
            solver_1_5.window_live_delta_ua_buf,
            vec![(info.surface_id, state_idx, delta_1_5)]
        );
        assert_eq!(
            solver_0.window_live_delta_ua_buf,
            vec![(info.surface_id, state_idx, delta_0)]
        );

        // Wind raises the live exterior film and conductance and strengthens
        // the sky correction relative to the calm baseline.
        let mut windy_env = env.clone();
        windy_env.weather.wind_speed_m_s = 5.0;
        let mut windy = window_lwr_solver(1.5, &windy_env);
        let mut u_windy = DVector::zeros(windy.model.input_dim());
        windy
            .apply_exterior_longwave_inputs_iterative(&mut u_windy, &windy_env)
            .unwrap();
        let (_, h_out_windy, u_windy_live) = expected_live_window_skin(
            &info,
            windy_env.weather.outdoor_temp_c,
            windy.x[0],
            windy_env.weather.wind_speed_m_s,
            windy_env.weather.wind_dir_deg,
        );
        assert!(h_out_windy > h_out_live);
        assert!(u_windy_live > u_live);
        let expected_windy_sky =
            expected_window_sky_w(&info, &windy_env, u_windy_live, h_out_windy);
        assert!((u_windy[1] - expected_windy_sky).abs() < 1e-6);
        assert!(u_windy[1].abs() < u_1_5[1].abs());
        assert!(windy.lwr_coupling_buf[0].2 > delta_1_5);
    }

    /// Guard-condition regression: a sub-floor baseline h_out (`0.0`) falls
    /// back to the ASHRAE peak coefficient through `h_out_base`, so its
    /// baseline conductance `u_base` and the Woodbury residual `(U_live -
    /// U_base) * A` use 34 W/(m^2*K) rather than dividing by zero.
    #[test]
    fn window_lwr_falls_back_to_ashrae_below_guard() {
        let env = window_lwr_env();
        let mut solver = window_lwr_solver(0.0, &env);
        let mut u = DVector::zeros(solver.model.input_dim());
        solver
            .apply_exterior_longwave_inputs_iterative(&mut u, &env)
            .unwrap();

        let info = solver.config.exterior_surfaces[0];
        let (_t_surface, h_out_live, u_live) = expected_live_window_skin(
            &info,
            env.weather.outdoor_temp_c,
            solver.x[0],
            env.weather.wind_speed_m_s,
            env.weather.wind_dir_deg,
        );
        let expected_sky = expected_window_sky_w(&info, &env, u_live, h_out_live);
        assert!(
            (u[1] - expected_sky).abs() < 1e-6,
            "h_out=0.0: live sky correction should use U_live/h_out_live, \
             expected {expected_sky:.6} W, got {:.6} W",
            u[1]
        );

        let r_in_plus_glass =
            1.0 / info.u_factor_w_m2_k - window_exterior_film_r_nfrc(info.u_factor_w_m2_k);
        let u_base_floored = 1.0 / (r_in_plus_glass + 1.0 / H_OUT_ASHRAE_PEAK);
        let expected_delta = (u_live - u_base_floored) * info.area_m2;
        let delta = solver.lwr_coupling_buf[0].2;
        assert!(
            (delta - expected_delta).abs() < 1e-9,
            "h_out=0.0: Woodbury delta must use the ASHRAE fallback baseline {expected_delta:.6}, \
             got {delta:.6}"
        );
    }

    /// Build a minimal one-zone `ThermalSolver` with one or more OPAQUE
    /// exterior surfaces on the iterative skin-solve path (rad_frac > 0),
    /// with the exact parallel rad_res and the static baseline conductance
    /// consistent with its `r_film`.
    fn iterative_wall_solver_with_surfaces(
        env: &EnvironmentState,
        extra_surface_ids: &[u32],
    ) -> crate::thermal_solver::ThermalSolver {
        use std::collections::HashMap;

        use crate::state_space::{OutputMapping, StateSpaceModel};
        use crate::thermal_solver::{
            BoundaryCategory, ExteriorSurfaceInfo, StateSpaceWiring, ThermalSolverConfig,
        };
        use hares_types::ZoneId;
        use nalgebra::DMatrix;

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
            ..Default::default()
        };

        let base = ExteriorSurfaceInfo {
            surface_id: 200,
            state_index: 0,
            input_index: 1,
            area_m2: 12.0,
            emissivity: 0.9,
            tilt_deg: 90.0,
            azimuth_deg: 180.0,
            rad_frac: 0.5,
            rad_res_k_w: 0.05,
            local_wind_factor: 1.0,
            roughness_factor: 1.67,
            baseline_conductance_w_k: 12.0 / 0.03,
            absorptance: 0.8,
            boundary_category: Some(BoundaryCategory::Wall),
            u_factor_w_m2_k: 0.0,
            h_out_w_m2_k: 1.0 / 0.03,
            sky_dome_factor: 1.0,
        };
        let exterior_surfaces = std::iter::once(base)
            .chain(
                extra_surface_ids
                    .iter()
                    .map(|&surface_id| ExteriorSurfaceInfo { surface_id, ..base }),
            )
            .collect();
        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            exterior_surfaces,
            ..ThermalSolverConfig::new(ZoneId(1))
        };

        crate::thermal_solver::ThermalSolver::new(model, wiring, config, 60.0, env, 22.0).unwrap()
    }

    fn iterative_wall_solver(env: &EnvironmentState) -> crate::thermal_solver::ThermalSolver {
        iterative_wall_solver_with_surfaces(env, &[])
    }

    /// An environment like `window_lwr_env` with the sky and air
    /// temperatures the caller picks.
    fn iterative_wall_env(t_air_c: f64, t_sky_c: f64) -> EnvironmentState {
        let mut env = window_lwr_env();
        env.weather.outdoor_temp_c = t_air_c;
        env.weather.sky_temp_c = t_sky_c;
        env
    }

    /// The safeguarded-Newton skin solve closes the live solar + longwave +
    /// dynamic-convection balance and uses the warm start only as an initial
    /// guess: a different seed reaches the same fixed point.
    #[test]
    fn iterative_skin_solve_closes_live_balance_and_ignores_warm_start() {
        let mut env = iterative_wall_env(-15.0, -30.0);
        env.weather.solar_irradiance = vec![hares_types::SurfaceIrradiance {
            surface_id: 200,
            direct_w_m2: 400.0,
            diffuse_w_m2: 50.0,
            reflected_w_m2: 25.0,
            angle_of_incidence_rad: 0.4,
        }];
        let mut solver = iterative_wall_solver(&env);
        solver.refresh_solar_slot_map(&env);

        let info = solver.config.exterior_surfaces[0];
        let t_node_c = solver.x[0];
        let t_air_c = env.weather.outdoor_temp_c;
        let t_air_k4 = (t_air_c + CELSIUS_TO_KELVIN).powi(4);
        let t_sky_k4 = (env.weather.sky_temp_c + CELSIUS_TO_KELVIN).powi(4);
        let f_sky = sky_view_factor(info.tilt_deg);
        let beta = beta_factor(info.tilt_deg);
        let e_factor = info.emissivity * STEFAN_BOLTZMANN * info.area_m2;
        let irr = &env.weather.solar_irradiance[0];
        let solar_w = info.absorptance
            * info.area_m2
            * (irr.direct_w_m2 + irr.diffuse_w_m2 + irr.reflected_w_m2);
        let h_lwr_inj = e_factor * ((1.0 - beta * f_sky) * t_air_k4 + beta * f_sky * t_sky_k4);
        let t_surf_init = info.rad_frac * t_node_c + (1.0 - info.rad_frac) * t_air_c;
        let cos_tilt = libm::cos(info.tilt_deg.to_radians());
        let forced = doe2_live_forced_h(
            info.tilt_deg,
            info.azimuth_deg,
            env.weather.wind_dir_deg,
            env.weather.wind_speed_m_s,
            info.local_wind_factor,
        );

        let mut u = DVector::zeros(solver.model.input_dim());
        solver
            .apply_exterior_longwave_inputs_iterative(&mut u, &env)
            .unwrap();
        let solved_t_surf = solver.exterior_surface_temps[0];

        let h_live = doe2_exterior_convection_and_derivative(
            info.tilt_deg,
            cos_tilt,
            forced,
            info.roughness_factor,
            solved_t_surf,
            t_air_c,
        )
        .h_w_m2_k;
        let delta_q_conv =
            (h_live * info.area_m2 - info.baseline_conductance_w_k) * (t_air_c - solved_t_surf);
        let q_lwr = h_lwr_inj - e_factor * (solved_t_surf + CELSIUS_TO_KELVIN).powi(4);
        let residual =
            solved_t_surf - t_surf_init - (solar_w + q_lwr + delta_q_conv) * info.rad_res_k_w;
        assert!(
            residual.abs() < 1e-8,
            "solved skin must close the live balance, residual {residual:.3e} K"
        );
        let expected_injected = (solar_w + q_lwr + delta_q_conv) * info.rad_frac;
        assert!(
            (u[info.input_index] - expected_injected).abs() < 1e-6,
            "injected flux {:.6} W must match the live balance share {:.6} W",
            u[info.input_index],
            expected_injected
        );
        assert_eq!(solver.opaque_exterior_solar_w.to_bits(), solar_w.to_bits());
        assert!((solver.opaque_exterior_lwr_w - q_lwr).abs() < 1e-6);

        // A different warm start seeds Newton differently but reaches the same
        // certified root.
        solver.exterior_surface_temps[0] = 80.0;
        let mut u2 = DVector::zeros(solver.model.input_dim());
        solver
            .apply_exterior_longwave_inputs_iterative(&mut u2, &env)
            .unwrap();
        assert!(
            (solver.exterior_surface_temps[0] - solved_t_surf).abs() < 1e-8,
            "warm start must be an initial guess only: {} vs {solved_t_surf}",
            solver.exterior_surface_temps[0]
        );
        assert!((u2[info.input_index] - u[info.input_index]).abs() < 1e-6);
    }

    /// The sub-floor `h_out` fallback is a construction-time property of the
    /// surface, so its warning is emitted once at solver construction rather
    /// than on every transient step.
    #[test]
    fn window_h_out_fallback_warns_once_at_construction_not_each_step() {
        let env = window_lwr_env();
        let capture = WarningCapture::new("natural convection floor");
        let guard = capture.install();
        let mut solver = window_lwr_solver(0.0, &env);
        assert_eq!(
            capture.count(),
            1,
            "construction must emit the sub-floor fallback warning once"
        );
        let mut u = DVector::zeros(solver.model.input_dim());
        solver
            .apply_exterior_longwave_inputs_iterative(&mut u, &env)
            .unwrap();
        solver
            .apply_exterior_longwave_inputs_iterative(&mut u, &env)
            .unwrap();
        assert_eq!(
            capture.count(),
            1,
            "per-step window evaluation must not re-emit the construction-time warning"
        );
        drop(guard);
    }

    /// The observe diagnostics report the iteration count and the certified
    /// bracket width and residual of the safeguarded-Newton solve.
    #[cfg(feature = "observe")]
    #[test]
    fn skin_solver_reports_iterations_and_certified_diagnostics() {
        let mild = iterative_wall_env(-15.0, -15.0);
        let mut solver = iterative_wall_solver(&mild);
        let swung = iterative_wall_env(-15.0, 40.0);
        solver
            .prepare_inputs(&hares_types::PortSlots::default(), &swung)
            .unwrap();

        let gains = solver.component_gains();
        assert!(
            gains.skin_solver_iterations > 0,
            "a solved iterative skin must report its safeguarded-Newton iterations"
        );
        assert!(
            gains.max_skin_bracket_k <= 1e-10,
            "the certified bracket must close within x_tol, got {}",
            gains.max_skin_bracket_k
        );
        assert!(
            gains.max_skin_residual_k < 1e-5,
            "the certified residual must be tiny, got {}",
            gains.max_skin_residual_k
        );
    }

    /// Guard threshold boundary: h_out = 1.0 W/(m²·K) (exactly at the guard)
    /// must use the computed coefficient as the static baseline; h_out = 0.99
    /// (just below) must trigger the ASHRAE fallback. Under design-day sizing
    /// the baseline `U_base / h_out_base` scaling shows the threshold directly;
    /// at runtime the same baseline changes the Woodbury conductance residual.
    #[test]
    fn window_lwr_guard_threshold_applied_at_h_out_one() {
        let env = window_lwr_env();

        let mut solver_1_0 = window_lwr_solver(1.0, &env);
        let mut solver_0_99 = window_lwr_solver(0.99, &env);
        let mut u_design_1_0 = DVector::zeros(solver_1_0.model.input_dim());
        let mut u_design_0_99 = DVector::zeros(solver_0_99.model.input_dim());
        solver_1_0
            .apply_exterior_longwave_forcing(
                &mut u_design_1_0,
                env.weather.outdoor_temp_c,
                env.weather.sky_temp_c,
                &[],
            )
            .unwrap();
        solver_0_99
            .apply_exterior_longwave_forcing(
                &mut u_design_0_99,
                env.weather.outdoor_temp_c,
                env.weather.sky_temp_c,
                &[],
            )
            .unwrap();

        let info = solver_1_0.config.exterior_surfaces[0];
        let r_in_plus_glass =
            1.0 / info.u_factor_w_m2_k - window_exterior_film_r_nfrc(info.u_factor_w_m2_k);
        let u_base_1_0 = 1.0 / (r_in_plus_glass + 1.0);
        let u_base_floored = 1.0 / (r_in_plus_glass + 1.0 / H_OUT_ASHRAE_PEAK);
        let expected_1_0 = expected_window_sky_w(&info, &env, u_base_1_0, 1.0);
        let expected_fallback =
            expected_window_sky_w(&info, &env, u_base_floored, H_OUT_ASHRAE_PEAK);
        assert!(
            (u_design_1_0[1] - expected_1_0).abs() < 1e-6,
            "h_out=1.0 (at guard): design-day baseline should be {expected_1_0:.6} W, \
             got {:.6} W",
            u_design_1_0[1]
        );
        assert!(
            (u_design_0_99[1] - expected_fallback).abs() < 1e-6,
            "h_out=0.99 (below guard): design-day fallback should be {expected_fallback:.6} W, \
             got {:.6} W",
            u_design_0_99[1]
        );

        let mut u_live_1_0 = DVector::zeros(solver_1_0.model.input_dim());
        let mut u_live_0_99 = DVector::zeros(solver_0_99.model.input_dim());
        solver_1_0
            .apply_exterior_longwave_inputs_iterative(&mut u_live_1_0, &env)
            .unwrap();
        solver_0_99
            .apply_exterior_longwave_inputs_iterative(&mut u_live_0_99, &env)
            .unwrap();
        let (_t_surface, _h_out_live, u_live) = expected_live_window_skin(
            &info,
            env.weather.outdoor_temp_c,
            solver_1_0.x[0],
            env.weather.wind_speed_m_s,
            env.weather.wind_dir_deg,
        );
        let delta_1_0 = solver_1_0.lwr_coupling_buf[0].2;
        let delta_0_99 = solver_0_99.lwr_coupling_buf[0].2;
        let expected_delta_1_0 = (u_live - u_base_1_0) * info.area_m2;
        let expected_delta_0_99 = (u_live - u_base_floored) * info.area_m2;
        assert!((delta_1_0 - expected_delta_1_0).abs() < 1e-9);
        assert!((delta_0_99 - expected_delta_0_99).abs() < 1e-9);
        assert!(
            (u_live_1_0[1] - u_live_0_99[1]).abs() < 1e-9,
            "the live sky correction is independent of the baseline guard branch"
        );
    }

    // ── Opaque rad_frac == 0 Woodbury LWR coupling ─────────────────────────
    //
    // Tests that the linearised LWR for opaque surfaces with no RC film node
    // is correctly routed through the full-column coupling mechanism:
    //   1. No B·u injection (u[input_index] unchanged)
    //   2. lwr_coupling_buf receives (state_idx, input_idx, h_rad, T_eff)
    //   3. The scalar-column next-step temperature matches the closed form:
    //      x_next = (N·x + B·u + b·h_rad·T_eff) / (1 + b·h_rad)
    //   4. Linearised flux equals full T⁴ flux at the linearisation point

    /// Build a minimal one-zone solver with a single opaque exterior surface
    /// having rad_frac == 0 (no RC film node). The surface is a 20 m² wall
    /// at emissivity 0.9, tilt 90° (vertical), with the caller's baseline
    /// exterior film conductance [W/K].
    fn opaque_lwr_solver(
        baseline_conductance_w_k: f64,
        env: &EnvironmentState,
    ) -> crate::thermal_solver::ThermalSolver {
        use std::collections::HashMap;

        use crate::state_space::{OutputMapping, StateSpaceModel};
        use crate::thermal_solver::{
            BoundaryCategory, ExteriorSurfaceInfo, StateSpaceWiring, ThermalSolverConfig,
        };
        use hares_types::ZoneId;
        use nalgebra::DMatrix;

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
            ..Default::default()
        };

        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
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
                baseline_conductance_w_k,
                absorptance: 0.0,
                boundary_category: Some(BoundaryCategory::Wall),
                u_factor_w_m2_k: 0.0,
                h_out_w_m2_k: 5.0,
                sky_dome_factor: 1.0,
            }],
            ..ThermalSolverConfig::new(ZoneId(1))
        };

        crate::thermal_solver::ThermalSolver::new(model, wiring, config, 60.0, env, 20.0).unwrap()
    }

    /// Verify that the opaque rad_frac == 0 branch routes radiative exchange
    /// through the semi-implicit coupling and injects the live convection
    /// delta explicitly into `u` for both negative and positive `DeltaG`.
    #[test]
    fn opaque_lwr_rad_frac_zero_routes_through_coupling_and_injects_convection_delta() {
        let env = window_lwr_env();
        let t_air_c = env.weather.outdoor_temp_c;
        let forced = doe2_live_forced_h(90.0, 180.0, env.weather.wind_dir_deg, 0.0, 1.0);

        for label in ["negative delta G", "positive delta G"] {
            let reference = opaque_lwr_solver(100.0, &env);
            let t_node_c = reference.x[0];
            let h_live = doe2_exterior_convection_and_derivative(
                90.0,
                libm::cos(90.0_f64.to_radians()),
                forced,
                1.67,
                t_node_c,
                t_air_c,
            )
            .h_w_m2_k;
            let g_live = h_live * 20.0;
            let baseline = if label == "negative delta G" {
                g_live + 50.0
            } else {
                (g_live - 50.0).max(0.0)
            };
            let mut solver = opaque_lwr_solver(baseline, &env);
            let mut u = nalgebra::DVector::zeros(2);
            u[0] = t_air_c;
            solver
                .apply_exterior_longwave_inputs_iterative(&mut u, &env)
                .unwrap();
            let expected_delta_q = (g_live - baseline) * (t_air_c - t_node_c);
            assert!(
                (u[1] - expected_delta_q).abs() < 1e-6,
                "{label}: u[input_index] must carry the explicit convection delta {expected_delta_q:.6} W, got {:.6} W",
                u[1]
            );
            assert!(
                u[1].abs() > 1.0,
                "{label}: the case must exercise a nonzero convection delta"
            );
        }

        let mut solver = opaque_lwr_solver(100.0, &env);
        let mut u = nalgebra::DVector::zeros(2);
        u[0] = t_air_c;
        solver
            .apply_exterior_longwave_inputs_iterative(&mut u, &env)
            .unwrap();

        // 2. lwr_coupling_buf must have one entry.
        assert_eq!(
            solver.lwr_coupling_buf.len(),
            1,
            "opaque rad_frac==0: lwr_coupling_buf must have exactly 1 entry"
        );

        let (state_idx, input_idx, h_rad, t_eff_c) = solver.lwr_coupling_buf[0];
        assert_eq!(state_idx, 0, "state_idx must be 0");
        assert_eq!(input_idx, 1, "input_idx must be 1");
        assert!(
            h_rad > 0.0,
            "h_rad must be positive (4·ε·σ·A·T³ > 0), got {h_rad}"
        );

        // 3. Linearised flux must equal full T⁴ flux at the linearisation point.
        let t_surf_c = solver.x[0];
        let f_sky = sky_view_factor(90.0);
        let beta = beta_factor(90.0);
        let surface = ExteriorSurface {
            area_m2: 20.0,
            emissivity: 0.9,
            sky_view_factor: f_sky,
            beta,
        };
        let q_lw_full = exterior_longwave_w(&surface, -30.0, -15.0, t_surf_c);
        let q_lw_linearised = h_rad * (t_eff_c - t_surf_c);
        assert_eq!(
            solver.opaque_exterior_lwr_w.to_bits(),
            q_lw_full.to_bits(),
            "the prepared view factors must preserve the full-flux diagnostic bit for bit"
        );
        assert!(
            (q_lw_full - q_lw_linearised).abs() < 1e-3,
            "linearised flux ({q_lw_linearised:.6} W) must equal full T⁴ flux ({q_lw_full:.6} W)"
        );

        // 4. h_rad must match the analytical formula 4·ε·σ·A·T_surf³.
        let t_surf_k = t_surf_c + CELSIUS_TO_KELVIN;
        let e_factor = 0.9 * STEFAN_BOLTZMANN * 20.0;
        let h_rad_expected = 4.0 * e_factor * t_surf_k.powi(3);
        assert_eq!(
            h_rad.to_bits(),
            h_rad_expected.to_bits(),
            "the prepared e_factor must preserve h_rad bit for bit"
        );
        let t_air_k4 = (-15.0 + CELSIUS_TO_KELVIN).powi(4);
        let t_sky_k4 = (-30.0 + CELSIUS_TO_KELVIN).powi(4);
        let h_lwr_inj = e_factor * ((1.0 - beta * f_sky) * t_air_k4 + beta * f_sky * t_sky_k4);
        let t_eff_expected = (h_lwr_inj / h_rad_expected + 0.75 * t_surf_k) - CELSIUS_TO_KELVIN;
        assert_eq!(
            t_eff_c.to_bits(),
            t_eff_expected.to_bits(),
            "the prepared beta*f_sky factor must preserve T_eff bit for bit"
        );
    }

    /// A direct-node surface must reject a non-finite live convection
    /// evaluation just as the eliminated-skin solve does, rather than
    /// accepting a NaN input vector as a successful prepare.
    #[test]
    fn direct_node_non_finite_convection_fails_closed_with_surface_context() {
        let mut env = window_lwr_env();
        env.weather.wind_speed_m_s = f64::NAN;
        let mut solver = opaque_lwr_solver(100.0, &env);
        let err = solver
            .prepare_inputs(&hares_types::PortSlots::default(), &env)
            .expect_err("a non-finite direct-node convection delta must fail closed");
        let message = err.to_string();
        assert!(
            message.contains("exterior surface 200") && message.contains("non-finite"),
            "the failure must name the surface and its non-finite convection, got: {message}"
        );
    }

    /// A failed environment build must not commit the skin temperatures
    /// computed before the failure. The prepare phase's warm start is the
    /// pre-step state whether the build succeeds or fails, and a corrected
    /// retry must match a solver that never saw the malformed weather.
    #[test]
    fn failed_skin_solve_restores_the_exterior_warm_start() {
        let mut valid_env = iterative_wall_env(-15.0, -30.0);
        valid_env.weather.solar_irradiance = vec![
            hares_types::SurfaceIrradiance {
                surface_id: 200,
                direct_w_m2: 400.0,
                diffuse_w_m2: 50.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.4,
            },
            hares_types::SurfaceIrradiance {
                surface_id: 201,
                direct_w_m2: 300.0,
                diffuse_w_m2: 25.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.4,
            },
        ];
        let mut invalid_env = valid_env.clone();
        invalid_env.weather.solar_irradiance[1].direct_w_m2 = f64::NAN;
        let ports = hares_types::PortSlots::default();
        let mut solver = iterative_wall_solver_with_surfaces(&valid_env, &[201]);
        let before = solver.snapshot_state();

        let err = solver
            .prepare_inputs(&ports, &invalid_env)
            .expect_err("non-finite weather on the second surface must fail");
        assert!(
            err.to_string().contains("exterior skin 201"),
            "the failure must name the surface that could not solve: {err}"
        );
        assert_eq!(
            solver.snapshot_state(),
            before,
            "a failed prepare must leave the complete persisted solver state untouched"
        );

        let recovered = solver
            .resolve_new(&ports, &valid_env, std::time::Duration::from_secs(60))
            .expect("corrected weather retries successfully");
        let mut control = iterative_wall_solver_with_surfaces(&valid_env, &[201]);
        let expected = control
            .resolve_new(&ports, &valid_env, std::time::Duration::from_secs(60))
            .expect("the clean control step succeeds");
        assert_eq!(
            recovered, expected,
            "a corrected retry must match the clean step"
        );
        assert_eq!(
            solver.snapshot_state(),
            control.snapshot_state(),
            "a corrected retry must match the clean post-step state"
        );
    }

    /// A failed solve after a successful prepare must invalidate the earlier
    /// environment capture. Otherwise an identical retry can adopt the prior
    /// weather's inputs instead of failing closed again. The failure must be
    /// finite: non-finite weather never satisfies the bitwise identity check.
    #[test]
    fn failed_skin_solve_invalidates_previous_environment_capture() {
        let ports = hares_types::PortSlots::default();
        let valid_env = iterative_wall_env(-15.0, -30.0);
        let mut solver = iterative_wall_solver(&valid_env);
        solver
            .prepare_inputs(&ports, &valid_env)
            .expect("the initial valid capture succeeds");

        let mut unbracketable = valid_env.clone();
        unbracketable.weather.solar_irradiance = vec![hares_types::SurfaceIrradiance {
            surface_id: 200,
            direct_w_m2: 1.0e8,
            diffuse_w_m2: 0.0,
            reflected_w_m2: 0.0,
            angle_of_incidence_rad: 0.4,
        }];
        solver
            .prepare_inputs(&ports, &unbracketable)
            .expect_err("the finite unbracketable balance must fail");
        let error = solver
            .prepare_inputs(&ports, &unbracketable)
            .expect_err("an identical retry must not reuse the earlier valid capture");
        assert!(
            error.to_string().contains("exterior skin 200"),
            "the retry must report the failing surface, got: {error}"
        );
    }

    /// The live window balance must reject malformed wind at the weather
    /// boundary rather than feeding it into the DOE-2 branch and fixed point.
    #[test]
    fn non_finite_wind_fails_closed_for_window_skin() {
        for (wind_speed_m_s, wind_dir_deg, field) in
            [(f64::NAN, 180.0, "wind_speed"), (4.0, f64::NAN, "wind_dir")]
        {
            let mut env = window_lwr_env();
            env.weather.wind_speed_m_s = wind_speed_m_s;
            env.weather.wind_dir_deg = wind_dir_deg;
            let mut solver = window_lwr_solver(2.0, &env);
            let err = solver
                .prepare_inputs(&hares_types::PortSlots::default(), &env)
                .expect_err("non-finite window wind must fail closed");
            let message = err.to_string();
            assert!(
                message.contains("surface 100") && message.contains(field),
                "the window wind failure must name the surface and {field}, got: {message}"
            );
        }
    }

    /// A NaN wind direction must not silently select the leeward branch on
    /// either opaque application path.
    #[test]
    fn non_finite_wind_direction_fails_closed_on_both_opaque_paths() {
        let mut env = window_lwr_env();
        env.weather.wind_dir_deg = f64::NAN;
        for mut solver in [opaque_lwr_solver(100.0, &env), iterative_wall_solver(&env)] {
            let err = solver
                .prepare_inputs(&hares_types::PortSlots::default(), &env)
                .expect_err("a non-finite wind direction must fail closed");
            assert!(
                err.to_string().contains("wind_dir"),
                "the failure must name the invalid wind direction, got: {err}"
            );
        }
    }

    /// Verify that the single-column Woodbury LWR coupling produces the correct
    /// next-step temperature: x_next = (N·x + B·u + b·h_rad·T_eff) / (1 + b·h_rad).
    /// The implicit column operator is stable for any timestep; the warmup
    /// regression test (`hpxml_path_applies_default_warmup` at 1-hour
    /// timesteps) verifies this end-to-end.
    #[test]
    fn opaque_lwr_coupling_next_step_matches_scalar_closed_form() {
        let env = window_lwr_env();
        let mut solver = opaque_lwr_solver(100.0, &env);

        // Apply LWR and build coupling.
        let mut u = nalgebra::DVector::zeros(2);
        u[0] = env.weather.outdoor_temp_c;
        solver
            .apply_exterior_longwave_inputs_iterative(&mut u, &env)
            .unwrap();
        solver.build_coupling().unwrap();

        // Verify coupling_buf has 1 entry (from LWR, no infiltration in this config).
        assert!(
            !solver.coupling_buf.is_empty(),
            "coupling_buf must not be empty after build_coupling"
        );

        let coupling = solver.coupling_buf[0];
        assert_eq!(coupling.state_idx, 0, "coupling state index must be 0");

        // Verify the coupling carries the linearised conductance and effective
        // driving temperature directly.
        let (_, _, h_rad, t_eff_c) = solver.lwr_coupling_buf[0];
        let b_coeff = solver.model.b_eff()[(0, 1)];
        assert_eq!(coupling.input_col, 1);
        assert!(
            (coupling.conductance_w_k - h_rad).abs() < 1e-12,
            "coupling conductance ({:.10}) must match h_rad ({h_rad:.10})",
            coupling.conductance_w_k
        );
        assert!(
            (coupling.driving_temp_c - t_eff_c).abs() < 1e-9,
            "coupling driving temperature ({:.10}) must match T_eff ({t_eff_c:.10})",
            coupling.driving_temp_c
        );

        // Verify the closed-form row: x_next = (N·x + B·u + b·h_rad·T_eff) / (1 + d)
        // where B·u includes ALL input columns (outdoor temp + zone sensible).
        let n = solver.model.n_mat()[(0, 0)];
        let b00 = solver.model.b_eff()[(0, 0)];
        let b01 = solver.model.b_eff()[(0, 1)];
        let b_u_full = b00 * u[0] + b01 * u[1];
        let x0 = solver.x[0];
        let d = h_rad * b_coeff;
        let rhs = n * x0 + b_u_full + b_coeff * h_rad * t_eff_c;
        let x_next_expected = rhs / (1.0 + d);

        // Run the actual full-column Woodbury step.
        let mut scratch = crate::state_space::WoodburyScratch::new(
            solver.model.state_dim(),
            solver.coupling_buf.len(),
        );
        let mut buf = nalgebra::DVector::zeros(solver.model.state_dim());
        solver
            .model
            .step_with_column_coupling_into(
                &solver.x,
                &u,
                &solver.coupling_buf,
                &mut scratch,
                &mut buf,
            )
            .unwrap();

        assert!(
            (buf[0] - x_next_expected).abs() < 1e-4,
            "x_next ({:.10}) must match scalar Woodbury closed form ({:.10})",
            buf[0],
            x_next_expected
        );
    }

    /// First-principles closure test for the iterative exterior-radiation
    /// solve (rad_frac > 0 path).
    ///
    /// The exterior skin is an eliminated (capacitance-free) node between the
    /// convection-only exterior film R_f and the outermost material
    /// half-layer R_h. Its exact steady balance is:
    ///
    ///   (T_s − T_air)/R_f + (T_s − T_node)/R_h = S + q_lwr(T_s)
    ///
    /// Expanding around the no-flux divider temperature
    /// t_init = rad_frac·T_node + (1−rad_frac)·T_air gives the fixed point
    ///
    ///   T_s = t_init + (S + q_lwr)·R_par,   R_par = (R_f·R_h)/(R_f + R_h)
    ///
    /// — the *parallel* combination, not the bare film resistance. With the
    /// parallel form, the current-divider injection (Q·rad_frac into the
    /// outer RC node) is exactly consistent with the series conductance path
    /// at every state, not just at steady state.
    ///
    /// Geometry chosen so R_h ≈ R_f (thin residential skin — wood siding,
    /// stucco, metal; ASHRAE 140 case 600 wall construction), which is where
    /// the bare-film approximation is worst.
    #[test]
    fn iterative_skin_temperature_satisfies_exact_skin_balance() {
        use crate::state_space::{OutputMapping, StateSpaceModel};
        use crate::thermal_solver::{
            BoundaryCategory, ExteriorSurfaceInfo, StateSpaceWiring, ThermalSolverConfig,
        };
        use hares_types::ZoneId;
        use nalgebra::DMatrix;
        use std::collections::HashMap;

        let area_m2 = 20.0;
        let r_film = 0.03; // m²K/W (windy exterior film)
        let r_half = 0.05; // m²K/W (outer half-layer: wood-siding-class skin)
        let emissivity = 0.9;
        let absorptance = 0.6;
        let t_air = 35.0;
        let t_sky = 15.0;
        let t_node = 25.0;
        let poa_w_m2 = 900.0;

        let rad_frac = r_film / (r_film + r_half);
        // The contract under test: `solver_builder` must emit the PARALLEL
        // combination (R_f·R_h)/(R_f+R_h)/A — the exact eliminated-skin
        // resistance. The bare-film form R_f/A over-drives the skin
        // temperature (OCHRE's res_material >> res_film approximation breaks
        // down precisely in the R_h ≈ R_f regime exercised here).
        let rad_res_k_w = (r_film * r_half / (r_film + r_half)) / area_m2;

        let a_c = DMatrix::from_row_slice(1, 1, &[-1e-4]);
        let b_c = DMatrix::from_row_slice(1, 2, &[1e-4, 1e-5]);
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
            ..Default::default()
        };
        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            exterior_surfaces: vec![ExteriorSurfaceInfo {
                surface_id: 200,
                state_index: 0,
                input_index: 1,
                area_m2,
                emissivity,
                tilt_deg: 0.0, // horizontal: sky_view_factor = 1, beta = 1
                azimuth_deg: 180.0,
                rad_frac,
                rad_res_k_w,
                local_wind_factor: 1.0,
                roughness_factor: 1.67,
                baseline_conductance_w_k: area_m2 / r_film,
                absorptance,
                boundary_category: Some(BoundaryCategory::Roof),
                u_factor_w_m2_k: 0.0,
                h_out_w_m2_k: 1.0 / r_film,
                sky_dome_factor: 1.0,
            }],
            ..ThermalSolverConfig::new(ZoneId(1))
        };

        let mut env = window_lwr_env();
        env.weather.outdoor_temp_c = t_air;
        env.weather.ground_temp_c = t_air;
        env.weather.sky_temp_c = t_sky;
        env.weather.solar_irradiance = vec![hares_types::SurfaceIrradiance {
            surface_id: 200,
            direct_w_m2: 700.0,
            diffuse_w_m2: 200.0,
            reflected_w_m2: 0.0,
            angle_of_incidence_rad: 0.5,
        }];

        let mut solver =
            crate::thermal_solver::ThermalSolver::new(model, wiring, config, 60.0, &env, 25.0)
                .unwrap();
        solver.x[0] = t_node;
        // Direct callers of the apply functions must refresh the per-step
        // irradiance resolution first (production rebuilds it in
        // `build_input_vector`).
        solver.refresh_solar_slot_map(&env);

        let mut u = DVector::zeros(2);
        solver
            .apply_exterior_longwave_inputs_iterative(&mut u, &env)
            .unwrap();
        let t_skin_solver = solver.exterior_surface_temps[0];

        // Exact live skin balance: the static film cancels against the
        // convection delta, leaving conduction plus live convection balanced
        // by absorbed solar and net longwave:
        //   (T−T_node)/R_h + h_live(T)·A·(T−T_air) − S − q_lwr(T) = 0
        // (horizontal roof: f_sky = 1, beta = 1, so q_lwr = εσA(T_sky⁴ − T⁴)).
        let r_h = r_half / area_m2; // K/W
        let solar_w = absorptance * area_m2 * poa_w_m2;
        let e_factor = emissivity * STEFAN_BOLTZMANN * area_m2;
        let t_sky_k4 = (t_sky + CELSIUS_TO_KELVIN).powi(4);
        let q_lwr = |t_c: f64| -> f64 { e_factor * (t_sky_k4 - (t_c + CELSIUS_TO_KELVIN).powi(4)) };
        let live_h = |t_c: f64| -> f64 {
            doe2_exterior_convection_and_derivative(0.0, 1.0, 0.0, 1.67, t_c, t_air).h_w_m2_k
        };
        let balance = |t_c: f64| -> f64 {
            (t_c - t_node) / r_h + live_h(t_c) * area_m2 * (t_c - t_air) - solar_w - q_lwr(t_c)
        };
        let mut lo = -100.0_f64;
        let mut hi = 200.0_f64;
        assert!(balance(lo) * balance(hi) < 0.0);
        for _ in 0..5000 {
            let mid = 0.5 * (lo + hi);
            if balance(lo) * balance(mid) <= 0.0 {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        let t_exact = 0.5 * (lo + hi);
        assert!(
            balance(t_exact).abs() < 1e-5,
            "bisection of the exact skin balance did not converge: residual={:.2e} W",
            balance(t_exact)
        );

        // (1) The converged skin temperature must match the exact balance.
        assert!(
            (t_skin_solver - t_exact).abs() < 0.05,
            "iterative skin temp {t_skin_solver:.3}°C must match exact skin-balance \
             solution {t_exact:.3}°C within 0.05 K (residual of exact balance at \
             solver value: {:.2} W)",
            balance(t_skin_solver)
        );

        // (2) The injection into the outer RC node must equal the exact
        // divider share of the total live skin flux (solar + LWR + dynamic
        // convection delta), evaluated at the exact skin temperature.
        let delta_q_conv_exact = (live_h(t_exact) * area_m2 - area_m2 / r_film) * (t_air - t_exact);
        let q_total_exact = solar_w + q_lwr(t_exact) + delta_q_conv_exact;
        let injected_expected = q_total_exact * rad_frac;
        assert!(
            (u[1] - injected_expected).abs() / injected_expected.abs() < 0.01,
            "injected flux {:.1} W must match exact divider share {:.1} W",
            u[1],
            injected_expected
        );
    }

    /// The runtime zone-wiring fallbacks (index-0 attribution,
    /// 20 °C substitution) are gone — construction must reject the states
    /// that used to engage them, with the zone named.
    #[test]
    fn construction_rejects_missing_indoor_zone_wiring_with_zone_named() {
        use std::collections::HashMap;

        use crate::state_space::{OutputMapping, StateSpaceModel};
        use crate::thermal_solver::{
            BoundaryCategory, BoundaryDiagnosticInfo, DrivingTemp, StateSpaceWiring,
            ThermalSolverConfig,
        };
        use hares_types::ZoneId;
        use nalgebra::DMatrix;

        let a_c = DMatrix::from_row_slice(1, 1, &[-1e-4]);
        let b_c = DMatrix::from_row_slice(1, 2, &[1e-4, 1e-5]);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();

        // Indoor zone 1 with boundary diagnostics configured, but the
        // wiring has NO zone_output_indices entry — the pre-fix runtime
        // silently attributed diagnostics to output 0.
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ..Default::default()
        };
        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            boundary_diagnostics: vec![BoundaryDiagnosticInfo::SteadyState {
                zone_id: ZoneId(1),
                ua_w_k: 20.0,
                driving_temp: DrivingTemp::Outdoor,
                category: BoundaryCategory::Wall,
                surface_id: None,
            }],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let env = window_lwr_env();
        let err =
            crate::thermal_solver::ThermalSolver::new(model, wiring, config, 60.0, &env, 22.0)
                .expect_err("diagnostics without a zone output index must be rejected");
        assert!(
            err.to_string().contains("indoor zone 1")
                && err.to_string().contains("zone_output_indices"),
            "error must name the zone and the missing map, got: {err}"
        );
    }

    /// An interior-LWR zone absent from the environment used to be
    /// silently substituted with 20 °C at runtime; construction must reject
    /// it with the zone named.
    #[test]
    fn construction_rejects_interior_lwr_zone_absent_from_env() {
        use std::collections::HashMap;

        use crate::state_space::{OutputMapping, StateSpaceModel};
        use crate::thermal_solver::{InteriorLwrZoneConfig, StateSpaceWiring, ThermalSolverConfig};
        use hares_types::ZoneId;
        use nalgebra::DMatrix;

        let a_c = DMatrix::from_row_slice(1, 1, &[-1e-4]);
        let b_c = DMatrix::from_row_slice(1, 2, &[1e-4, 1e-5]);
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
            c_zone_j_k: HashMap::from([(ZoneId(1), 1e5)]),
            outdoor_temp_input_indices: vec![0],
            ..Default::default()
        };
        // Zone 9 has LWR surfaces configured but does not exist in env.
        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            interior_lwr_zones: vec![InteriorLwrZoneConfig {
                zone_id: ZoneId(9),
                surfaces: vec![],
                scriptf: None,
            }],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let env = window_lwr_env();
        let err =
            crate::thermal_solver::ThermalSolver::new(model, wiring, config, 60.0, &env, 22.0)
                .expect_err("LWR zone absent from env must be rejected");
        assert!(
            err.to_string().contains("zone 9") && err.to_string().contains("not present"),
            "error must name the absent zone, got: {err}"
        );
    }

    /// The construction-time wiring contract ("out-of-range indices...
    /// fails fast with the offending surface named, instead of silently
    /// mis-wiring") must cover the ground-node wiring too. A
    /// `ground_temp_input_indices` entry beyond the model's input dimension
    /// passes the ground-depth presence check (the depth IS in
    /// `ground_drivers`) but breaks the cache/drivers
    /// parallelism: `apply_outdoor_inputs` skips the out-of-range column
    /// (`if idx < u.len()`), so `cached_ground_temps_c` never receives that
    /// depth's entry, and the first step's per-boundary accumulation hits
    /// the `expect` whose message claims the lookup was "validated at
    /// ThermalSolver construction" — a mid-run panic on a wiring error the
    /// construction validation exists to reject.
    #[test]
    fn construction_rejects_out_of_range_ground_input_index_with_depth_named() {
        use std::collections::HashMap;

        use crate::state_space::{OutputMapping, StateSpaceModel};
        use crate::thermal_solver::{
            BoundaryCategory, BoundaryDiagnosticInfo, DrivingTemp, StateSpaceWiring,
            ThermalSolverConfig,
        };
        use hares_types::ZoneId;
        use nalgebra::DMatrix;

        let a_c = DMatrix::from_row_slice(1, 1, &[-1e-4]);
        let b_c = DMatrix::from_row_slice(1, 2, &[1e-4, 1e-5]); // input_dim = 2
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
            // Column 5 does not exist (input_dim = 2): the depth itself is
            // registered, so the presence check alone cannot catch it.
            ground_temp_input_indices: vec![5],
            ground_drivers: vec![crate::boundary_rc::GroundDriver::legacy_kusuda(2.0)],
            ..Default::default()
        };
        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            boundary_diagnostics: vec![BoundaryDiagnosticInfo::SteadyState {
                zone_id: ZoneId(1),
                ua_w_k: 20.0,
                driving_temp: DrivingTemp::Ground(crate::boundary_rc::GroundDriver::legacy_kusuda(
                    2.0,
                )),
                category: BoundaryCategory::Wall,
                surface_id: None,
            }],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let env = window_lwr_env();
        let err =
            crate::thermal_solver::ThermalSolver::new(model, wiring, config, 60.0, &env, 22.0)
                .expect_err("out-of-range ground input index must be rejected at construction");
        assert!(
            err.to_string().contains("ground") && err.to_string().contains('5'),
            "error must name the ground wiring and the offending index, got: {err}"
        );
    }

    /// Ground input wiring must be parallel: `ground_temp_input_indices`
    /// and `ground_drivers` in lockstep. A length mismatch
    /// (e.g. one valid index registered against two depths) passes the
    /// depth-presence check — the diagnostic's depth IS in the list — but
    /// the runtime cache is built by zipping the two vecs, so the extra
    /// depth has no cache entry and the per-boundary accumulation hits the
    /// same "validated at ThermalSolver construction" `expect` mid-run.
    /// Pins the construction parallelism check.
    #[test]
    fn construction_rejects_non_parallel_ground_input_wiring() {
        use std::collections::HashMap;

        use crate::state_space::{OutputMapping, StateSpaceModel};
        use crate::thermal_solver::{
            BoundaryCategory, BoundaryDiagnosticInfo, DrivingTemp, StateSpaceWiring,
            ThermalSolverConfig,
        };
        use hares_types::ZoneId;
        use nalgebra::DMatrix;

        let a_c = DMatrix::from_row_slice(1, 1, &[-1e-4]);
        let b_c = DMatrix::from_row_slice(1, 2, &[1e-4, 1e-5]);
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
            // One VALID index registered against two depths: the diag's
            // depth (8.0) is present in the depths list, so the presence
            // check alone passes — only the parallelism check catches it.
            ground_temp_input_indices: vec![0],
            ground_drivers: vec![
                crate::boundary_rc::GroundDriver::legacy_kusuda(2.0),
                crate::boundary_rc::GroundDriver::legacy_kusuda(8.0),
            ],
            ..Default::default()
        };
        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            boundary_diagnostics: vec![BoundaryDiagnosticInfo::SteadyState {
                zone_id: ZoneId(1),
                ua_w_k: 20.0,
                driving_temp: DrivingTemp::Ground(crate::boundary_rc::GroundDriver::legacy_kusuda(
                    8.0,
                )),
                category: BoundaryCategory::Wall,
                surface_id: None,
            }],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let env = window_lwr_env();
        let err =
            crate::thermal_solver::ThermalSolver::new(model, wiring, config, 60.0, &env, 22.0)
                .expect_err("non-parallel ground input wiring must be rejected at construction");
        assert!(
            err.to_string().contains("parallel"),
            "error must name the parallelism violation, got: {err}"
        );
    }

    /// An out-of-range `outdoor_temp_input_indices` entry is the SILENT
    /// sibling of the ground-index bomb: every consumer guards with
    /// `if idx < u.len()` and skips (`apply_outdoor_inputs`,
    /// `initialize_steady_state`), so no panic ever fires — the outdoor
    /// driving column is simply never written and stays 0.0, and the
    /// building silently simulates against a phantom 0 °C outdoor
    /// boundary. The construction contract ("out-of-range indices... fail
    /// fast... instead of silently mis-wiring") must cover it.
    #[test]
    fn construction_rejects_out_of_range_outdoor_input_index() {
        use std::collections::HashMap;

        use crate::state_space::{OutputMapping, StateSpaceModel};
        use crate::thermal_solver::{StateSpaceWiring, ThermalSolverConfig};
        use hares_types::ZoneId;
        use nalgebra::DMatrix;

        let a_c = DMatrix::from_row_slice(1, 1, &[-1e-4]);
        let b_c = DMatrix::from_row_slice(1, 2, &[1e-4, 1e-5]); // input_dim = 2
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
            // Column 9 does not exist (input_dim = 2): guarded skips in
            // apply_outdoor_inputs and initialize_steady_state mean the
            // outdoor column is silently never driven.
            outdoor_temp_input_indices: vec![9],
            ..Default::default()
        };
        let config = ThermalSolverConfig {
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let env = window_lwr_env();
        let err =
            crate::thermal_solver::ThermalSolver::new(model, wiring, config, 60.0, &env, 22.0)
                .expect_err("out-of-range outdoor input index must be rejected at construction");
        assert!(
            err.to_string().contains("outdoor") && err.to_string().contains('9'),
            "error must name the outdoor wiring and the offending index, got: {err}"
        );
    }

    /// An out-of-range `zone_output_indices` VALUE passes the construction
    /// presence check (which only tests that the indoor zone has an entry)
    /// and detonates mid-run: the per-boundary accumulation indexes
    /// `y_next[zone_output_idx]` unguarded, so the first step panics with a
    /// bare index-out-of-bounds instead of a construction error naming the
    /// zone. Same class as the ground-index bomb: presence checked, range
    /// not.
    #[test]
    fn construction_rejects_out_of_range_zone_output_index() {
        use std::collections::HashMap;

        use crate::state_space::{OutputMapping, StateSpaceModel};
        use crate::thermal_solver::{
            BoundaryCategory, BoundaryDiagnosticInfo, DrivingTemp, StateSpaceWiring,
            ThermalSolverConfig,
        };
        use hares_types::ZoneId;
        use nalgebra::DMatrix;

        let a_c = DMatrix::from_row_slice(1, 1, &[-1e-4]);
        let b_c = DMatrix::from_row_slice(1, 2, &[1e-4, 1e-5]);
        let mapping = OutputMapping {
            output_count: 1, // the only valid output index is 0
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();

        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            // Entry exists (passes the presence check) but points beyond
            // the single output.
            zone_output_indices: HashMap::from([(ZoneId(1), 7)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ..Default::default()
        };
        // Diagnostics non-empty so the presence check engages on the map.
        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            boundary_diagnostics: vec![BoundaryDiagnosticInfo::SteadyState {
                zone_id: ZoneId(1),
                ua_w_k: 20.0,
                driving_temp: DrivingTemp::Outdoor,
                category: BoundaryCategory::Wall,
                surface_id: None,
            }],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let env = window_lwr_env();
        let err =
            crate::thermal_solver::ThermalSolver::new(model, wiring, config, 60.0, &env, 22.0)
                .expect_err("out-of-range zone output index must be rejected at construction");
        assert!(
            err.to_string().contains("output") && err.to_string().contains('7'),
            "error must name the output wiring and the offending index, got: {err}"
        );
    }

    /// The construction-time range pass over `StateSpaceWiring` rejects an
    /// out-of-range VALUE in every index-bearing map — not just the two maps
    /// (zone output, outdoor temperature) pinned by their own tests above.
    /// The unpinned branches share the pass but fail through distinct modes
    /// when absent: zone-state and solar indices arm a deferred panic /
    /// silently dropped solar, and zone-sensible / indoor-temperature
    /// indices are guard-and-skipped everywhere, so their injections vanish
    /// silently (all zone-air gains discarded; the zone-air-balance
    /// residual corrupted). One test over the shared pass, one case per
    /// remaining branch; each error must name its wiring and index.
    #[test]
    fn construction_rejects_out_of_range_value_in_every_remaining_wiring_map() {
        use std::collections::HashMap;

        use crate::state_space::{OutputMapping, StateSpaceModel};
        use crate::thermal_solver::{StateSpaceWiring, ThermalSolverConfig};
        use hares_types::ZoneId;
        use nalgebra::DMatrix;

        let build_model = || {
            let a_c = DMatrix::from_row_slice(1, 1, &[-1e-4]);
            let b_c = DMatrix::from_row_slice(1, 2, &[1e-4, 1e-5]); // input_dim = 2
            let mapping = OutputMapping {
                output_count: 1,
                node_to_output: vec![(0, 0, 1.0)],
                input_to_output: vec![],
            };
            StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap()
        };
        let base_wiring = || StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ..Default::default()
        };

        let mut state_case = base_wiring();
        state_case.zone_state_indices = HashMap::from([(ZoneId(1), 7)]); // state_dim = 1
        let mut sensible_case = base_wiring();
        sensible_case.zone_sensible_input_indices = HashMap::from([(ZoneId(1), 9)]);
        let mut indoor_case = base_wiring();
        indoor_case.indoor_temp_input_indices = vec![9];
        let mut solar_case = base_wiring();
        solar_case.solar_input_indices = HashMap::from([(42, 9)]);

        let cases: [(&str, StateSpaceWiring); 4] = [
            ("state index", state_case),
            ("sensible-heat input index", sensible_case),
            ("indoor temperature input index", indoor_case),
            ("solar input index", solar_case),
        ];
        for (name_fragment, wiring) in cases {
            let config = ThermalSolverConfig {
                ..ThermalSolverConfig::new(ZoneId(1))
            };
            let env = window_lwr_env();
            let err = crate::thermal_solver::ThermalSolver::new(
                build_model(),
                wiring,
                config,
                60.0,
                &env,
                22.0,
            )
            .expect_err("out-of-range wiring value must be rejected at construction");
            let msg = err.to_string();
            assert!(
                msg.contains(name_fragment) && msg.contains("out of range"),
                "error for the '{name_fragment}' branch must name the wiring and \
                 say why, got: {msg}"
            );
        }
    }

    /// Two exterior surfaces sharing a DEDICATED injection column (not a
    /// zone's additive sensible-heat column, where sharing is legitimate)
    /// must be rejected at construction: one surface's flux would land in
    /// the other's column. `ThermalSolverConfig::validate` deliberately
    /// cannot see this (it is wiring-aware); the check lives in
    /// `ThermalSolver::new` and had no pinning test.
    #[test]
    fn construction_rejects_duplicate_dedicated_exterior_input_column() {
        use std::collections::HashMap;

        use crate::state_space::{OutputMapping, StateSpaceModel};
        use crate::thermal_solver::{
            BoundaryCategory, ExteriorSurfaceInfo, StateSpaceWiring, ThermalSolverConfig,
        };
        use hares_types::ZoneId;
        use nalgebra::DMatrix;

        let surface = |surface_id: u32| ExteriorSurfaceInfo {
            surface_id,
            state_index: 0,
            input_index: 1, // both surfaces share dedicated column 1
            area_m2: 20.0,
            emissivity: 0.9,
            tilt_deg: 90.0,
            azimuth_deg: 180.0,
            rad_frac: 0.0, // non-iterative path: no skin wiring needed
            rad_res_k_w: 0.0,
            local_wind_factor: 1.0,
            roughness_factor: 1.67,
            baseline_conductance_w_k: 0.0,
            absorptance: 0.7,
            boundary_category: Some(BoundaryCategory::Wall),
            u_factor_w_m2_k: 0.0,
            h_out_w_m2_k: 33.0,
            sky_dome_factor: 1.0,
        };

        let a_c = DMatrix::from_row_slice(1, 1, &[-1e-4]);
        let b_c = DMatrix::from_row_slice(1, 3, &[1e-4, 1e-5, 1e-6]); // input_dim = 3
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 2)]),
            outdoor_temp_input_indices: vec![0],
            ..Default::default()
        };
        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            exterior_surfaces: vec![surface(10), surface(11)],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let env = window_lwr_env();
        let err =
            crate::thermal_solver::ThermalSolver::new(model, wiring, config, 60.0, &env, 22.0)
                .expect_err("duplicate dedicated exterior input column must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("duplicate") && msg.contains("input_index 1"),
            "error must name the duplicated column, got: {msg}"
        );
    }

    /// The prepared view factors must reproduce the direct tilt/area
    /// computations bit for bit: the substitution of precomputed constants
    /// for the per-step expressions must not perturb a single ULP.
    #[test]
    fn prepared_exterior_view_factors_match_direct_computation_bit_for_bit() {
        use crate::thermal_solver::{BoundaryCategory, ExteriorSurfaceInfo};

        for &(tilt_deg, area_m2, emissivity) in
            &[(90.0, 12.0, 0.84), (0.0, 20.0, 0.9), (45.0, 5.0, 0.7)]
        {
            let info = ExteriorSurfaceInfo {
                surface_id: 100,
                state_index: 0,
                input_index: 1,
                area_m2,
                emissivity,
                tilt_deg,
                azimuth_deg: 180.0,
                rad_frac: 0.0,
                rad_res_k_w: 0.0,
                local_wind_factor: 1.0,
                roughness_factor: 1.67,
                baseline_conductance_w_k: 0.0,
                absorptance: 0.0,
                boundary_category: Some(BoundaryCategory::Wall),
                u_factor_w_m2_k: 0.0,
                h_out_w_m2_k: 5.0,
                sky_dome_factor: 1.0,
            };
            let prep = PreparedExteriorSurface::new(&info, false, 0.0, None);
            let f_sky = sky_view_factor(tilt_deg);
            let beta = beta_factor(tilt_deg);
            assert_eq!(prep.f_sky.to_bits(), f_sky.to_bits());
            assert_eq!(prep.beta.to_bits(), beta.to_bits());
            assert_eq!(prep.beta_f_sky.to_bits(), (beta * f_sky).to_bits());
            assert_eq!(
                prep.e_factor.to_bits(),
                (emissivity * STEFAN_BOLTZMANN * area_m2).to_bits()
            );
            assert_eq!(
                prep.window_sky_coeff.to_bits(),
                (emissivity * STEFAN_BOLTZMANN * beta * f_sky).to_bits()
            );
        }
    }

    /// A minimal one-zone solver with an interior two-surface LWR zone, for
    /// the lag-telemetry gate test. The surfaces share one input column; the
    /// test reads the lag map, not the injection.
    fn interior_lwr_debug_solver(env: &EnvironmentState) -> crate::thermal_solver::ThermalSolver {
        use std::collections::HashMap;

        use crate::state_space::{OutputMapping, StateSpaceModel};
        use crate::thermal_solver::{
            InteriorLwrZoneConfig, InteriorSurfaceInfo, StateSpaceWiring, ThermalSolverConfig,
        };
        use hares_types::ZoneId;
        use nalgebra::DMatrix;

        let a_c = DMatrix::from_row_slice(2, 2, &[-1.0 / 50_000.0, 0.0, 0.0, -1.0 / 40_000.0]);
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
            outdoor_temp_input_indices: vec![0],
            ..Default::default()
        };
        let mut zone = InteriorLwrZoneConfig {
            zone_id: ZoneId(1),
            surfaces: vec![
                InteriorSurfaceInfo {
                    state_index: 0,
                    input_index: 1,
                    area_m2: 10.0,
                    azimuth_deg: 0.0,
                    tilt_deg: 90.0,
                    emissivity: 0.9,
                    radiation_frac: 0.5,
                    rad_res_k_w: 100.0,
                    solar_absorptance: 0.0,
                    is_floor: false,
                    driving_temp: None,
                },
                InteriorSurfaceInfo {
                    state_index: 1,
                    input_index: 1,
                    area_m2: 10.0,
                    azimuth_deg: 0.0,
                    tilt_deg: 90.0,
                    emissivity: 0.9,
                    radiation_frac: 0.5,
                    rad_res_k_w: 100.0,
                    solar_absorptance: 0.0,
                    is_floor: false,
                    driving_temp: None,
                },
            ],
            scriptf: None,
        };
        zone.compute_scriptf();
        let config = ThermalSolverConfig {
            interior_lwr_zones: vec![zone],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        crate::thermal_solver::ThermalSolver::new(model, wiring, config, 60.0, env, 20.0).unwrap()
    }

    /// The interior-LWR zone-temperature lag map is bookkeeping for a DEBUG
    /// event no production subscriber consumes. With DEBUG disabled the pass
    /// leaves it at its construction-time value; with a DEBUG subscriber
    /// installed the pass records the step's committed zone temperature.
    #[test]
    fn interior_lwr_lag_map_is_gated_behind_debug() {
        let zone = hares_types::ZoneId(1);
        let env = window_lwr_env();
        let mut solver = interior_lwr_debug_solver(&env);
        let seeded = solver.prev_zone_temps_c.get(&zone).copied();

        // No subscriber: DEBUG is disabled, so the map does not advance even
        // though the committed zone temperature has changed.
        let mut changed = env.clone();
        changed.zones[0].temperature_c = env.zones[0].temperature_c + 4.0;
        let mut u = DVector::zeros(2);
        solver
            .apply_interior_longwave_inputs(&mut u, &changed)
            .unwrap();
        assert_eq!(
            solver.prev_zone_temps_c.get(&zone).copied(),
            seeded,
            "with DEBUG disabled the lag map must not advance"
        );

        // A DEBUG subscriber enables the gate: the pass records the current
        // committed zone temperature and emits the lag event.
        let subscriber = WarningCapture::new("lag observable");
        let guard = subscriber.install();
        solver
            .apply_interior_longwave_inputs(&mut u, &changed)
            .unwrap();
        drop(guard);
        assert_eq!(
            solver.prev_zone_temps_c.get(&zone).copied(),
            Some(changed.zones[0].temperature_c),
            "with DEBUG enabled the lag map must record the committed zone temperature"
        );
        assert!(
            subscriber.count() > 0,
            "with DEBUG enabled the changed zone temperature must emit the lag event"
        );
    }

    /// The early-certified continuation reuses the local fast path's exact
    /// balance samples and reproduces the full-bracket kernel's root, fluxes,
    /// residual, derivative, bracket width, and iteration count bit for bit on
    /// warm starts that need more than the two local Newton attempts.
    #[test]
    fn skin_continuation_reuses_local_samples_and_matches_full_bracket_bits() {
        use crate::thermal_solver::{BoundaryCategory, ExteriorSurfaceInfo};

        let info = ExteriorSurfaceInfo {
            surface_id: 200,
            state_index: 0,
            input_index: 1,
            area_m2: 12.0,
            emissivity: 0.9,
            tilt_deg: 90.0,
            azimuth_deg: 180.0,
            rad_frac: 0.5,
            rad_res_k_w: 0.05,
            local_wind_factor: 1.0,
            roughness_factor: 1.67,
            baseline_conductance_w_k: 12.0 / 0.03,
            absorptance: 0.8,
            boundary_category: Some(BoundaryCategory::Wall),
            u_factor_w_m2_k: 0.0,
            h_out_w_m2_k: 1.0 / 0.03,
            sky_dome_factor: 1.0,
        };
        let mut prep = PreparedExteriorSurface::new(&info, false, 0.0, None);
        let mut compared = 0usize;
        for (t_ext, t_sky, t_node, wind_speed, solar_w, warm_offset) in [
            (-15.0, -30.0, 21.0, 3.5, 250.0, 5.0),
            (-15.0, -30.0, 21.0, 3.5, 250.0, 25.0),
            (35.0, 15.0, 25.0, 2.0, 600.0, -4.0),
            (5.0, -10.0, 20.0, 0.0, 0.0, 3.0),
        ] {
            let t_air_k4 = fourth_power(t_ext + CELSIUS_TO_KELVIN);
            let t_sky_eff_k4 = fourth_power(t_sky + CELSIUS_TO_KELVIN);
            let forced_smooth_h = prep.live_forced_h(wind_speed, 180.0);
            let convection = prep.convection_base.with_forced_smooth_h(forced_smooth_h);
            let h_lwr_inj = prep.e_factor
                * ((1.0 - prep.beta_f_sky) * t_air_k4 + prep.beta_f_sky * t_sky_eff_k4);
            let t_surf_init = info.rad_frac * t_node + (1.0 - info.rad_frac) * t_ext;
            let balance = SkinBalance {
                h_lwr_inj,
                e_factor: prep.e_factor,
                solar_w,
                rad_frac: info.rad_frac,
                rad_res_k_w: info.rad_res_k_w,
                area_m2: info.area_m2,
                g_base: prep.baseline_conductance_w_k,
                air_temp_c: t_ext,
                t_surf_init,
                convection,
            };
            let skin_y_lo = libm::cbrt(SKIN_SOLVE_MIN_TEMP_C - t_ext);
            let skin_y_hi = libm::cbrt(SKIN_SOLVE_MAX_TEMP_C - t_ext);
            let skin_max_abs_y = skin_y_lo.abs().max(skin_y_hi.abs());
            let skin_max_slope = 3.0 * skin_max_abs_y * skin_max_abs_y;
            let step = SkinStepEnv {
                t_ext_c: t_ext,
                t_sky_valid: true,
                t_air_k4,
                t_sky_eff_k4,
                wind_speed_m_s: wind_speed,
                wind_dir_deg: 180.0,
                skin_y_lo,
                skin_y_hi,
                skin_x_tol_y: SKIN_SOLVE_X_TOL_K / (2.0 * skin_max_slope),
                skin_max_slope,
            };
            let delta_warm = t_surf_init + warm_offset - t_ext;
            let y_guess = if delta_warm == 0.0 {
                delta_warm
            } else {
                libm::cbrt(delta_warm)
            };
            let bounds = SkinSolveBounds {
                y_lo: skin_y_lo,
                y_hi: skin_y_hi,
                x_tol_k: SKIN_SOLVE_X_TOL_K,
            };
            let mut local_iterations = 0u32;
            let mut guess_sample = None;
            let mut local_samples = SkinSampleCache::default();
            let local = try_local_skin_certified_solve(
                &balance,
                bounds,
                y_guess,
                None,
                &mut guess_sample,
                &mut local_samples,
                &mut local_iterations,
            );
            if local.is_some() {
                continue;
            }
            let full = full_bracket_skin_solve::<false>(
                &balance,
                &step,
                y_guess,
                guess_sample,
                local_iterations,
            )
            .expect("well-posed skin balance certifies on the full bracket");
            if let Some(mut continued) = try_local_bracketed_newton::<false>(
                &balance,
                &step,
                y_guess,
                guess_sample,
                &local_samples,
            ) {
                continued.iterations = continued.iterations.saturating_add(local_iterations);
                assert_eq!(continued.root.to_bits(), full.root.to_bits());
                assert_eq!(
                    continued.bracket_width_k.to_bits(),
                    full.bracket_width_k.to_bits()
                );
                assert_eq!(continued.residual.to_bits(), full.residual.to_bits());
                assert_eq!(continued.t_surface_c.to_bits(), full.t_surface_c.to_bits());
                assert_eq!(continued.injected_w.to_bits(), full.injected_w.to_bits());
                assert_eq!(continued.q_lw_w.to_bits(), full.q_lw_w.to_bits());
                assert_eq!(
                    continued.point.residual.to_bits(),
                    full.point.residual.to_bits()
                );
                assert_eq!(
                    continued.point.derivative.to_bits(),
                    full.point.derivative.to_bits()
                );
                assert_eq!(
                    continued.point.q_lw_w.to_bits(),
                    full.point.q_lw_w.to_bits()
                );
                assert_eq!(
                    continued.point.t_surface_c.to_bits(),
                    full.point.t_surface_c.to_bits()
                );
                assert_eq!(
                    continued.point.qd_total_w.to_bits(),
                    full.point.qd_total_w.to_bits()
                );
                assert_eq!(continued.iterations, full.iterations);

                // Poisoning every recorded local sample must make the
                // continuation reject the cached iterate, proving the local
                // fast path recorded it and the continuation looked it up
                // instead of recomputing the balance point.
                let mut poisoned_samples = local_samples;
                for (_, point) in [&mut poisoned_samples.first, &mut poisoned_samples.second]
                    .into_iter()
                    .flatten()
                {
                    point.residual = f64::NAN;
                }
                assert!(
                    try_local_bracketed_newton::<false>(
                        &balance,
                        &step,
                        y_guess,
                        guess_sample,
                        &poisoned_samples,
                    )
                    .is_none(),
                    "the continuation must consume a recorded local sample"
                );

                // An upper endpoint whose residual is non-finite defeats the
                // full-bracket kernel but not the continuation, which never
                // evaluates the upper endpoint.
                let mut broken_upper_step = step;
                broken_upper_step.skin_y_hi = 1e200;
                assert!(
                    full_bracket_skin_solve::<false>(
                        &balance,
                        &broken_upper_step,
                        y_guess,
                        guess_sample,
                        local_iterations,
                    )
                    .is_err(),
                    "the full-bracket kernel must evaluate the upper endpoint"
                );
                let continued_entry =
                    solve_exterior_skin(&balance, &broken_upper_step, y_guess, None)
                        .expect("the entry point must certify through the continuation");
                assert_eq!(continued_entry.root.to_bits(), full.root.to_bits());
                assert_eq!(
                    continued_entry.bracket_width_k.to_bits(),
                    full.bracket_width_k.to_bits()
                );
                assert_eq!(continued_entry.residual.to_bits(), full.residual.to_bits());
                assert_eq!(
                    continued_entry.t_surface_c.to_bits(),
                    full.t_surface_c.to_bits()
                );
                assert_eq!(
                    continued_entry.injected_w.to_bits(),
                    full.injected_w.to_bits()
                );
                assert_eq!(continued_entry.q_lw_w.to_bits(), full.q_lw_w.to_bits());
                assert_eq!(continued_entry.iterations, full.iterations);
                compared += 1;
            }

            let entry = solve_exterior_skin(&balance, &step, y_guess, None)
                .expect("well-posed skin balance certifies through the entry point");
            assert_eq!(entry.root.to_bits(), full.root.to_bits());
            assert_eq!(
                entry.bracket_width_k.to_bits(),
                full.bracket_width_k.to_bits()
            );
            assert_eq!(entry.residual.to_bits(), full.residual.to_bits());
            assert_eq!(entry.t_surface_c.to_bits(), full.t_surface_c.to_bits());
            assert_eq!(entry.injected_w.to_bits(), full.injected_w.to_bits());
            assert_eq!(entry.q_lw_w.to_bits(), full.q_lw_w.to_bits());
            assert_eq!(entry.iterations, full.iterations);
        }
        assert!(
            compared > 0,
            "at least one local-miss warm start must exercise the continuation"
        );
    }

    /// Observe-gated exterior-skin diagnostics distinguish three paths:
    /// 1. Local certified fast-path solves report positive iterations and zero
    ///    full-bracket fallbacks.
    /// 2. Exact per-surface memo hits report zero Newton iterations and count
    ///    the memo hit explicitly.
    /// 3. A warm start at the singular zero-difference crossing (`T_warm == T_air`)
    ///    or far outside the local basin falls back to the full-bracket solver
    ///    and increments the full-bracket fallback count.
    #[cfg(feature = "observe")]
    #[test]
    fn skin_solver_diagnostics_distinguish_fast_path_memo_hit_and_full_bracket_fallback() {
        let mut env = iterative_wall_env(10.0, 0.0);
        env.weather.solar_irradiance = vec![hares_types::SurfaceIrradiance {
            surface_id: 200,
            direct_w_m2: 400.0,
            diffuse_w_m2: 0.0,
            reflected_w_m2: 0.0,
            angle_of_incidence_rad: 0.0,
        }];
        let mut solver = iterative_wall_solver(&env);
        // Physical Thévenin skin coupling: rad_res = R_film || R_outer / A <= 1 / G_base.
        let r_film_ext = 0.06;
        let area_m2 = 12.0;
        let coupling = crate::skin_rad_coupling(r_film_ext, 0.06, area_m2).expect("coupling");
        let info = &mut solver.config.exterior_surfaces[0];
        info.rad_frac = coupling.rad_frac;
        info.rad_res_k_w = coupling.rad_res_k_w;
        info.baseline_conductance_w_k = area_m2 / r_film_ext;
        info.h_out_w_m2_k = 1.0 / r_film_ext;
        let b_eff = solver.model.b_eff()[(info.state_index, info.input_index)];
        solver.prepared_exterior_surfaces[0] =
            PreparedExteriorSurface::new(info, false, b_eff, None);
        solver.refresh_solar_slot_map(&env);
        let mut u = DVector::zeros(solver.model.input_dim());

        // 1. Initial solve starting at T_air places y_guess = 0 (singular
        //    derivative on the cube-root coordinate), forcing the local fast
        //    path to hand off to the full-bracket safeguarded-Newton fallback.
        solver.exterior_surface_temps[0] = env.weather.outdoor_temp_c;
        solver
            .apply_exterior_longwave_inputs_iterative(&mut u, &env)
            .unwrap();
        let converged_t_surf = solver.exterior_surface_temps[0];
        assert!(
            solver.skin_solver_iterations > 0,
            "full-bracket fallback must report positive iterations"
        );
        assert_eq!(
            solver.skin_solver_memo_hits, 0,
            "full-bracket fallback is not a memo hit"
        );
        assert_eq!(
            solver.skin_solver_full_bracket_fallbacks, 1,
            "singular warm start must trigger and count the full-bracket fallback"
        );
        assert!(
            solver.max_skin_bracket_k <= 1e-10,
            "full-bracket fallback must certify within tolerance, got {}",
            solver.max_skin_bracket_k
        );

        // 2. A nearby warm start within the 2-step Newton basin (typical
        //    step-to-step evolution) certifies on the local fast path with
        //    positive iterations and zero fallbacks.
        let nearby_warm_start = converged_t_surf + 0.05;
        solver.exterior_surface_temps[0] = nearby_warm_start;
        u.fill(0.0);
        solver
            .apply_exterior_longwave_inputs_iterative(&mut u, &env)
            .unwrap();
        assert!(
            solver.skin_solver_iterations > 0,
            "fresh local fast-path solve must report positive iterations"
        );
        assert_eq!(
            solver.skin_solver_memo_hits, 0,
            "fresh solve must not count as a memo hit"
        );
        assert_eq!(
            solver.skin_solver_full_bracket_fallbacks, 0,
            "nearby warm start must certify on the local fast path without full-bracket fallback"
        );
        assert!(
            solver.max_skin_bracket_k <= 1e-10,
            "fast-path bracket must certify within tolerance, got {}",
            solver.max_skin_bracket_k
        );

        // 3. Re-evaluating with the exact same environment, state, and warm
        //    start hits the exact per-surface point memo: zero Newton
        //    iterations, one memo hit, zero full-bracket fallbacks, and the
        //    certified bracket/residual preserved.
        solver.exterior_surface_temps[0] = nearby_warm_start;
        u.fill(0.0);
        solver
            .apply_exterior_longwave_inputs_iterative(&mut u, &env)
            .unwrap();
        assert_eq!(
            solver.skin_solver_iterations, 0,
            "exact memo hit performs no Newton iterations and must report zero"
        );
        assert_eq!(
            solver.skin_solver_memo_hits, 1,
            "exact memo hit must increment skin_solver_memo_hits"
        );
        assert_eq!(
            solver.skin_solver_full_bracket_fallbacks, 0,
            "exact memo hit must not increment full-bracket fallbacks"
        );
        assert!(
            solver.max_skin_bracket_k <= 1e-10,
            "memo hit must retain the certified bracket width, got {}",
            solver.max_skin_bracket_k
        );
    }

    /// A freshly restored solver does not carry the in-memory skin point cache,
    /// so unchanged weather must still resume the continuous trajectory bitwise.
    #[test]
    fn unchanged_weather_checkpoint_restore_matches_the_continuous_skin_cache() {
        let env = iterative_wall_env(-15.0, -30.0);
        let ports = hares_types::PortSlots::default();
        let mut continuous = iterative_wall_solver(&env);
        for _ in 0..4 {
            continuous
                .resolve_new(&ports, &env, std::time::Duration::from_secs(60))
                .unwrap();
        }
        let snapshot = continuous.snapshot_state();
        let mut restored = iterative_wall_solver(&env);
        restored.restore_state(&snapshot).unwrap();

        for step in 0..8 {
            let expected = continuous
                .resolve_new(&ports, &env, std::time::Duration::from_secs(60))
                .unwrap();
            let actual = restored
                .resolve_new(&ports, &env, std::time::Duration::from_secs(60))
                .unwrap();
            assert_eq!(actual, expected, "restored step {step} differs");
            for ((_, actual_c), (_, expected_c)) in actual
                .zone_temperatures_c
                .iter()
                .zip(&expected.zone_temperatures_c)
            {
                assert_eq!(
                    actual_c.to_bits(),
                    expected_c.to_bits(),
                    "restored zone temperature bits differ at step {step}"
                );
            }
            let actual_snapshot = restored.snapshot_state();
            let expected_snapshot = continuous.snapshot_state();
            assert_eq!(
                actual_snapshot, expected_snapshot,
                "restored state at step {step} differs"
            );
            for (field, actual_values, expected_values) in [
                (
                    "state",
                    actual_snapshot.x.as_slice(),
                    expected_snapshot.x.as_slice(),
                ),
                (
                    "input",
                    actual_snapshot.last_u.as_slice(),
                    expected_snapshot.last_u.as_slice(),
                ),
                (
                    "skin",
                    actual_snapshot.lwr_t_prev_c.as_slice(),
                    expected_snapshot.lwr_t_prev_c.as_slice(),
                ),
            ] {
                for (index, (actual_value, expected_value)) in
                    actual_values.iter().zip(expected_values).enumerate()
                {
                    assert_eq!(
                        actual_value.to_bits(),
                        expected_value.to_bits(),
                        "restored {field} bits differ at step {step}, index {index}"
                    );
                }
            }
        }
    }

    /// The live window exterior-skin memo must be observationally identical to
    /// a fresh evaluation: after a checkpoint restore clears the memo, the
    /// same environment must reproduce every output bitwise.
    #[test]
    fn window_skin_memo_matches_uncached_after_checkpoint_restore() {
        let mut env = window_lwr_env();
        env.weather.wind_speed_m_s = 4.0;
        env.weather.wind_dir_deg = 210.0;
        let mut cached = window_lwr_solver(2.0, &env);
        let mut u_first = DVector::zeros(cached.model.input_dim());
        cached
            .apply_exterior_longwave_inputs_iterative(&mut u_first, &env)
            .unwrap();
        let snapshot = cached.snapshot_state();
        let mut restored = window_lwr_solver(2.0, &env);
        restored.restore_state(&snapshot).unwrap();

        let mut u_cached = DVector::zeros(cached.model.input_dim());
        let mut u_restored = DVector::zeros(restored.model.input_dim());
        cached
            .apply_exterior_longwave_inputs_iterative(&mut u_cached, &env)
            .unwrap();
        restored
            .apply_exterior_longwave_inputs_iterative(&mut u_restored, &env)
            .unwrap();

        for (cached_v, restored_v) in u_cached.iter().zip(u_restored.iter()) {
            assert_eq!(cached_v.to_bits(), restored_v.to_bits());
        }
        assert_eq!(
            cached.lwr_coupling_buf.len(),
            restored.lwr_coupling_buf.len()
        );
        for (cached_entry, restored_entry) in cached
            .lwr_coupling_buf
            .iter()
            .zip(&restored.lwr_coupling_buf)
        {
            assert_eq!(cached_entry.0, restored_entry.0);
            assert_eq!(cached_entry.1, restored_entry.1);
            assert_eq!(cached_entry.2.to_bits(), restored_entry.2.to_bits());
            assert_eq!(cached_entry.3.to_bits(), restored_entry.3.to_bits());
        }
        assert_eq!(
            cached.window_live_delta_ua_buf.len(),
            restored.window_live_delta_ua_buf.len()
        );
        for (cached_entry, restored_entry) in cached
            .window_live_delta_ua_buf
            .iter()
            .zip(&restored.window_live_delta_ua_buf)
        {
            assert_eq!(cached_entry.0, restored_entry.0);
            assert_eq!(cached_entry.1, restored_entry.1);
            assert_eq!(cached_entry.2.to_bits(), restored_entry.2.to_bits());
        }

        let ports = hares_types::PortSlots::default();
        for step in 0..4 {
            let expected = cached
                .resolve_new(&ports, &env, std::time::Duration::from_secs(60))
                .unwrap();
            let actual = restored
                .resolve_new(&ports, &env, std::time::Duration::from_secs(60))
                .unwrap();
            assert_eq!(actual, expected, "restored window step {step} differs");
            assert_eq!(
                actual
                    .zone_temperatures_c
                    .iter()
                    .map(|(_, value)| value.to_bits())
                    .collect::<Vec<_>>(),
                expected
                    .zone_temperatures_c
                    .iter()
                    .map(|(_, value)| value.to_bits())
                    .collect::<Vec<_>>(),
                "restored window zone bits differ at step {step}"
            );
            assert_eq!(
                restored.component_gains().window_heat_gain_w.to_bits(),
                cached.component_gains().window_heat_gain_w.to_bits(),
                "restored window diagnostic differs at step {step}"
            );
            assert_eq!(
                restored.snapshot_state(),
                cached.snapshot_state(),
                "restored window state differs at step {step}"
            );
        }
    }

    /// Sky temperature changes the window's longwave forcing but not its skin
    /// balance. Reusing the skin memo across a sky-only change must therefore
    /// produce the same forcing and coupling bits as a fresh evaluation.
    #[test]
    fn window_skin_memo_matches_fresh_evaluation_after_sky_only_change() {
        let initial_env = window_lwr_env();
        let mut changed_sky_env = initial_env.clone();
        changed_sky_env.weather.sky_temp_c = 5.0;
        let mut cached = window_lwr_solver(2.0, &initial_env);
        let mut initial_u = DVector::zeros(cached.model.input_dim());
        cached
            .apply_exterior_longwave_inputs_iterative(&mut initial_u, &initial_env)
            .unwrap();
        let mut cached_u = DVector::zeros(cached.model.input_dim());
        cached
            .apply_exterior_longwave_inputs_iterative(&mut cached_u, &changed_sky_env)
            .unwrap();

        let mut fresh = window_lwr_solver(2.0, &changed_sky_env);
        let mut fresh_u = DVector::zeros(fresh.model.input_dim());
        fresh
            .apply_exterior_longwave_inputs_iterative(&mut fresh_u, &changed_sky_env)
            .unwrap();
        for (cached, fresh) in cached_u.iter().zip(fresh_u.iter()) {
            assert_eq!(
                cached.to_bits(),
                fresh.to_bits(),
                "memoized sky forcing must match a fresh evaluation"
            );
        }
        assert_eq!(cached.lwr_coupling_buf.len(), fresh.lwr_coupling_buf.len());
        for (cached, fresh) in cached.lwr_coupling_buf.iter().zip(&fresh.lwr_coupling_buf) {
            assert_eq!(cached.0, fresh.0);
            assert_eq!(cached.1, fresh.1);
            assert_eq!(cached.2.to_bits(), fresh.2.to_bits());
            assert_eq!(cached.3.to_bits(), fresh.3.to_bits());
        }
        assert_ne!(
            cached_u, initial_u,
            "the changed sky must actually alter the window forcing"
        );
    }

    /// Restoring onto a fresh target must preserve the construction-time
    /// exterior-buffer capacity: cloning an empty Vec drops its capacity, so
    /// the first live-window evaluation must not allocate on the step path.
    #[test]
    fn restored_window_evaluation_reuses_exterior_buffer_capacity() {
        let mut env = window_lwr_env();
        env.weather.wind_speed_m_s = 4.0;
        let mut written = window_lwr_solver(2.0, &env);
        written
            .resolve_new(
                &hares_types::PortSlots::default(),
                &env,
                std::time::Duration::from_secs(60),
            )
            .unwrap();
        let snapshot = written.snapshot_state();
        let fresh_target = window_lwr_solver(2.0, &env);
        let mut restored = fresh_target.clone();
        restored.restore_state(&snapshot).unwrap();
        let mut u = DVector::zeros(restored.model.input_dim());

        let before = hares_types::alloc_count::thread_allocations()
            .expect("the test binary installs the counting allocator");
        restored
            .apply_exterior_longwave_inputs_iterative(&mut u, &env)
            .unwrap();
        let after = hares_types::alloc_count::thread_allocations()
            .expect("the test binary installs the counting allocator");
        assert_eq!(
            after,
            before,
            "the first restored window evaluation allocated {} times",
            after - before
        );
    }

    /// Direct-node (`rad_frac == 0`) live convection memoization must return
    /// exact bits on repeated inputs and invalidate whenever outdoor air
    /// temperature, wind speed, wind direction, or node temperature changes.
    #[test]
    fn direct_node_convection_memo_reuses_exact_bits_and_invalidates_on_any_input_change() {
        let base_env = iterative_wall_env(-15.0, -30.0);
        let make_direct_solver = |env: &EnvironmentState| {
            let mut solver = iterative_wall_solver(env);
            let info = &mut solver.config.exterior_surfaces[0];
            info.rad_frac = 0.0;
            info.rad_res_k_w = 0.0;
            info.azimuth_deg = 180.0;
            let b_eff = solver.model.b_eff()[(info.state_index, info.input_index)];
            solver.prepared_exterior_surfaces[0] =
                PreparedExteriorSurface::new(info, false, b_eff, None);
            solver
        };

        let mut cached = make_direct_solver(&base_env);
        let input_idx = cached.config.exterior_surfaces[0].input_index;
        let state_idx = cached.config.exterior_surfaces[0].state_index;

        // First evaluation populates the direct-node memo; second hits it.
        let mut u_first = DVector::zeros(cached.model.input_dim());
        cached
            .apply_exterior_longwave_inputs_iterative(&mut u_first, &base_env)
            .unwrap();
        let mut u_hit = DVector::zeros(cached.model.input_dim());
        cached
            .apply_exterior_longwave_inputs_iterative(&mut u_hit, &base_env)
            .unwrap();
        assert_eq!(
            u_hit[input_idx].to_bits(),
            u_first[input_idx].to_bits(),
            "memo hit must be bit-identical to the fresh computation"
        );

        // Changing any of the four determining inputs must invalidate the memo
        // and match a fresh solver with an empty memo bit for bit.
        let mut env_air = base_env.clone();
        env_air.weather.outdoor_temp_c =
            f64::from_bits(base_env.weather.outdoor_temp_c.to_bits() + 1);
        let mut env_sky = base_env.clone();
        env_sky.weather.sky_temp_c = f64::from_bits(base_env.weather.sky_temp_c.to_bits() + 1);
        let mut env_ws = base_env.clone();
        env_ws.weather.wind_speed_m_s = 6.2;
        let mut env_wd = base_env.clone();
        env_wd.weather.wind_dir_deg = 10.0;

        for (label, env_case, node_delta) in [
            ("outdoor_temp_1ulp", env_air, 0.0),
            ("sky_temp_1ulp", env_sky, 0.0),
            ("wind_speed", env_ws, 0.0),
            ("wind_dir", env_wd, 0.0),
            ("node_temp", base_env.clone(), 1.5),
        ] {
            let mut fresh = make_direct_solver(&env_case);
            if node_delta != 0.0 {
                cached.x[state_idx] += node_delta;
                fresh.x[state_idx] = cached.x[state_idx];
            } else {
                fresh.x[state_idx] = cached.x[state_idx];
            }
            let mut u_cached = DVector::zeros(cached.model.input_dim());
            let mut u_fresh = DVector::zeros(fresh.model.input_dim());
            cached
                .apply_exterior_longwave_inputs_iterative(&mut u_cached, &env_case)
                .unwrap();
            fresh
                .apply_exterior_longwave_inputs_iterative(&mut u_fresh, &env_case)
                .unwrap();
            assert_eq!(
                u_cached[input_idx].to_bits(),
                u_fresh[input_idx].to_bits(),
                "memoized solver must match fresh solver bit-for-bit after {label} change"
            );
            assert_eq!(
                cached.opaque_exterior_lwr_w.to_bits(),
                fresh.opaque_exterior_lwr_w.to_bits(),
                "memoized solver LWR diagnostic must match fresh solver bit-for-bit after {label} change"
            );
            assert_eq!(
                cached.lwr_coupling_buf, fresh.lwr_coupling_buf,
                "memoized solver LWR coupling must match fresh solver bit-for-bit after {label} change"
            );
        }
    }

    /// Exact DC steady state for the linearised exterior LWR coupling at
    /// `rad_frac == 0` across timesteps. The fixture's shared input column
    /// has entries on both state rows, so the off-diagonal full-column
    /// Woodbury correction is load-bearing: a diagonal-only operator would
    /// miss the second row's steady-state response.
    #[test]
    fn opaque_lwr_rad_frac_zero_is_exact_dc_fixed_point_across_timesteps() {
        use std::collections::HashMap;

        use crate::state_space::{OutputMapping, StateSpaceModel, WoodburyScratch};
        use crate::thermal_solver::{
            BoundaryCategory, ExteriorSurfaceInfo, StateSpaceWiring, ThermalSolver,
            ThermalSolverConfig,
        };
        use hares_types::ZoneId;
        use nalgebra::DMatrix;

        let env = window_lwr_env();
        let t_out = env.weather.outdoor_temp_c;
        let c0 = 200_000.0_f64;
        let c1 = 500_000.0_f64;
        let g_01 = 100.0_f64;
        let g_out = 50.0_f64;
        let a_c = DMatrix::from_row_slice(
            2,
            2,
            &[-(g_01 + g_out) / c0, g_01 / c0, g_01 / c1, -g_01 / c1],
        );
        // Input 0 drives the outdoor boundary; input 1 is a shared direct
        // injection column with entries on both state rows.
        let b_c = DMatrix::from_row_slice(2, 2, &[g_out / c0, 1.0 / c0, 0.0, 0.25 / c1]);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1)]),
            outdoor_temp_input_indices: vec![0],
            ..Default::default()
        };
        let surface = ExteriorSurfaceInfo {
            surface_id: 200,
            state_index: 1,
            input_index: 1,
            area_m2: 20.0,
            emissivity: 0.9,
            tilt_deg: 90.0,
            azimuth_deg: 180.0,
            rad_frac: 0.0,
            rad_res_k_w: 0.0,
            local_wind_factor: 1.0,
            roughness_factor: 1.67,
            baseline_conductance_w_k: 0.0,
            absorptance: 0.0,
            boundary_category: Some(BoundaryCategory::Wall),
            u_factor_w_m2_k: 0.0,
            h_out_w_m2_k: 5.0,
            sky_dome_factor: 1.0,
        };

        for dt in [60.0_f64, 900.0, 3600.0] {
            let model = StateSpaceModel::from_continuous(&a_c, &b_c, dt, &mapping).unwrap();
            let config = ThermalSolverConfig {
                indoor_zone_id: ZoneId(1),
                exterior_surfaces: vec![surface],
                ..ThermalSolverConfig::new(ZoneId(1))
            };
            let mut solver =
                ThermalSolver::new(model, wiring.clone(), config, dt, &env, 20.0).unwrap();
            let mut u = DVector::from_vec(vec![t_out, 0.0]);
            solver
                .apply_exterior_longwave_inputs_iterative(&mut u, &env)
                .unwrap();
            solver.build_coupling().unwrap();
            let coupling = solver
                .coupling_buf
                .iter()
                .find(|c| c.state_idx == 1 && c.input_col == 1)
                .copied()
                .expect("the rad_frac==0 LWR coupling must be emitted");
            let h = coupling.conductance_w_k;
            let t_eff = coupling.driving_temp_c;

            // Exact continuous steady state of the linearised operator: the
            // coupling applies h*(T_eff - x[1]) through the shared input
            // column, so its matrix and forcing are rank-one updates.
            let mut a_exact = a_c.clone();
            let mut force = &b_c * &u;
            for row in 0..2 {
                a_exact[(row, 1)] -= h * b_c[(row, 1)];
                force[row] += h * t_eff * b_c[(row, 1)];
            }
            let x_dc = (-a_exact)
                .lu()
                .solve(&force)
                .expect("the linearised steady state solves");
            assert!(
                b_c[(0, 1)].abs() > 0.0 && b_c[(1, 1)].abs() > 0.0,
                "the fixture's coupling column must carry an off-diagonal entry"
            );

            let mut scratch = WoodburyScratch::new(2, solver.coupling_buf.len());
            let mut next = DVector::zeros(2);
            solver
                .model
                .step_with_column_coupling_into(
                    &x_dc,
                    &u,
                    &solver.coupling_buf,
                    &mut scratch,
                    &mut next,
                )
                .unwrap();
            let scale = x_dc.iter().fold(1.0_f64, |acc, v| acc.max(v.abs()));
            for row in 0..2 {
                assert!(
                    (next[row] - x_dc[row]).abs() / scale < 1e-12,
                    "dt={dt} row {row}: Woodbury step leaves the exact DC fixed point: \
                     dc={} next={}",
                    x_dc[row],
                    next[row]
                );
            }
        }
    }

    #[test]
    fn design_day_natural_skin_certifies_a_near_air_root_within_the_bracket_budget() {
        use std::collections::HashMap;

        use crate::state_space::{OutputMapping, StateSpaceModel};
        use crate::thermal_solver::{
            BoundaryCategory, ExteriorSurfaceInfo, StateSpaceWiring, ThermalSolverConfig,
        };
        use hares_types::ZoneId;
        use nalgebra::DMatrix;

        // A fleet cooling-design-day wall sitting at the zero-forced-convection
        // near-air crossing needs more than 64 iterations to certify.
        let air_temp_c = 24.287_689_722_841_247_f64;
        let t_node_c = 24.287_395_248_182_133_f64;
        let warm_surface_c = 24.266_125_818_610_732_f64;
        let info = ExteriorSurfaceInfo {
            surface_id: 200,
            state_index: 0,
            input_index: 1,
            area_m2: 13.935_456_000_000_013,
            emissivity: 0.9,
            tilt_deg: 90.0,
            azimuth_deg: 180.0,
            rad_frac: 0.202_406_824_681_598,
            rad_res_k_w: 0.011_382_781_196_234_896,
            local_wind_factor: 1.0,
            roughness_factor: 1.52,
            baseline_conductance_w_k: 70.070_149_075_888_7,
            absorptance: 0.8,
            boundary_category: Some(BoundaryCategory::Wall),
            u_factor_w_m2_k: 0.0,
            h_out_w_m2_k: 1.0 / 0.03,
            sky_dome_factor: 1.0,
        };
        let mut env = window_lwr_env();
        env.weather.outdoor_temp_c = air_temp_c;
        env.weather.sky_temp_c = air_temp_c;
        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (2.0 * 50_000.0)]);
        let b_c = DMatrix::from_row_slice(1, 2, &[1.0 / (2.0 * 50_000.0), 1.0 / 50_000.0]);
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
            ..Default::default()
        };
        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            exterior_surfaces: vec![info],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let mut solver =
            crate::thermal_solver::ThermalSolver::new(model, wiring, config, 60.0, &env, 22.0)
                .unwrap();
        solver.x[0] = t_node_c;
        solver.exterior_surface_temps[0] = warm_surface_c;
        let mut u = DVector::zeros(2);
        solver
            .apply_exterior_longwave_forcing(&mut u, air_temp_c, air_temp_c, &[])
            .expect("near-air natural skin balance must certify");

        let solved_surface_c = solver.exterior_surface_temps[0];
        let t_surf_init = info.rad_frac * t_node_c + (1.0 - info.rad_frac) * air_temp_c;
        let t_air_k = air_temp_c + CELSIUS_TO_KELVIN;
        let e_factor = info.emissivity * STEFAN_BOLTZMANN * info.area_m2;
        let q_lw =
            e_factor * (fourth_power(t_air_k) - fourth_power(solved_surface_c + CELSIUS_TO_KELVIN));
        let forced_smooth_h = doe2_live_forced_h_for_surface(
            doe2_is_horizontal_from_cos_tilt(libm::cos(info.tilt_deg.to_radians())),
            info.azimuth_deg,
            0.0,
            0.0,
            info.local_wind_factor,
        );
        let convection = ExteriorConvectionPrepared::new(
            info.tilt_deg,
            libm::cos(info.tilt_deg.to_radians()),
            forced_smooth_h,
            info.roughness_factor,
        );
        let h_live = convection.h_at_delta_cuberoot(libm::cbrt(solved_surface_c - air_temp_c));
        let delta_q_conv = (h_live * info.area_m2 - info.baseline_conductance_w_k)
            * (air_temp_c - solved_surface_c);
        let residual = solved_surface_c - t_surf_init - (q_lw + delta_q_conv) * info.rad_res_k_w;
        assert!(
            residual.abs() < 1e-8,
            "near-air natural skin solve must close the skin balance, residual {residual:.3e} K"
        );
        let expected_injected = (q_lw + delta_q_conv) * info.rad_frac;
        assert!(
            (u[1] - expected_injected).abs() < 1e-6,
            "injected flux {} W must match the live balance share {expected_injected} W",
            u[1]
        );
    }

    /// A window's exterior sky longwave correction injects into its owning
    /// zone's sensible column, not the solver's indoor-zone alias, and a
    /// window exterior surface with no owning-zone entry fails construction.
    #[test]
    fn exterior_window_longwave_injects_into_the_windows_own_zone() {
        use std::collections::HashMap;

        use crate::state_space::{OutputMapping, StateSpaceModel};
        use crate::thermal_solver::{
            BoundaryCategory, ExteriorSurfaceInfo, StateSpaceWiring, ThermalSolverConfig,
        };
        use hares_types::{ZoneId, ZoneState};
        use nalgebra::DMatrix;

        let mut env = window_lwr_env();
        env.zones.push(ZoneState {
            id: ZoneId(2),
            temperature_c: 25.0,
            humidity_ratio: 0.008,
            volume_m3: 200.0,
        });
        let c = 50_000.0;
        let a_c = DMatrix::from_row_slice(2, 2, &[-1.0 / (2.0 * c), 0.0, 0.0, -1.0 / (2.0 * c)]);
        let b_c = DMatrix::from_row_slice(
            2,
            3,
            &[1.0 / (2.0 * c), 1.0 / c, 0.0, 1.0 / (2.0 * c), 0.0, 1.0 / c],
        );
        let mapping = OutputMapping {
            output_count: 2,
            node_to_output: vec![(0, 0, 1.0), (1, 1, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping).unwrap();
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZoneId(1), 0), (ZoneId(2), 1)]),
            zone_output_indices: HashMap::from([(ZoneId(1), 0), (ZoneId(2), 1)]),
            zone_sensible_input_indices: HashMap::from([(ZoneId(1), 1), (ZoneId(2), 2)]),
            outdoor_temp_input_indices: vec![0],
            ..Default::default()
        };
        let surface = ExteriorSurfaceInfo {
            surface_id: 100,
            state_index: 1,
            input_index: 2,
            area_m2: 12.0,
            emissivity: 0.84,
            tilt_deg: 90.0,
            azimuth_deg: 180.0,
            rad_frac: 0.0,
            rad_res_k_w: 0.0,
            local_wind_factor: 1.0,
            roughness_factor: 1.67,
            baseline_conductance_w_k: 0.0,
            absorptance: 0.0,
            boundary_category: Some(BoundaryCategory::Window),
            u_factor_w_m2_k: 3.0,
            h_out_w_m2_k: 25.0,
            sky_dome_factor: 1.0,
        };
        let window_properties = HashMap::from([(
            100,
            super::super::config::WindowSolarProperties {
                shgc: 0.4,
                winter_shgc: 0.4,
                u_factor_w_m2_k: 3.0,
                area_m2: 12.0,
                transmittance: 0.3,
                winter_transmittance: 0.3,
                radiation_frac: 0.2,
                glazing_curve: hares_physics::solar::GlazingCurve::from_u_shgc(3.0, 0.4),
                tilt_deg: 90.0,
                azimuth_deg: 180.0,
                overhang: None,
            },
        )]);
        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            window_properties,
            window_zone_ids: HashMap::from([(100, ZoneId(2))]),
            exterior_surfaces: vec![surface],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let mut solver = crate::thermal_solver::ThermalSolver::new(
            model.clone(),
            wiring.clone(),
            config,
            60.0,
            &env,
            22.0,
        )
        .expect("the multi-zone window solver constructs");
        let mut u = nalgebra::DVector::zeros(3);
        solver
            .apply_exterior_longwave_inputs_iterative(&mut u, &env)
            .expect("exterior longwave applies");
        assert_eq!(u[1].to_bits(), 0.0_f64.to_bits());
        assert!(
            u[2] < 0.0,
            "the owning zone receives the cooling sky correction: {}",
            u[2]
        );

        let bad_config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            window_properties: HashMap::from([(
                100,
                super::super::config::WindowSolarProperties {
                    shgc: 0.4,
                    winter_shgc: 0.4,
                    u_factor_w_m2_k: 3.0,
                    area_m2: 12.0,
                    transmittance: 0.3,
                    winter_transmittance: 0.3,
                    radiation_frac: 0.2,
                    glazing_curve: hares_physics::solar::GlazingCurve::from_u_shgc(3.0, 0.4),
                    tilt_deg: 90.0,
                    azimuth_deg: 180.0,
                    overhang: None,
                },
            )]),
            window_zone_ids: HashMap::new(),
            exterior_surfaces: vec![surface],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let err =
            crate::thermal_solver::ThermalSolver::new(model, wiring, bad_config, 60.0, &env, 22.0)
                .expect_err("a window with no owning zone must fail construction");
        assert!(
            err.to_string().contains("window has no owning zone"),
            "{err}"
        );
    }
}
