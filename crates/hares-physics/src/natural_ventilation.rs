//! Single-zone per-facade natural ventilation on the EnergyPlus AirflowNetwork
//! formulation.
//!
//! A dwelling's operable windows are modelled as a set of vertical apertures
//! connected to one indoor zone node. For each timestep the module solves the
//! scalar zone reference pressure that balances the mass flow through every
//! aperture, then reports the outdoor-air inflow, the buoyancy exchange and the
//! diagnostic residual.
//!
//! # Physics
//!
//! - **Local terrain wind profile.** The meteorological 10 m wind is corrected
//!   to the aperture mid-height with the ASHRAE power law
//!   ([`terrain_wind_speed`]), precomputed per aperture at construction so the
//!   hot loop performs no `pow`.
//! - **Surface-averaged wind pressure coefficient.** [`WindPressureTable`]
//!   carries the Swami & Chandra (1988) low-rise correlation
//!   `Cp(alpha, ln S)` sampled at `0, 30, ..., 360` degrees, with
//!   `cp[12] == cp[0]`, and interpolates linearly at runtime. The high-rise
//!   `[0.25, 4.0]` side-ratio clamp does not apply to the low-rise branch.
//! - **Vertical aperture integration.** Each aperture is integrated over its
//!   height exactly as EnergyPlus `SimpleOpening`: the neutral height splits the
//!   one-way and two-way flow regimes, and `|y|^{3/2}` is evaluated as
//!   `|y| * sqrt(|y|)` with no `pow`.
//! - **Single-sided floor.** When every active aperture lies on one facade, or
//!   on opposite facades under parallel wind, the uniform wall-averaged pressure
//!   coefficient leaves no cross-facade pressure. The solved exchange is then
//!   floored by the Warren & Parkins (1985) 10 m reference-wind estimator
//!   `0.025 * sum(A_eff) * V_ref(10 m)`.
//!
//! # References
//!
//! - M.V. Swami and S. Chandra (1988), "Correlations for Pressure Distribution
//!   on Buildings and Calculation of Natural-Ventilation Airflow", ASHRAE
//!   Transactions 94(1): 243-266.
//! - W.G. Brown and H.B. Solvason (1962), "Natural convection through
//!   rectangular openings in partitions", International Journal of Heat and
//!   Mass Transfer 5: 859-868.
//! - P.R. Warren and L.M. Parkins (1985), "Single-sided ventilation through open
//!   windows", ASHRAE/DOE/BTECC Conference on Thermal Performance of the
//!   Exterior Envelopes of Buildings III, pp. 209-228.
//! - EnergyPlus `AirflowNetwork` `Solver.cpp` and `Elements.cpp`.
//! - ASHRAE Handbook of Fundamentals, Chapter 24 (wind pressure coefficients).

use crate::air_properties::{check_air_density_plausible, moist_air_density_kg_m3};
use crate::constants::GRAVITY_STANDARD_M_S2;
use crate::infiltration::{TerrainClass, terrain_wind_speed, wind_incidence_angle_deg};
use hares_types::HaresError;

/// Degrees to radians.
const DEG_TO_RAD: f64 = std::f64::consts::PI / 180.0;

/// Two thirds, the aperture integration factor.
const TWO_THIRDS: f64 = 2.0 / 3.0;

/// Default discharge coefficient for a fully open aperture (EnergyPlus
/// `Discharge Coefficient` default, `DiscCoef = 0.60`).
pub const DEFAULT_DISCHARGE_COEFFICIENT: f64 = crate::constants::DEFAULT_DOORWAY_DISCHARGE_COEFF;

/// Density difference [kg/m^3] below which the aperture is treated as the
/// isothermal open-orifice limit rather than the two-way buoyancy integral.
/// Below this the `F0 - FH` subtraction loses precision and the flow is
/// indistinguishable from the `B -> 0` limit.
const MIN_DENSITY_DIFFERENCE_KG_M3: f64 = 1.0e-6;

/// Convergence tolerance on the mass-balance residual [kg/s].
const MASS_BALANCE_TOLERANCE_KG_S: f64 = 1.0e-12;

/// Maximum safeguarded Newton iterations before a non-convergence error.
const MAX_MASS_BALANCE_ITERATIONS: u32 = 100;

/// Warren & Parkins (1985) single-sided wind exchange coefficient.
const WARREN_PARKINS_COEFFICIENT: f64 = 0.025;

/// Seconds per hour, for the air-change cap.
const SECONDS_PER_HOUR: f64 = 3600.0;

/// Maximum number of apertures whose per-step wind pressure `p_w` is cached on
/// the stack during a single solve. Models with more apertures fall back to
/// inline evaluation with identical arithmetic and zero heap allocation.
const STACK_WIND_PRESSURE_CAP: usize = 32;

/// The Swami & Chandra (1988) low-rise surface-averaged wind pressure
/// coefficient correlation evaluated at one incidence angle.
///
/// `g` is `ln S`, the natural logarithm of the facade side ratio, passed
/// directly so the caller can fall back to `g = 0` (`S = 1`) when the
/// orthogonal wall width is unavailable. The high-rise `[0.25, 4.0]` clamp on
/// the side ratio does not apply here.
fn swami_chandra_cp(incidence_deg: f64, g: f64) -> f64 {
    let alpha = incidence_deg * DEG_TO_RAD;
    let half = alpha / 2.0;
    let sin_half = libm::sin(half);
    let cos_half = libm::cos(half);
    let sin_alpha = libm::sin(alpha);
    let sin_2ag = libm::sin(2.0 * alpha * g);
    let arg = 1.248 - 0.703 * sin_half - 1.175 * sin_alpha * sin_alpha
        + 0.131 * sin_2ag * sin_2ag * sin_2ag
        + 0.769 * cos_half
        + 0.07 * (g * sin_half) * (g * sin_half)
        + 0.717 * cos_half * cos_half;
    0.6 * libm::log(arg)
}

/// `|x|^{3/2}` via `|x| * sqrt(|x|)`: the aperture integral factor, evaluated
/// without a `pow` call.
#[inline]
fn abs_pow_3_2(x: f64) -> f64 {
    let a = x.abs();
    a * a.sqrt()
}

/// `(h + a)^{3/2} - a^{3/2}` for `a >= 0`, the one-way aperture integral.
///
/// Factoring the difference of cubes as `(u - v)(u^2 + uv + v^2)` with
/// `u = sqrt(h + a)` and `v = sqrt(a)` turns it into
/// `h (u^2 + uv + v^2) / (u + v)`, which has no cancellation. The naive
/// `|Y|^{3/2}` difference loses most of its significant digits when the
/// neutral height lies far outside the aperture, which is exactly the
/// near-isothermal, wind-driven regime.
#[inline]
fn aperture_span_pow_3_2(a: f64, h: f64) -> f64 {
    let u = (h + a).sqrt();
    let v = a.sqrt();
    h * (u * u + u * v + v * v) / (u + v)
}

/// `sqrt(h + a) - sqrt(a)` for `a >= 0`, the one-way derivative factor,
/// rationalised to `h / (sqrt(h + a) + sqrt(a))` to avoid cancellation.
#[inline]
fn aperture_span_sqrt(a: f64, h: f64) -> f64 {
    h / ((h + a).sqrt() + a.sqrt())
}

/// Precomputed bin index and fractional position within a 30-degree wind
/// direction interval, shared across all apertures in one timestep.
#[derive(Clone, Copy, Debug)]
struct WindDirectionSample {
    index: usize,
    frac: f64,
}

impl WindDirectionSample {
    #[inline]
    fn from_degrees(wind_direction_deg: f64) -> Self {
        let direction = wind_direction_deg.rem_euclid(360.0);
        let scaled = direction / 30.0;
        // `direction` is in [0, 360), so `scaled` is in [0, 12); clamp the
        // floor to 11 so a value that rounds up to exactly 12 cannot index
        // past the end of the table.
        let index = (scaled.floor() as usize).min(11);
        let frac = scaled - index as f64;
        Self { index, frac }
    }
}

/// The surface-averaged wind pressure coefficient of one facade as a function
/// of absolute wind direction.
///
/// The table holds `Cp` at `0, 30, ..., 360` degrees of wind direction for a
/// facade with the given azimuth and side ratio. The value at `360` repeats the
/// value at `0` exactly, so interpolation wraps without a discontinuity.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindPressureTable {
    /// `Cp` at wind directions `0, 30, ..., 360` degrees; `cp[12] == cp[0]`.
    pub cp: [f64; 13],
}

impl WindPressureTable {
    /// Build the table for a facade normal at `facade_azimuth_deg` (degrees
    /// clockwise from North) with side ratio `S` (facade width over adjacent
    /// wall width).
    ///
    /// A non-finite or non-positive side ratio falls back to `S = 1`
    /// (`g = 0`), matching the EnergyPlus fallback when the adjacent wall width
    /// is unavailable. Opening specifications built by
    /// [`NaturalVentilationModel::new`] reject a non-positive side ratio, so the
    /// fallback serves direct callers of this constructor.
    #[must_use]
    pub fn from_facade_and_side_ratio(facade_azimuth_deg: f64, side_ratio: f64) -> Self {
        let g = if side_ratio.is_finite() && side_ratio > 0.0 {
            libm::log(side_ratio)
        } else {
            0.0
        };
        let mut cp = [0.0_f64; 13];
        for (index, slot) in cp.iter_mut().enumerate().take(12) {
            let wind_direction_deg = index as f64 * 30.0;
            let incidence = wind_incidence_angle_deg(facade_azimuth_deg, wind_direction_deg);
            *slot = swami_chandra_cp(incidence, g);
        }
        cp[12] = cp[0];
        Self { cp }
    }

    /// Linearly interpolate the coefficient at `wind_direction_deg`, wrapping
    /// around `0/360`.
    #[must_use]
    pub fn interpolate(&self, wind_direction_deg: f64) -> f64 {
        self.interpolate_sample(WindDirectionSample::from_degrees(wind_direction_deg))
    }

    #[inline]
    fn interpolate_sample(&self, sample: WindDirectionSample) -> f64 {
        self.cp[sample.index] * (1.0 - sample.frac) + self.cp[sample.index + 1] * sample.frac
    }
}

/// The construction-time specification of one operable aperture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OpeningSpec {
    /// Azimuth of the outward facade normal, degrees clockwise from North.
    pub azimuth_deg: f64,
    /// Full openable area of the aperture [m^2] (sash area before the runtime
    /// open fraction).
    pub openable_area_m2: f64,
    /// Vertical height of the aperture `m`.
    pub height_m: f64,
    /// Elevation of the aperture sill above the zone reference `m`.
    pub z_bot_m: f64,
    /// Facade width over adjacent wall width, used for the pressure
    /// coefficient.
    pub side_ratio: f64,
    /// Aperture discharge coefficient.
    pub discharge_coefficient: f64,
}

/// A validated aperture with its precomputed pressure coefficient table and
/// terrain wind factor, borrowed by the hot loop.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ResolvedOpening {
    azimuth_deg: f64,
    cp_table: WindPressureTable,
    /// `V_ref(z_mid) / V_met` at the aperture mid-height.
    v_terrain_factor: f64,
    openable_area_m2: f64,
    height_m: f64,
    z_bot_m: f64,
    discharge_coefficient: f64,
}

/// The runtime outdoor and indoor conditions the mass balance reads.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AirflowConditions {
    /// Zone air temperature `degrees C`.
    pub t_zone_c: f64,
    /// Outdoor air temperature `degrees C`.
    pub t_out_c: f64,
    /// Zone humidity ratio [kg/kg].
    pub w_zone: f64,
    /// Outdoor humidity ratio [kg/kg].
    pub w_out: f64,
    /// Zone absolute pressure `Pa`, used for the indoor moist-air density.
    pub p_zone_pa: f64,
    /// Outdoor absolute pressure `Pa`, used for the outdoor moist-air density.
    pub p_out_pa: f64,
    /// Meteorological wind speed [m/s] at the 10 m reference height.
    pub wind_speed_m_s: f64,
    /// Wind direction `degrees` clockwise from North.
    pub wind_direction_deg: f64,
}

/// Which part of an aperture is passing air.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpeningFlowRegime {
    /// The aperture is closed and passes no air.
    Closed,
    /// One-way inflow over the whole aperture.
    Inflow,
    /// One-way outflow over the whole aperture.
    Outflow,
    /// Two-way flow split by the neutral height.
    TwoWay,
}

/// The AFN flow through one aperture before the aggregate single-sided floor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OpeningFlow {
    /// Mass flow into the zone [kg/s].
    pub inflow_kg_s: f64,
    /// Mass flow out of the zone [kg/s].
    pub outflow_kg_s: f64,
    /// Neutral height relative to the sill `m`; `NaN` in the isothermal limit,
    /// where the pressure difference is uniform over the aperture.
    pub neutral_height_m: f64,
    /// Which flow regime the aperture is in.
    pub regime: OpeningFlowRegime,
}

/// The solved single-zone ventilation state for one timestep.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NaturalVentilationSummary {
    /// Zone reference (gauge) pressure that balances the apertures `Pa`.
    pub zone_pressure_pa: f64,
    /// Outdoor-air volumetric inflow solved from the mass balance [m^3/s].
    pub afn_inflow_m3_s: f64,
    /// The Warren & Parkins (1985) floor [m^3/s], or zero when its
    /// single-sided or parallel-wind applicability conditions are not met.
    pub single_sided_floor_m3_s: f64,
    /// The physical outdoor-air inflow, `max(afn, floor)` [m^3/s].
    pub inflow_m3_s: f64,
    /// The matching outflow [m^3/s], referenced to the indoor density so the
    /// inflow and outflow carry the same mass.
    pub outflow_m3_s: f64,
    /// The converged mass-balance residual [kg/s].
    pub mass_residual_kg_s: f64,
    /// Newton iterations taken.
    pub iterations: u32,
    /// Whether the single-sided floor exceeded the solved AFN exchange.
    pub floor_active: bool,
}

/// Precomputed single-sided floor applicability when every aperture shares a
/// positive uniform open fraction.
#[derive(Clone, Copy, Debug, PartialEq)]
enum UniformFloorApplicability {
    /// At least two apertures lie on non-opposite facades: cross-ventilation
    /// always exists and the single-sided floor never applies.
    Never,
    /// Every aperture lies on the same facade azimuth: the single-sided floor
    /// always applies.
    Always,
    /// Apertures lie exclusively on two opposite facades: the single-sided
    /// floor applies only when the wind blows parallel to those facades
    /// (90 degrees from `reference_azimuth_deg`).
    Opposite { reference_azimuth_deg: f64 },
}

fn classify_uniform_floor_applicability(openings: &[ResolvedOpening]) -> UniformFloorApplicability {
    let Some((first, rest)) = openings.split_first() else {
        return UniformFloorApplicability::Always;
    };
    let mut has_opposite_facade = false;
    for opening in rest {
        match wind_incidence_angle_deg(first.azimuth_deg, opening.azimuth_deg) {
            0.0 => {}
            180.0 => has_opposite_facade = true,
            _ => return UniformFloorApplicability::Never,
        }
    }
    if has_opposite_facade {
        UniformFloorApplicability::Opposite {
            reference_azimuth_deg: first.azimuth_deg,
        }
    } else {
        UniformFloorApplicability::Always
    }
}

/// A validated natural ventilation model: the precomputed apertures and the
/// 10 m terrain factor.
///
/// Built once from [`OpeningSpec`]s and then solved repeatedly with
/// [`Self::solve_step`], which performs no heap allocation and no
/// transcendental evaluation.
#[derive(Clone, Debug, PartialEq)]
pub struct NaturalVentilationModel {
    openings: Vec<ResolvedOpening>,
    v_10m_terrain_factor: f64,
    uniform_floor_applicability: UniformFloorApplicability,
}

/// Step-invariant buoyancy, density, and wind-direction quantities shared
/// across the bracket scan, safeguarded Newton iterations, and final flow pass.
#[derive(Clone, Copy)]
struct StepConstants {
    rho_out: f64,
    rho_in: f64,
    b: f64,
    sqrt_rho_out: f64,
    sqrt_rho_in: f64,
    sqrt_b: f64,
    is_isothermal: bool,
    wind_sample: WindDirectionSample,
}

impl StepConstants {
    #[inline]
    fn new(rho_out: f64, rho_in: f64, wind_direction_deg: f64) -> Self {
        let drho = rho_out - rho_in;
        let b = GRAVITY_STANDARD_M_S2 * drho;
        Self {
            rho_out,
            rho_in,
            b,
            sqrt_rho_out: rho_out.sqrt(),
            sqrt_rho_in: rho_in.sqrt(),
            sqrt_b: b.abs().sqrt(),
            is_isothermal: drho.abs() < MIN_DENSITY_DIFFERENCE_KG_M3,
            wind_sample: WindDirectionSample::from_degrees(wind_direction_deg),
        }
    }
}

/// The per-aperture flow the solver sees, including the analytical derivative
/// used by Newton.
struct OpeningEvaluation {
    net_kg_s: f64,
    inflow_kg_s: f64,
    outflow_kg_s: f64,
    /// `d(net)/d(zone pressure)`, always non-positive.
    dnet_dpin: f64,
    neutral_height_m: f64,
    regime: OpeningFlowRegime,
}

/// The open fraction of every aperture, uniform or per aperture, without
/// allocating.
#[derive(Clone, Copy)]
enum OpenFractions<'a> {
    Uniform(f64),
    PerOpening(&'a [f64]),
}

impl OpenFractions<'_> {
    #[inline]
    fn get(&self, index: usize) -> f64 {
        match self {
            Self::Uniform(fraction) => *fraction,
            Self::PerOpening(fractions) => fractions[index],
        }
    }
}

/// The wind pressure at an aperture `Pa` for a precomputed wind-direction
/// sample and outdoor density.
#[inline]
fn wind_pressure(opening: &ResolvedOpening, wind_speed_m_s: f64, step: &StepConstants) -> f64 {
    let cp = opening.cp_table.interpolate_sample(step.wind_sample);
    let v_local = wind_speed_m_s * opening.v_terrain_factor;
    0.5 * step.rho_out * v_local * v_local * cp
}

/// Integrate the flow through one aperture at the given zone pressure.
///
/// Positive `net_kg_s` is flow into the zone. The neutral height is
/// `(Delta P_0) / B`; the one-way branches integrate the whole aperture, the
/// two-way branch splits it. The isothermal limit is used when the density
/// difference is below the numerical threshold.
#[inline]
fn evaluate_opening(
    opening: &ResolvedOpening,
    step: &StepConstants,
    p_w: f64,
    open_fraction: f64,
    zone_pressure_pa: f64,
) -> OpeningEvaluation {
    let a_eff = opening.openable_area_m2 * open_fraction;
    if a_eff <= 0.0 {
        return OpeningEvaluation {
            net_kg_s: 0.0,
            inflow_kg_s: 0.0,
            outflow_kg_s: 0.0,
            dnet_dpin: 0.0,
            neutral_height_m: f64::NAN,
            regime: OpeningFlowRegime::Closed,
        };
    }
    let height = opening.height_m;
    let b = step.b;
    let dp0 = (p_w - zone_pressure_pa) - b * opening.z_bot_m;
    let w_eff = a_eff / height;
    let c = std::f64::consts::SQRT_2 * w_eff * opening.discharge_coefficient;
    let sqrt_rho_out = step.sqrt_rho_out;
    let sqrt_rho_in = step.sqrt_rho_in;

    if step.is_isothermal {
        // Isothermal open-orifice limit: the pressure difference is uniform
        // over the aperture and the flow is one-way.
        let dp_mid = dp0 - 0.5 * b * height;
        if dp_mid >= 0.0 {
            let net = opening.discharge_coefficient * a_eff * (2.0 * step.rho_out * dp_mid).sqrt();
            let dnet_dpin = if dp_mid > 0.0 {
                -net / (2.0 * dp_mid)
            } else {
                f64::NEG_INFINITY
            };
            OpeningEvaluation {
                net_kg_s: net,
                inflow_kg_s: net,
                outflow_kg_s: 0.0,
                dnet_dpin,
                neutral_height_m: f64::NAN,
                regime: OpeningFlowRegime::Inflow,
            }
        } else {
            let net = opening.discharge_coefficient * a_eff * (2.0 * step.rho_in * -dp_mid).sqrt();
            let dnet_dpin = if dp_mid < 0.0 {
                -net / (2.0 * -dp_mid)
            } else {
                f64::NEG_INFINITY
            };
            OpeningEvaluation {
                net_kg_s: -net,
                inflow_kg_s: 0.0,
                outflow_kg_s: net,
                dnet_dpin,
                neutral_height_m: f64::NAN,
                regime: OpeningFlowRegime::Outflow,
            }
        }
    } else {
        let y = dp0 / b;
        if y <= 0.0 || y >= height {
            // The whole aperture is one-way, and the integral is a
            // difference of two large powers that cancels badly when the
            // neutral height sits far outside the aperture. Evaluate it from
            // the stable span identity instead.
            let a = if y <= 0.0 { -y } else { y - height };
            let sqrt_b = step.sqrt_b;
            let magnitude = TWO_THIRDS * c * sqrt_b * aperture_span_pow_3_2(a, height);
            let derivative = c * aperture_span_sqrt(a, height) / sqrt_b;
            let outflow = (y <= 0.0) == (b >= 0.0);
            if outflow {
                OpeningEvaluation {
                    net_kg_s: -sqrt_rho_in * magnitude,
                    inflow_kg_s: 0.0,
                    outflow_kg_s: sqrt_rho_in * magnitude,
                    dnet_dpin: -sqrt_rho_in * derivative,
                    neutral_height_m: y,
                    regime: OpeningFlowRegime::Outflow,
                }
            } else {
                OpeningEvaluation {
                    net_kg_s: sqrt_rho_out * magnitude,
                    inflow_kg_s: sqrt_rho_out * magnitude,
                    outflow_kg_s: 0.0,
                    dnet_dpin: -sqrt_rho_out * derivative,
                    neutral_height_m: y,
                    regime: OpeningFlowRegime::Inflow,
                }
            }
        } else {
            let sqrt_b = step.sqrt_b;
            let f0 = TWO_THIRDS * c * sqrt_b * abs_pow_3_2(y);
            let fh = TWO_THIRDS * c * sqrt_b * abs_pow_3_2(height - y);
            let df0 = c * dp0.abs().sqrt() / b.abs();
            let dfh = c * ((height - y) / b).abs().sqrt();
            if b >= 0.0 {
                // Two-way: inflow below the neutral height, outflow above.
                OpeningEvaluation {
                    net_kg_s: sqrt_rho_out * f0 - sqrt_rho_in * fh,
                    inflow_kg_s: sqrt_rho_out * f0,
                    outflow_kg_s: sqrt_rho_in * fh,
                    dnet_dpin: -(sqrt_rho_in * dfh + sqrt_rho_out * df0),
                    neutral_height_m: y,
                    regime: OpeningFlowRegime::TwoWay,
                }
            } else {
                OpeningEvaluation {
                    net_kg_s: sqrt_rho_out * fh - sqrt_rho_in * f0,
                    inflow_kg_s: sqrt_rho_out * fh,
                    outflow_kg_s: sqrt_rho_in * f0,
                    dnet_dpin: -(sqrt_rho_out * dfh + sqrt_rho_in * df0),
                    neutral_height_m: y,
                    regime: OpeningFlowRegime::TwoWay,
                }
            }
        }
    }
}

impl NaturalVentilationModel {
    /// Validate the aperture specifications and precompute the pressure
    /// coefficient tables and terrain wind factors.
    ///
    /// Fails closed with [`HaresError::Physics`] on an empty opening set or any
    /// non-finite, non-positive dimension, side ratio or discharge coefficient.
    pub fn new(openings: Vec<OpeningSpec>, terrain: TerrainClass) -> Result<Self, HaresError> {
        if openings.is_empty() {
            return Err(HaresError::Physics(
                "natural ventilation model requires at least one opening".to_string(),
            ));
        }
        let mut resolved = Vec::with_capacity(openings.len());
        for (index, spec) in openings.iter().enumerate() {
            validate_opening_spec(spec, index)?;
            let z_mid = spec.z_bot_m + 0.5 * spec.height_m;
            let v_terrain_factor =
                terrain_wind_speed(1.0, terrain.alpha(), terrain.delta_m(), z_mid);
            let cp_table =
                WindPressureTable::from_facade_and_side_ratio(spec.azimuth_deg, spec.side_ratio);
            resolved.push(ResolvedOpening {
                azimuth_deg: spec.azimuth_deg,
                cp_table,
                v_terrain_factor,
                openable_area_m2: spec.openable_area_m2,
                height_m: spec.height_m,
                z_bot_m: spec.z_bot_m,
                discharge_coefficient: spec.discharge_coefficient,
            });
        }
        let v_10m_terrain_factor =
            terrain_wind_speed(1.0, terrain.alpha(), terrain.delta_m(), 10.0);
        let uniform_floor_applicability = classify_uniform_floor_applicability(&resolved);
        Ok(Self {
            openings: resolved,
            v_10m_terrain_factor,
            uniform_floor_applicability,
        })
    }

    /// Solve the zone pressure and ventilation for one timestep with the same
    /// open fraction on every aperture.
    pub fn solve_step(
        &self,
        conditions: &AirflowConditions,
        open_fraction: f64,
    ) -> Result<NaturalVentilationSummary, HaresError> {
        validate_open_fraction(open_fraction)?;
        self.solve_core(conditions, OpenFractions::Uniform(open_fraction), None)
    }

    /// Solve the zone pressure and ventilation for one timestep with one open
    /// fraction per aperture, in the same order as the model's openings.
    ///
    /// Fails closed when `open_fractions` does not match the aperture count or
    /// holds an out-of-range value.
    pub fn solve_step_with_open_fractions(
        &self,
        conditions: &AirflowConditions,
        open_fractions: &[f64],
    ) -> Result<NaturalVentilationSummary, HaresError> {
        if open_fractions.len() != self.openings.len() {
            return Err(HaresError::Physics(format!(
                "natural ventilation open_fractions length {} does not match the {} openings",
                open_fractions.len(),
                self.openings.len()
            )));
        }
        for fraction in open_fractions {
            validate_open_fraction(*fraction)?;
        }
        self.solve_core(conditions, OpenFractions::PerOpening(open_fractions), None)
    }

    /// Solve the zone pressure and ventilation and write the per-aperture AFN
    /// flow into `out` for diagnostics. The summary applies any active floor;
    /// its inflow and outflow remain mass-conserving.
    ///
    /// `open_fractions` and `out` must both match the aperture count.
    pub fn solve_detailed(
        &self,
        conditions: &AirflowConditions,
        open_fractions: &[f64],
        out: &mut [OpeningFlow],
    ) -> Result<NaturalVentilationSummary, HaresError> {
        if open_fractions.len() != self.openings.len() {
            return Err(HaresError::Physics(format!(
                "natural ventilation open_fractions length {} does not match the {} openings",
                open_fractions.len(),
                self.openings.len()
            )));
        }
        if out.len() != self.openings.len() {
            return Err(HaresError::Physics(format!(
                "natural ventilation detail slice length {} does not match the {} openings",
                out.len(),
                self.openings.len()
            )));
        }
        for fraction in open_fractions {
            validate_open_fraction(*fraction)?;
        }
        self.solve_core(
            conditions,
            OpenFractions::PerOpening(open_fractions),
            Some(out),
        )
    }

    /// The shared mass-balance solve, optionally recording per-aperture detail.
    fn solve_core(
        &self,
        conditions: &AirflowConditions,
        fractions: OpenFractions<'_>,
        mut out: Option<&mut [OpeningFlow]>,
    ) -> Result<NaturalVentilationSummary, HaresError> {
        validate_conditions(conditions)?;
        let rho_out =
            moist_air_density_kg_m3(conditions.p_out_pa, conditions.t_out_c, conditions.w_out);
        check_air_density_plausible(rho_out, "natural ventilation outdoor air")?;
        let rho_in =
            moist_air_density_kg_m3(conditions.p_zone_pa, conditions.t_zone_c, conditions.w_zone);
        check_air_density_plausible(rho_in, "natural ventilation zone air")?;

        let total_a_eff: f64 = self
            .openings
            .iter()
            .enumerate()
            .map(|(index, opening)| opening.openable_area_m2 * fractions.get(index))
            .sum();

        if total_a_eff <= 0.0 {
            if let Some(out) = out.as_deref_mut() {
                for slot in out.iter_mut() {
                    *slot = OpeningFlow {
                        inflow_kg_s: 0.0,
                        outflow_kg_s: 0.0,
                        neutral_height_m: f64::NAN,
                        regime: OpeningFlowRegime::Closed,
                    };
                }
            }
            return Ok(NaturalVentilationSummary {
                zone_pressure_pa: 0.0,
                afn_inflow_m3_s: 0.0,
                single_sided_floor_m3_s: 0.0,
                inflow_m3_s: 0.0,
                outflow_m3_s: 0.0,
                mass_residual_kg_s: 0.0,
                iterations: 0,
                floor_active: false,
            });
        }

        let step = StepConstants::new(rho_out, rho_in, conditions.wind_direction_deg);
        let mut p_w_buf = [0.0_f64; STACK_WIND_PRESSURE_CAP];
        let (zone_pressure_pa, iterations, mass_residual_kg_s) = self.solve_zone_pressure(
            conditions.wind_speed_m_s,
            &step,
            p_w_buf.get_mut(..self.openings.len()),
            fractions,
        )?;
        let cached_p_w = p_w_buf.get(..self.openings.len());

        let mut mdot_in = 0.0;
        for (index, opening) in self.openings.iter().enumerate() {
            let p_w = match cached_p_w {
                Some(cache) => cache[index],
                None => wind_pressure(opening, conditions.wind_speed_m_s, &step),
            };
            let evaluation =
                evaluate_opening(opening, &step, p_w, fractions.get(index), zone_pressure_pa);
            mdot_in += evaluation.inflow_kg_s;
            if let Some(out) = out.as_deref_mut() {
                out[index] = OpeningFlow {
                    inflow_kg_s: evaluation.inflow_kg_s,
                    outflow_kg_s: evaluation.outflow_kg_s,
                    neutral_height_m: evaluation.neutral_height_m,
                    regime: evaluation.regime,
                };
            }
        }

        let afn_inflow_m3_s = mdot_in / rho_out;
        let single_sided_floor_m3_s = if self.single_sided_floor_applies(conditions, fractions) {
            let v_10m = conditions.wind_speed_m_s * self.v_10m_terrain_factor;
            WARREN_PARKINS_COEFFICIENT * total_a_eff * v_10m
        } else {
            0.0
        };
        let floor_active = single_sided_floor_m3_s > afn_inflow_m3_s;
        let inflow_m3_s = afn_inflow_m3_s.max(single_sided_floor_m3_s);
        // The floor replaces the solved exchange with a mass-conserving one:
        // report the outflow that carries the same mass at the indoor density.
        let outflow_m3_s = inflow_m3_s * rho_out / rho_in;

        Ok(NaturalVentilationSummary {
            zone_pressure_pa,
            afn_inflow_m3_s,
            single_sided_floor_m3_s,
            inflow_m3_s,
            outflow_m3_s,
            mass_residual_kg_s,
            iterations,
            floor_active,
        })
    }

    /// Whether the single-sided estimator applies to the active apertures.
    /// Opposite facades need parallel wind before their cross-pressure vanishes.
    fn single_sided_floor_applies(
        &self,
        conditions: &AirflowConditions,
        fractions: OpenFractions<'_>,
    ) -> bool {
        match fractions {
            OpenFractions::Uniform(fraction) => {
                if fraction == 0.0 {
                    return true;
                }
                match self.uniform_floor_applicability {
                    UniformFloorApplicability::Never => false,
                    UniformFloorApplicability::Always => true,
                    UniformFloorApplicability::Opposite {
                        reference_azimuth_deg,
                    } => {
                        wind_incidence_angle_deg(
                            reference_azimuth_deg,
                            conditions.wind_direction_deg,
                        ) == 90.0
                    }
                }
            }
            OpenFractions::PerOpening(_) => {
                self.single_sided_floor_applies_dynamic(conditions, fractions)
            }
        }
    }

    /// Dynamic facade scan for per-opening open fractions (where individual
    /// apertures may be closed on a step).
    fn single_sided_floor_applies_dynamic(
        &self,
        conditions: &AirflowConditions,
        fractions: OpenFractions<'_>,
    ) -> bool {
        let mut first_azimuth = None;
        let mut has_opposite_facade = false;
        for (index, opening) in self.openings.iter().enumerate() {
            if fractions.get(index) == 0.0 {
                continue;
            }
            if let Some(first) = first_azimuth {
                match wind_incidence_angle_deg(first, opening.azimuth_deg) {
                    0.0 => {}
                    180.0 => has_opposite_facade = true,
                    _ => return false,
                }
            } else {
                first_azimuth = Some(opening.azimuth_deg);
            }
        }
        !has_opposite_facade
            || first_azimuth.is_some_and(|azimuth| {
                wind_incidence_angle_deg(azimuth, conditions.wind_direction_deg) == 90.0
            })
    }

    /// Solve for the zone pressure that balances the aperture mass flows.
    fn solve_zone_pressure(
        &self,
        wind_speed_m_s: f64,
        step: &StepConstants,
        mut cached_p_w: Option<&mut [f64]>,
        fractions: OpenFractions<'_>,
    ) -> Result<(f64, u32, f64), HaresError> {
        let b = step.b;
        let mut lo = f64::INFINITY;
        let mut hi = f64::NEG_INFINITY;
        if let Some(cache) = cached_p_w.as_deref_mut() {
            for (opening, slot) in self.openings.iter().zip(cache.iter_mut()) {
                let p_w = wind_pressure(opening, wind_speed_m_s, step);
                *slot = p_w;
                let bottom = p_w - b * opening.z_bot_m;
                let top = p_w - b * (opening.z_bot_m + opening.height_m);
                lo = lo.min(bottom).min(top);
                hi = hi.max(bottom).max(top);
            }
        } else {
            for opening in &self.openings {
                let p_w = wind_pressure(opening, wind_speed_m_s, step);
                let bottom = p_w - b * opening.z_bot_m;
                let top = p_w - b * (opening.z_bot_m + opening.height_m);
                lo = lo.min(bottom).min(top);
                hi = hi.max(bottom).max(top);
            }
        }
        let cached_p_w = cached_p_w.as_deref();
        let pad = (hi - lo).abs().max(1.0);
        let mut p_lo = lo - pad;
        let mut p_hi = hi + pad;
        let mut p = 0.5 * (p_lo + p_hi);
        let mut residual = f64::INFINITY;
        let mut iterations = 0;
        let mut older_step = p_hi - p_lo;
        let mut last_step = older_step;

        for iteration in 0..MAX_MASS_BALANCE_ITERATIONS {
            let (phi, dphi) = self.sum_flow(wind_speed_m_s, step, cached_p_w, fractions, p);
            residual = phi;
            iterations = iteration + 1;
            if phi.abs() <= MASS_BALANCE_TOLERANCE_KG_S {
                return Ok((p, iterations, residual));
            }
            if phi > 0.0 {
                p_lo = p;
            } else {
                p_hi = p;
            }
            let midpoint = 0.5 * (p_lo + p_hi);
            if midpoint <= p_lo || midpoint >= p_hi {
                // The bracket has collapsed to adjacent floats: the zone
                // pressure is converged to machine precision. Near the
                // isothermal zero-flow limit the aperture flow scales as
                // sqrt(|dP|), so the mass-balance function is not Lipschitz
                // and the absolute residual cannot reach the tolerance; it
                // sits at the sqrt-noise floor, which is still a negligible
                // air exchange. Accepting here keeps valid calm, mild
                // conditions from failing a solve that has no better float
                // answer.
                return Ok((p, iterations, residual));
            }
            let newton = if dphi.is_finite() && dphi < 0.0 {
                p - phi / dphi
            } else {
                f64::NAN
            };
            // A square-root root can make Newton bounce between bracket edges.
            // Besides rejecting out-of-bracket steps, reject a step that is
            // not shrinking relative to the previous one, then bisect.
            let newton_leaves_bracket = ((p - p_hi) * dphi - phi) * ((p - p_lo) * dphi - phi) > 0.0;
            let newton_is_too_slow = (2.0 * phi).abs() > (older_step * dphi).abs();
            if !newton.is_finite() || newton == p || newton_leaves_bracket || newton_is_too_slow {
                older_step = last_step;
                last_step = 0.5 * (p_hi - p_lo);
                p = midpoint;
            } else {
                older_step = last_step;
                last_step = phi / dphi;
                p = newton;
            }
        }

        Err(HaresError::Physics(format!(
            "natural ventilation mass balance did not converge: residual {residual:.3e} kg/s after {iterations} iterations"
        )))
    }

    /// The net mass flow and its derivative at the given zone pressure.
    fn sum_flow(
        &self,
        wind_speed_m_s: f64,
        step: &StepConstants,
        cached_p_w: Option<&[f64]>,
        fractions: OpenFractions<'_>,
        zone_pressure_pa: f64,
    ) -> (f64, f64) {
        let mut net = 0.0;
        let mut derivative = 0.0;
        if let Some(cache) = cached_p_w {
            for (index, (opening, &p_w)) in self.openings.iter().zip(cache.iter()).enumerate() {
                let evaluation =
                    evaluate_opening(opening, step, p_w, fractions.get(index), zone_pressure_pa);
                net += evaluation.net_kg_s;
                derivative += evaluation.dnet_dpin;
            }
        } else {
            for (index, opening) in self.openings.iter().enumerate() {
                let p_w = wind_pressure(opening, wind_speed_m_s, step);
                let evaluation =
                    evaluate_opening(opening, step, p_w, fractions.get(index), zone_pressure_pa);
                net += evaluation.net_kg_s;
                derivative += evaluation.dnet_dpin;
            }
        }
        (net, derivative)
    }
}

/// Whether the OCHRE comfort gate allows natural ventilation for the given
/// conditions.
///
/// Returns `false` when the outdoor air is at or above
/// `max_outdoor_humidity_ratio`, the zone is not warmer than the outdoors, or
/// the zone is not above `t_base_c`.
#[must_use]
#[inline]
pub fn comfort_gate_allows(
    conditions: &AirflowConditions,
    t_base_c: f64,
    max_outdoor_humidity_ratio: f64,
) -> bool {
    !(conditions.w_out >= max_outdoor_humidity_ratio
        || conditions.t_zone_c <= conditions.t_out_c
        || conditions.t_zone_c <= t_base_c)
}

/// Apply the OCHRE comfort gate and the air-change cap to a physical flow.
///
/// The gate returns zero when the zone is not warmer than the outdoors, is not
/// above the comfort base, or the outdoor air is more humid than the threshold.
/// Otherwise it scales by
/// `adj = ((t_zone - t_base) / (t_zone - t_out)).clamp(0, 1)` and caps the
/// result at `max_ach * zone_volume_m3 / 3600`. Under the `observe` feature the
/// `adj` clamp and the cap each record their site in the workspace clamp census.
#[must_use]
pub fn apply_comfort_gating_and_cap(
    physical_q_m3_s: f64,
    conditions: &AirflowConditions,
    t_base_c: f64,
    max_outdoor_humidity_ratio: f64,
    zone_volume_m3: f64,
    max_ach: f64,
) -> f64 {
    if !comfort_gate_allows(conditions, t_base_c, max_outdoor_humidity_ratio) {
        return 0.0;
    }
    let adj_raw = (conditions.t_zone_c - t_base_c) / (conditions.t_zone_c - conditions.t_out_c);
    #[cfg(feature = "observe")]
    if !(0.0..=1.0).contains(&adj_raw) {
        hares_types::clamp_census::record(
            hares_types::clamp_census::ClampSite::NaturalVentilationAdj,
        );
    }
    let adj = adj_raw.clamp(0.0, 1.0);
    apply_ach_cap(adj * physical_q_m3_s, zone_volume_m3, max_ach)
}

/// Cap a physical ventilation flow at `max_ach` air changes per hour for
/// the zone.
///
/// Split out of [`apply_comfort_gating_and_cap`] because the scheduled and
/// forced-open operable-window policies apply the cap without the
/// `AutomaticComfort` adjustment factor, and the cap's clamp-census site
/// must be recorded exactly once on every path.
#[must_use]
pub fn apply_ach_cap(physical_q_m3_s: f64, zone_volume_m3: f64, max_ach: f64) -> f64 {
    let max_flow = max_ach * zone_volume_m3 / SECONDS_PER_HOUR;
    #[cfg(feature = "observe")]
    if physical_q_m3_s > max_flow {
        hares_types::clamp_census::record(
            hares_types::clamp_census::ClampSite::NaturalVentilationAchCap,
        );
    }
    physical_q_m3_s.min(max_flow)
}

/// Validate one opening specification, naming its index in the error.
fn validate_opening_spec(spec: &OpeningSpec, index: usize) -> Result<(), HaresError> {
    let checks = [
        ("azimuth_deg", spec.azimuth_deg),
        ("openable_area_m2", spec.openable_area_m2),
        ("height_m", spec.height_m),
        ("z_bot_m", spec.z_bot_m),
        ("side_ratio", spec.side_ratio),
        ("discharge_coefficient", spec.discharge_coefficient),
    ];
    for (name, value) in checks {
        if !value.is_finite() {
            return Err(HaresError::Physics(format!(
                "natural ventilation opening {index} has non-finite {name}: {value}"
            )));
        }
    }
    if spec.openable_area_m2 <= 0.0 {
        return Err(HaresError::Physics(format!(
            "natural ventilation opening {index} has non-positive openable_area_m2: {}",
            spec.openable_area_m2
        )));
    }
    if spec.height_m <= 0.0 {
        return Err(HaresError::Physics(format!(
            "natural ventilation opening {index} has non-positive height_m: {}",
            spec.height_m
        )));
    }
    if spec.z_bot_m < 0.0 {
        return Err(HaresError::Physics(format!(
            "natural ventilation opening {index} has negative z_bot_m: {}",
            spec.z_bot_m
        )));
    }
    if spec.side_ratio <= 0.0 {
        return Err(HaresError::Physics(format!(
            "natural ventilation opening {index} has non-positive side_ratio: {}",
            spec.side_ratio
        )));
    }
    if spec.discharge_coefficient <= 0.0 {
        return Err(HaresError::Physics(format!(
            "natural ventilation opening {index} has non-positive discharge_coefficient: {}",
            spec.discharge_coefficient
        )));
    }
    Ok(())
}

/// Validate the runtime conditions and uniform open fraction without running
/// the mass-balance solver.
///
/// Fails closed on non-finite or non-physical inputs so a caller that skips
/// [`NaturalVentilationModel::solve_step`] when [`comfort_gate_allows`] is
/// `false` enforces the same runtime input contract.
#[inline]
pub fn validate_step_inputs(
    conditions: &AirflowConditions,
    open_fraction: f64,
) -> Result<(), HaresError> {
    validate_open_fraction(open_fraction)?;
    validate_conditions(conditions)
}

/// Validate the runtime conditions, failing closed on non-finite or
/// non-physical values.
#[inline]
fn validate_conditions(conditions: &AirflowConditions) -> Result<(), HaresError> {
    let checks = [
        ("t_zone_c", conditions.t_zone_c),
        ("t_out_c", conditions.t_out_c),
        ("w_zone", conditions.w_zone),
        ("w_out", conditions.w_out),
        ("p_zone_pa", conditions.p_zone_pa),
        ("p_out_pa", conditions.p_out_pa),
        ("wind_speed_m_s", conditions.wind_speed_m_s),
        ("wind_direction_deg", conditions.wind_direction_deg),
    ];
    for (name, value) in checks {
        if !value.is_finite() {
            return Err(HaresError::Physics(format!(
                "natural ventilation condition {name} is non-finite: {value}"
            )));
        }
    }
    if conditions.p_zone_pa <= 0.0 || conditions.p_out_pa <= 0.0 {
        return Err(HaresError::Physics(format!(
            "natural ventilation requires positive absolute pressures: zone {} Pa, outdoor {} Pa",
            conditions.p_zone_pa, conditions.p_out_pa
        )));
    }
    if conditions.w_zone < 0.0 || conditions.w_out < 0.0 {
        return Err(HaresError::Physics(format!(
            "natural ventilation requires non-negative humidity ratios: zone {}, outdoor {}",
            conditions.w_zone, conditions.w_out
        )));
    }
    if conditions.wind_speed_m_s < 0.0 {
        return Err(HaresError::Physics(format!(
            "natural ventilation wind speed is negative: {}",
            conditions.wind_speed_m_s
        )));
    }
    Ok(())
}

/// Validate one runtime open fraction.
#[inline]
fn validate_open_fraction(fraction: f64) -> Result<(), HaresError> {
    if !fraction.is_finite() || !(0.0..=1.0).contains(&fraction) {
        return Err(HaresError::Physics(format!(
            "natural ventilation open_fraction must be in [0, 1], got {fraction}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::air_properties::moist_air_density_kg_m3;
    use crate::test_utils::approx_eq;

    /// The default indoor/outdoor conditions used across the aperture tests.
    fn base_conditions() -> AirflowConditions {
        AirflowConditions {
            t_zone_c: 22.0,
            t_out_c: 10.0,
            w_zone: 0.008,
            w_out: 0.008,
            p_zone_pa: 101_325.0,
            p_out_pa: 101_325.0,
            wind_speed_m_s: 3.0,
            wind_direction_deg: 0.0,
        }
    }

    /// One aperture specification with the standard side ratio and discharge
    /// coefficient.
    fn spec(azimuth_deg: f64, openable_area_m2: f64, height_m: f64, z_bot_m: f64) -> OpeningSpec {
        OpeningSpec {
            azimuth_deg,
            openable_area_m2,
            height_m,
            z_bot_m,
            side_ratio: 1.0,
            discharge_coefficient: DEFAULT_DISCHARGE_COEFFICIENT,
        }
    }

    fn model(openings: Vec<OpeningSpec>) -> NaturalVentilationModel {
        NaturalVentilationModel::new(openings, TerrainClass::Suburban)
            .expect("test model builds from valid openings")
    }

    fn densities(conditions: &AirflowConditions) -> (f64, f64) {
        (
            moist_air_density_kg_m3(conditions.p_out_pa, conditions.t_out_c, conditions.w_out),
            moist_air_density_kg_m3(conditions.p_zone_pa, conditions.t_zone_c, conditions.w_zone),
        )
    }

    /// The wind pressure at an aperture, computed independently from the
    /// public pressure table and terrain profile for the test expectations.
    fn expected_wind_pressure_pa(
        azimuth_deg: f64,
        side_ratio: f64,
        z_mid_m: f64,
        conditions: &AirflowConditions,
        rho_out: f64,
        terrain: TerrainClass,
    ) -> f64 {
        let table = WindPressureTable::from_facade_and_side_ratio(azimuth_deg, side_ratio);
        let cp = table.interpolate(conditions.wind_direction_deg);
        let v_factor = terrain_wind_speed(1.0, terrain.alpha(), terrain.delta_m(), z_mid_m);
        let v = conditions.wind_speed_m_s * v_factor;
        0.5 * rho_out * v * v * cp
    }

    fn zero_flow() -> OpeningFlow {
        OpeningFlow {
            inflow_kg_s: 0.0,
            outflow_kg_s: 0.0,
            neutral_height_m: 0.0,
            regime: OpeningFlowRegime::Inflow,
        }
    }

    // -- Swami & Chandra pressure coefficient table -------------------------

    /// EnergyPlus `Solver.cpp` `CalcWindPressureCoeffs` low-rise branch values
    /// for a facade at 0 degrees, generated from the same correlation at
    /// 17 significant digits. A mismatch means the correlation, its argument
    /// order, or the periodicity changed.
    const ENERGYPLUS_CP_TABLES: &[(f64, [f64; 13])] = &[
        (
            0.5,
            [
                0.603_459_442_981_054_6,
                0.458_724_348_542_793_5,
                0.056_719_308_016_847_59,
                -0.517_133_883_732_101_7,
                -0.638_199_273_858_107_4,
                -0.340_305_051_520_024_4,
                -0.225_815_143_260_106_7,
                -0.340_305_051_520_024_4,
                -0.638_199_273_858_107_4,
                -0.517_133_883_732_101_7,
                0.056_719_308_016_847_59,
                0.458_724_348_542_793_5,
                0.603_459_442_981_054_6,
            ],
        ),
        (
            0.75,
            [
                0.603_459_442_981_054_6,
                0.467_879_164_490_087_8,
                0.107_679_447_253_273_4,
                -0.524_034_208_123_136_7,
                -0.910_270_934_857_552_2,
                -0.553_556_591_903_490_3,
                -0.505_748_787_315_692,
                -0.553_556_591_903_490_3,
                -0.910_270_934_857_552_2,
                -0.524_034_208_123_136_7,
                0.107_679_447_253_273_4,
                0.467_879_164_490_087_8,
                0.603_459_442_981_054_6,
            ],
        ),
        (
            1.0,
            [
                0.603_459_442_981_054_6,
                0.468_713_317_677_311_2,
                0.118_805_484_158_196_4,
                -0.442_674_571_819_490_4,
                -0.680_511_085_800_398_9,
                -0.389_747_080_343_860_4,
                -0.364_181_690_591_335_7,
                -0.389_747_080_343_860_4,
                -0.680_511_085_800_398_9,
                -0.442_674_571_819_490_4,
                0.118_805_484_158_196_4,
                0.468_713_317_677_311_2,
                0.603_459_442_981_054_6,
            ],
        ),
        (
            4.0 / 3.0,
            [
                0.603_459_442_981_054_6,
                0.469_759_200_866_512_5,
                0.131_127_377_452_617_4,
                -0.364_624_642_948_792,
                -0.502_605_427_049_843,
                -0.251_261_844_060_720_1,
                -0.239_273_248_986_668_1,
                -0.251_261_844_060_720_1,
                -0.502_605_427_049_843,
                -0.364_624_642_948_792,
                0.131_127_377_452_617_4,
                0.469_759_200_866_512_5,
                0.603_459_442_981_054_6,
            ],
        ),
        (
            2.0,
            [
                0.603_459_442_981_054_6,
                0.479_755_185_831_276_4,
                0.182_554_637_487_781_5,
                -0.339_795_956_970_965_9,
                -0.632_250_529_158_472_9,
                -0.369_529_340_224_549_9,
                -0.451_856_486_677_114,
                -0.369_529_340_224_549_9,
                -0.632_250_529_158_472_9,
                -0.339_795_956_970_965_9,
                0.182_554_637_487_781_5,
                0.479_755_185_831_276_4,
                0.603_459_442_981_054_6,
            ],
        ),
    ];

    #[test]
    fn pressure_table_matches_the_energyplus_swami_chandra_values() {
        for (side_ratio, expected) in ENERGYPLUS_CP_TABLES {
            let table = WindPressureTable::from_facade_and_side_ratio(0.0, *side_ratio);
            for (index, expected_value) in expected.iter().enumerate() {
                assert!(
                    (table.cp[index] - expected_value).abs() < 1e-12,
                    "S={side_ratio} cp[{index}]: got {}, expected {expected_value}",
                    table.cp[index],
                );
            }
        }
    }

    #[test]
    fn pressure_table_repeats_exactly_at_360_degrees() {
        let table = WindPressureTable::from_facade_and_side_ratio(37.0, 1.3);
        assert_eq!(table.cp[12].to_bits(), table.cp[0].to_bits());
    }

    #[test]
    fn pressure_table_is_bit_deterministic() {
        let first = WindPressureTable::from_facade_and_side_ratio(123.0, 0.8);
        let second = WindPressureTable::from_facade_and_side_ratio(123.0, 0.8);
        for index in 0..13 {
            assert_eq!(first.cp[index].to_bits(), second.cp[index].to_bits());
        }
    }

    #[test]
    fn pressure_table_interpolation_wraps_across_north() {
        let table = WindPressureTable::from_facade_and_side_ratio(0.0, 1.0);
        approx_eq(table.interpolate(0.0), table.cp[0], 1e-15);
        approx_eq(table.interpolate(360.0), table.cp[0], 1e-15);
        approx_eq(
            table.interpolate(15.0),
            0.5 * (table.cp[0] + table.cp[1]),
            1e-15,
        );
        approx_eq(
            table.interpolate(345.0),
            0.5 * (table.cp[11] + table.cp[0]),
            1e-15,
        );
        approx_eq(
            table.interpolate(-15.0),
            0.5 * (table.cp[11] + table.cp[0]),
            1e-15,
        );
        // A direction that rounds up to the end of the axis must not index
        // past the table.
        assert!(table.interpolate(359.999_999_999_999_94).is_finite());
    }

    #[test]
    fn low_rise_pressure_table_does_not_clamp_the_side_ratio() {
        // Under the high-rise [0.25, 4.0] clamp, S=0.1 would collapse to
        // S=0.25 and S=10 would collapse to S=4.
        let below = WindPressureTable::from_facade_and_side_ratio(0.0, 0.1);
        let below_clamped = WindPressureTable::from_facade_and_side_ratio(0.0, 0.25);
        let above = WindPressureTable::from_facade_and_side_ratio(0.0, 10.0);
        let above_clamped = WindPressureTable::from_facade_and_side_ratio(0.0, 4.0);
        assert_ne!(below, below_clamped);
        assert_ne!(above, above_clamped);
        // An unavailable side ratio falls back to S = 1.
        assert_eq!(
            WindPressureTable::from_facade_and_side_ratio(0.0, 1.0),
            WindPressureTable::from_facade_and_side_ratio(0.0, -1.0)
        );
    }

    // -- aperture integration ----------------------------------------------

    #[test]
    fn single_opening_buoyancy_recovers_brown_solvason_in_the_boussinesq_limit() {
        // The EnergyPlus aperture integral uses each side's own density, so
        // it reduces to the Brown & Solvason exchange only as the density
        // difference vanishes. A 0.001 K difference keeps the two within
        // 1e-9, pinning the limiting identity.
        let t_zone_c = 22.0;
        let t_out_c = t_zone_c - 1.0e-3;
        let height_m = 1.2;
        let area_m2 = 1.0;
        let z_bot_m = 0.9;
        let vent = model(vec![spec(0.0, area_m2, height_m, z_bot_m)]);
        let mut conditions = base_conditions();
        conditions.t_zone_c = t_zone_c;
        conditions.t_out_c = t_out_c;
        conditions.wind_speed_m_s = 0.0;
        let mut detail = [zero_flow()];
        let summary = vent
            .solve_detailed(&conditions, &[1.0], &mut detail)
            .expect("buoyancy-only single opening solves");

        let (rho_out, rho_in) = densities(&conditions);
        let rho_bar = 0.5 * (rho_out + rho_in);
        let drho = (rho_out - rho_in).abs();
        // Brown & Solvason volumetric exchange at the mean density.
        let expected_volume_m3_s = (1.0 / 3.0)
            * DEFAULT_DISCHARGE_COEFFICIENT
            * area_m2
            * (GRAVITY_STANDARD_M_S2 * height_m * drho / rho_bar).sqrt();
        let model_volume_m3_s = detail[0].inflow_kg_s / rho_bar;
        let relative_error =
            (model_volume_m3_s - expected_volume_m3_s).abs() / expected_volume_m3_s;
        assert!(
            relative_error < 1e-9,
            "Brown & Solvason exchange: got {model_volume_m3_s}, expected {expected_volume_m3_s} (rel {relative_error:e})"
        );
        assert_eq!(detail[0].regime, OpeningFlowRegime::TwoWay);
        assert!(summary.mass_residual_kg_s.abs() <= MASS_BALANCE_TOLERANCE_KG_S);
    }

    #[test]
    fn single_opening_uses_all_three_flow_regimes() {
        let height_m = 1.2;
        let z_bot_m = 1.0;

        // Two-way: a single buoyant aperture with no wind splits at a neutral
        // height inside the aperture.
        let buoyant = model(vec![spec(0.0, 1.0, height_m, z_bot_m)]);
        let mut calm = base_conditions();
        calm.wind_speed_m_s = 0.0;
        let mut detail = [zero_flow()];
        buoyant
            .solve_detailed(&calm, &[1.0], &mut detail)
            .expect("calm single opening solves");
        assert_eq!(detail[0].regime, OpeningFlowRegime::TwoWay);
        assert!(detail[0].neutral_height_m > 0.0 && detail[0].neutral_height_m < height_m);

        // Strong wind across a north/south pair drives the windward aperture
        // fully inward and the leeward aperture fully outward.
        let cross = model(vec![
            spec(0.0, 0.5, height_m, z_bot_m),
            spec(180.0, 0.5, height_m, z_bot_m),
        ]);
        let mut windy = base_conditions();
        windy.wind_speed_m_s = 25.0;
        windy.wind_direction_deg = 0.0;
        let mut detail = [zero_flow(), zero_flow()];
        cross
            .solve_detailed(&windy, &[1.0, 1.0], &mut detail)
            .expect("strong wind solves");
        assert_eq!(detail[0].regime, OpeningFlowRegime::Inflow);
        assert_eq!(detail[1].regime, OpeningFlowRegime::Outflow);
        assert!(detail[0].neutral_height_m >= height_m);
        assert!(detail[1].neutral_height_m <= 0.0);
    }

    #[test]
    fn two_opening_cross_ventilation_matches_the_series_effective_area() {
        // Isothermal conditions place both apertures in the open-orifice
        // limit, where the mass balance reduces to
        // Q = Cd * A1 A2 / sqrt(A1^2 + A2^2) * sqrt(2 rho dP).
        let height_m = 1.2;
        let z_bot_m = 1.0;
        let a_north = 1.5;
        let a_south = 0.8;
        let north = OpeningSpec {
            side_ratio: 1.7,
            ..spec(0.0, a_north, height_m, z_bot_m)
        };
        let south = OpeningSpec {
            side_ratio: 0.6,
            ..spec(180.0, a_south, height_m, z_bot_m)
        };
        let terrain = TerrainClass::Urban;
        let vent = NaturalVentilationModel::new(vec![north, south], terrain)
            .expect("cross-ventilation model builds");
        let mut conditions = base_conditions();
        conditions.t_out_c = conditions.t_zone_c;
        conditions.wind_direction_deg = 0.0;
        let (rho_out, _) = densities(&conditions);
        let z_mid = z_bot_m + 0.5 * height_m;
        let p_north = expected_wind_pressure_pa(0.0, 1.7, z_mid, &conditions, rho_out, terrain);
        let p_south = expected_wind_pressure_pa(180.0, 0.6, z_mid, &conditions, rho_out, terrain);
        let dp = p_north - p_south;
        let a_eff = a_north * a_south / (a_north * a_north + a_south * a_south).sqrt();
        let expected_inflow_m3_s =
            DEFAULT_DISCHARGE_COEFFICIENT * a_eff * (2.0 * dp / rho_out).sqrt();

        let summary = vent
            .solve_step(&conditions, 1.0)
            .expect("cross ventilation solves");
        approx_eq(summary.single_sided_floor_m3_s, 0.0, 0.0);
        assert!(
            (summary.inflow_m3_s - expected_inflow_m3_s).abs() / expected_inflow_m3_s < 1e-9,
            "series effective area: got {}, expected {expected_inflow_m3_s}",
            summary.inflow_m3_s
        );
        assert!(
            summary.zone_pressure_pa > p_south && summary.zone_pressure_pa < p_north,
            "zone pressure {} must sit between the aperture pressures {p_south} and {p_north}",
            summary.zone_pressure_pa
        );
        assert!(summary.mass_residual_kg_s.abs() <= MASS_BALANCE_TOLERANCE_KG_S);
    }

    #[test]
    fn isothermal_and_near_isothermal_openings_are_continuous() {
        // Aperture flows must not jump when the buoyancy branch switches to
        // the isothermal open-orifice limit.
        let height_m = 1.2;
        let vent = model(vec![
            spec(0.0, 1.0, height_m, 1.0),
            spec(180.0, 1.0, height_m, 1.0),
        ]);
        let mut isothermal = base_conditions();
        isothermal.t_out_c = isothermal.t_zone_c;
        let q_isothermal = vent.solve_step(&isothermal, 1.0).unwrap().inflow_m3_s;

        let mut tiny_buoyancy = isothermal;
        tiny_buoyancy.t_out_c = isothermal.t_zone_c - 1.0e-3;
        let q_tiny = vent.solve_step(&tiny_buoyancy, 1.0).unwrap().inflow_m3_s;

        let relative = (q_tiny - q_isothermal).abs() / q_isothermal;
        assert!(
            relative < 1e-6,
            "isothermal continuity: isothermal {q_isothermal}, near-isothermal {q_tiny} (rel {relative:e})"
        );
    }

    #[test]
    fn near_isothermal_wind_driven_flow_still_converges() {
        // Just above the isothermal threshold the one-way aperture integral is
        // a difference of two nearly equal large powers. The stable span
        // identity must keep the mass balance solvable to 1e-12 kg/s.
        let vent = model(vec![spec(0.0, 1.0, 1.2, 1.0), spec(180.0, 1.0, 1.2, 1.0)]);
        let mut conditions = base_conditions();
        conditions.t_out_c = conditions.t_zone_c - 3.0e-4;
        conditions.wind_speed_m_s = 3.0;
        let summary = vent
            .solve_step(&conditions, 1.0)
            .expect("near-isothermal flow converges");
        assert!(summary.mass_residual_kg_s.abs() <= MASS_BALANCE_TOLERANCE_KG_S);
        assert!(summary.afn_inflow_m3_s > 0.0);
    }

    #[test]
    fn calm_near_isothermal_conditions_converge_at_the_pressure_floor() {
        // The open-orifice flow scales as sqrt(|dP|), so near the isothermal
        // zero-flow solution the mass balance is not Lipschitz and the
        // absolute 1e-12 residual is unreachable in f64. The solver must still
        // converge on the pressure and report a negligible exchange rather
        // than failing a valid calm, mild condition.
        let vent = model(vec![
            spec(0.0, 0.6, 1.2, 1.0),
            spec(90.0, 0.6, 1.2, 1.0),
            spec(180.0, 0.6, 1.2, 1.0),
            spec(270.0, 0.6, 1.2, 1.0),
        ]);
        for delta_t in [
            1.0e-5_f64,
            1.0e-4,
            2.0e-4,
            2.447_247_992_196_781e-4,
            1.0e-3,
            0.01,
        ] {
            let mut conditions = base_conditions();
            conditions.t_out_c = conditions.t_zone_c - delta_t;
            conditions.wind_speed_m_s = 0.0;
            let summary = vent.solve_step(&conditions, 1.0).unwrap_or_else(|error| {
                panic!("calm near-isothermal solve failed at dT={delta_t:e}: {error}")
            });
            assert!(summary.afn_inflow_m3_s >= 0.0);
            assert!(
                summary.mass_residual_kg_s.abs() <= 1.0e-9,
                "residual at the pressure floor: {} kg/s at dT={delta_t:e}",
                summary.mass_residual_kg_s
            );
        }
    }

    #[test]
    fn reverse_buoyancy_solves_with_positive_exchange() {
        // Warmer outdoors inverts the density difference; the aperture
        // integral must still balance and report a positive exchange.
        let height_m = 1.2;
        let vent = model(vec![spec(0.0, 1.0, height_m, 1.0)]);
        let mut conditions = base_conditions();
        conditions.t_zone_c = 18.0;
        conditions.t_out_c = 30.0;
        conditions.wind_speed_m_s = 0.0;
        let mut detail = [zero_flow()];
        let summary = vent
            .solve_detailed(&conditions, &[1.0], &mut detail)
            .expect("reverse buoyancy solves");
        assert!(summary.afn_inflow_m3_s > 0.0);
        assert_eq!(detail[0].regime, OpeningFlowRegime::TwoWay);
        assert!(summary.mass_residual_kg_s.abs() <= MASS_BALANCE_TOLERANCE_KG_S);
    }

    #[test]
    fn humid_outdoor_air_reduces_the_buoyancy_exchange() {
        // Humid outdoor air is less dense at the same temperature, so the
        // buoyancy pressure difference and the exchange fall.
        let vent = model(vec![spec(0.0, 1.0, 1.2, 1.0), spec(180.0, 1.0, 1.2, 1.0)]);
        let mut dry = base_conditions();
        dry.wind_speed_m_s = 0.0;
        dry.w_out = 0.0;
        dry.w_zone = 0.0;
        let dry_flow = vent.solve_step(&dry, 1.0).unwrap().afn_inflow_m3_s;
        let mut humid = dry;
        humid.w_out = 0.02;
        let humid_flow = vent.solve_step(&humid, 1.0).unwrap().afn_inflow_m3_s;
        assert!(
            humid_flow < dry_flow,
            "humid outdoor air: dry {dry_flow}, humid {humid_flow}"
        );
    }

    #[test]
    fn open_fraction_scales_the_flow_monotonically() {
        let vent = model(vec![spec(0.0, 1.0, 1.2, 1.0), spec(180.0, 1.0, 1.2, 1.0)]);
        let mut conditions = base_conditions();
        conditions.t_out_c = conditions.t_zone_c;
        let closed = vent.solve_step(&conditions, 0.0).unwrap().inflow_m3_s;
        let quarter = vent.solve_step(&conditions, 0.25).unwrap().inflow_m3_s;
        let full = vent.solve_step(&conditions, 1.0).unwrap().inflow_m3_s;
        approx_eq(closed, 0.0, 1e-15);
        assert!(
            quarter > closed && full > quarter,
            "{closed} {quarter} {full}"
        );
        let mut detail = [zero_flow(), zero_flow()];
        vent.solve_detailed(&conditions, &[0.0, 0.0], &mut detail)
            .unwrap();
        assert_eq!(detail[0].regime, OpeningFlowRegime::Closed);
        assert_eq!(detail[1].regime, OpeningFlowRegime::Closed);
    }

    #[test]
    fn closed_apertures_do_not_change_the_active_flow_network() {
        let north = spec(0.0, 1.1, 1.2, 0.8);
        let south = spec(180.0, 0.7, 1.0, 3.4);
        let mixed = model(vec![north, south]);
        let active_only = model(vec![north]);
        let mut conditions = base_conditions();
        conditions.wind_speed_m_s = 7.0;
        conditions.wind_direction_deg = 25.0;

        let mut detail = [zero_flow(), zero_flow()];
        let mixed_summary = mixed
            .solve_detailed(&conditions, &[0.35, 0.0], &mut detail)
            .expect("selectively open model solves");
        let active_summary = active_only
            .solve_step(&conditions, 0.35)
            .expect("equivalent single-opening model solves");

        assert_eq!(detail[1].regime, OpeningFlowRegime::Closed);
        approx_eq(detail[1].inflow_kg_s, 0.0, 0.0);
        approx_eq(detail[1].outflow_kg_s, 0.0, 0.0);
        approx_eq(
            mixed_summary.zone_pressure_pa,
            active_summary.zone_pressure_pa,
            1.0e-9,
        );
        approx_eq(
            mixed_summary.afn_inflow_m3_s,
            active_summary.afn_inflow_m3_s,
            1.0e-12,
        );
        approx_eq(
            mixed_summary.single_sided_floor_m3_s,
            active_summary.single_sided_floor_m3_s,
            1.0e-12,
        );
    }

    // -- single-sided floor -------------------------------------------------

    #[test]
    fn single_aspect_apartment_is_floored_by_warren_parkins() {
        let height_m = 1.2;
        let area_m2 = 1.0;
        let vent = model(vec![spec(0.0, area_m2, height_m, 1.0)]);
        let mut conditions = base_conditions();
        conditions.wind_speed_m_s = 5.0;
        let summary = vent.solve_step(&conditions, 1.0).unwrap();
        let v_10m_factor = terrain_wind_speed(
            1.0,
            TerrainClass::Suburban.alpha(),
            TerrainClass::Suburban.delta_m(),
            10.0,
        );
        let expected_floor_m3_s = 0.025 * area_m2 * conditions.wind_speed_m_s * v_10m_factor;
        approx_eq(summary.single_sided_floor_m3_s, expected_floor_m3_s, 1e-12);
        assert!(summary.inflow_m3_s >= expected_floor_m3_s);

        // The floor combination preserves mass: inflow and outflow carry the
        // same mass at their own densities.
        let (rho_out, rho_in) = densities(&conditions);
        approx_eq(
            summary.inflow_m3_s * rho_out,
            summary.outflow_m3_s * rho_in,
            1e-12,
        );
    }

    #[test]
    fn floor_activates_only_when_it_exceeds_the_solved_exchange() {
        let vent = model(vec![spec(0.0, 0.1, 1.2, 1.0)]);
        let mut calm = base_conditions();
        calm.wind_speed_m_s = 0.0;
        let calm_summary = vent.solve_step(&calm, 1.0).unwrap();
        assert!(!calm_summary.floor_active);
        approx_eq(
            calm_summary.inflow_m3_s,
            calm_summary.afn_inflow_m3_s,
            1e-15,
        );

        let mut windy = base_conditions();
        windy.wind_speed_m_s = 20.0;
        let windy_summary = vent.solve_step(&windy, 1.0).unwrap();
        assert!(windy_summary.floor_active);
        approx_eq(
            windy_summary.inflow_m3_s,
            windy_summary.single_sided_floor_m3_s,
            1e-15,
        );
    }

    #[test]
    fn cross_facade_flow_is_not_replaced_by_the_single_sided_floor() {
        let vent = model(vec![
            spec(0.0, 1.0, 1.2, 1.0),
            spec(90.0, 0.01, 1.2, 1.0),
            spec(180.0, 0.01, 1.2, 1.0),
            spec(270.0, 0.01, 1.2, 1.0),
        ]);
        let mut conditions = base_conditions();
        conditions.t_out_c = conditions.t_zone_c;
        conditions.wind_direction_deg = 80.0;

        let summary = vent
            .solve_step(&conditions, 1.0)
            .expect("cross-facade flow solves");

        assert!(summary.afn_inflow_m3_s > 0.0);
        assert!(!summary.floor_active);
        approx_eq(summary.single_sided_floor_m3_s, 0.0, 0.0);
        approx_eq(summary.inflow_m3_s, summary.afn_inflow_m3_s, 0.0);
    }

    #[test]
    fn detailed_flows_reconcile_with_the_mass_conserving_floor() {
        let vent = model(vec![spec(0.0, 0.4, 1.2, 1.0)]);
        let mut conditions = base_conditions();
        conditions.wind_speed_m_s = 20.0;
        let mut detail = [zero_flow()];
        let summary = vent
            .solve_detailed(&conditions, &[1.0], &mut detail)
            .expect("floor-active detailed solve succeeds");
        assert!(summary.floor_active);

        let (rho_out, rho_in) = densities(&conditions);
        approx_eq(
            detail[0].inflow_kg_s - detail[0].outflow_kg_s,
            summary.mass_residual_kg_s,
            1.0e-12,
        );
        approx_eq(
            detail[0].inflow_kg_s / rho_out,
            summary.afn_inflow_m3_s,
            1.0e-12,
        );
        approx_eq(
            summary.inflow_m3_s * rho_out,
            summary.outflow_m3_s * rho_in,
            1.0e-12,
        );
    }

    // -- comfort gating and cap --------------------------------------------

    #[test]
    fn comfort_gating_closes_when_any_gate_fails() {
        let mut conditions = base_conditions();
        conditions.t_zone_c = 25.0;
        conditions.t_out_c = 20.0;
        conditions.w_out = 0.005;
        let open = apply_comfort_gating_and_cap(1.0, &conditions, 22.0, 0.02, 100.0, 20.0);
        assert!(open > 0.0);

        let mut too_cold = conditions;
        too_cold.t_zone_c = 20.0;
        approx_eq(
            apply_comfort_gating_and_cap(1.0, &too_cold, 22.0, 0.02, 100.0, 20.0),
            0.0,
            1e-15,
        );

        let mut below_base = conditions;
        below_base.t_zone_c = 21.0;
        approx_eq(
            apply_comfort_gating_and_cap(1.0, &below_base, 22.0, 0.02, 100.0, 20.0),
            0.0,
            1e-15,
        );

        let mut too_humid = conditions;
        too_humid.w_out = 0.02;
        approx_eq(
            apply_comfort_gating_and_cap(1.0, &too_humid, 22.0, 0.02, 100.0, 20.0),
            0.0,
            1e-15,
        );

        assert!(comfort_gate_allows(&conditions, 22.0, 0.02));
        assert!(!comfort_gate_allows(&too_cold, 22.0, 0.02));
        assert!(!comfort_gate_allows(&below_base, 22.0, 0.02));
        assert!(!comfort_gate_allows(&too_humid, 22.0, 0.02));
    }

    #[test]
    fn comfort_gating_scales_by_the_comfort_base_ratio() {
        let conditions = AirflowConditions {
            t_zone_c: 25.0,
            t_out_c: 20.0,
            w_out: 0.005,
            ..base_conditions()
        };
        // adj = (25 - 22) / (25 - 20) = 0.6, below the 20 ACH cap of a
        // 200 m^3 zone.
        approx_eq(
            apply_comfort_gating_and_cap(1.0, &conditions, 22.0, 0.02, 200.0, 20.0),
            0.6,
            1e-15,
        );
    }

    #[test]
    fn comfort_gating_caps_at_the_air_change_limit() {
        let conditions = AirflowConditions {
            t_zone_c: 25.0,
            t_out_c: 20.0,
            w_out: 0.005,
            ..base_conditions()
        };
        // adj = 0.6, so 10 m^3/s gates to 6 m^3/s; the cap is
        // 20 ACH * 100 m^3 / 3600 = 0.5556 m^3/s.
        let cap = 20.0 * 100.0 / 3600.0;
        approx_eq(
            apply_comfort_gating_and_cap(10.0, &conditions, 22.0, 0.02, 100.0, 20.0),
            cap,
            1e-15,
        );
    }

    #[cfg(feature = "observe")]
    #[test]
    fn comfort_gating_records_the_adjustment_clamp_and_the_cap() {
        use hares_types::clamp_census::{ClampSite, take};

        let mut conditions = base_conditions();
        conditions.t_zone_c = 25.0;
        conditions.t_out_c = 20.0;
        conditions.w_out = 0.005;

        // A comfort base below the outdoor temperature drives adj above 1.
        let _ = take();
        let clamped = apply_comfort_gating_and_cap(0.5, &conditions, 18.0, 0.02, 100.0, 20.0);
        approx_eq(clamped, 0.5, 1e-15);
        let census = take();
        assert_eq!(census.count(ClampSite::NaturalVentilationAdj), 1);
        assert_eq!(census.count(ClampSite::NaturalVentilationAchCap), 0);

        // A large gated flow trips the air-change cap.
        let _ = take();
        let capped = apply_comfort_gating_and_cap(10.0, &conditions, 22.0, 0.02, 100.0, 20.0);
        approx_eq(capped, 20.0 * 100.0 / 3600.0, 1e-15);
        let census = take();
        assert_eq!(census.count(ClampSite::NaturalVentilationAchCap), 1);
        assert_eq!(census.count(ClampSite::NaturalVentilationAdj), 0);
    }

    // -- dwelling archetypes ------------------------------------------------

    #[test]
    fn four_facade_house_has_positive_flow_across_all_wind_directions() {
        let height_m = 1.2;
        let vent = model(vec![
            spec(0.0, 0.6, height_m, 1.0),
            spec(90.0, 0.6, height_m, 1.0),
            spec(180.0, 0.6, height_m, 1.0),
            spec(270.0, 0.6, height_m, 1.0),
        ]);
        let mut conditions = base_conditions();
        conditions.wind_speed_m_s = 4.0;
        for direction in (0..360).step_by(15) {
            conditions.wind_direction_deg = f64::from(direction);
            let summary = vent.solve_step(&conditions, 1.0).unwrap();
            assert!(
                summary.afn_inflow_m3_s > 0.0,
                "wind {direction} deg gave zero AFN inflow"
            );
            assert!(summary.iterations >= 1);
            assert!(summary.mass_residual_kg_s.abs() <= MASS_BALANCE_TOLERANCE_KG_S);
        }

        // The north-west wind that a scalar azimuth average would erase.
        conditions.wind_direction_deg = 315.0;
        let north_west = vent.solve_step(&conditions, 1.0).unwrap();
        assert!(
            north_west.afn_inflow_m3_s > 0.0,
            "north-west wind gave zero AFN inflow"
        );
    }

    #[test]
    fn two_facade_terrace_flows_more_perpendicular_than_parallel() {
        let height_m = 1.2;
        let vent = model(vec![
            spec(0.0, 0.8, height_m, 1.0),
            spec(180.0, 0.8, height_m, 1.0),
        ]);
        let mut conditions = base_conditions();
        conditions.t_out_c = conditions.t_zone_c;
        conditions.wind_speed_m_s = 4.0;
        conditions.wind_direction_deg = 0.0;
        let perpendicular = vent.solve_step(&conditions, 1.0).unwrap().afn_inflow_m3_s;
        conditions.wind_direction_deg = 90.0;
        let parallel_summary = vent.solve_step(&conditions, 1.0).unwrap();
        let parallel = parallel_summary.afn_inflow_m3_s;
        assert!(parallel_summary.floor_active);
        approx_eq(
            parallel_summary.inflow_m3_s,
            parallel_summary.single_sided_floor_m3_s,
            0.0,
        );
        assert!(
            perpendicular > 5.0 * parallel.max(1e-9),
            "perpendicular {perpendicular} vs parallel {parallel}"
        );
        assert!(
            parallel < 1e-6,
            "parallel wind must not drive flow across a blank party wall, got {parallel}"
        );
    }

    #[test]
    fn stack_flow_increases_monotonically_with_storey_count() {
        let height_m = 1.2;
        let storey_height_m = 2.5;
        let mut flows = Vec::new();
        for storeys in [1.0_f64, 1.5, 2.0, 3.0] {
            let outlet_z = 1.0 + storeys * storey_height_m;
            let vent = model(vec![
                spec(0.0, 0.5, height_m, 1.0),
                spec(0.0, 0.5, height_m, outlet_z),
            ]);
            let mut conditions = base_conditions();
            conditions.wind_speed_m_s = 0.0;
            flows.push(vent.solve_step(&conditions, 1.0).unwrap().afn_inflow_m3_s);
        }
        for pair in flows.windows(2) {
            assert!(
                pair[1] > pair[0],
                "stack flow must increase with storeys: {flows:?}"
            );
        }
    }

    // -- fail-closed validation --------------------------------------------

    #[test]
    fn model_rejects_an_empty_opening_set() {
        let result = NaturalVentilationModel::new(Vec::new(), TerrainClass::Suburban);
        assert!(result.is_err(), "an empty opening set must fail closed");
    }

    #[test]
    fn model_rejects_malformed_opening_specs() {
        let cases: &[(&str, OpeningSpec)] = &[
            (
                "non-finite area",
                OpeningSpec {
                    openable_area_m2: f64::NAN,
                    ..spec(0.0, 1.0, 1.2, 1.0)
                },
            ),
            (
                "zero area",
                OpeningSpec {
                    openable_area_m2: 0.0,
                    ..spec(0.0, 1.0, 1.2, 1.0)
                },
            ),
            (
                "negative height",
                OpeningSpec {
                    height_m: -1.0,
                    ..spec(0.0, 1.0, 1.2, 1.0)
                },
            ),
            (
                "negative sill",
                OpeningSpec {
                    z_bot_m: -0.5,
                    ..spec(0.0, 1.0, 1.2, 1.0)
                },
            ),
            (
                "zero side ratio",
                OpeningSpec {
                    side_ratio: 0.0,
                    ..spec(0.0, 1.0, 1.2, 1.0)
                },
            ),
            (
                "non-finite azimuth",
                OpeningSpec {
                    azimuth_deg: f64::INFINITY,
                    ..spec(0.0, 1.0, 1.2, 1.0)
                },
            ),
            (
                "non-positive discharge coefficient",
                OpeningSpec {
                    discharge_coefficient: 0.0,
                    ..spec(0.0, 1.0, 1.2, 1.0)
                },
            ),
        ];
        for (name, opening) in cases {
            let result = NaturalVentilationModel::new(vec![*opening], TerrainClass::Suburban);
            assert!(result.is_err(), "{name} must fail closed");
        }
    }

    #[test]
    fn solver_rejects_mismatched_and_invalid_open_fractions() {
        let vent = model(vec![spec(0.0, 1.0, 1.2, 1.0), spec(180.0, 1.0, 1.2, 1.0)]);
        let conditions = base_conditions();
        assert!(
            vent.solve_step_with_open_fractions(&conditions, &[0.5])
                .is_err(),
            "a short fraction slice must fail closed"
        );
        assert!(
            vent.solve_step_with_open_fractions(&conditions, &[0.5, 0.5, 0.5])
                .is_err(),
            "a long fraction slice must fail closed"
        );
        assert!(
            vent.solve_step_with_open_fractions(&conditions, &[0.5, 1.5])
                .is_err(),
            "an out-of-range fraction must fail closed"
        );
        assert!(
            vent.solve_step(&conditions, -0.1).is_err(),
            "a negative uniform fraction must fail closed"
        );
        assert!(
            vent.solve_step(&conditions, f64::NAN).is_err(),
            "a non-finite uniform fraction must fail closed"
        );
        let mut detail = [zero_flow()];
        assert!(
            vent.solve_detailed(&conditions, &[0.5, 0.5], &mut detail)
                .is_err(),
            "a mismatched detail slice must fail closed"
        );
    }

    #[test]
    fn solver_rejects_non_finite_and_non_physical_conditions() {
        let vent = model(vec![spec(0.0, 1.0, 1.2, 1.0)]);
        let cases: &[(&str, AirflowConditions)] = &[
            (
                "non-finite zone temperature",
                AirflowConditions {
                    t_zone_c: f64::NAN,
                    ..base_conditions()
                },
            ),
            (
                "non-finite wind direction",
                AirflowConditions {
                    wind_direction_deg: f64::INFINITY,
                    ..base_conditions()
                },
            ),
            (
                "negative wind speed",
                AirflowConditions {
                    wind_speed_m_s: -1.0,
                    ..base_conditions()
                },
            ),
            (
                "non-positive pressure",
                AirflowConditions {
                    p_out_pa: 0.0,
                    ..base_conditions()
                },
            ),
            (
                "negative humidity ratio",
                AirflowConditions {
                    w_out: -0.001,
                    ..base_conditions()
                },
            ),
        ];
        for (name, conditions) in cases {
            assert!(
                vent.solve_step(conditions, 1.0).is_err(),
                "{name} must fail closed"
            );
            assert!(
                validate_step_inputs(conditions, 1.0).is_err(),
                "validate_step_inputs: {name} must fail closed"
            );
        }
        assert!(
            validate_step_inputs(&base_conditions(), f64::NAN).is_err(),
            "validate_step_inputs: NaN open_fraction must fail closed"
        );
        assert!(
            validate_step_inputs(&base_conditions(), 1.5).is_err(),
            "validate_step_inputs: out-of-range open_fraction must fail closed"
        );
        assert!(validate_step_inputs(&base_conditions(), 0.5).is_ok());
    }

    #[test]
    fn uniform_floor_applicability_matches_dynamic_scan_across_facade_topologies() {
        let topologies: &[(&str, Vec<f64>)] = &[
            ("single north", vec![0.0]),
            ("duplicate same facade", vec![0.0, 360.0, 0.0]),
            ("single oblique", vec![135.0, 135.0]),
            ("opposite north-south", vec![0.0, 180.0]),
            (
                "opposite east-west repeated",
                vec![90.0, 270.0, 90.0, 450.0],
            ),
            ("opposite oblique", vec![35.0, 215.0]),
            ("orthogonal pair", vec![0.0, 90.0]),
            ("opposite plus third", vec![0.0, 180.0, 90.0]),
            ("three facades", vec![0.0, 120.0, 240.0]),
            ("four facades", vec![0.0, 90.0, 180.0, 270.0]),
        ];
        let wind_directions = [
            0.0, 35.0, 45.0, 90.0, 125.0, 180.0, 215.0, 270.0, 305.0, 315.0,
        ];

        for (label, azimuths) in topologies {
            let specs = azimuths.iter().map(|&az| spec(az, 0.5, 1.2, 1.0)).collect();
            let vent = model(specs);
            for wind_direction_deg in wind_directions {
                let conditions = AirflowConditions {
                    wind_direction_deg,
                    ..base_conditions()
                };
                for fraction in [0.0, 0.5, 1.0] {
                    let uniform = OpenFractions::Uniform(fraction);
                    let fast = vent.single_sided_floor_applies(&conditions, uniform);
                    let dynamic = vent.single_sided_floor_applies_dynamic(&conditions, uniform);
                    assert_eq!(
                        fast, dynamic,
                        "topology '{label}' at wind {wind_direction_deg} deg, frac {fraction}: \
                         fast={fast} != dynamic={dynamic}"
                    );
                }
            }
        }
    }

    #[test]
    fn model_exceeding_stack_wind_pressure_cache_matches_equivalent_grouped_model() {
        // 40 openings (> STACK_WIND_PRESSURE_CAP = 32): 10 identical openings
        // per cardinal facade, each with 1/10 of the area of the 4-opening model.
        let grouped = model(vec![
            spec(0.0, 1.0, 1.2, 1.0),
            spec(90.0, 1.0, 1.2, 1.0),
            spec(180.0, 1.0, 1.2, 1.0),
            spec(270.0, 1.0, 1.2, 1.0),
        ]);
        let mut many_specs = Vec::with_capacity(40);
        for _ in 0..10 {
            for az in [0.0, 90.0, 180.0, 270.0] {
                many_specs.push(spec(az, 0.1, 1.2, 1.0));
            }
        }
        assert!(many_specs.len() > STACK_WIND_PRESSURE_CAP);
        let many = model(many_specs);

        let conditions = AirflowConditions {
            wind_direction_deg: 315.0,
            wind_speed_m_s: 4.5,
            ..base_conditions()
        };
        let s_grouped = grouped.solve_step(&conditions, 0.75).unwrap();
        let s_many = many.solve_step(&conditions, 0.75).unwrap();
        approx_eq(s_many.zone_pressure_pa, s_grouped.zone_pressure_pa, 1e-11);
        approx_eq(s_many.afn_inflow_m3_s, s_grouped.afn_inflow_m3_s, 1e-12);
        approx_eq(s_many.inflow_m3_s, s_grouped.inflow_m3_s, 1e-12);
        approx_eq(s_many.outflow_m3_s, s_grouped.outflow_m3_s, 1e-12);
    }

    #[test]
    fn solver_rejects_an_implausible_air_density() {
        let vent = model(vec![spec(0.0, 1.0, 1.2, 1.0)]);
        // 50 kPa at 20 C is about 0.59 kg/m^3, below the plausible range.
        let conditions = AirflowConditions {
            p_out_pa: 50_000.0,
            p_zone_pa: 50_000.0,
            ..base_conditions()
        };
        assert!(
            vent.solve_step(&conditions, 1.0).is_err(),
            "an implausible air density must fail closed"
        );
    }
    #[test]
    fn solver_converges_across_realistic_conditions() {
        // A convergence guard across the reachable condition space: four
        // facades, reverse and strong buoyancy, calm through storm wind, and
        // partially to fully open apertures. Every solve must meet the mass
        // balance tolerance.
        let vent = model(vec![
            spec(0.0, 0.6, 1.2, 1.0),
            spec(90.0, 0.6, 1.2, 1.0),
            spec(180.0, 0.6, 1.2, 1.0),
            spec(270.0, 0.6, 1.2, 1.0),
        ]);
        for delta_t in [-15.0_f64, 0.0, 3.0e-4, 5.0, 30.0] {
            for wind_speed in [0.0_f64, 0.5, 2.0, 12.0] {
                for direction in (0..360).step_by(45) {
                    for fraction in [0.1_f64, 1.0] {
                        let mut conditions = base_conditions();
                        conditions.t_out_c = conditions.t_zone_c - delta_t;
                        conditions.wind_speed_m_s = wind_speed;
                        conditions.wind_direction_deg = f64::from(direction);
                        let summary = vent.solve_step(&conditions, fraction).unwrap_or_else(|error| {
                            panic!(
                                "solve failed at dT={delta_t}, wind={wind_speed}, dir={direction}, frac={fraction}: {error}"
                            )
                        });
                        assert!(
                            summary.mass_residual_kg_s.abs() <= MASS_BALANCE_TOLERANCE_KG_S,
                            "residual at dT={delta_t}, wind={wind_speed}, dir={direction}, frac={fraction}: {}",
                            summary.mass_residual_kg_s
                        );
                    }
                }
            }
        }
    }
}
