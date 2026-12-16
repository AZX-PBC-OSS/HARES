//! Ground heat transfer models.
//!
//! Implements the Kusuda-Achenbach undisturbed ground temperature model
//! (EnergyPlus ERM 26.1, Undisturbed Ground Temperature Model: Kusuda-Achenbach),
//! the ISO 13370:2017 reduced annual-harmonic slab-on-grade and buried-slab
//! ground heat transfer kernel, the ISO 13370:2017 clause 7.3.3 below-grade
//! foundation wall steady-state and Annex H whole-basement periodic coupling,
//! the ASHRAE 90.1-2022 perimeter conduction factor (F2) method for
//! slab-on-grade heat loss, and the `SourceTemperature` enum for heat pump
//! source-side temperature selection (air-source, ground-source, water-source).
//!
//! Reference:
//! - Kusuda, T. and Achenbach, P.R. (1965), "Earth Temperatures and Thermal
//!   Diffusivity at Selected Stations in the United States", ASHRAE Transactions,
//!   Vol. 71(1), pp. 61-74.
//! - ISO 13370:2017, *Thermal performance of buildings. Heat transfer via the
//!   ground. Calculation methods*, clause 7.3.3 and Annex H (below-grade walls),
//!   and clause 9.3.2 with Annexes C and D (slab-on-grade and buried slabs).
//! - ASHRAE Handbook of Fundamentals 2021, Ch. 27 (Heat, Air, and Moisture Control
//!   in Building Assemblies: Examples): below-grade heat transfer boundary
//!   conditions for basement walls, slab-on-grade, and crawlspace floors.
//! - ASHRAE 90.1-2022, Table A6.3.1: slab-on-grade F-factor perimeter heat loss
//!   coefficients, converted Btu/(h·ft·°F) -> W/(m·K) via factor 1.73074.
//! - EnergyPlus Engineering Reference: Ground Heat Transfer, "Undisturbed Ground
//!   Temperature Model: Kusuda-Achenbach".

use hares_types::EnvironmentState;
use std::f64::consts::PI;
use std::sync::Arc;

use crate::borehole::BoreholeGFunctionModel;

/// Default soil thermal diffusivity [m²/day].
///
/// HARES uses 0.05 m²/day for moist mixed clay/sand soils representative of
/// typical residential sites. This value is consistent with multiple
/// independent EnergyPlus defaults for damp/moist soil:
///
/// - EnergyPlus IDD V26.1.0 `Site:GroundDomain:Slab` defaults to
///   k=1.5 W/m·K, ρ=2800 kg/m³, cp=850 J/kg·K, yielding
///   α = k/(ρ·cp) ≈ 0.0545 m²/day.
/// - EnergyPlus `EarthTube.cc:413-414` "Heavy and Damp" soil type uses
///   α = 0.05573 m²/day.
/// - OCHRE `ochre/utils/schedule.py:245-249` (DOE-2 GTEMP correlation,
///   α = 0.025 ft²/hr) converts to α ≈ 0.0557 m²/day.
///
/// Foundation-adjacent soil is typically disturbed, backfilled, and subject
/// to drainage — conditions where a damp/moist soil is the representative
/// default. Drier soils (e.g. EnergyPlus "Light and Dry" at
/// 0.02419 m²/day) are appropriate only for arid, unvegetated sites.
pub const DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY: f64 = 0.05;

/// Default phase shift: day of minimum surface temperature.
///
/// For northern hemisphere mid-latitudes, minimum ground surface temp occurs
/// around day 35 (early February). EnergyPlus default.
pub const DEFAULT_PHASE_DAY_NORTHERN: f64 = 35.0;

/// Default phase shift for southern hemisphere.
/// 182.5-day offset from northern = average half-year (365/2).
pub const DEFAULT_PHASE_DAY_SOUTHERN: f64 = 35.0 + 182.5;

/// Legacy representative depth for slab-on-grade ground temperature (m).
///
/// EPW Data Dictionary v9.6 specifies 0.5 m as the standard reference depth
/// for GroundTemperatures:BuildingSurface. Slab assembly uses the equivalent
/// depth from [`iso13370_slab_ground`] instead of this constant; it is
/// retained as a public symbol for external callers.
pub const DEFAULT_SLAB_GROUND_DEPTH_M: f64 = 0.5;

/// Period `[days]` -- one year.
const TAU_DAYS: f64 = 365.0;

/// Kusuda-Achenbach undisturbed ground temperature model.
///
/// Computes ground temperature at depth `z` and day of year `t`:
///
/// ```text
/// T(z,t) = T_mean - T_amplitude × exp(-z × √(π / (α × τ)))
///          × cos(2π(t - θ)/τ - z × √(π / (α × τ)))
/// ```
///
/// # Arguments
///
/// * `depth_m` -- Depth below ground surface (m). 0 = surface.
/// * `day_of_year` -- Day of year [1–366]. 1 = January 1.
/// * `t_mean_annual_c` -- Average annual soil surface temperature [°C].
///   Approximated by annual average outdoor dry-bulb temperature.
/// * `t_amplitude_c` -- Amplitude of yearly soil surface temperature variation [°C].
///   Half of (max monthly average - min monthly average) outdoor temperature.
/// * `phase_day` -- Day of year with minimum surface temperature.
///   ~35 for northern hemisphere, ~217 for southern.
/// * `diffusivity_m2_per_day` -- Soil thermal diffusivity [m²/day].
///   Typical: 0.04–0.07. Use [`DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY`] if unknown.
///
/// # Returns
///
/// Undisturbed ground temperature [°C] at the specified depth and time.
#[must_use]
pub fn kusuda_achenbach_temp(
    depth_m: f64,
    day_of_year: f64,
    t_mean_annual_c: f64,
    t_amplitude_c: f64,
    phase_day: f64,
    diffusivity_m2_per_day: f64,
) -> f64 {
    if diffusivity_m2_per_day <= 0.0 || !diffusivity_m2_per_day.is_finite() {
        return t_mean_annual_c;
    }
    let depth = depth_m.max(0.0);
    let decay = (PI / (diffusivity_m2_per_day * TAU_DAYS)).sqrt();
    let attenuation = libm::exp(-depth * decay);
    let phase = 2.0 * PI * (day_of_year - phase_day) / TAU_DAYS - depth * decay;

    t_mean_annual_c - t_amplitude_c * attenuation * libm::cos(phase)
}

/// ASHRAE slab perimeter heat loss (W).
///
/// Simple perimeter-loss method from ASHRAE Handbook of Fundamentals Ch. 27:
/// `Q = F2 × P × (T_indoor - T_ground_surface)`
///
/// where F2 is the heat loss coefficient per unit length of exposed perimeter
/// [W/(m·K)], determined by insulation configuration.
///
/// # Arguments
///
/// * `perimeter_m` -- Exposed perimeter length (m).
/// * `f2_w_per_m_k` -- Perimeter heat loss coefficient [W/(m·K)].
///   See [`f2_coefficient`] for ASHRAE 90.1-2022 Table A6.3.1 values.
/// * `t_indoor_c` -- Indoor zone temperature [°C].
/// * `t_ground_surface_c` -- Ground surface temperature [°C].
#[must_use]
pub fn slab_perimeter_loss_w(
    perimeter_m: f64,
    f2_w_per_m_k: f64,
    t_indoor_c: f64,
    t_ground_surface_c: f64,
) -> f64 {
    f2_w_per_m_k * perimeter_m * (t_indoor_c - t_ground_surface_c)
}

/// Foundation wall heat loss (W).
///
/// Simplified below-grade wall loss:
/// `Q = A × (T_indoor - T_ground) / R_wall`
///
/// where T_ground is the Kusuda-Achenbach temperature at the average
/// below-grade depth.
///
/// # Arguments
///
/// * `below_grade_area_m2` -- Below-grade wall area (m²).
/// * `r_wall_m2_k_w` -- Total wall R-value including insulation [m²·K/W].
/// * `t_indoor_c` -- Indoor zone temperature [°C].
/// * `t_ground_c` -- Ground temperature at average below-grade depth [°C].
#[must_use]
pub fn foundation_wall_loss_w(
    below_grade_area_m2: f64,
    r_wall_m2_k_w: f64,
    t_indoor_c: f64,
    t_ground_c: f64,
) -> f64 {
    if r_wall_m2_k_w <= 0.0 {
        return 0.0;
    }
    below_grade_area_m2 * (t_indoor_c - t_ground_c) / r_wall_m2_k_w
}

/// Perimeter loss coefficient F2 [W/(m·K)] per ASHRAE 90.1-2022 Table A6.3.1.
///
/// Returns the F2 heat loss coefficient for slab-on-grade per unit length of
/// exposed perimeter. Retained as a public backwards-compatibility symbol:
/// it maps the legacy uninsulated/R-5/R-10 R-value bands onto the tabulated
/// 24 in. vertical insulation row of [`f2_ashrae_90_1`], whose values are
/// `Btu/(h·ft·°F) × 1.730734666 = W/(m·K)`. New code should call
/// [`f2_ashrae_90_1`] with an explicit [`SlabInsulationConfiguration`].
///
/// # Arguments
///
/// * `insulation_r_m2_k_w` -- Perimeter insulation nominal R-value [m²·K/W].
///   Domestic slabs are assumed uninsulated when this is missing/zero.
/// * `heated` -- Whether the slab has radiant heating elements (`true`) or is
///   unheated (`false`). A conditioned basement is not a heated slab.
#[must_use]
pub fn f2_coefficient(insulation_r_m2_k_w: f64, heated: bool) -> f64 {
    // The legacy bands select one of the tabulated 0/5/10 `h*ft^2*F/Btu`
    // columns; the 24 in. vertical row carries all three, so the delegation
    // can never leave the tabulated range.
    let anchor_r_ip = if !insulation_r_m2_k_w.is_finite() {
        0.0
    } else if insulation_r_m2_k_w >= 1.76 {
        10.0
    } else if insulation_r_m2_k_w >= 0.88 {
        5.0
    } else {
        0.0
    };
    let heating = if heated {
        SlabHeating::Heated
    } else {
        SlabHeating::Unheated
    };
    f2_ashrae_90_1(
        SlabInsulationConfiguration::Vertical {
            depth_m: crate::units::length_in_to_m(24.0),
            r_m2_k_w: anchor_r_ip * R_IP_TO_SI_M2_K_W,
        },
        heating,
    )
    .expect("the tabulated 24 in. vertical anchor R-values are in range")
}

// ---------------------------------------------------------------------------
// ISO 13370:2017 reduced annual-harmonic slab ground model
// ---------------------------------------------------------------------------

/// Default soil thermal conductivity [W/(m*K)].
///
/// One `Btu/(h*ft*F)`, the ANSI/RESNET/ICC 301-2022 Addendum C and
/// OpenStudio-HPXML default for sites that do not declare soil properties.
pub const DEFAULT_SOIL_CONDUCTIVITY_W_M_K: f64 = crate::units::CONDUCTIVITY_BTU_HR_FT_F_TO_W_M_K;

/// ISO 13370:2017 downward interior surface resistance [m^2*K/W].
///
/// The standard fixes this value independently of the interior long-wave
/// radiation network, so a slab assembled with a different StarMesh film still
/// uses 0.17 m^2*K/W here.
pub const ISO13370_R_SI_M2_K_W: f64 = 0.17;

/// ISO 13370:2017 exterior surface resistance [m^2*K/W].
pub const ISO13370_R_SE_M2_K_W: f64 = 0.04;

/// Concrete thermal conductivity [W/(m*K)] used for the slab build-up.
pub const ISO13370_CONCRETE_CONDUCTIVITY_W_M_K: f64 = 1.312675;

/// ISO 13370 annual period `[days]`.
pub const ISO13370_ANNUAL_PERIOD_DAYS: f64 = TAU_DAYS;

/// Default foundation wall thickness `[m]` when no connected wall is resolved.
pub const ISO13370_DEFAULT_WALL_THICKNESS_M: f64 = 0.30;

/// Default connected foundation wall thickness `[m]` (8 in.).
pub const ISO13370_CONNECTED_WALL_THICKNESS_M: f64 = 0.2032;

/// Default concrete slab thickness `[m]` (4 in.), matching OpenStudio-HPXML
/// `Defaults.apply_slabs`.
pub const ISO13370_DEFAULT_SLAB_THICKNESS_M: f64 = 0.1016;

/// Thermal conductivity [W/(m*K)] of the edge insulation assumed by the
/// ISO 13370 Annex D equivalent-thickness correction.
const EDGE_INSULATION_CONDUCTIVITY_W_M_K: f64 = 0.029;

/// One `h*ft^2*F/Btu` in m^2*K/W; converts ASHRAE tabulated R-values to SI.
const R_IP_TO_SI_M2_K_W: f64 = 0.17611018368;

/// Perimeter (edge) insulation layer for the ISO 13370 slab kernel.
///
/// ISO 13370 Annex D distinguishes vertical insulation applied to the slab edge
/// (`m = 2`) from horizontal insulation extending inward from the perimeter
/// (`m = 1`). The placement is carried by which field of [`SlabGroundInput`]
/// holds the layer, so the layer itself only carries its extent and resistance.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SlabEdgeInsulation {
    /// Insulation extent `[m]`: vertical depth below the slab or horizontal width
    /// inward from the perimeter.
    pub extent_m: f64,
    /// Rated thermal resistance of the insulation [m^2*K/W].
    pub r_m2_k_w: f64,
}

/// Pure-SI inputs for the ISO 13370:2017 reduced annual-harmonic slab kernel.
///
/// Every field is SI. Use [`DEFAULT_SOIL_CONDUCTIVITY_W_M_K`] and
/// [`DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY`] when the site does not declare soil
/// properties, and [`ISO13370_DEFAULT_WALL_THICKNESS_M`] when no connected
/// foundation wall is resolved.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SlabGroundInput {
    /// Slab floor area [m^2].
    pub area_m2: f64,
    /// Exposed perimeter of the slab `[m]`.
    pub exposed_perimeter_m: f64,
    /// Depth of the floor below the ground surface `[m]`; 0 for slab-on-grade.
    pub burial_depth_m: f64,
    /// Soil thermal conductivity [W/(m*K)].
    pub soil_conductivity_w_m_k: f64,
    /// Soil thermal diffusivity [m^2/day].
    pub soil_diffusivity_m2_per_day: f64,
    /// Thickness of the surrounding foundation wall `[m]`.
    pub wall_thickness_m: f64,
    /// Slab thickness `[m]`; 0 for a dirt crawlspace floor.
    pub slab_thickness_m: f64,
    /// Fraction of the floor covered by carpet in `[0, 1]`.
    pub carpet_fraction: f64,
    /// Rated carpet thermal resistance [m^2*K/W].
    pub carpet_r_m2_k_w: f64,
    /// Whole-slab insulation resistance under the entire floor [m^2*K/W].
    pub whole_slab_insulation_r_m2_k_w: f64,
    /// Vertical edge insulation, if present.
    pub vertical_edge_insulation: Option<SlabEdgeInsulation>,
    /// Horizontal edge insulation, if present.
    pub horizontal_edge_insulation: Option<SlabEdgeInsulation>,
}

/// Steady-state and reduced annual-harmonic results of [`iso13370_slab_ground`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SlabGroundThermal {
    /// Steady-state thermal transmittance of the slab [W/(m^2*K)].
    pub u_eff_w_m2_k: f64,
    /// Steady-state ground-coupled conductance [W/K].
    pub h_ss_w_per_k: f64,
    /// Reduced annual-harmonic (periodic) ground-coupled conductance [W/K].
    pub h_pe_w_per_k: f64,
    /// Fictitious soil resistance outside the floor build-up [m^2*K/W].
    pub r_fictitious_m2_k_w: f64,
    /// Total resistance from zone air to undisturbed ground [m^2*K/W].
    pub r_total_m2_k_w: f64,
    /// Equivalent Kusuda ground depth matching the periodic conductance `[m]`.
    pub effective_ground_depth_m: f64,
    /// Floor build-up resistance (concrete plus carpet plus whole-slab
    /// insulation) [m^2*K/W].
    pub r_floor_m2_k_w: f64,
    /// Characteristic dimension `d_t` of the slab `[m]`, for direct use as
    /// [`FoundationWallGroundSpec::connected_slab_d_t_m`] on connected walls.
    pub d_t_m: f64,
}

/// Failure to compute the ISO 13370 slab ground model from the supplied input.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum SlabGroundError {
    /// An input was not finite.
    #[error("{field} must be finite, got {value}")]
    NonFinite {
        /// Name of the offending input.
        field: &'static str,
        /// The non-finite value.
        value: f64,
    },
    /// An input that must be strictly positive was not.
    #[error("{field} must be positive, got {value}")]
    NotPositive {
        /// Name of the offending input.
        field: &'static str,
        /// The non-positive value.
        value: f64,
    },
    /// An input that must be non-negative was negative.
    #[error("{field} must be non-negative, got {value}")]
    Negative {
        /// Name of the offending input.
        field: &'static str,
        /// The negative value.
        value: f64,
    },
    /// An input fell outside its permitted range.
    #[error("{field} must lie in [{min}, {max}], got {value}")]
    OutOfRange {
        /// Name of the offending input.
        field: &'static str,
        /// The out-of-range value.
        value: f64,
        /// Inclusive lower bound.
        min: f64,
        /// Inclusive upper bound.
        max: f64,
    },
    /// The derived steady-state conductance was not positive.
    #[error("steady-state slab conductance must be positive, got {h_ss_w_per_k} W/K")]
    NonPositiveSteadyStateConductance {
        /// The non-positive steady-state conductance.
        h_ss_w_per_k: f64,
    },
    /// The derived periodic conductance was not positive.
    #[error("periodic slab conductance must be positive, got {h_pe_w_per_k} W/K")]
    NonPositivePeriodicConductance {
        /// The non-positive periodic conductance.
        h_pe_w_per_k: f64,
    },
    /// The derived periodic conductance exceeded the steady-state conductance.
    #[error(
        "periodic conductance {h_pe_w_per_k} W/K exceeds steady-state conductance \
         {h_ss_w_per_k} W/K"
    )]
    PeriodicExceedsSteadyState {
        /// The periodic conductance.
        h_pe_w_per_k: f64,
        /// The steady-state conductance.
        h_ss_w_per_k: f64,
    },
    /// The derived fictitious soil resistance was not positive.
    #[error("fictitious soil resistance must be positive, got {r_fictitious_m2_k_w} m^2*K/W")]
    NonPositiveFictitiousResistance {
        /// The non-positive fictitious soil resistance.
        r_fictitious_m2_k_w: f64,
    },
    /// The slab declared two horizontal edge-insulation placements, whose
    /// combined effect this reduced model does not define.
    #[error(
        "exterior horizontal and partial under-slab edge insulation cannot be combined \
         by this reduced ground model"
    )]
    UnsupportedHorizontalEdgeInsulationCombination,
}

/// Steady-state and reduced annual-harmonic ground heat transfer for a slab.
///
/// Implements the ISO 13370:2017 characteristic dimension and floor transmittance
/// (clause 9.3.2), the Annex D edge-insulation correction, and the Annex C
/// periodic conductance that maps onto an equivalent Kusuda ground depth.
///
/// The model is pure SI and fail-closed: non-finite or out-of-domain inputs and
/// non-physical derived states return a typed [`SlabGroundError`] rather than
/// clamping or panicking.
///
/// # Errors
///
/// Returns [`SlabGroundError`] for non-finite or out-of-domain inputs, and for
/// derived states with a non-positive steady-state or periodic conductance, a
/// periodic conductance above the steady-state conductance, or a non-positive
/// fictitious soil resistance.
pub fn iso13370_slab_ground(input: &SlabGroundInput) -> Result<SlabGroundThermal, SlabGroundError> {
    validate_slab_ground_input(input)?;

    let lambda_g = input.soil_conductivity_w_m_k;
    let r_concrete = if input.slab_thickness_m > 0.0 {
        input.slab_thickness_m / ISO13370_CONCRETE_CONDUCTIVITY_W_M_K
    } else {
        0.0
    };
    let r_carpet = input.carpet_fraction * input.carpet_r_m2_k_w;
    let r_f = r_concrete + r_carpet + input.whole_slab_insulation_r_m2_k_w;

    let b_prime = input.area_m2 / (0.5 * input.exposed_perimeter_m);
    let d_t =
        input.wall_thickness_m + lambda_g * (ISO13370_R_SI_M2_K_W + r_f + ISO13370_R_SE_M2_K_W);
    let x = d_t + 0.5 * input.burial_depth_m;

    // ISO 13370:2017 clause 9.3.2 floor transmittance. The two branches are
    // C^0-continuous at x = b_prime to within 0.014%.
    let u_bf = if x < b_prime {
        (2.0 * lambda_g / (PI * b_prime + x)) * libm::log(PI * b_prime / x + 1.0)
    } else {
        lambda_g / (0.457 * b_prime + x)
    };

    let delta = (input.soil_diffusivity_m2_per_day * ISO13370_ANNUAL_PERIOD_DAYS / PI).sqrt();
    let edge = select_edge_effect(input, lambda_g, d_t, delta);

    let h_ss = input.area_m2 * u_bf + input.exposed_perimeter_m * edge.psi_ge_w_per_m_k;
    if !h_ss.is_finite() || h_ss <= 0.0 {
        return Err(SlabGroundError::NonPositiveSteadyStateConductance { h_ss_w_per_k: h_ss });
    }
    let u_eff = h_ss / input.area_m2;

    let h_pe = 0.37
        * input.exposed_perimeter_m
        * lambda_g
        * libm::exp(-input.burial_depth_m / delta)
        * edge.periodic_log_factor;
    if !h_pe.is_finite() || h_pe <= 0.0 {
        return Err(SlabGroundError::NonPositivePeriodicConductance { h_pe_w_per_k: h_pe });
    }
    if h_pe > h_ss {
        return Err(SlabGroundError::PeriodicExceedsSteadyState {
            h_pe_w_per_k: h_pe,
            h_ss_w_per_k: h_ss,
        });
    }

    let r_fictitious = 1.0 / u_eff - ISO13370_R_SI_M2_K_W - r_f;
    if !r_fictitious.is_finite() || r_fictitious <= 0.0 {
        return Err(SlabGroundError::NonPositiveFictitiousResistance {
            r_fictitious_m2_k_w: r_fictitious,
        });
    }

    Ok(SlabGroundThermal {
        u_eff_w_m2_k: u_eff,
        h_ss_w_per_k: h_ss,
        h_pe_w_per_k: h_pe,
        r_fictitious_m2_k_w: r_fictitious,
        r_total_m2_k_w: 1.0 / u_eff,
        effective_ground_depth_m: -delta * libm::log(h_pe / h_ss),
        r_floor_m2_k_w: r_f,
        d_t_m: d_t,
    })
}

/// The steady-state and periodic edge-insulation effect selected for a slab.
struct SlabEdgeEffect {
    /// Edge conductance per unit perimeter [W/(m*K)]; non-positive, it reduces
    /// the steady-state conductance.
    psi_ge_w_per_m_k: f64,
    /// Periodic logarithmic factor multiplying `0.37 * P * lambda_g * exp(-z/delta)`.
    periodic_log_factor: f64,
}

/// Select the Annex D edge-insulation effect, taking the larger reduction when
/// both vertical and horizontal edge insulation are supplied.
fn select_edge_effect(
    input: &SlabGroundInput,
    lambda_g: f64,
    d_t: f64,
    delta: f64,
) -> SlabEdgeEffect {
    let vertical = input
        .vertical_edge_insulation
        .map(|edge| slab_edge_effect(edge, 2.0, lambda_g, d_t, delta));
    let horizontal = input
        .horizontal_edge_insulation
        .map(|edge| slab_edge_effect(edge, 1.0, lambda_g, d_t, delta));
    match (vertical, horizontal) {
        (None, None) => SlabEdgeEffect {
            psi_ge_w_per_m_k: 0.0,
            periodic_log_factor: libm::log(delta / d_t + 1.0),
        },
        (Some(vertical), None) => vertical,
        (None, Some(horizontal)) => horizontal,
        (Some(vertical), Some(horizontal)) => {
            if vertical.psi_ge_w_per_m_k <= horizontal.psi_ge_w_per_m_k {
                vertical
            } else {
                horizontal
            }
        }
    }
}

/// ISO 13370 Annex D edge-insulation effect for one layer.
fn slab_edge_effect(
    edge: SlabEdgeInsulation,
    placement_factor: f64,
    lambda_g: f64,
    d_t: f64,
    delta: f64,
) -> SlabEdgeEffect {
    let d_n = edge.r_m2_k_w * EDGE_INSULATION_CONDUCTIVITY_W_M_K;
    let d_prime = (lambda_g * (edge.r_m2_k_w - d_n / lambda_g)).max(0.0);
    let m_d = placement_factor * edge.extent_m;
    let psi_ge =
        -(lambda_g / PI) * (libm::log(m_d / d_t + 1.0) - libm::log(m_d / (d_t + d_prime) + 1.0));
    let decay = libm::exp(-m_d / delta);
    let periodic_log_factor = (1.0 - decay) * libm::log(delta / (d_t + d_prime) + 1.0)
        + decay * libm::log(delta / d_t + 1.0);
    SlabEdgeEffect {
        psi_ge_w_per_m_k: psi_ge,
        periodic_log_factor,
    }
}

/// Validate every [`SlabGroundInput`] field before the kernel runs.
fn validate_slab_ground_input(input: &SlabGroundInput) -> Result<(), SlabGroundError> {
    require_finite("area_m2", input.area_m2)?;
    require_positive("area_m2", input.area_m2)?;
    require_finite("exposed_perimeter_m", input.exposed_perimeter_m)?;
    require_positive("exposed_perimeter_m", input.exposed_perimeter_m)?;
    require_finite("burial_depth_m", input.burial_depth_m)?;
    require_non_negative("burial_depth_m", input.burial_depth_m)?;
    require_finite("soil_conductivity_w_m_k", input.soil_conductivity_w_m_k)?;
    require_positive("soil_conductivity_w_m_k", input.soil_conductivity_w_m_k)?;
    require_finite(
        "soil_diffusivity_m2_per_day",
        input.soil_diffusivity_m2_per_day,
    )?;
    require_positive(
        "soil_diffusivity_m2_per_day",
        input.soil_diffusivity_m2_per_day,
    )?;
    require_finite("wall_thickness_m", input.wall_thickness_m)?;
    require_positive("wall_thickness_m", input.wall_thickness_m)?;
    require_finite("slab_thickness_m", input.slab_thickness_m)?;
    require_non_negative("slab_thickness_m", input.slab_thickness_m)?;
    require_finite("carpet_fraction", input.carpet_fraction)?;
    if !(0.0..=1.0).contains(&input.carpet_fraction) {
        return Err(SlabGroundError::OutOfRange {
            field: "carpet_fraction",
            value: input.carpet_fraction,
            min: 0.0,
            max: 1.0,
        });
    }
    require_finite("carpet_r_m2_k_w", input.carpet_r_m2_k_w)?;
    require_non_negative("carpet_r_m2_k_w", input.carpet_r_m2_k_w)?;
    require_finite(
        "whole_slab_insulation_r_m2_k_w",
        input.whole_slab_insulation_r_m2_k_w,
    )?;
    require_non_negative(
        "whole_slab_insulation_r_m2_k_w",
        input.whole_slab_insulation_r_m2_k_w,
    )?;
    for (extent_field, r_field, edge) in [
        (
            "vertical_edge_insulation.extent_m",
            "vertical_edge_insulation.r_m2_k_w",
            input.vertical_edge_insulation,
        ),
        (
            "horizontal_edge_insulation.extent_m",
            "horizontal_edge_insulation.r_m2_k_w",
            input.horizontal_edge_insulation,
        ),
    ] {
        let Some(edge) = edge else { continue };
        require_finite(extent_field, edge.extent_m)?;
        require_positive(extent_field, edge.extent_m)?;
        require_finite(r_field, edge.r_m2_k_w)?;
        require_non_negative(r_field, edge.r_m2_k_w)?;
    }
    Ok(())
}

/// A ground-kernel input error that names the offending field.
///
/// The slab and foundation-wall kernels share the same finite, positive, and
/// non-negative input checks but return distinct public error enums, so each
/// error type supplies its own field-naming constructors.
trait GroundInputFieldError: Sized {
    fn non_finite(field: &'static str, value: f64) -> Self;
    fn not_positive(field: &'static str, value: f64) -> Self;
    fn negative(field: &'static str, value: f64) -> Self;
}

impl GroundInputFieldError for SlabGroundError {
    fn non_finite(field: &'static str, value: f64) -> Self {
        Self::NonFinite { field, value }
    }
    fn not_positive(field: &'static str, value: f64) -> Self {
        Self::NotPositive { field, value }
    }
    fn negative(field: &'static str, value: f64) -> Self {
        Self::Negative { field, value }
    }
}

/// Require a finite input value.
fn require_finite<E: GroundInputFieldError>(field: &'static str, value: f64) -> Result<(), E> {
    if value.is_finite() {
        Ok(())
    } else {
        Err(E::non_finite(field, value))
    }
}

/// Require a strictly positive input value.
fn require_positive<E: GroundInputFieldError>(field: &'static str, value: f64) -> Result<(), E> {
    if value > 0.0 {
        Ok(())
    } else {
        Err(E::not_positive(field, value))
    }
}

/// Require a non-negative input value.
fn require_non_negative<E: GroundInputFieldError>(
    field: &'static str,
    value: f64,
) -> Result<(), E> {
    if value >= 0.0 {
        Ok(())
    } else {
        Err(E::negative(field, value))
    }
}

// ---------------------------------------------------------------------------
// ISO 13370:2017 clause 7.3.3 below-grade foundation wall ground model
// ---------------------------------------------------------------------------

/// ISO 13370:2017 interior surface resistance for a below-grade wall under
/// horizontal heat flow [m^2*K/W].
pub const ISO13370_R_SI_WALL_M2_K_W: f64 = 0.13;

/// OpenStudio-HPXML interior wall surface film resistance [m^2*K/W] (0.68
/// h*ft^2*F/Btu).
///
/// An HPXML `AssemblyEffectiveRValue` includes this interior film. The ISO
/// 13370 wall kernel applies its own [`ISO13370_R_SI_WALL_M2_K_W`], so a typed
/// foundation wall construction strips this value from the declared assembly
/// resistance before adding the real material layers.
pub const HPXML_INTERIOR_WALL_FILM_R_M2_K_W: f64 = 0.119755;

/// Construction and geometry of one below-grade foundation wall.
///
/// Every field is SI. `r_wall_m2_k_w` is the real wall build-up (structure,
/// interior finish, and insulation) excluding both surface films and the soil
/// outside; [`iso13370_foundation_wall_steady_state`] adds the ISO interior
/// wall film and the exterior soil path. Each member's burial depth is
/// supplied separately, and the group's soil properties are passed alongside
/// the member specs rather than duplicated into them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FoundationWallGroundSpec {
    /// Below-grade wall area [m^2].
    pub area_m2: f64,
    /// Wall build-up resistance excluding films and soil [m^2*K/W].
    pub r_wall_m2_k_w: f64,
    /// Characteristic dimension `d_t` of the connected slab `[m]`, obtained
    /// directly from [`SlabGroundThermal::d_t_m`] when the wall belongs to a
    /// slab-on-grade or basement floor.
    pub connected_slab_d_t_m: Option<f64>,
}

/// Steady-state results of [`iso13370_foundation_wall_steady_state`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FoundationWallSteadyState {
    /// Steady-state below-grade wall transmittance [W/(m^2*K)].
    pub u_bw_w_m2_k: f64,
    /// Steady-state ground-coupled conductance `A_bg * U_bw` [W/K].
    pub h_ss_w_per_k: f64,
    /// Fictitious soil resistance outside the real wall build-up [m^2*K/W].
    pub r_fictitious_m2_k_w: f64,
    /// Equivalent soil thickness `d_w` from the wall build-up `[m]`.
    pub d_w_m: f64,
    /// Characteristic soil thickness `min(d_t, d_w)` used by the kernel `[m]`.
    pub d_eff_m: f64,
}

/// One member wall's steady-state and periodic results inside a group.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FoundationWallMemberThermal {
    /// Steady-state results of this member wall.
    pub steady_state: FoundationWallSteadyState,
    /// Periodic conductance distributed to this member [W/K].
    pub h_pe_w_per_k: f64,
}

/// Pure-SI inputs for the ISO 13370 Annex H whole-basement periodic coupling.
///
/// A basement group is one connected slab/basement with a shared exposed
/// perimeter, periodic-group depth, and soil. Members are the below-grade
/// walls connected to it; each retains its own steady-state burial depth.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FoundationWallGroupInput<'a> {
    /// Below-grade member walls of one connected basement.
    pub members: &'a [FoundationWallGroundSpec],
    /// Each member wall's own burial depth `[m]`, parallel to `members`.
    /// These depths drive the members' steady-state `U_bw` values.
    pub member_burial_depths_m: &'a [f64],
    /// Exposed perimeter of the connected slab `[m]`. `None` selects the
    /// singleton fallback `P = A_bg / z`, which requires exactly one member.
    pub exposed_perimeter_m: Option<f64>,
    /// Resolved burial depth of the basement group `[m]`, used only by the
    /// whole-basement periodic term.
    pub burial_depth_m: f64,
    /// Soil thermal conductivity [W/(m*K)].
    pub soil_conductivity_w_m_k: f64,
    /// Soil thermal diffusivity [m^2/day].
    pub soil_diffusivity_m2_per_day: f64,
}

/// Whole-basement periodic results of [`iso13370_foundation_wall_group_periodic`].
#[derive(Debug, Clone, PartialEq)]
pub struct FoundationWallGroupThermal {
    /// Whole-basement periodic wall conductance [W/K].
    pub h_pe_group_w_per_k: f64,
    /// Sum of member steady-state conductances [W/K].
    pub h_ss_group_w_per_k: f64,
    /// Equivalent soil thickness from the area-harmonic group wall resistance
    /// `[m]`.
    pub d_w_group_m: f64,
    /// Equivalent Kusuda ground depth matching `H_pe_group` `[m]`.
    pub effective_ground_depth_m: f64,
    /// Per-member results, parallel to [`FoundationWallGroupInput::members`].
    pub members: Vec<FoundationWallMemberThermal>,
}

/// Failure to compute the ISO 13370 below-grade foundation wall ground model.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum FoundationWallGroundError {
    /// An input was not finite.
    #[error("{field} must be finite, got {value}")]
    NonFinite {
        /// Name of the offending input.
        field: &'static str,
        /// The non-finite value.
        value: f64,
    },
    /// An input that must be strictly positive was not.
    #[error("{field} must be positive, got {value}")]
    NotPositive {
        /// Name of the offending input.
        field: &'static str,
        /// The non-positive value.
        value: f64,
    },
    /// An input that must be non-negative was negative.
    #[error("{field} must be non-negative, got {value}")]
    Negative {
        /// Name of the offending input.
        field: &'static str,
        /// The negative value.
        value: f64,
    },
    /// The derived steady-state conductance was not positive.
    #[error("steady-state foundation wall conductance must be positive, got {h_ss_w_per_k} W/K")]
    NonPositiveSteadyStateConductance {
        /// The non-positive steady-state conductance.
        h_ss_w_per_k: f64,
    },
    /// The derived whole-basement periodic conductance was not positive.
    #[error("periodic foundation wall conductance must be positive, got {h_pe_w_per_k} W/K")]
    NonPositivePeriodicConductance {
        /// The non-positive periodic conductance.
        h_pe_w_per_k: f64,
    },
    /// The derived periodic conductance exceeded the steady-state conductance.
    #[error(
        "periodic foundation wall conductance {h_pe_w_per_k} W/K exceeds steady-state \
         conductance {h_ss_w_per_k} W/K"
    )]
    PeriodicExceedsSteadyState {
        /// The periodic conductance.
        h_pe_w_per_k: f64,
        /// The steady-state conductance.
        h_ss_w_per_k: f64,
    },
    /// The derived fictitious soil resistance was not positive.
    #[error("fictitious soil resistance must be positive, got {r_fictitious_m2_k_w} m^2*K/W")]
    NonPositiveFictitiousResistance {
        /// The non-positive fictitious soil resistance.
        r_fictitious_m2_k_w: f64,
    },
    /// The group declared no member walls.
    #[error("a foundation wall group must contain at least one member wall")]
    EmptyGroup,
    /// The member and member-depth slices have different lengths.
    #[error("foundation wall group has {members} members but {depths} member burial depths")]
    MemberDepthCountMismatch {
        /// Number of member walls supplied.
        members: usize,
        /// Number of member burial depths supplied.
        depths: usize,
    },
    /// The singleton perimeter fallback needs exactly one member wall.
    #[error("the singleton perimeter fallback requires exactly one wall, got {count}")]
    SingletonFallbackRequiresSingleWall {
        /// Number of member walls supplied.
        count: usize,
    },
    /// The derived equivalent ground depth was not finite.
    #[error("equivalent ground depth must be finite, got {effective_ground_depth_m} m")]
    NonFiniteEffectiveGroundDepth {
        /// The non-finite equivalent ground depth.
        effective_ground_depth_m: f64,
    },
}

impl GroundInputFieldError for FoundationWallGroundError {
    fn non_finite(field: &'static str, value: f64) -> Self {
        Self::NonFinite { field, value }
    }
    fn not_positive(field: &'static str, value: f64) -> Self {
        Self::NotPositive { field, value }
    }
    fn negative(field: &'static str, value: f64) -> Self {
        Self::Negative { field, value }
    }
}

/// ISO 13370:2017 clause 7.3.3 steady-state below-grade wall transmittance.
///
/// The wall build-up `r_wall_m2_k_w` excludes both surface films and the soil.
/// The kernel forms `d_w = lambda_g * (0.13 + R_w + 0.04)`, replaces `d_t` with
/// `d_w` when `d_w < d_t` (never the reverse), and reports the fictitious soil
/// resistance outside the real build-up as `1 / U_bw - 0.13 - R_w` with no
/// separate exterior film subtraction, matching [`iso13370_slab_ground`] where
/// the ground is a fixed-temperature node with zero exterior film.
///
/// # Errors
///
/// Returns [`FoundationWallGroundError`] for non-finite, non-positive, or
/// negative inputs, a non-positive derived steady-state conductance, and a
/// non-positive fictitious soil resistance.
pub fn iso13370_foundation_wall_steady_state(
    spec: &FoundationWallGroundSpec,
    burial_depth_m: f64,
    soil_conductivity_w_m_k: f64,
) -> Result<FoundationWallSteadyState, FoundationWallGroundError> {
    require_finite("area_m2", spec.area_m2)?;
    require_positive("area_m2", spec.area_m2)?;
    require_finite("r_wall_m2_k_w", spec.r_wall_m2_k_w)?;
    require_non_negative("r_wall_m2_k_w", spec.r_wall_m2_k_w)?;
    require_finite("burial_depth_m", burial_depth_m)?;
    require_positive("burial_depth_m", burial_depth_m)?;
    require_finite("soil_conductivity_w_m_k", soil_conductivity_w_m_k)?;
    require_positive("soil_conductivity_w_m_k", soil_conductivity_w_m_k)?;
    let connected_slab_d_t_m = match spec.connected_slab_d_t_m {
        Some(d_t) => {
            require_finite("connected_slab_d_t_m", d_t)?;
            require_positive("connected_slab_d_t_m", d_t)?;
            Some(d_t)
        }
        None => None,
    };

    let d_w = soil_conductivity_w_m_k
        * (ISO13370_R_SI_WALL_M2_K_W + spec.r_wall_m2_k_w + ISO13370_R_SE_M2_K_W);
    let d_eff = connected_slab_d_t_m.map_or(d_w, |d_t| d_t.min(d_w));
    let u_bw = (2.0 * soil_conductivity_w_m_k / (PI * burial_depth_m))
        * (1.0 + 0.5 * d_eff / (d_eff + burial_depth_m))
        * libm::log(burial_depth_m / d_w + 1.0);

    let h_ss = spec.area_m2 * u_bw;
    if !h_ss.is_finite() || h_ss <= 0.0 {
        return Err(
            FoundationWallGroundError::NonPositiveSteadyStateConductance { h_ss_w_per_k: h_ss },
        );
    }
    let r_fictitious = 1.0 / u_bw - ISO13370_R_SI_WALL_M2_K_W - spec.r_wall_m2_k_w;
    if !r_fictitious.is_finite() || r_fictitious <= 0.0 {
        return Err(FoundationWallGroundError::NonPositiveFictitiousResistance {
            r_fictitious_m2_k_w: r_fictitious,
        });
    }

    Ok(FoundationWallSteadyState {
        u_bw_w_m2_k: u_bw,
        h_ss_w_per_k: h_ss,
        r_fictitious_m2_k_w: r_fictitious,
        d_w_m: d_w,
        d_eff_m: d_eff,
    })
}

/// ISO 13370:2017 Annex H whole-basement group periodic wall coupling.
///
/// The basement periodic term is computed once for the whole connected group
/// from the group's exposed perimeter `P`, burial depth `z`, and area-harmonic
/// wall resistance `R_w_group`, then distributed to each member wall by its
/// share of the steady-state conductance. Multiplying `P` by the wall count
/// would double-count the basement periodic path.
///
/// The group maps to one equivalent Kusuda depth
/// `z_eq = -delta * ln(H_pe_group / sum(H_ss))`, preserving the established
/// reduced annual-harmonic phase convention. A finite `z_eq` deeper than the
/// wall is physically valid on shallow walls and is not rejected.
///
/// # Errors
///
/// Returns [`FoundationWallGroundError`] for non-finite, non-positive, or
/// negative inputs, an empty group or mismatched member-depth slices, a
/// singleton perimeter fallback with more than one wall, a non-positive or
/// non-finite derived periodic conductance, a
/// periodic conductance above the group steady-state conductance, and a
/// non-finite equivalent ground depth.
pub fn iso13370_foundation_wall_group_periodic(
    input: &FoundationWallGroupInput<'_>,
) -> Result<FoundationWallGroupThermal, FoundationWallGroundError> {
    require_finite("burial_depth_m", input.burial_depth_m)?;
    require_positive("burial_depth_m", input.burial_depth_m)?;
    require_finite("soil_conductivity_w_m_k", input.soil_conductivity_w_m_k)?;
    require_positive("soil_conductivity_w_m_k", input.soil_conductivity_w_m_k)?;
    require_finite(
        "soil_diffusivity_m2_per_day",
        input.soil_diffusivity_m2_per_day,
    )?;
    require_positive(
        "soil_diffusivity_m2_per_day",
        input.soil_diffusivity_m2_per_day,
    )?;
    if input.members.is_empty() {
        return Err(FoundationWallGroundError::EmptyGroup);
    }
    if input.member_burial_depths_m.len() != input.members.len() {
        return Err(FoundationWallGroundError::MemberDepthCountMismatch {
            members: input.members.len(),
            depths: input.member_burial_depths_m.len(),
        });
    }
    let exposed_perimeter_m = match input.exposed_perimeter_m {
        Some(perimeter_m) => {
            require_finite("exposed_perimeter_m", perimeter_m)?;
            require_positive("exposed_perimeter_m", perimeter_m)?;
            perimeter_m
        }
        None => {
            if input.members.len() != 1 {
                return Err(
                    FoundationWallGroundError::SingletonFallbackRequiresSingleWall {
                        count: input.members.len(),
                    },
                );
            }
            input.members[0].area_m2 / input.burial_depth_m
        }
    };

    let mut members = Vec::with_capacity(input.members.len());
    let mut area_sum = 0.0;
    let mut area_over_r_sum = 0.0;
    let mut h_ss_group = 0.0;
    for (spec, &member_burial_depth_m) in input.members.iter().zip(input.member_burial_depths_m) {
        let steady_state = iso13370_foundation_wall_steady_state(
            spec,
            member_burial_depth_m,
            input.soil_conductivity_w_m_k,
        )?;
        area_sum += spec.area_m2;
        area_over_r_sum += spec.area_m2 / spec.r_wall_m2_k_w;
        h_ss_group += steady_state.h_ss_w_per_k;
        members.push(FoundationWallMemberThermal {
            steady_state,
            h_pe_w_per_k: 0.0,
        });
    }

    let r_wall_group = area_sum / area_over_r_sum;
    let d_w_group = input.soil_conductivity_w_m_k
        * (ISO13370_R_SI_WALL_M2_K_W + r_wall_group + ISO13370_R_SE_M2_K_W);
    let delta = (input.soil_diffusivity_m2_per_day * ISO13370_ANNUAL_PERIOD_DAYS / PI).sqrt();
    let h_pe_group = 0.37
        * exposed_perimeter_m
        * input.soil_conductivity_w_m_k
        * 2.0
        * (1.0 - libm::exp(-input.burial_depth_m / delta))
        * libm::log(delta / d_w_group + 1.0);
    if !h_pe_group.is_finite() || h_pe_group <= 0.0 {
        return Err(FoundationWallGroundError::NonPositivePeriodicConductance {
            h_pe_w_per_k: h_pe_group,
        });
    }
    if h_pe_group > h_ss_group {
        return Err(FoundationWallGroundError::PeriodicExceedsSteadyState {
            h_pe_w_per_k: h_pe_group,
            h_ss_w_per_k: h_ss_group,
        });
    }
    let effective_ground_depth_m = -delta * libm::log(h_pe_group / h_ss_group);
    if !effective_ground_depth_m.is_finite() {
        return Err(FoundationWallGroundError::NonFiniteEffectiveGroundDepth {
            effective_ground_depth_m,
        });
    }
    for member in &mut members {
        member.h_pe_w_per_k = h_pe_group * member.steady_state.h_ss_w_per_k / h_ss_group;
    }

    Ok(FoundationWallGroupThermal {
        h_pe_group_w_per_k: h_pe_group,
        h_ss_group_w_per_k: h_ss_group,
        d_w_group_m: d_w_group,
        effective_ground_depth_m,
        members,
    })
}

// ---------------------------------------------------------------------------
// ASHRAE 90.1-2022 Table A6.3.1-1 slab F-factor API
// ---------------------------------------------------------------------------

/// Whether a slab-on-grade floor carries heating elements.
///
/// ASHRAE 90.1 defines a *heated* slab as one with heating elements within or
/// beneath the slab; it is not a conditioned basement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlabHeating {
    /// Slab without heating elements.
    Unheated,
    /// Radiant slab with heating elements within or beneath it.
    Heated,
}

/// Slab-on-grade insulation configuration for [`f2_ashrae_90_1`].
///
/// Widths and depths are the tabulated ASHRAE 90.1 configurations
/// (12/24/36/48 in.). R-values are SI `[m^2*K/W]`; the tabulated R bounds differ
/// by configuration and interpolation never extrapolates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SlabInsulationConfiguration {
    /// No perimeter or under-slab insulation.
    Uninsulated,
    /// Horizontal perimeter insulation extending `width_m` inward.
    Horizontal {
        /// Insulation width `[m]`; one of 12/24/36/48 in.
        width_m: f64,
        /// Rated insulation resistance [m^2*K/W].
        r_m2_k_w: f64,
    },
    /// Vertical perimeter insulation extending `depth_m` downward.
    Vertical {
        /// Insulation depth `[m]`; one of 12/24/36/48 in.
        depth_m: f64,
        /// Rated insulation resistance [m^2*K/W].
        r_m2_k_w: f64,
    },
    /// Continuous insulation around the perimeter and under the whole slab.
    FullyInsulated {
        /// Rated insulation resistance [m^2*K/W].
        r_m2_k_w: f64,
    },
    /// Under-slab insulation spanning the entire slab without perimeter
    /// insulation. ASHRAE 90.1 Table A6.3.1-1 does not tabulate this
    /// configuration, so [`f2_ashrae_90_1`] rejects it rather than substituting
    /// a neighbouring row.
    UnderSlabOnly {
        /// Rated insulation resistance [m^2*K/W].
        r_m2_k_w: f64,
    },
}

/// Failure to evaluate an ASHRAE 90.1 slab F-factor.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum SlabF2Error {
    /// The rated R-value was not finite.
    #[error("rated R-value must be finite, got {r_m2_k_w} m^2*K/W")]
    NonFiniteRValue {
        /// The non-finite R-value.
        r_m2_k_w: f64,
    },
    /// The rated R-value was negative.
    #[error("rated R-value must be non-negative, got {r_m2_k_w} m^2*K/W")]
    NegativeRValue {
        /// The negative R-value.
        r_m2_k_w: f64,
    },
    /// The rated R-value fell outside the tabulated bounds for the
    /// configuration.
    #[error(
        "rated R-value {r_m2_k_w} m^2*K/W is outside the tabulated range \
         [{min_m2_k_w}, {max_m2_k_w}] m^2*K/W"
    )]
    RValueOutOfRange {
        /// The out-of-range R-value.
        r_m2_k_w: f64,
        /// Tabulated lower bound [m^2*K/W].
        min_m2_k_w: f64,
        /// Tabulated upper bound [m^2*K/W].
        max_m2_k_w: f64,
    },
    /// The horizontal insulation width was not a tabulated value.
    #[error("horizontal insulation width {width_m} m is not one of 12/24/36/48 in.")]
    UnsupportedWidth {
        /// The unsupported width `[m]`.
        width_m: f64,
    },
    /// The vertical insulation depth was not a tabulated value.
    #[error("vertical insulation depth {depth_m} m is not one of 12/24/36/48 in.")]
    UnsupportedDepth {
        /// The unsupported depth `[m]`.
        depth_m: f64,
    },
    /// The configuration has no ASHRAE 90.1 Table A6.3.1-1 row.
    #[error("the insulation configuration is not populated in ASHRAE 90.1 Table A6.3.1-1")]
    UnpopulatedConfiguration,
}

/// ASHRAE 90.1 Table A6.3.1-1 slab-on-grade F-factor [W/(m*K)].
///
/// Returns the perimeter heat-loss factor for the requested insulation
/// configuration and slab heating state, converting the tabulated
/// `Btu/(h*ft*F)` value to SI. R-values are linearly interpolated between the
/// tabulated columns; values outside the tabulated range, unsupported widths or
/// depths, and unpopulated configurations return a typed [`SlabF2Error`] rather
/// than extrapolating.
///
/// # Errors
///
/// Returns [`SlabF2Error`] for non-finite or negative R-values, R-values
/// outside the configuration's tabulated bounds, widths or depths that are not
/// one of 12/24/36/48 in., and the unpopulated [`SlabInsulationConfiguration::UnderSlabOnly`]
/// configuration.
pub fn f2_ashrae_90_1(
    config: SlabInsulationConfiguration,
    heating: SlabHeating,
) -> Result<f64, SlabF2Error> {
    let r_si = match config {
        SlabInsulationConfiguration::Uninsulated => 0.0,
        SlabInsulationConfiguration::Horizontal { r_m2_k_w, .. }
        | SlabInsulationConfiguration::Vertical { r_m2_k_w, .. }
        | SlabInsulationConfiguration::FullyInsulated { r_m2_k_w }
        | SlabInsulationConfiguration::UnderSlabOnly { r_m2_k_w } => r_m2_k_w,
    };
    if !r_si.is_finite() {
        return Err(SlabF2Error::NonFiniteRValue { r_m2_k_w: r_si });
    }
    if r_si < 0.0 {
        return Err(SlabF2Error::NegativeRValue { r_m2_k_w: r_si });
    }

    let row = match config {
        SlabInsulationConfiguration::Uninsulated => &ASHRAE_UNINSULATED_ROW,
        SlabInsulationConfiguration::Horizontal { width_m, .. } => {
            let index =
                slab_extent_index(width_m).ok_or(SlabF2Error::UnsupportedWidth { width_m })?;
            &ASHRAE_HORIZONTAL_ROWS[index]
        }
        SlabInsulationConfiguration::Vertical { depth_m, .. } => {
            let index =
                slab_extent_index(depth_m).ok_or(SlabF2Error::UnsupportedDepth { depth_m })?;
            &ASHRAE_VERTICAL_ROWS[index]
        }
        SlabInsulationConfiguration::FullyInsulated { .. } => &ASHRAE_FULLY_INSULATED_ROW,
        SlabInsulationConfiguration::UnderSlabOnly { .. } => {
            return Err(SlabF2Error::UnpopulatedConfiguration);
        }
    };

    let f_ip = interpolate_slab_f(row, r_si / R_IP_TO_SI_M2_K_W, heating)?;
    Ok(crate::units::conductivity_btu_h_ft_f_to_w_m_k(f_ip))
}

/// One ASHRAE 90.1 Table A6.3.1-1 row: tabulated R-values [h*ft^2*F/Btu] and
/// the matching unheated and heated F-factors [Btu/(h*ft*F)].
struct AshraeSlabFRow {
    r_ip: &'static [f64],
    unheated_ip: &'static [f64],
    heated_ip: &'static [f64],
}

/// ASHRAE 90.1 Table A6.3.1-1 uninsulated slab row.
const ASHRAE_UNINSULATED_ROW: AshraeSlabFRow = AshraeSlabFRow {
    r_ip: &[0.0],
    unheated_ip: &[0.73],
    heated_ip: &[1.35],
};

/// Horizontal perimeter insulation rows, in 12/24/36/48 in. order.
const ASHRAE_HORIZONTAL_ROWS: [AshraeSlabFRow; 4] = [
    AshraeSlabFRow {
        r_ip: &[0.0, 5.0, 7.5, 10.0, 15.0],
        unheated_ip: &[0.73, 0.72, 0.71, 0.71, 0.71],
        heated_ip: &[1.35, 1.31, 1.31, 1.30, 1.30],
    },
    AshraeSlabFRow {
        r_ip: &[0.0, 5.0, 7.5, 10.0, 15.0],
        unheated_ip: &[0.73, 0.70, 0.70, 0.70, 0.69],
        heated_ip: &[1.35, 1.28, 1.27, 1.26, 1.25],
    },
    AshraeSlabFRow {
        r_ip: &[0.0, 5.0, 7.5, 10.0, 15.0],
        unheated_ip: &[0.73, 0.68, 0.67, 0.66, 0.66],
        heated_ip: &[1.35, 1.24, 1.21, 1.20, 1.18],
    },
    AshraeSlabFRow {
        r_ip: &[0.0, 5.0, 7.5, 10.0, 15.0],
        unheated_ip: &[0.73, 0.67, 0.65, 0.64, 0.63],
        heated_ip: &[1.35, 1.20, 1.17, 1.13, 1.11],
    },
];

/// Vertical perimeter insulation rows, in 12/24/36/48 in. order.
const ASHRAE_VERTICAL_ROWS: [AshraeSlabFRow; 4] = [
    AshraeSlabFRow {
        r_ip: &[0.0, 5.0, 7.5, 10.0, 15.0, 20.0, 25.0, 30.0],
        unheated_ip: &[0.73, 0.61, 0.60, 0.58, 0.57, 0.567, 0.565, 0.564],
        heated_ip: &[1.35, 1.06, 1.02, 1.00, 0.98, 0.968, 0.964, 0.961],
    },
    AshraeSlabFRow {
        r_ip: &[0.0, 5.0, 7.5, 10.0, 15.0, 20.0, 25.0, 30.0],
        unheated_ip: &[0.73, 0.58, 0.56, 0.54, 0.52, 0.510, 0.505, 0.502],
        heated_ip: &[1.35, 0.99, 0.95, 0.90, 0.86, 0.843, 0.832, 0.827],
    },
    AshraeSlabFRow {
        r_ip: &[0.0, 5.0, 7.5, 10.0, 15.0, 20.0, 25.0, 30.0],
        unheated_ip: &[0.73, 0.56, 0.53, 0.51, 0.48, 0.472, 0.464, 0.460],
        heated_ip: &[1.35, 0.95, 0.89, 0.84, 0.79, 0.762, 0.747, 0.740],
    },
    AshraeSlabFRow {
        r_ip: &[0.0, 5.0, 7.5, 10.0, 15.0, 20.0, 25.0, 30.0],
        unheated_ip: &[0.73, 0.54, 0.51, 0.48, 0.45, 0.434, 0.424, 0.419],
        heated_ip: &[1.35, 0.91, 0.85, 0.78, 0.72, 0.688, 0.671, 0.659],
    },
];

/// ASHRAE 90.1 Table A6.3.1-1 fully insulated slab row.
const ASHRAE_FULLY_INSULATED_ROW: AshraeSlabFRow = AshraeSlabFRow {
    r_ip: &[
        0.0, 5.0, 7.5, 10.0, 15.0, 20.0, 25.0, 30.0, 35.0, 40.0, 45.0, 50.0, 55.0,
    ],
    unheated_ip: &[
        0.73, 0.46, 0.41, 0.36, 0.30, 0.261, 0.233, 0.213, 0.198, 0.186, 0.176, 0.168, 0.161,
    ],
    heated_ip: &[
        1.35, 0.74, 0.64, 0.55, 0.44, 0.373, 0.326, 0.296, 0.273, 0.255, 0.239, 0.227, 0.217,
    ],
};

/// Match a tabulated 12/24/36/48 in. insulation extent to its row index.
fn slab_extent_index(extent_m: f64) -> Option<usize> {
    const EXTENT_TOLERANCE_M: f64 = 1e-6;
    [12.0, 24.0, 36.0, 48.0].iter().position(|&inches| {
        (extent_m - crate::units::length_in_to_m(inches)).abs() <= EXTENT_TOLERANCE_M
    })
}

/// Linearly interpolate a tabulated F-factor row at an IP R-value.
fn interpolate_slab_f(
    row: &AshraeSlabFRow,
    r_ip: f64,
    heating: SlabHeating,
) -> Result<f64, SlabF2Error> {
    let values = match heating {
        SlabHeating::Unheated => row.unheated_ip,
        SlabHeating::Heated => row.heated_ip,
    };
    debug_assert_eq!(row.r_ip.len(), values.len());
    let first = row.r_ip[0];
    let last = row.r_ip[row.r_ip.len() - 1];
    const R_TOLERANCE_IP: f64 = 1e-9;
    if r_ip < first - R_TOLERANCE_IP || r_ip > last + R_TOLERANCE_IP {
        return Err(SlabF2Error::RValueOutOfRange {
            r_m2_k_w: r_ip * R_IP_TO_SI_M2_K_W,
            min_m2_k_w: first * R_IP_TO_SI_M2_K_W,
            max_m2_k_w: last * R_IP_TO_SI_M2_K_W,
        });
    }
    let r_ip = r_ip.clamp(first, last);
    for window in 1..row.r_ip.len() {
        let lower = window - 1;
        if r_ip <= row.r_ip[window] {
            let span = row.r_ip[window] - row.r_ip[lower];
            let fraction = if span > 0.0 {
                (r_ip - row.r_ip[lower]) / span
            } else {
                0.0
            };
            return Ok(values[lower] + fraction * (values[window] - values[lower]));
        }
    }
    Ok(values[values.len() - 1])
}

// ---------------------------------------------------------------------------
// Source temperature model for heat pump equipment
// ---------------------------------------------------------------------------

/// How equipment determines its source-side heat exchange temperature.
///
/// For air-source equipment (ASHP, MSHP), this is outdoor air dry-bulb temperature.
/// For ground-source equipment (GSHP), this is entering water/ground temperature
/// computed from the Kusuda-Achenbach model, a constant, or a transient borehole
/// heat exchanger model via g-function convolution.
///
/// EnergyPlus supports `Coil:Cooling:WaterToAirHeatPump:EquationFit` and
/// `Coil:Heating:WaterToAirHeatPump:EquationFit` objects that use entering water
/// temperature as the source-side variable in place of outdoor air temperature.
#[derive(Clone, Debug)]
pub enum SourceTemperature {
    /// Use outdoor air dry-bulb temperature (standard air-source behavior).
    OutdoorAir,
    /// Use a constant entering water/ground temperature [°C].
    Constant(f64),
    /// Use ground temperature at specified depth via the Kusuda-Achenbach model.
    ///
    /// # References
    /// - EnergyPlus ERM 26.1 — Undisturbed Ground Temperature Model: Kusuda-Achenbach
    /// - Kusuda & Achenbach (1965), ASHRAE Trans. 71(1):61-74
    KusudaAchenbach {
        /// Borehole depth below ground surface (m).
        borehole_depth_m: f64,
        /// Soil thermal diffusivity [m²/day]. Use
        /// [`DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY`] if unknown.
        soil_diffusivity_m2_per_day: f64,
    },
    /// Transient borehole heat exchanger model using g-function convolution.
    ///
    /// Computes time-varying entering water temperature from far-field ground
    /// temperature (Kusuda-Achenbach), past heat extraction/rejection history,
    /// and borehole thermal resistance. See [`BoreholeGFunctionModel`] for the
    /// physics.
    ///
    /// # References
    /// - Eskilson, P. (1987). *Thermal Analysis of Heat Extraction Boreholes.*
    ///   PhD Thesis, Lund University.
    /// - EnergyPlus Engineering Reference: `GroundHeatExchanger:Vertical`
    BoreholeGFunction {
        /// Borehole model instance. `GshpHeater` and `GshpCooler` each
        /// construct their own, so the two thermal histories stay independent
        /// even when both serve the same borehole loop, and neither is
        /// checkpointed: a restored simulation resumes at the undisturbed
        /// far-field temperature. The [`Arc`] carries the enum's `Clone`
        /// derive (`BoreholeGFunctionModel` is not `Clone`), so a cloned
        /// `SourceTemperature` shares one history instead of forking it.
        model: Arc<BoreholeGFunctionModel>,
    },
}

impl SourceTemperature {
    /// Compute the source-side temperature [°C] from the environment state.
    #[must_use]
    pub fn compute(&self, env: &EnvironmentState) -> f64 {
        match self {
            Self::OutdoorAir => env.weather.outdoor_temp_c,
            Self::Constant(t) => *t,
            Self::KusudaAchenbach {
                borehole_depth_m,
                soil_diffusivity_m2_per_day,
            } => kusuda_achenbach_temp(
                *borehole_depth_m,
                env.weather.day_of_year,
                env.weather.ground_t_mean_c,
                env.weather.ground_t_amplitude_c,
                env.weather.ground_phase_day,
                *soil_diffusivity_m2_per_day,
            ),
            Self::BoreholeGFunction { model } => model.compute_entering_water_temp(env),
        }
    }

    /// Record the heat injection/extraction rate for the current timestep.
    ///
    /// # Sign convention (Eskilson 1987)
    ///
    /// Positive `heat_rate_w` = heat injected INTO the ground (cooling mode:
    /// the condenser rejects heat, warming the ground). Negative = heat
    /// extracted FROM the ground (heating mode: the evaporator removes energy,
    /// cooling the ground).
    ///
    /// Call this **after** computing equipment performance for the current
    /// step, so that this heat rate feeds into the convolution for *future*
    /// timesteps. The current step's `compute` result is unaffected.
    ///
    /// This is a no-op for [`SourceTemperature::OutdoorAir`], [`SourceTemperature::Constant`],
    /// and [`SourceTemperature::KusudaAchenbach`] variants.
    ///
    /// # Parameters
    ///
    /// * `heat_rate_w` -- Net thermal power exchanged with the ground (W),
    ///   positive for injection (cooling), negative for extraction (heating).
    /// * `dt_s` -- Duration of the timestep (s).
    pub fn record_source_heat_rate(&self, heat_rate_w: f64, dt_s: f64) {
        if let Self::BoreholeGFunction { model } = self {
            model.record_heat_rate(heat_rate_w, dt_s);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kusuda_at_surface_matches_sinusoidal() {
        // At depth=0, the model reduces to T_mean - T_amp * cos(2π(t-θ)/τ)
        let t_mean = 12.0;
        let t_amp = 10.0;
        let phase = 35.0;

        // At t=phase (day of minimum), cos(0) = 1 → T = T_mean - T_amp = 2°C
        let t_min = kusuda_achenbach_temp(0.0, phase, t_mean, t_amp, phase, 0.05);
        assert!(
            (t_min - 2.0).abs() < 0.1,
            "surface temp at minimum day should be ~2°C, got {t_min}"
        );

        // At t=phase+182.5 (day of maximum), cos(π) = -1 → T = T_mean + T_amp = 22°C
        let t_max = kusuda_achenbach_temp(0.0, phase + 182.5, t_mean, t_amp, phase, 0.05);
        assert!(
            (t_max - 22.0).abs() < 0.1,
            "surface temp at maximum day should be ~22°C, got {t_max}"
        );
    }

    #[test]
    fn kusuda_at_depth_attenuates_amplitude() {
        let t_mean = 12.0;
        let t_amp = 10.0;
        let phase = 35.0;
        let alpha = 0.05;

        // At 3m depth, amplitude should be significantly attenuated
        let t_3m_min = kusuda_achenbach_temp(3.0, phase, t_mean, t_amp, phase, alpha);
        let t_3m_max = kusuda_achenbach_temp(3.0, phase + 182.5, t_mean, t_amp, phase, alpha);
        let amplitude_3m = (t_3m_max - t_3m_min) / 2.0;

        assert!(
            amplitude_3m < 2.0,
            "amplitude at 3m should be <2°C (highly damped), got {amplitude_3m}"
        );
        assert!(
            amplitude_3m > 0.0,
            "amplitude at 3m should still be positive"
        );
    }

    #[test]
    fn kusuda_deep_approaches_annual_mean() {
        let t_mean = 12.0;
        let t_amp = 10.0;

        // At 10m depth, temperature should be very close to annual mean
        let t_deep = kusuda_achenbach_temp(10.0, 180.0, t_mean, t_amp, 35.0, 0.05);
        assert!(
            (t_deep - t_mean).abs() < 1.0,
            "deep ground temp should be ~{t_mean}°C ±1, got {t_deep}"
        );
    }

    #[test]
    fn slab_perimeter_loss_positive_when_indoor_warmer() {
        let q = slab_perimeter_loss_w(40.0, 1.17, 20.0, 5.0);
        assert!(q > 0.0, "heat loss should be positive when indoor > ground");
        // Expected: 1.17 × 40 × 15 = 702 W
        assert!((q - 702.0).abs() < 1.0, "expected ~702 W, got {q}");
    }

    #[test]
    fn insulated_slab_loses_less_than_uninsulated() {
        let q_uninsulated = slab_perimeter_loss_w(40.0, f2_coefficient(0.0, false), 20.0, 5.0);
        let q_r5 = slab_perimeter_loss_w(40.0, f2_coefficient(0.88, false), 20.0, 5.0);
        let q_r10 = slab_perimeter_loss_w(40.0, f2_coefficient(1.76, false), 20.0, 5.0);

        assert!(q_uninsulated > q_r5, "R-5 should reduce loss");
        assert!(q_r5 > q_r10, "R-10 should reduce further");
    }

    #[test]
    fn foundation_wall_loss_proportional_to_area() {
        let q1 = foundation_wall_loss_w(10.0, 2.0, 20.0, 8.0);
        let q2 = foundation_wall_loss_w(20.0, 2.0, 20.0, 8.0);
        assert!(
            (q2 - 2.0 * q1).abs() < 0.01,
            "doubling area should double loss"
        );
    }

    #[test]
    fn foundation_wall_zero_r_returns_zero() {
        let q = foundation_wall_loss_w(10.0, 0.0, 20.0, 8.0);
        assert_eq!(
            q, 0.0,
            "zero R-value should return zero loss (not infinite)"
        );
    }

    #[test]
    fn kusuda_invalid_diffusivity_returns_mean() {
        let t = kusuda_achenbach_temp(1.0, 100.0, 12.0, 10.0, 35.0, 0.0);
        assert_eq!(t, 12.0, "zero diffusivity should return annual mean");
    }

    /// Regression test: verifies the Definition-of-Done
    /// numerical example (140 m² slab, P=50 m, uninsulated unheated F2≈1.263, ΔT=15°C → ~947 W).
    ///
    /// This test exercises slab_perimeter_loss_w and f2_coefficient in isolation.
    /// It will keep passing regardless of whether those functions are wired into
    /// the solver — use it to confirm the physics is correct, not that the
    /// integration is done.
    #[test]
    fn slab_140m2_p50_uninsulated_15k_delta_approx_947w() {
        let perimeter_m = 50.0;
        let f2 = f2_coefficient(0.0, false); // uninsulated unheated → 1.263 W/(m·K)
        let t_indoor_c = 20.0;
        let t_ground_c = 5.0; // ΔT = 15 K
        let q = slab_perimeter_loss_w(perimeter_m, f2, t_indoor_c, t_ground_c);
        // Expected: 1.263 × 50 × 15 = 947.25 W (~947 W, ±5%)
        let expected = 947.25;
        let tolerance = expected * 0.05;
        assert!(
            (q - expected).abs() <= tolerance,
            "expected {expected} ± {tolerance} W, got {q} W"
        );
    }

    /// Regression test: insulated slab (R-5 perimeter) must
    /// produce strictly lower heat loss than uninsulated at the same ΔT.
    #[test]
    fn r5_perimeter_slab_lower_loss_than_uninsulated() {
        let perimeter_m = 50.0;
        let delta_t = 15.0;
        let t_indoor = 20.0;
        let t_ground = t_indoor - delta_t;
        let q_unins =
            slab_perimeter_loss_w(perimeter_m, f2_coefficient(0.0, false), t_indoor, t_ground);
        let q_r5 =
            slab_perimeter_loss_w(perimeter_m, f2_coefficient(0.88, false), t_indoor, t_ground);
        assert!(
            q_r5 < q_unins,
            "R-5 perimeter insulation should reduce loss: unins={q_unins} W, R-5={q_r5} W"
        );
    }

    /// The retained legacy `f2_coefficient` delegates to the 24 in. vertical
    /// ASHRAE 90.1-2022 row: R-0 -> 1.263436, R-5 -> 1.003826 and R-10 ->
    /// 0.934597 W/(m*K), with the legacy R-value bands selecting the anchors.
    #[test]
    fn f2_coefficient_delegates_to_the_24_in_vertical_row() {
        for (r_m2_k_w, expected) in [
            (0.0, 1.263_436_306_18),
            (0.88, 1.003_826_106_28),
            (1.76, 0.934_596_719_64),
        ] {
            let got = f2_coefficient(r_m2_k_w, false);
            assert!(
                (got - expected).abs() < 1e-9,
                "R={r_m2_k_w} m^2*K/W: got {got}, expected {expected}"
            );
        }
        // The heated column stays above the unheated one on the same row.
        assert!(f2_coefficient(0.0, true) > f2_coefficient(0.0, false));
    }
}
