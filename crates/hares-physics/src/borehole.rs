//! Transient borehole heat exchanger model using g-function convolution.
//!
//! Implements a g-function-based model after Eskilson (1987) for vertical
//! borehole heat exchangers. Computes the entering water temperature from:
//!
//! - Far-field ground temperature (Kusuda-Achenbach at borehole mid-depth)
//! - Borehole wall temperature perturbation from past heat extraction/rejection
//!   computed via temporal superposition of the infinite line source response
//! - Borehole thermal resistance between circulating fluid and borehole wall
//!
//! # References
//!
//! - Eskilson, P. (1987). *Thermal Analysis of Heat Extraction Boreholes.*
//!   PhD Thesis, Lund University.
//! - EnergyPlus Engineering Reference: `GroundHeatExchanger:Vertical`
//! - Ingersoll, L.R. et al. (1954). *Heat Conduction with Engineering,
//!   Geological, and Other Applications.* — infinite line source theory.
//! - Carslaw, H.S. & Jaeger, J.C. (1959). *Conduction of Heat in Solids.*
//!   Ch. 10 — exponential integral for the infinite line source.

use std::collections::VecDeque;
use std::f64::consts::{EULER_GAMMA, PI};
use std::sync::RwLock;

use hares_types::EnvironmentState;

use super::constants::SECONDS_PER_DAY;
use super::ground::{DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY, kusuda_achenbach_temp};

// ---------------------------------------------------------------------------
// Numerical constants
// ---------------------------------------------------------------------------

/// Maximum number of load blocks held on one coalescing level before its two
/// oldest blocks are merged onto the next level.
const MAX_BLOCKS_PER_LEVEL: usize = 8;

// ---------------------------------------------------------------------------
// Default borehole parameters
// ---------------------------------------------------------------------------

/// Default vertical borehole depth [m]. 60 m ≈ 200 ft, typical for a
/// single-family residential vertical ground loop.
const DEFAULT_BOREHOLE_DEPTH_M: f64 = 60.0;

/// Default borehole radius [m]. 0.0762 m = 3″ radius (6″ diameter),
/// typical for residential vertical boreholes drilled with a 6″ auger.
const DEFAULT_BOREHOLE_RADIUS_M: f64 = 0.0762;

/// Default center-to-center shank spacing [m] for the U-tube pipes.
/// 0.062 m ≈ 2.44″, typical for a 3/4″ U-tube installed in a 6″ borehole
/// with 1″ spacers.
const DEFAULT_SHANK_SPACING_M: f64 = 0.062;

/// Default number of boreholes in the field. Single borehole for residential.
const DEFAULT_NUMBER_OF_BOREHOLES: u32 = 1;

/// Default soil thermal conductivity [W/(m·K)]. 2.0 W/(m·K) is a
/// representative moist-soil default (2019 ASHRAE Handbook, HVAC
/// Applications, Ch. 35, Table 2: Thermal Properties of Selected Soils,
/// Rocks, and Bore Grouts/Fills).
const DEFAULT_SOIL_CONDUCTIVITY_W_PER_M_K: f64 = 2.0;

/// Default soil thermal diffusivity [m²/day]. Consistent with
/// [`super::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY`].
const DEFAULT_BOREHOLE_DIFFUSIVITY_M2_PER_DAY: f64 = DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY;

/// Default grout thermal conductivity [W/(m·K)]. 0.73 W/(m·K) is a
/// representative low-solids bentonite grout value (2019 ASHRAE Handbook,
/// HVAC Applications, Ch. 35, Table 2).
const DEFAULT_GROUT_CONDUCTIVITY_W_PER_M_K: f64 = 0.73;

/// Default HDPE pipe outer radius [m]. 0.0133 m ≈ 0.524″ for 3/4″ SDR11
/// (2.67 cm OD / 2.17 cm ID).
const DEFAULT_PIPE_OUTER_RADIUS_M: f64 = 0.01335;

/// Default HDPE pipe inner radius [m]. 0.01085 m ≈ 0.427″ for 3/4″ SDR11.
const DEFAULT_PIPE_INNER_RADIUS_M: f64 = 0.01085;

/// Default HDPE pipe thermal conductivity [W/(m·K)].
/// PE 3408 / PE 4710 at ~20°C.
const DEFAULT_PIPE_CONDUCTIVITY_W_PER_M_K: f64 = 0.40;

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Immutable configuration for a vertical borehole heat exchanger.
///
/// All lengths in metres, thermal conductivities in W/(m·K),
/// diffusivity in m²/day.
#[derive(Clone, Debug, PartialEq)]
pub struct BoreholeConfig {
    /// Vertical borehole depth below ground surface (m).
    pub borehole_depth_m: f64,
    /// Borehole radius (half the drilled diameter) (m).
    pub borehole_radius_m: f64,
    /// Center-to-center spacing of the U-tube shanks (m).
    pub shank_spacing_m: f64,
    /// Number of boreholes in the field.
    pub number_of_boreholes: u32,
    /// Soil thermal conductivity [W/(m·K)].
    pub soil_conductivity_w_per_m_k: f64,
    /// Soil thermal diffusivity [m²/day].
    pub soil_diffusivity_m2_per_day: f64,
    /// Grout (backfill) thermal conductivity [W/(m·K)].
    pub grout_conductivity_w_per_m_k: f64,
    /// HDPE U-tube pipe outer radius (m).
    pub pipe_outer_radius_m: f64,
    /// HDPE U-tube pipe inner radius (m).
    pub pipe_inner_radius_m: f64,
    /// HDPE pipe thermal conductivity [W/(m·K)].
    pub pipe_conductivity_w_per_m_k: f64,
}

impl Default for BoreholeConfig {
    fn default() -> Self {
        Self {
            borehole_depth_m: DEFAULT_BOREHOLE_DEPTH_M,
            borehole_radius_m: DEFAULT_BOREHOLE_RADIUS_M,
            shank_spacing_m: DEFAULT_SHANK_SPACING_M,
            number_of_boreholes: DEFAULT_NUMBER_OF_BOREHOLES,
            soil_conductivity_w_per_m_k: DEFAULT_SOIL_CONDUCTIVITY_W_PER_M_K,
            soil_diffusivity_m2_per_day: DEFAULT_BOREHOLE_DIFFUSIVITY_M2_PER_DAY,
            grout_conductivity_w_per_m_k: DEFAULT_GROUT_CONDUCTIVITY_W_PER_M_K,
            pipe_outer_radius_m: DEFAULT_PIPE_OUTER_RADIUS_M,
            pipe_inner_radius_m: DEFAULT_PIPE_INNER_RADIUS_M,
            pipe_conductivity_w_per_m_k: DEFAULT_PIPE_CONDUCTIVITY_W_PER_M_K,
        }
    }
}

// ---------------------------------------------------------------------------
// Thermal history storage
// ---------------------------------------------------------------------------

/// A contiguous interval over which the heat exchange rate is constant.
///
/// Positive `heat_rate_w` = heat injected INTO the ground (cooling/rejection).
/// Negative = heat extracted FROM the ground (heating/extraction). See
/// [`BoreholeGFunctionModel::record_heat_rate`] for the full sign convention.
#[derive(Clone, Copy, Debug)]
struct LoadBlock {
    /// Heat exchange rate with the ground [W] over the block's duration.
    heat_rate_w: f64,
    /// Duration of the block [s].
    duration_s: f64,
}

impl LoadBlock {
    /// Merge two adjacent blocks, `older` then `newer`, into one block with the
    /// same total duration and the duration-weighted average heat rate.
    ///
    /// When the two rates are exactly equal the merged rate is copied verbatim,
    /// so a constant load stays bit-exact through any number of cascades.
    fn merge(older: Self, newer: Self) -> Self {
        let duration_s = older.duration_s + newer.duration_s;
        let heat_rate_w = if older.heat_rate_w == newer.heat_rate_w {
            older.heat_rate_w
        } else {
            older.heat_rate_w
                + (newer.heat_rate_w - older.heat_rate_w) * (newer.duration_s / duration_s)
        };
        Self {
            heat_rate_w,
            duration_s,
        }
    }
}

/// Past heat extraction/rejection rates stored as a discrete power-of-two
/// binary hierarchical aggregation of contiguous load blocks.
///
/// Level 0 holds one block per recorded timestep, newest at the back. Once a
/// level reaches [`MAX_BLOCKS_PER_LEVEL`] blocks its two oldest are merged into
/// a single block on the next level, and the cascade repeats upward. The total
/// block count therefore grows as `O(log N)` rather than `O(N)`, and no history
/// is ever evicted.
///
/// Within every level blocks are ordered oldest at the front and newest at the
/// back, and every block on level `l` is newer than every block on level
/// `l + 1`. Walking levels from 0 upward with each level in reverse therefore
/// visits the whole history newest to oldest, which is exactly the order the
/// g-function convolution needs.
#[derive(Debug)]
struct AggregatedLoadHistory {
    levels: Vec<VecDeque<LoadBlock>>,
}

impl Clone for AggregatedLoadHistory {
    fn clone(&self) -> Self {
        // Preserve spare capacity as well as the blocks. The benchmark clones
        // a prepared model immediately before timing one more record, which
        // must see the same allocation behavior as the continuous model.
        let mut levels = Vec::with_capacity(self.levels.capacity());
        levels.extend(self.levels.iter().map(|level| {
            let mut cloned = VecDeque::with_capacity(level.capacity());
            cloned.extend(level.iter().copied());
            cloned
        }));
        Self { levels }
    }
}

impl AggregatedLoadHistory {
    fn new() -> Self {
        Self { levels: Vec::new() }
    }

    /// Most recent recorded heat rate [W], or 0.0 when nothing is recorded.
    fn latest_heat_rate_w(&self) -> f64 {
        self.levels
            .first()
            .and_then(|level| level.back())
            .map_or(0.0, |block| block.heat_rate_w)
    }

    /// Append a block of heat rate `heat_rate_w` sustained for `duration_s`
    /// seconds, coalescing any level that has filled up.
    fn push(&mut self, heat_rate_w: f64, duration_s: f64) {
        self.push_at_level(
            0,
            LoadBlock {
                heat_rate_w,
                duration_s,
            },
        );
        let mut level = 0;
        while self.levels[level].len() >= MAX_BLOCKS_PER_LEVEL {
            let older = self.levels[level]
                .pop_front()
                .expect("level length checked above");
            let newer = self.levels[level]
                .pop_front()
                .expect("level length checked above");
            self.push_at_level(level + 1, LoadBlock::merge(older, newer));
            level += 1;
        }
    }

    fn push_at_level(&mut self, level: usize, block: LoadBlock) {
        if self.levels.len() <= level {
            self.levels.resize_with(level + 1, VecDeque::new);
        }
        self.levels[level].push_back(block);
    }
}

// ---------------------------------------------------------------------------
// Borehole thermal resistance — first-order multipole method
// ---------------------------------------------------------------------------

/// Pipe wall thermal resistance per unit pipe length [m·K/W].
///
/// Steady-state radial conduction through a cylindrical pipe wall.
///
/// Reference: Carslaw, H.S. & Jaeger, J.C. (1959). *Conduction of Heat in
/// Solids*, 2nd ed. Oxford University Press. § 2.3, p. 189.
fn pipe_conduction_resistance_per_unit_length(
    outer_radius_m: f64,
    inner_radius_m: f64,
    pipe_conductivity_w_per_m_k: f64,
) -> f64 {
    if outer_radius_m <= inner_radius_m || pipe_conductivity_w_per_m_k <= 0.0 {
        return 0.0;
    }
    libm::log(outer_radius_m / inner_radius_m) / (2.0 * PI * pipe_conductivity_w_per_m_k)
}

/// Compute the dimensionless multipole parameters for a single U-tube.
///
/// Reference: Javed, S. & Spitler, J.D. (2016). "Accuracy of Borehole
/// Thermal Resistance Calculation Methods for Grouted Single U-tube
/// Ground Heat Exchangers." Applied Energy 187:790–806. § 3.1.
struct MultipoleParams {
    /// θ₁ = s / (2 · r_b) — dimensionless shank position
    /// where s is the center-to-center shank spacing and r_b is the borehole radius.
    theta1: f64,
    /// θ₂ = r_b / r_po — borehole-to-pipe radius ratio.
    theta2: f64,
    /// θ₃ = 1 / (2 · θ₁ · θ₂) = r_po / s — auxiliary geometric parameter.
    theta3: f64,
    /// σ = (k_g − k_s) / (k_g + k_s) — thermal conductivity contrast
    /// between grout and soil. σ < 0 when grout is less conductive than soil.
    sigma: f64,
    /// β = 2 · π · k_g · R_pipe — dimensionless pipe resistance
    /// where R_pipe is the pipe wall conduction resistance per unit length.
    beta: f64,
}

fn compute_multipole_params(config: &BoreholeConfig) -> MultipoleParams {
    let r_b = config.borehole_radius_m;
    let r_po = config.pipe_outer_radius_m;
    let s = config.shank_spacing_m;
    let k_g = config.grout_conductivity_w_per_m_k;
    let k_s = config.soil_conductivity_w_per_m_k;

    let theta1 = s / (2.0 * r_b);
    let theta2 = r_b / r_po;
    let theta3 = 1.0 / (2.0 * theta1 * theta2); // equivalently r_po / s
    let sigma = (k_g - k_s) / (k_g + k_s);

    let r_pipe = pipe_conduction_resistance_per_unit_length(
        r_po,
        config.pipe_inner_radius_m,
        config.pipe_conductivity_w_per_m_k,
    );
    let beta = 2.0 * PI * k_g * r_pipe;

    MultipoleParams {
        theta1,
        theta2,
        theta3,
        sigma,
        beta,
    }
}

/// Compute the borehole average thermal resistance for a single U-tube
/// using the first-order multipole method.
///
/// This is the primary output: R_b_avg [m·K/W] per unit borehole length,
/// representing the steady-state resistance between the borehole wall
/// and the average fluid temperature.
///
/// Reference: Javed, S. & Spitler, J.D. (2016). "Accuracy of Borehole
/// Thermal Resistance Calculation Methods for Grouted Single U-tube
/// Ground Heat Exchangers." Applied Energy 187:790–806. Equation 13.
///
/// ```text
/// R_b_avg = (1 / (4π · k_g)) · (β + ln(θ₂ / (2·θ₁·(1−θ₁⁴)^σ))
///           − num / den)
///
/// where:
///   num = θ₃² · [1 − (4σ·θ₁⁴) / (1−θ₁⁴)]²
///   den = (1+β)/(1−β) + θ₃² · [1 + (16σ·θ₁⁴) / (1−θ₁⁴)²]
/// ```
///
/// The first-order multipole method was developed by Claesson & Hellström
/// (2011). Javed & Spitler (2016) validated the first-order approximation
/// against the full multipole series solution and found it accurate to
/// within 0.2% across the typical parameter range for grouted boreholes.
///
/// Reference: Claesson, J. & Hellström, G. (2011). "Multipole method
/// to compute the conductive heat flows to and between pipes in a
/// borehole heat exchanger." HVAC&R Research 17(6):895–911.
#[must_use]
pub fn borehole_resistance_first_order_multipole(config: &BoreholeConfig) -> f64 {
    let r_b = config.borehole_radius_m;
    let k_g = config.grout_conductivity_w_per_m_k;

    // Guard against degenerate geometries.
    if r_b <= config.pipe_outer_radius_m || k_g <= 0.0 {
        return 0.0;
    }

    let p = compute_multipole_params(config);
    let k_g_eff = k_g.max(f64::MIN_POSITIVE);

    let theta1_2 = p.theta1 * p.theta1;
    let theta1_4 = theta1_2 * theta1_2;
    let one_minus_theta1_4 = 1.0 - theta1_4;

    // Final term 1: ln(θ₂ / (2 · θ₁ · (1 − θ₁⁴)^σ))
    let denom_ft1 = 2.0 * p.theta1 * libm::pow(one_minus_theta1_4, p.sigma).max(f64::MIN_POSITIVE);
    let ft1 = libm::log(p.theta2 / denom_ft1);

    // Numerator of final term 2: θ₃² · [1 − 4σ·θ₁⁴ / (1 − θ₁⁴)]²
    let inner_num = 1.0 - (4.0 * p.sigma * theta1_4) / one_minus_theta1_4;
    let theta3_2 = p.theta3 * p.theta3;
    let inner_num2 = inner_num * inner_num;
    let num_ft2 = theta3_2 * inner_num2;

    // Denominator of final term 2: (1+β)/(1−β) + θ₃²·[1 + 16σ·θ₁⁴ / (1−θ₁⁴)²]
    let den_ft2_pt1 = if (1.0 - p.beta).abs() > f64::EPSILON {
        (1.0 + p.beta) / (1.0 - p.beta)
    } else {
        // β = 1 would imply a short-circuit; treat as degenerate.
        f64::MAX
    };
    let den_ft2_pt2 =
        theta3_2 * (1.0 + (16.0 * p.sigma * theta1_4) / (one_minus_theta1_4 * one_minus_theta1_4));
    let den_ft2 = den_ft2_pt1 + den_ft2_pt2;

    let ft2 = if den_ft2.abs() > f64::EPSILON {
        num_ft2 / den_ft2
    } else {
        0.0
    };

    (1.0 / (4.0 * PI * k_g_eff)) * (p.beta + ft1 - ft2)
}

/// Total borehole thermal resistance per unit length [m·K/W] for a single
/// U-tube, computed via the first-order multipole method.
///
/// R_b' = R_b_avg (Javed & Spitler 2016, Equation 13)
///
/// This is the resistance used for the borehole-wall-to-average-fluid
/// temperature calculation in [`BoreholeGFunctionModel`].
fn borehole_resistance_per_unit_length(config: &BoreholeConfig) -> f64 {
    borehole_resistance_first_order_multipole(config)
}

/// Grout-only thermal resistance derived from the multipole method.
///
/// R_grout' = R_b_avg − R_pipe' / 2
///
/// The pipe conduction resistance is divided by 2 because the two legs
/// of the U-tube provide parallel heat transfer paths.
///
/// Reference: Javed, S. & Spitler, J.D. (2016). Equation 3.
// Validation helper used only by the tests below; production code uses
// borehole_resistance_per_unit_length, which calls the first-order multipole
// method directly. The grout-only split provides a verifiable intermediate
// value for test coverage of Javed & Spitler (2016) Eq. 3.
#[cfg(test)]
fn grout_resistance_per_unit_length(config: &BoreholeConfig) -> f64 {
    let r_b_avg = borehole_resistance_first_order_multipole(config);
    let r_pipe = pipe_conduction_resistance_per_unit_length(
        config.pipe_outer_radius_m,
        config.pipe_inner_radius_m,
        config.pipe_conductivity_w_per_m_k,
    );
    r_b_avg - r_pipe / 2.0
}

// ---------------------------------------------------------------------------
// Exponential integral E₁(x) — infinite line source kernel
// ---------------------------------------------------------------------------

/// Series weights `1 / (k · k!)` for the term index `k = 1..=20`, used by
/// the x ≤ 1 branch of [`exp_int_e1`].
///
/// `k · k!` is exactly representable in f64 for `k ≤ 17` (`17 · 17!` ≈
/// 6.05e15 < 2⁵³), so those entries are the correctly rounded reciprocals;
/// for `k ≥ 18` the product exceeds 2⁵³, while `x^k ≤ 1` bounds those terms
/// by `w_k ≤ 1/(18 · 18!) ≈ 8.7e-18 < 1e-16` and the convergence test exits
/// no later than `k = 18`. Multiplying `(-x)^k` by a pre-rounded reciprocal
/// `1 / (k · k!)` rather than dividing `(-x)^k / (k · k!)` introduces at
/// most 1-2 ULP of rounding difference (near machine precision, well within
/// the `4 * f64::EPSILON` series oracle tolerance).
const E1_SERIES_WEIGHTS: [f64; 20] = {
    let mut weights = [0.0_f64; 20];
    let mut factorial = 1.0_f64;
    let mut k = 1.0_f64;
    let mut i = 0;
    while i < 20 {
        factorial *= k; // k!
        weights[i] = 1.0 / (k * factorial); // 1 / (k · k!)
        k += 1.0;
        i += 1;
    }
    weights
};

/// Exponential integral E₁(x) = ∫_x^∞ e^{-t} / t dt  for x > 0.
///
/// Computed piecewise: a convergent series for x ≤ 1 and a rational fit
/// for x > 1.
///
/// For x ≤ 1: series expansion
///   E₁(x) = -γ - ln(x) - Σ_{k=1}^∞ (-x)^k / (k · k!)
///
/// For x > 1: rational approximation in Horner form
///   x·eˣ·E₁(x) = (x⁴ + a₁x³ + a₂x² + a₃x + a₄) /
///                (x⁴ + b₁x³ + b₂x² + b₃x + b₄) + ε(x)
///
/// The x > 1 rational fit has |ε(x)| < 2×10⁻⁸ (Abramowitz & Stegun 1964,
/// Eq. 5.1.56); the series branch converges to near machine precision.
fn exp_int_e1(x: f64) -> f64 {
    if x <= 0.0 {
        return f64::INFINITY;
    }

    if x <= 1.0 {
        // Series expansion for small x:
        // E₁(x) = -γ - ln(x) - Σ_{k=1}^∞ (-x)^k / (k · k!)
        // Reference: Abramowitz & Stegun 1964, Eq. 5.1.11
        //
        // Each term is `(-x)^k · E1_SERIES_WEIGHTS[k-1]` with the weight
        // 1/(k · k!) tabulated instead of recomputed: this eliminates the
        // loop-carried factorial recurrence and per-term division inside
        // the series loop (`libm::log(x)` remains part of the branch cost)
        // for the O(log N) per-step aggregated-history walk (each block
        // evaluates E₁ once).
        let mut e1 = -EULER_GAMMA - libm::log(x);
        let mut x_pow = 1.0_f64; // (-x)^k

        for &weight in E1_SERIES_WEIGHTS.iter() {
            x_pow *= -x; // (-x)^k = (-x)^{k-1} · (-x)
            let a_k = x_pow * weight; // (-x)^k / (k · k!)
            e1 -= a_k;
            if a_k.abs() < 1e-16 {
                break;
            }
        }
        e1
    } else {
        // e^{-x} underflows to 0 for huge finite x and +inf; E₁ is then zero
        // at double precision, so return before the polynomials, which would
        // otherwise overflow to inf and make the ratio NaN.
        let exp_neg_x = libm::exp(-x);
        if exp_neg_x == 0.0 {
            return 0.0;
        }
        // Abramowitz & Stegun 1964, Eq. 5.1.56 (4/4), verbatim coefficients:
        // x e^x E₁(x) = N(x)/D(x) + ε(x), |ε(x)| < 2e-8
        let numer = (((x + 8.573_328_740_1) * x + 18.059_016_973_0) * x + 8.634_760_892_5) * x
            + 0.267_773_734_3;
        let denom = (((x + 9.573_322_345_4) * x + 25.632_956_148_6) * x + 21.099_653_082_7) * x
            + 3.958_496_922_8;
        exp_neg_x * numer / (x * denom)
    }
}

// ---------------------------------------------------------------------------
// g-function
// ---------------------------------------------------------------------------

/// Dimensionless temperature response at the borehole wall (the g-function).
///
/// The g-function g(τ) gives the dimensionless temperature change at the
/// borehole wall for a unit-step heat pulse, where τ = t / t_s is the
/// dimensionless time and t_s = H² / (9α) is the characteristic diffusion
/// time.
///
/// This implementation uses the **infinite line source** (ILS) model as the
/// building block, which is the exact solution for a constant-strength line
/// source in an infinite homogeneous medium (Ingersoll et al. 1954).
///
/// ```text
/// g_ils(τ, r_b / H) = 0.5 · E₁(x),  x = 9 (r_b / H)² / (4 τ)
/// ```
///
/// where E₁ is the exponential integral and r_b / H is the dimensionless
/// borehole radius. Substituting `t = τ · t_s = τ H² / (9α)` into the ILS
/// argument `x = r_b² / (4 α t)` yields `x = 9 (r_b / H)² / (4 τ)`.
///
/// The pure ILS response is evaluated for all positive τ with no regime
/// handoff branch. Eskilson's radial validity condition `t > 5 r_b² / α`
/// (equivalently `τ > 45 (r_b / H)²`) marks where the line-source
/// idealization applies; at earlier times grout and fluid capacitance
/// dominate and ILS overestimates the response. Pure ILS also neglects
/// finite-length and ground-surface effects: it grows logarithmically
/// without bound and increasingly overestimates the temperature change
/// relative to finite line source (FLS) solutions at multi-decade times
/// (τ ≥ 1), while staying within about 2% of FLS over 1-year residential
/// horizons.
///
/// Eskilson (1987) defines the characteristic time as:
/// ```text
/// t_s = H² / (9α)   [s]
/// ```
/// where H is borehole depth [m] and α is soil thermal diffusivity [m²/s].
fn g_function(tau: f64, rb_over_h: f64) -> f64 {
    if tau <= 0.0 {
        return 0.0;
    }
    // ILS g-function argument: with t = τ t_s = τ H² / (9α),
    // x = rb² / (4αt) = (9/4) (rb/H)² / τ
    let x = (9.0 / 4.0) * (rb_over_h * rb_over_h) / tau.max(f64::MIN_POSITIVE);
    if x > 700.0 {
        // e^{-x} → 0, E₁ is negligible
        return 0.0;
    }
    0.5 * exp_int_e1(x)
}

// ---------------------------------------------------------------------------
// Borehole model
// ---------------------------------------------------------------------------

/// Transient borehole heat exchanger model.
///
/// Tracks cumulative heat extraction/rejection history and computes the
/// time-varying entering water temperature via g-function convolution.
///
/// # Interior mutability
///
/// The thermal history is stored behind a [`RwLock`] so that
/// [`Self::compute_entering_water_temp`] can read the history via `&self` while
/// [`Self::record_heat_rate`] can update it. This is a legitimate use of interior
/// mutability: the model presents an immutable façade to equipment code
/// that calls `SourceTemperature::compute(&self, …)`, while accumulating
/// state internally.
#[derive(Debug)]
pub struct BoreholeGFunctionModel {
    config: BoreholeConfig,
    history: RwLock<AggregatedLoadHistory>,
    /// Characteristic time scale t_s = H² / (9α) [s].
    ts_s: f64,
    /// Dimensionless borehole radius r_b / H.
    rb_over_h: f64,
    /// Pre-computed borehole thermal resistance per unit length [m·K/W].
    rb_per_unit_length: f64,
}

impl BoreholeGFunctionModel {
    /// Create a new borehole model with the given configuration.
    #[must_use]
    pub fn new(config: BoreholeConfig) -> Self {
        let diffusivity_m2_per_s = if config.soil_diffusivity_m2_per_day > 0.0 {
            config.soil_diffusivity_m2_per_day / SECONDS_PER_DAY
        } else {
            DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY / SECONDS_PER_DAY
        };
        // Eskilson (1987): characteristic time t_s = H² / (9α)
        let ts_s = config.borehole_depth_m * config.borehole_depth_m / (9.0 * diffusivity_m2_per_s);
        let rb_over_h = config.borehole_radius_m / config.borehole_depth_m;
        let rb_per_unit_length = borehole_resistance_per_unit_length(&config);

        Self {
            config,
            history: RwLock::new(AggregatedLoadHistory::new()),
            ts_s,
            rb_over_h,
            rb_per_unit_length,
        }
    }

    /// Compute the entering water temperature [°C] from the far-field
    /// ground temperature and the borehole thermal perturbation history.
    ///
    /// # Equation
    ///
    /// ```text
    /// T_f(t) = T_far(t) + ΔT_b(t) + q'(t) · R_b'
    /// ```
    ///
    /// where:
    /// - `T_far(t)` is the Kusuda-Achenbach temperature at borehole mid-depth
    /// - `ΔT_b(t)` is the borehole wall temperature perturbation from
    ///   g-function convolution of past heat rates
    /// - `q'(t) = Q(t) / H / N` is the most recent heat extraction rate per
    ///   unit borehole length per borehole [W/m]
    /// - `R_b'` is the borehole thermal resistance per unit length [m·K/W]
    #[must_use]
    pub fn compute_entering_water_temp(&self, env: &EnvironmentState) -> f64 {
        // Far-field ground temperature at borehole mid-depth
        let t_far = kusuda_achenbach_temp(
            self.config.borehole_depth_m / 2.0,
            env.weather.day_of_year,
            env.weather.ground_t_mean_c,
            env.weather.ground_t_amplitude_c,
            env.weather.ground_phase_day,
            self.config.soil_diffusivity_m2_per_day,
        );

        let history = self
            .history
            .read()
            .expect("borehole history RwLock poisoned");
        let delta_t_wall = self.compute_wall_perturbation(&history);

        // Add the resistive temperature drop from the most recent heat rate:
        // T_f = T_b + q' · R_b'
        // where q' is the heat rate per unit length per borehole.
        let latest_q = history.latest_heat_rate_w();
        let n_bh = self.config.number_of_boreholes.max(1) as f64;
        let h = self.config.borehole_depth_m.max(1.0);
        // Heat extraction per unit length per borehole [W/m]
        let q_per_unit = latest_q / h / n_bh;
        // Temperature drop from borehole wall to fluid [K].
        // From Javed & Spitler (2016): R_b' = (T_f - T_borehole_wall) / q'
        // Rearranged: T_f = T_borehole_wall + q' · R_b'
        // where q' is positive for injection (cooling) per Eskilson convention.
        let delta_t_resistance = q_per_unit * self.rb_per_unit_length;

        t_far + delta_t_wall + delta_t_resistance
    }

    /// Compute the borehole wall temperature perturbation [°C] from the
    /// g-function convolution of past heat rates.
    ///
    /// Uses temporal superposition (convolution) of step-changes in heat
    /// extraction rate, following Eskilson (1987):
    ///
    /// ```text
    /// ΔT_b(t_n) = (1 / (2π k_s H N)) × Σ_{i=1}^{n} (q_i − q_{i−1}) ×
    ///              g((t_n − t_{i−1}) / t_s)
    /// ```
    ///
    /// **Sign convention** (Eskilson 1987): positive Q means heat injected
    /// INTO the ground (cooling/rejection → ground warms → ΔT_b > 0).
    /// Negative Q means heat extracted FROM the ground (heating/extraction →
    /// ground cools → ΔT_b < 0).
    ///
    /// The convolution is evaluated block by block over the aggregated
    /// history, newest to oldest, as `Σ q_i · (g(age_start_i) − g(age_end_i))`.
    /// This telescopes to the step-change form above when no blocks are merged
    /// and approximates it when they are. The walk costs one `g_function` call
    /// per stored block, which is `O(log N)`.
    fn compute_wall_perturbation(&self, history: &AggregatedLoadHistory) -> f64 {
        let k_s = self.config.soil_conductivity_w_per_m_k;
        let h = self.config.borehole_depth_m.max(1.0);
        let n = self.config.number_of_boreholes.max(1) as f64;
        // Pre-factor for the borehole wall temperature change per unit heat rate.
        // Positive Q (injection) → positive ΔT_b (warming).
        let coeff = 1.0 / (2.0 * PI * k_s * h * n);

        let ts = self.ts_s.max(f64::MIN_POSITIVE);
        let rb_over_h = self.rb_over_h;

        let mut age_end_s = 0.0;
        let mut g_end = 0.0;
        let mut sum = 0.0;
        for level in &history.levels {
            for block in level.iter().rev() {
                let age_start_s = age_end_s + block.duration_s;
                let g_start = g_function(age_start_s / ts, rb_over_h);
                sum += block.heat_rate_w * (g_start - g_end);
                age_end_s = age_start_s;
                g_end = g_start;
            }
        }

        sum * coeff
    }

    /// Record heat extraction/injection rate for the current timestep.
    ///
    /// Call this **after** computing equipment performance for the current
    /// step, so that this heat rate feeds into the convolution for *future*
    /// timesteps.
    ///
    /// # Sign convention (Eskilson 1987)
    ///
    /// Positive `heat_rate_w` = heat injected INTO the ground (cooling mode:
    /// heat pump rejects heat to the ground loop, warming the borehole).
    ///
    /// Negative `heat_rate_w` = heat extracted FROM the ground (heating mode:
    /// heat pump removes energy from the ground loop, cooling the borehole).
    ///
    /// # Parameters
    ///
    /// * `heat_rate_w` -- Net thermal power exchanged with the ground (W),
    ///   positive for injection (cooling), negative for extraction (heating).
    /// * `dt_s` -- Duration of the timestep (s).
    ///
    /// Non-finite `heat_rate_w` or `dt_s`, and `dt_s <= 0.0`, are no-ops: the
    /// recorded history and [`Self::compute_entering_water_temp`] are left
    /// untouched.
    pub fn record_heat_rate(&self, heat_rate_w: f64, dt_s: f64) {
        if !heat_rate_w.is_finite() || !dt_s.is_finite() || dt_s <= 0.0 {
            return;
        }
        self.history
            .write()
            .expect("borehole history RwLock poisoned")
            .push(heat_rate_w, dt_s);
    }
}

/// A deep copy of the model's immutable configuration and its accumulated
/// thermal history. `RwLock` is not `Clone`, so the lock is rebuilt around
/// a copy of the guarded history (read under the same poison convention as
/// the model's readers). The clone shares nothing with the original: both
/// histories can be recorded into without affecting the other.
impl Clone for BoreholeGFunctionModel {
    fn clone(&self) -> Self {
        Self {
            config: self.config.clone(),
            history: RwLock::new(
                self.history
                    .read()
                    .expect("borehole history RwLock poisoned")
                    .clone(),
            ),
            ts_s: self.ts_s,
            rb_over_h: self.rb_over_h,
            rb_per_unit_length: self.rb_per_unit_length,
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // --- E₁ function accuracy ---

    /// Reference values for E₁ computed with mpmath at 50 decimal digits,
    /// rounded to the nearest f64. The literals round-trip exactly.
    const E1_REFERENCE_POINTS: &[(f64, f64)] = &[
        (0.1, 1.822_923_958_419_390_6),
        (0.5, 0.559_773_594_776_160_8),
        (1.0 - 1e-12, 0.219_383_934_395_888_16),
        (1.0, 0.219_383_934_395_520_29),
        (1.0 + 1e-12, 0.219_383_934_395_152_36),
        (2.0, 0.048_900_510_708_061_12),
        (5.0, 0.001_148_295_591_275_325_7),
        (10.0, 4.156_968_929_685_325e-6),
        (20.0, 9.835_525_290_649_882e-11),
        (100.0, 3.683_597_761_682_032e-46),
        (700.0, 1.406_518_766_234_033e-307),
        (710.0, 6.295_773_636_739_05e-312),
        (720.0, 2.818_633_44e-316),
        (738.0, 5e-324),
        (750.0, 0.0), // e^{-750} underflows: true value < 1e-325
    ];

    /// Tolerance for the x > 1 branch: the A&S Eq. 5.1.56 fitted error bound
    /// scaled by e^{-x}/x, plus the declared representation and rounding slack.
    fn e1_oracle_tolerance(x: f64, reference: f64) -> f64 {
        2e-8 * libm::exp(-x) / x + 64.0 * f64::EPSILON * reference.abs()
    }

    /// E₁ matches a 50-digit reference oracle at small-x series points.
    #[test]
    fn e1_matches_reference_on_series_branch() {
        for &(x, reference) in E1_REFERENCE_POINTS.iter().filter(|&&(x, _)| x <= 1.0) {
            let val = exp_int_e1(x);
            // The 20-term series converges to near machine precision.
            assert!(
                (val - reference).abs() <= 4.0 * f64::EPSILON * reference.abs(),
                "E₁({x}) = {val}, reference {reference}"
            );
        }
    }

    /// E₁ matches a 50-digit reference oracle at rational-fit points,
    /// including huge x where e^{-x} underflows and both agree on 0.0.
    #[test]
    fn e1_matches_reference_on_rational_fit_branch() {
        for &(x, reference) in E1_REFERENCE_POINTS.iter().filter(|&&(x, _)| x > 1.0) {
            let val = exp_int_e1(x);
            assert!(
                (val - reference).abs() <= e1_oracle_tolerance(x, reference),
                "E₁({x}) = {val}, reference {reference}"
            );
        }
    }

    /// E₁ is continuous across the x = 1 seam between the series and the
    /// rational fit.
    #[test]
    fn e1_is_continuous_across_the_seam_at_one() {
        let below = exp_int_e1(1.0 - 1e-12);
        let at = exp_int_e1(1.0);
        let above = exp_int_e1(1.0 + 1e-12);
        // dE₁/dx = -e^{-x}/x, so over ±1e-12 the true change is ~3.7e-13;
        // 1e-11 leaves float slack while still catching any seam jump.
        let max_step = 1e-11;
        assert!(
            below > at && at > above,
            "E₁ must decrease monotonically through x = 1: below={below}, at={at}, above={above}"
        );
        assert!(
            (below - at).abs() <= max_step && (at - above).abs() <= max_step,
            "E₁ must be continuous at x = 1: below={below}, at={at}, above={above}"
        );
    }

    /// E₁ returns 0.0 for +inf and huge finite x (where e^{-x} underflows)
    /// instead of a NaN from an inf/inf polynomial ratio.
    #[test]
    fn e1_underflows_to_zero_for_huge_arguments() {
        assert_eq!(exp_int_e1(f64::INFINITY), 0.0);
        assert_eq!(exp_int_e1(1e308), 0.0);
        assert_eq!(exp_int_e1(1e4), 0.0);
    }

    /// E₁ is +inf for x <= 0 and NaN for NaN input.
    #[test]
    fn e1_extreme_domain_inputs() {
        assert_eq!(exp_int_e1(0.0), f64::INFINITY);
        assert_eq!(exp_int_e1(-1.0), f64::INFINITY);
        assert!(exp_int_e1(f64::NAN).is_nan());
    }

    /// E₁ decreases strictly across densely log-spaced positive x until
    /// e^{-x} underflows to 0.0, after which it stays at 0.0.
    #[test]
    fn e1_strictly_decreasing_across_log_spaced_domain() {
        let n = 4_000;
        let mut prev = exp_int_e1(1e-6);
        assert!(prev > 0.0);
        for k in 1..=n {
            let x = 1e-6 * 1e10_f64.powf(k as f64 / n as f64);
            let val = exp_int_e1(x);
            assert!(val >= 0.0, "E₁({x}) = {val} must be non-negative");
            if prev > 0.0 {
                assert!(val < prev, "E₁ must decrease: E₁({x}) = {val} after {prev}");
            } else {
                assert!(
                    val <= prev,
                    "E₁ must be non-increasing after underflow: E₁({x}) = {val} after {prev}"
                );
            }
            prev = val;
        }
        assert_eq!(prev, 0.0, "E₁ must reach the underflow plateau by x = 1e4");
    }

    // --- g-function ---

    /// g-function approaches zero as τ → 0.
    #[test]
    fn g_function_zero_at_tau_zero() {
        assert_eq!(g_function(0.0, 0.001), 0.0);
        assert_eq!(g_function(-1.0, 0.001), 0.0);
    }

    /// g-function should be positive and strictly increasing for small τ.
    #[test]
    fn g_function_increasing_with_tau() {
        let g1 = g_function(0.01, 0.001);
        let g2 = g_function(0.1, 0.001);
        let g3 = g_function(1.0, 0.001);
        assert!(g1 > 0.0, "g(0.01) > 0");
        assert!(g1 < g2, "g(0.01) < g(0.1)");
        assert!(g2 < g3, "g(0.1) < g(1.0)");
    }

    /// `g_function(tau, r_b / H)` matches the infinite line source solution
    /// `0.5 * E_1(9 * (r_b / H)^2 / (4 * tau))` across three aspect ratios and
    /// eight decades of Eskilson dimensionless time (tau from 1e-6 to 1e2)
    /// `tau = 9 * alpha * t / H^2`. Reference values computed independently
    /// with mpmath at 80 decimal digits.
    #[test]
    fn g_function_matches_infinite_line_source_time_conversion() {
        const CASES: &[(f64, f64, f64)] = &[
            (0.0005, 1e-6, 0.245_239_384_466_532_4),
            (0.0005, 1e-4, 2.304_467_882_855_573),
            (0.0005, 1e-2, 4.604_272_550_593_603),
            (0.0005, 1.0, 6.906_829_800_233_112),
            (0.0005, 100.0, 9.209_414_614_789_697),
            (0.00075, 1e-6, 0.071_440_932_568_966_99),
            (0.00075, 1e-4, 1.902_502_383_484_038),
            (0.00075, 1e-2, 4.198_842_597_128_739),
            (0.00075, 1.0, 6.501_365_043_687_287),
            (0.00075, 100.0, 8.803_949_510_197_158),
            (0.001, 1e-6, 0.017_381_036_559_722_3),
            (0.001, 1e-4, 1.619_699_186_261_316),
            (0.001, 1e-2, 3.911_209_739_101_352),
            (0.001, 1.0, 6.213_683_463_422_573),
            (0.001, 100.0, 8.516_267_442_667_252),
        ];

        for &(r, tau, expected) in CASES {
            let x = (9.0 / 4.0) * r.powi(2) / tau;
            let actual = g_function(tau, r);
            assert_eq!(
                actual.to_bits(),
                (0.5 * exp_int_e1(x)).to_bits(),
                "the aspect-ratio square changed at tau={tau}, r={r}"
            );
            let tol = if x <= 1.0 {
                4.0 * f64::EPSILON * expected.abs()
            } else {
                0.5 * e1_oracle_tolerance(x, 2.0 * expected)
            };
            assert!(
                (actual - expected).abs() <= tol,
                "g_function(tau={tau}, r={r}) [x={x}]: actual={actual}, expected={expected}, tol={tol}"
            );
        }
    }

    // --- borehole resistance ---

    #[test]
    fn pipe_resistance_positive_for_valid_geometry() {
        let r_pipe = pipe_conduction_resistance_per_unit_length(0.01335, 0.01085, 0.40);
        assert!(r_pipe > 0.0, "pipe resistance must be positive");
        // Verified: ln(0.01335/0.01085) / (2π × 0.40) ≈ 0.2073 / 2.5133 = 0.0825
        // Reference: Carslaw & Jaeger (1959) §2.3.
        assert!(
            (r_pipe - 0.0825).abs() < 0.005,
            "pipe resistance ~0.0825 m·K/W, got {r_pipe}"
        );
    }

    #[test]
    fn pipe_resistance_zero_for_invalid_input() {
        assert_eq!(
            pipe_conduction_resistance_per_unit_length(0.01, 0.02, 0.4),
            0.0,
            "outer ≤ inner → zero resistance"
        );
        assert_eq!(
            pipe_conduction_resistance_per_unit_length(0.02, 0.01, 0.0),
            0.0,
            "zero conductivity → zero resistance"
        );
    }

    /// Grout resistance via first-order multipole method for default geometry.
    /// Reference: Javed & Spitler (2016) Eq. 3: R_grout = R_b_avg − R_pipe / 2.
    #[test]
    fn grout_resistance_from_multipole_method() {
        let cfg = BoreholeConfig::default();
        let r_grout = grout_resistance_per_unit_length(&cfg);
        assert!(r_grout > 0.0, "grout resistance must be positive");
        // Verified numerically: 0.208 m·K/W for default geometry
        assert!(
            (r_grout - 0.208).abs() < 0.05,
            "grout resistance ~0.208 m·K/W for default geometry, got {r_grout}"
        );
    }

    /// Borehole resistance via Javed & Spitler (2016) Eq. 13 for default geometry.
    /// Verified numerically against EnergyPlus reference implementation.
    #[test]
    fn borehole_resistance_matches_javed_spitler_2016_eq13() {
        let cfg = BoreholeConfig::default();
        let rb = borehole_resistance_per_unit_length(&cfg);
        // Verified: R_b_avg = 0.250 m·K/W (Python verification)
        assert!(
            (rb - 0.250).abs() < 0.02,
            "borehole resistance ~0.250 m·K/W (Javed & Spitler 2016 Eq. 13), got {rb}"
        );
        // Sanity bounds: typical U-tube R_b' is 0.10–0.30 m·K/W
        assert!(rb > 0.05 && rb < 0.50);
    }

    /// Wider shank spacing reduces thermal short-circuiting → lower resistance.
    #[test]
    fn wider_shank_spacing_reduces_resistance() {
        let cfg_narrow = BoreholeConfig {
            shank_spacing_m: 0.040, // tight shanks → more short-circuiting
            ..BoreholeConfig::default()
        };
        let cfg_wide = BoreholeConfig {
            shank_spacing_m: 0.080, // wide shanks → less short-circuiting
            ..BoreholeConfig::default()
        };
        let rb_narrow = borehole_resistance_per_unit_length(&cfg_narrow);
        let rb_wide = borehole_resistance_per_unit_length(&cfg_wide);
        assert!(
            rb_narrow > rb_wide,
            "wider shank spacing should reduce thermal short-circuiting: \
             narrow={rb_narrow}, wide={rb_wide}"
        );
    }

    // --- Borehole model behavior ---

    /// With no thermal history, entering water temp equals far-field ground
    /// temperature at borehole mid-depth.
    #[test]
    fn no_history_returns_far_field_temp() {
        let model = BoreholeGFunctionModel::new(BoreholeConfig::default());
        // Build a minimal EnvironmentState via the types crate. Since we don't
        // have access to test_utils here, use the lowest-level construction.
        // The test verifies the baseline: with zero history entries,
        // ΔT_wall = 0 and T_f = T_far.
        let env = make_test_env(10.0, 0.0, 35.0, 182.0);
        let t = model.compute_entering_water_temp(&env);
        // At mid-depth (30m) with amplitude 0, T_far = T_mean = 10°C
        assert!(
            (t - 10.0).abs() < 1.0,
            "no history → T_f ≈ T_far = 10°C, got {t}"
        );
    }

    /// Recording heat extraction (heating mode: Q < 0) should cause the
    /// entering water temperature to drop over time (ground cools).
    #[test]
    fn sustained_heat_extraction_decreases_ewt() {
        let model = BoreholeGFunctionModel::new(BoreholeConfig::default());
        let env = make_test_env(10.0, 0.0, 35.0, 182.0);

        // 30 days of continuous heat extraction at 5 kW (negative sign:
        // Eskilson convention, extraction = negative Q)
        let q_w = -5_000.0;
        let dt_s = 3600.0;
        let t_initial = model.compute_entering_water_temp(&env);

        for _ in 0..(24 * 30) {
            model.record_heat_rate(q_w, dt_s);
        }

        let t_depleted = model.compute_entering_water_temp(&env);
        assert!(
            t_depleted < t_initial,
            "30 days extraction should decrease EWT: initial={t_initial}, depleted={t_depleted}"
        );
        let drop = t_initial - t_depleted;
        assert!(
            drop > 0.5,
            "30 days of 5 kW extraction should drop EWT > 0.5°C, got {drop}°C"
        );
    }

    /// Recording heat rejection (cooling mode: Q > 0) should cause the
    /// entering water temperature to rise over time (ground warms).
    #[test]
    fn sustained_heat_rejection_increases_ewt() {
        let model = BoreholeGFunctionModel::new(BoreholeConfig::default());
        let env = make_test_env(10.0, 0.0, 35.0, 182.0);

        // 30 days of continuous heat rejection at 5 kW (positive sign:
        // Eskilson convention, injection = positive Q)
        let q_w = 5_000.0;
        let dt_s = 3600.0;
        let t_initial = model.compute_entering_water_temp(&env);

        for _ in 0..(24 * 30) {
            model.record_heat_rate(q_w, dt_s);
        }

        let t_charged = model.compute_entering_water_temp(&env);
        assert!(
            t_charged > t_initial,
            "30 days rejection should increase EWT: initial={t_initial}, charged={t_charged}"
        );
        let rise = t_charged - t_initial;
        assert!(
            rise > 0.5,
            "30 days of 5 kW rejection should raise EWT > 0.5°C, got {rise}°C"
        );
    }

    /// Zero heat rate over long periods should cause the perturbation to
    /// approach zero (thermal recovery of the ground).
    #[test]
    fn zero_heat_after_extraction_allows_recovery() {
        let model = BoreholeGFunctionModel::new(BoreholeConfig::default());
        let env = make_test_env(10.0, 0.0, 35.0, 182.0);

        // Extract heat for 30 days (negative Q)
        let q_w = -5_000.0;
        let dt_s = 3600.0;
        for _ in 0..(24 * 30) {
            model.record_heat_rate(q_w, dt_s);
        }
        let t_depleted = model.compute_entering_water_temp(&env);

        // Zero rate for 60 days (summer recovery)
        for _ in 0..(24 * 60) {
            model.record_heat_rate(0.0, dt_s);
        }
        let t_recovered = model.compute_entering_water_temp(&env);

        assert!(
            t_recovered > t_depleted,
            "60 days recovery should warm back toward initial: depleted={t_depleted}, recovered={t_recovered}"
        );
    }

    /// Multiple small entries produce the same result as one large entry
    /// with the same total heat: a constant load telescopes exactly, so any
    /// difference is pure floating-point summation slack.
    #[test]
    fn superposition_linearity() {
        let model1 = BoreholeGFunctionModel::new(BoreholeConfig::default());
        let model2 = BoreholeGFunctionModel::new(BoreholeConfig::default());
        let env = make_test_env(10.0, 0.0, 35.0, 182.0);

        // Model 1: 10 kW for 1 hour x 10 = 10 hours at constant 10 kW
        for _ in 0..10 {
            model1.record_heat_rate(10_000.0, 3600.0);
        }
        let t1 = model1.compute_entering_water_temp(&env);

        // Model 2: single 10-hour step at 10 kW
        model2.record_heat_rate(10_000.0, 36_000.0);
        let t2 = model2.compute_entering_water_temp(&env);

        assert!(
            (t1 - t2).abs() <= 1e-11,
            "discrete vs lumped constant load must agree within 1e-11 K: t1={t1}, t2={t2}"
        );
    }

    /// A field with N boreholes should show less temperature change than a
    /// single borehole for the same total load (because the load is shared).
    #[test]
    fn multiple_boreholes_share_load() {
        let cfg_single = BoreholeConfig {
            number_of_boreholes: 1,
            ..BoreholeConfig::default()
        };
        let cfg_four = BoreholeConfig {
            number_of_boreholes: 4,
            ..BoreholeConfig::default()
        };

        let model_single = BoreholeGFunctionModel::new(cfg_single);
        let model_four = BoreholeGFunctionModel::new(cfg_four);
        let env = make_test_env(10.0, 0.0, 35.0, 182.0);

        // Same total heat injection, split across boreholes
        for _ in 0..(24 * 30) {
            model_single.record_heat_rate(5_000.0, 3600.0);
            model_four.record_heat_rate(5_000.0, 3600.0);
        }

        let t_single = model_single.compute_entering_water_temp(&env);
        let t_four = model_four.compute_entering_water_temp(&env);

        // 4 boreholes → less temperature rise per borehole → lower EWT
        assert!(
            t_single > t_four,
            "4 boreholes should have smaller ΔT than 1: single={t_single}, four={t_four}"
        );
    }

    /// Higher borehole resistance amplifies the temperature drop during
    /// heat extraction: for a given negative heat rate, a model with larger
    /// R_b' should produce a lower entering water temperature.
    /// Verifies the sign of the resistance term in the governing equation
    /// T_f = T_far + ΔT_b + q'·R_b'.
    #[test]
    fn higher_resistance_lowers_ewt_during_extraction() {
        // Low pipe conductivity → higher R_pipe → higher total R_b'.
        // Pipe conductivity only affects R_b', not the wall perturbation
        // (which depends on soil conductivity), so this isolates the
        // resistance term sign.
        let cfg_high_rb = BoreholeConfig {
            pipe_conductivity_w_per_m_k: 0.10, // very insulating → high R_pipe, high R_b'
            ..BoreholeConfig::default()
        };
        let cfg_low_rb = BoreholeConfig {
            pipe_conductivity_w_per_m_k: 100.0, // very conductive → low R_pipe, low R_b'
            ..BoreholeConfig::default()
        };

        let model_high_rb = BoreholeGFunctionModel::new(cfg_high_rb);
        let model_low_rb = BoreholeGFunctionModel::new(cfg_low_rb);
        let env = make_test_env(10.0, 0.0, 35.0, 182.0);

        let q_w = -5_000.0;
        let dt_s = 3600.0;
        for _ in 0..(24 * 30) {
            model_high_rb.record_heat_rate(q_w, dt_s);
            model_low_rb.record_heat_rate(q_w, dt_s);
        }

        let t_high_rb = model_high_rb.compute_entering_water_temp(&env);
        let t_low_rb = model_low_rb.compute_entering_water_temp(&env);

        // Correct sign: higher R_b' → more temperature drop for the same
        // extraction → lower EWT. A sign error would reverse this.
        assert!(
            t_high_rb < t_low_rb,
            "higher R_b' should lower EWT during extraction: \
             high_Rb={t_high_rb}, low_Rb={t_low_rb}"
        );
    }

    // --- Aggregated load history and Duhamel oracle ---

    /// Exact step-change Duhamel superposition over the raw pulse sequence.
    ///
    /// For a piecewise-constant heat rate history this evaluates
    /// `sum_i (q_i - q_{i-1}) * g((t_n - t_{i-1}) / t_s)` directly, one term per
    /// recorded pulse, which is the textbook temporal-superposition form and is
    /// independent of the block aggregation the model uses.
    fn raw_duhamel_wall_perturbation(model: &BoreholeGFunctionModel, pulses: &[(f64, f64)]) -> f64 {
        let k_s = model.config.soil_conductivity_w_per_m_k;
        let h = model.config.borehole_depth_m.max(1.0);
        let n = model.config.number_of_boreholes.max(1) as f64;
        let ts = model.ts_s.max(f64::MIN_POSITIVE);
        let rb_over_h = model.rb_over_h;

        let total_s: f64 = pulses.iter().map(|&(_, dt_s)| dt_s).sum();
        let mut sum = 0.0;
        let mut prev_q = 0.0;
        let mut elapsed_start_s = 0.0;
        for &(q_w, dt_s) in pulses {
            let age_s = (total_s - elapsed_start_s).max(0.0);
            sum += (q_w - prev_q) * g_function(age_s / ts, rb_over_h);
            prev_q = q_w;
            elapsed_start_s += dt_s;
        }
        sum / (2.0 * PI * k_s * h * n)
    }

    /// Wall perturbation currently held by the model's aggregated history.
    fn aggregated_wall_perturbation(model: &BoreholeGFunctionModel) -> f64 {
        let history = model
            .history
            .read()
            .expect("borehole history RwLock poisoned");
        model.compute_wall_perturbation(&history)
    }

    /// Total number of load blocks currently stored across all levels.
    fn stored_block_count(model: &BoreholeGFunctionModel) -> usize {
        let history = model
            .history
            .read()
            .expect("borehole history RwLock poisoned");
        history.levels.iter().map(VecDeque::len).sum()
    }

    /// Total duration [s] and total energy [W*s] held by the aggregated history.
    fn stored_duration_and_energy(model: &BoreholeGFunctionModel) -> (f64, f64) {
        let history = model
            .history
            .read()
            .expect("borehole history RwLock poisoned");
        history
            .levels
            .iter()
            .flatten()
            .fold((0.0, 0.0), |(duration, energy), block| {
                (
                    duration + block.duration_s,
                    energy + block.heat_rate_w * block.duration_s,
                )
            })
    }

    /// Fewer than `MAX_BLOCKS_PER_LEVEL` blocks are stored verbatim and the
    /// aggregated convolution matches the raw Duhamel sum to machine precision.
    #[test]
    fn unaggregated_history_matches_raw_duhamel() {
        let model = BoreholeGFunctionModel::new(BoreholeConfig::default());
        let pulses = [
            (4_000.0, 60.0),
            (-1_500.0, 300.0),
            (2_750.0, 900.0),
            (0.0, 3_600.0),
            (-6_200.0, 60.0),
            (1_100.0, 1_800.0),
            (-900.0, 120.0),
        ];
        for &(q_w, dt_s) in &pulses {
            model.record_heat_rate(q_w, dt_s);
        }
        assert_eq!(stored_block_count(&model), pulses.len());
        assert_eq!(
            model
                .history
                .read()
                .expect("borehole history RwLock poisoned")
                .latest_heat_rate_w(),
            pulses.last().expect("pulses is non-empty").0
        );

        let raw = raw_duhamel_wall_perturbation(&model, &pulses);
        let aggregated = aggregated_wall_perturbation(&model);
        assert!(
            (aggregated - raw).abs() <= 1e-12,
            "aggregated {aggregated} vs raw {raw}"
        );
    }

    /// A constant load recorded for far more than the old 8,760-entry capacity
    /// reproduces the exact single-step response with no truncation and no
    /// drift through any number of coalescing cascades.
    #[test]
    fn constant_load_matches_single_step_response_beyond_capacity() {
        let model = BoreholeGFunctionModel::new(BoreholeConfig::default());
        let q_w = 5_000.0;
        let dt_s = 60.0;
        let steps = 20_000;
        for _ in 0..steps {
            model.record_heat_rate(q_w, dt_s);
        }

        let total_s = steps as f64 * dt_s;
        let k_s = model.config.soil_conductivity_w_per_m_k;
        let h = model.config.borehole_depth_m.max(1.0);
        let n = model.config.number_of_boreholes.max(1) as f64;
        let exact =
            q_w * g_function(total_s / model.ts_s, model.rb_over_h) / (2.0 * PI * k_s * h * n);

        let aggregated = aggregated_wall_perturbation(&model);
        assert!(
            (aggregated - exact).abs() <= 1e-11,
            "constant-load response {aggregated} vs exact {exact}"
        );
        assert_eq!(
            model
                .history
                .read()
                .expect("borehole history RwLock poisoned")
                .latest_heat_rate_w(),
            q_w
        );
    }

    /// Coalescing conserves total duration and total energy for both uniform
    /// and mixed timestep histories.
    #[test]
    fn coalescing_conserves_duration_and_energy() {
        let uniform: Vec<(f64, f64)> = (0..2_000)
            .map(|i| (3_000.0 * ((i % 7) as f64 - 3.0), 900.0))
            .collect();
        let mixed: Vec<(f64, f64)> = (0..1_500)
            .map(|i| {
                let dt_s = match i % 4 {
                    0 => 60.0,
                    1 => 300.0,
                    2 => 900.0,
                    _ => 3_600.0,
                };
                (2_500.0 * libm::sin(i as f64 * 0.37), dt_s)
            })
            .collect();

        for (name, pulses) in [("uniform", &uniform), ("mixed", &mixed)] {
            let model = BoreholeGFunctionModel::new(BoreholeConfig::default());
            for &(q_w, dt_s) in pulses {
                model.record_heat_rate(q_w, dt_s);
            }

            let raw_duration: f64 = pulses.iter().map(|&(_, dt_s)| dt_s).sum();
            let raw_energy: f64 = pulses.iter().map(|&(q_w, dt_s)| q_w * dt_s).sum();
            let raw_abs_energy: f64 = pulses.iter().map(|&(q_w, dt_s)| (q_w * dt_s).abs()).sum();
            let (agg_duration, agg_energy) = stored_duration_and_energy(&model);

            assert!(
                (agg_duration - raw_duration).abs() <= 1e-12 * raw_duration,
                "{name}: duration {agg_duration} vs {raw_duration}"
            );
            assert!(
                (agg_energy - raw_energy).abs() <= 1e-11 * raw_abs_energy.max(1.0),
                "{name}: energy {agg_energy} vs {raw_energy}"
            );
        }
    }

    /// A one-year hourly oscillating load stress profile tracks the raw Duhamel
    /// sum across every coalescing level.
    #[test]
    fn annual_hourly_oscillating_load_matches_raw_duhamel() {
        let model = BoreholeGFunctionModel::new(BoreholeConfig::default());
        let pulses: Vec<(f64, f64)> = (0..8_760)
            .map(|hour| {
                let daily = libm::sin((hour % 24) as f64 * PI / 12.0);
                let seasonal = libm::sin(hour as f64 * 2.0 * PI / 8_760.0);
                (4_000.0 * daily + 2_000.0 * seasonal, 3_600.0)
            })
            .collect();
        for &(q_w, dt_s) in &pulses {
            model.record_heat_rate(q_w, dt_s);
        }

        let raw = raw_duhamel_wall_perturbation(&model, &pulses);
        let aggregated = aggregated_wall_perturbation(&model);
        assert!(
            (aggregated - raw).abs() <= 0.02,
            "annual profile aggregated {aggregated} vs raw {raw}"
        );
    }

    /// Thirty days of extraction followed by sixty days of recovery tracks the
    /// raw Duhamel sum across the recovery transient.
    #[test]
    fn extraction_then_recovery_matches_raw_duhamel() {
        let model = BoreholeGFunctionModel::new(BoreholeConfig::default());
        let mut pulses = vec![(-5_000.0, 3_600.0); 24 * 30];
        pulses.extend(std::iter::repeat_n((0.0, 3_600.0), 24 * 60));
        for &(q_w, dt_s) in &pulses {
            model.record_heat_rate(q_w, dt_s);
        }

        let raw = raw_duhamel_wall_perturbation(&model, &pulses);
        let aggregated = aggregated_wall_perturbation(&model);
        assert!(
            (aggregated - raw).abs() <= 0.01,
            "extraction/recovery aggregated {aggregated} vs raw {raw}"
        );
    }

    /// A mixed-timestep, signed, varying load over 500+ steps tracks the raw
    /// Duhamel sum at the final step and at intermediate checkpoints that span
    /// several coalescing levels.
    #[test]
    fn variable_timestep_profile_matches_raw_duhamel_across_levels() {
        let model = BoreholeGFunctionModel::new(BoreholeConfig::default());
        let pulses: Vec<(f64, f64)> = (0..600)
            .map(|i| {
                let dt_s = match i % 4 {
                    0 => 60.0,
                    1 => 300.0,
                    2 => 900.0,
                    _ => 3_600.0,
                };
                let q_w =
                    6_000.0 * libm::sin(i as f64 * 0.13) + 1_500.0 * libm::cos(i as f64 * 0.05);
                (q_w, dt_s)
            })
            .collect();

        let mut recorded = 0;
        for &checkpoint in &[50usize, 150, 300, 600] {
            for &(q_w, dt_s) in &pulses[recorded..checkpoint] {
                model.record_heat_rate(q_w, dt_s);
            }
            recorded = checkpoint;

            let raw = raw_duhamel_wall_perturbation(&model, &pulses[..checkpoint]);
            let aggregated = aggregated_wall_perturbation(&model);
            assert!(
                (aggregated - raw).abs() <= 0.02,
                "checkpoint {checkpoint}: aggregated {aggregated} vs raw {raw}"
            );
        }

        let levels = model
            .history
            .read()
            .expect("borehole history RwLock poisoned")
            .levels
            .len();
        assert!(levels >= 3, "expected multi-level coalescing, got {levels}");
    }

    /// Minute-scale equipment cycling retains the raw response as short pulses
    /// are coalesced, including across the old history capacity.
    #[test]
    fn minute_scale_cycling_load_matches_raw_duhamel() {
        let model = BoreholeGFunctionModel::new(BoreholeConfig::default());
        let pulses: Vec<(f64, f64)> = (0..35_040)
            .map(|i| {
                let load = if i % 30 < 15 { -5_000.0 } else { 0.0 };
                (load, 60.0)
            })
            .collect();

        let mut recorded = 0;
        for &checkpoint in &[50usize, 150, 300, 600, 8_760, 35_040] {
            for &(q_w, dt_s) in &pulses[recorded..checkpoint] {
                model.record_heat_rate(q_w, dt_s);
            }
            recorded = checkpoint;

            let raw = raw_duhamel_wall_perturbation(&model, &pulses[..checkpoint]);
            let aggregated = aggregated_wall_perturbation(&model);
            assert!(
                (aggregated - raw).abs() <= 0.02,
                "checkpoint {checkpoint}: aggregated {aggregated} vs raw {raw}"
            );
        }
    }

    /// A full year of 60 s steps (525,600 pulses, far beyond the old
    /// 8,760-entry capacity) is retained in full and the stored block count
    /// stays logarithmic at the claimed ~103 blocks.
    #[test]
    fn history_retained_beyond_minute_scale_capacity() {
        let model = BoreholeGFunctionModel::new(BoreholeConfig::default());
        let steps = 365usize * 24 * 60;
        for i in 0..steps {
            model.record_heat_rate(1_000.0 + (i % 50) as f64, 60.0);
        }

        let (duration, _) = stored_duration_and_energy(&model);
        assert_eq!(
            duration,
            steps as f64 * 60.0,
            "all history must be retained"
        );

        let blocks = stored_block_count(&model);
        let bound = 7 * (steps.ilog2() as usize + 1);
        assert!(
            blocks <= bound,
            "stored {blocks} blocks exceeds logarithmic bound {bound}"
        );
    }

    /// Non-finite or non-positive inputs leave the recorded history untouched.
    #[test]
    fn invalid_heat_rate_inputs_are_noops() {
        let model = BoreholeGFunctionModel::new(BoreholeConfig::default());
        model.record_heat_rate(2_000.0, 60.0);
        let before_blocks = stored_block_count(&model);
        let before_perturbation = aggregated_wall_perturbation(&model);
        let before_latest = model
            .history
            .read()
            .expect("borehole history RwLock poisoned")
            .latest_heat_rate_w();

        for &(q_w, dt_s) in &[
            (f64::NAN, 60.0),
            (f64::INFINITY, 60.0),
            (f64::NEG_INFINITY, 60.0),
            (2_000.0, f64::NAN),
            (2_000.0, f64::INFINITY),
            (2_000.0, 0.0),
            (2_000.0, -60.0),
            (f64::NAN, f64::NAN),
        ] {
            model.record_heat_rate(q_w, dt_s);
        }

        assert_eq!(stored_block_count(&model), before_blocks);
        assert_eq!(
            model
                .history
                .read()
                .expect("borehole history RwLock poisoned")
                .latest_heat_rate_w(),
            before_latest
        );
        assert_eq!(aggregated_wall_perturbation(&model), before_perturbation);
    }

    /// Single-step wall perturbation and entering water temperature match the
    /// analytical infinite line source solution of Ingersoll et al. (1954) and
    /// Carslaw & Jaeger (1959):
    /// `dt_wall(t) = (q' / (2 * pi * k_s)) * 0.5 * E_1(r_b^2 / (4 * alpha * t))`.
    /// Drives `BoreholeGFunctionModel::new`, `record_heat_rate`, and
    /// `compute_entering_water_temp` end to end so the `t_s = H^2 / (9 * alpha)`
    /// to `g_function` coupling is pinned directly against dimensional physics.
    /// Reference `dt_ref` values computed independently with mpmath at 80 digits.
    #[test]
    fn single_step_wall_perturbation_matches_ingersoll_ils_solution() {
        let h_m = 100.0;
        let r_b_m = 0.075;
        let alpha_m2_per_s = 1.0e-6;
        let k_s = 2.0;
        let q_w = 5_000.0;
        let q_prime = q_w / h_m;
        let t_far_c = 10.0;

        let cfg = BoreholeConfig {
            borehole_depth_m: h_m,
            borehole_radius_m: r_b_m,
            number_of_boreholes: 1,
            soil_conductivity_w_per_m_k: k_s,
            soil_diffusivity_m2_per_day: alpha_m2_per_s * SECONDS_PER_DAY,
            ..BoreholeConfig::default()
        };
        let r_b_avg = borehole_resistance_first_order_multipole(&cfg);
        let env = make_test_env(t_far_c, 0.0, 35.0, 182.0);
        let scale = q_prime / (2.0 * PI * k_s);

        const CASES: &[(f64, f64)] = &[
            (300.0, 0.003_301_715_777_538_815),
            (3_600.0, 1.429_117_550_699_788),
            (86_400.0, 7.076_537_025_267_911),
            (365.0 * 86_400.0, 18.781_849_705_535_85),
        ];

        for &(elapsed_s, dt_ref) in CASES {
            let model = BoreholeGFunctionModel::new(cfg.clone());
            model.record_heat_rate(q_w, elapsed_s);

            let x = r_b_m.powi(2) / (4.0 * alpha_m2_per_s * elapsed_s);
            let actual_wall = aggregated_wall_perturbation(&model);
            let tol_wall = if x <= 1.0 {
                8.0 * f64::EPSILON * dt_ref.abs()
            } else {
                0.5 * scale * e1_oracle_tolerance(x, 2.0 * dt_ref / scale)
            };
            assert!(
                (actual_wall - dt_ref).abs() <= tol_wall,
                "wall perturbation at t={elapsed_s} s [x={x}]: actual={actual_wall}, \
                 expected={dt_ref}, tol={tol_wall}"
            );

            let actual_ewt = model.compute_entering_water_temp(&env);
            let expected_ewt = t_far_c + q_prime * r_b_avg + dt_ref;
            let tol_ewt = tol_wall + 8.0 * f64::EPSILON * expected_ewt.abs();
            assert!(
                (actual_ewt - expected_ewt).abs() <= tol_ewt,
                "entering water temp at t={elapsed_s} s [x={x}]: actual={actual_ewt}, \
                 expected={expected_ewt}, tol={tol_ewt}"
            );
        }
    }

    // --- Clone behavior ---

    /// A clone of a pre-populated, non-default model computes the same
    /// entering water temperature after the same next load, bit for bit, and
    /// the two histories then mutate independently.
    #[test]
    fn clone_preserves_history_and_mutates_independently() {
        let env = make_test_env(10.0, 0.0, 35.0, 182.0);
        let config = BoreholeConfig {
            borehole_depth_m: 90.0,
            borehole_radius_m: 0.08,
            number_of_boreholes: 3,
            pipe_conductivity_w_per_m_k: 0.5,
            ..BoreholeConfig::default()
        };
        let original = BoreholeGFunctionModel::new(config);
        for step in 0..200 {
            original.record_heat_rate(-1_000.0 - step as f64, 3600.0);
        }

        let clone = original.clone();
        original.record_heat_rate(-50_000.0, 3600.0);
        clone.record_heat_rate(-50_000.0, 3600.0);
        let original_before = original.compute_entering_water_temp(&env);
        let clone_before = clone.compute_entering_water_temp(&env);
        assert_eq!(
            original_before.to_bits(),
            clone_before.to_bits(),
            "a clone must preserve its configuration and history through the next load"
        );

        // Recording into the original leaves the clone's history untouched.
        original.record_heat_rate(-10_000.0, 3600.0);
        assert_eq!(
            clone_before.to_bits(),
            clone.compute_entering_water_temp(&env).to_bits(),
            "recording into the original must leave the clone's history unchanged"
        );
        let original_after = original.compute_entering_water_temp(&env);
        assert_ne!(
            original_before.to_bits(),
            original_after.to_bits(),
            "the original's own history must reflect the new load"
        );

        // Recording into the clone leaves the original where it was.
        clone.record_heat_rate(50_000.0, 3600.0);
        assert_eq!(
            original_after.to_bits(),
            original.compute_entering_water_temp(&env).to_bits(),
            "recording into the clone must leave the original's history unchanged"
        );
        assert_ne!(
            clone_before.to_bits(),
            clone.compute_entering_water_temp(&env).to_bits(),
            "the clone's own history must reflect the new load"
        );
    }

    // --- helpers ---

    fn make_test_env(
        ground_t_mean_c: f64,
        ground_t_amplitude_c: f64,
        ground_phase_day: f64,
        day_of_year: f64,
    ) -> EnvironmentState {
        use chrono::{FixedOffset, TimeZone};
        use hares_types::{GridState, ZoneId, ZoneState};

        EnvironmentState {
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: 21.0,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            }],
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            weather: hares_types::WeatherState {
                outdoor_temp_c: 15.0,
                ground_temp_c: ground_t_mean_c,
                ground_t_mean_c,
                ground_t_amplitude_c,
                ground_phase_day,
                day_of_year,
                ..Default::default()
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
            equipment_core: std::collections::HashMap::new(),
            dst_offset_secs: 0,
            current_time: FixedOffset::east_opt(0)
                .expect("UTC offset")
                .with_ymd_and_hms(2026, 6, 21, 12, 0, 0)
                .single()
                .expect("valid timestamp"),
            time_res: chrono::Duration::minutes(60),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }
}
