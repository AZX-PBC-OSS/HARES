//! Compact two-dimensional finite-volume ground domain with Peaceman-Rachford
//! ADI time stepping.
//!
//! `GroundDomain2D` models the soil around one connected foundation group in a
//! vertical two-dimensional cross-section, reduced to the characteristic length
//! `L_p = A / P_exposed`. The horizontal coordinate runs from the symmetry
//! plane at `x = 0` through the foundation floor to the far-field boundary at
//! `x = L_p + 40 m`; the vertical coordinate runs downward from exterior grade
//! to the deep-ground boundary at `z = 40 m`. Both the far-field and deep
//! boundaries are adiabatic (`ZeroFlux`), matching the compact Kiva domain
//! reduction.
//!
//! The domain is a cell-centred finite-volume discretisation on a graded mesh
//! with a default 0.2 m minimum cell dimension and growth ratios no larger than
//! the 3.0 Kiva limit. A slab-on-grade domain is rectangular; a basement domain
//! removes the foundation cavity (`x < L_p`, `z < below_grade_depth`) so its
//! floor and below-grade wall are distinct boundary faces.
//!
//! All inputs, state, fluxes, and outputs are SI: metres, kelvin-interval
//! Celsius temperatures, watts, joules, and seconds. Soil moisture, density,
//! and heat capacity are represented through the physical volumetric heat
//! capacity `rho * cp`, defaulting to `soil_conductivity / soil_diffusivity`
//! and optionally overridden for exact EnergyPlus `in.idf` parity attribution.
//!
//! Time stepping uses Peaceman-Rachford ADI:
//!
//! - the x-direction is implicit for the first half step and explicit for the
//!   second;
//! - the z-direction is explicit for the first half step and implicit for the
//!   second;
//! - each implicit sweep is solved with preallocated Thomas tridiagonal
//!   scratch, so a step performs no heap allocation;
//! - the discrete boundary energy transfer is accumulated alongside the step
//!   so callers and verification tests can check storage closure.
//!
//! Exterior grade surfaces use the shared HARES DOE-2 exterior convection
//! correlation with default `Rough` ground roughness, solar absorptance 0.9,
//! thermal emissivity 0.9, and absorbed horizontal solar `0.9 * GHI`. The
//! horizontal grade surface has a unity sky view factor and zero ground view
//! factor, so its longwave exchange is with the supplied sky temperature. The
//! ground surface roughness length defaults to the EnergyPlus
//! `Foundation:Kiva:Settings` value of 0.03 m and the local wind is supplied at
//! the 0.03 m grade centroid height.
//!
//! Foundation insulation is accepted as full under-slab resistance, optional
//! vertical or horizontal edge insulation, and optional basement wall
//! insulation. Combining exterior horizontal edge insulation with partial
//! under-slab horizontal insulation fails closed, matching the existing
//! horizontal edge-insulation contract.
//!
//! The domain supports deterministic weather-history initialisation: an
//! annual-mean deep-ground steady-state baseline followed by four 30-day
//! implicit lead-in steps ending at `start_day`, each driven by block-averaged
//! daily weather and the seasonally estimated indoor boundary temperature.
//! Non-annual histories take an explicitly labelled approximate harmonic
//! fallback.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::constants::STEFAN_BOLTZMANN;
use crate::film_coefficients::{
    SurfaceRoughness, doe2_exterior_convection_and_derivative,
    doe2_exterior_convection_coefficient_with_abs_cos, doe2_mowitt_windward_h,
};
pub use crate::ground::SlabEdgeInsulation;
use crate::ground::kusuda_achenbach_temp;

/// Kiva far-field width beyond the foundation perimeter `[m]`.
pub const KIVA_FAR_FIELD_WIDTH_M: f64 = 40.0;
/// Deep-ground boundary depth below exterior grade `[m]`.
pub const KIVA_DEEP_GROUND_DEPTH_M: f64 = 40.0;
/// Default minimum graded cell dimension `[m]`.
pub const KIVA_DEFAULT_MIN_CELL_SIZE_M: f64 = 0.2;
/// Default x-direction graded-mesh maximum growth ratio.
pub const KIVA_DEFAULT_X_GROWTH_RATIO: f64 = 1.6;
/// Default z-direction graded-mesh maximum growth ratio.
pub const KIVA_DEFAULT_Z_GROWTH_RATIO: f64 = 1.45;
/// Maximum supported graded-mesh growth ratio, matching Kiva's 3.0 limit.
pub const KIVA_MAX_GRID_GROWTH_RATIO: f64 = 3.0;
/// Default exterior grade solar absorptance.
pub const DEFAULT_GRADE_SOLAR_ABSORPTANCE: f64 = 0.9;
/// Default exterior grade thermal emissivity.
pub const DEFAULT_GRADE_THERMAL_EMISSIVITY: f64 = 0.9;
/// Default exterior grade surface roughness length `[m]`.
pub const DEFAULT_GRADE_SURFACE_ROUGHNESS_M: f64 = 0.03;
/// Default grade centroid height at which local wind is evaluated `[m]`.
pub const DEFAULT_GRADE_WIND_HEIGHT_M: f64 = 0.03;
/// OpenStudio-HPXML `BaseMaterial.Soil` soil density `[kg/m^3]` written into
/// ResStock/EnergyPlus `Foundation:Kiva:Settings` inputs, not the EnergyPlus
/// IDD object default (1842 kg/m^3 in the vendored 24.1 IDD).
///
/// OpenStudio-HPXML writes the `BaseMaterial.Soil` defaults (`115 lb/ft^3`,
/// `0.1 Btu/(lb*F)`) into every `Foundation:Kiva:Settings` in the cached
/// ResStock `in.idf` inputs and ignores the HPXML `<Soil><Diffusivity>`.
/// HARES keeps the physical HPXML `k / alpha` capacity as its default; this
/// value exists only for the explicit EnergyPlus-parity capacity mode.
pub const ENERGYPLUS_SOIL_DENSITY_KG_M3: f64 = 1842.3;
/// OpenStudio-HPXML `BaseMaterial.Soil` soil specific heat `[J/(kg*K)]`
/// (the OpenStudio-HPXML `0.1 Btu/(lb*F)` soil default) written into
/// ResStock/EnergyPlus `Foundation:Kiva:Settings` inputs, not the EnergyPlus
/// IDD object default (419 J/(kg*K) in the vendored 24.1 IDD).
pub const ENERGYPLUS_SOIL_SPECIFIC_HEAT_J_KG_K: f64 = 418.7;
/// The pinned OpenStudio-HPXML `BaseMaterial.Soil` soil volumetric heat
/// capacity `[J/(m^3*K)]` written into ResStock/EnergyPlus
/// `Foundation:Kiva:Settings` inputs: `1842.3 * 418.7 = 771,371.01`.
///
/// Not a physical soil property and not the EnergyPlus IDD object default
/// (`1842 * 419 = 771,798`): an OpenStudio-HPXML input default used for
/// explicit EnergyPlus-parity attribution. The product and the decimal literal
/// `771_371.01` have the same binary64 representation.
pub const ENERGYPLUS_SOIL_VOLUMETRIC_HEAT_CAPACITY_J_M3_K: f64 =
    ENERGYPLUS_SOIL_DENSITY_KG_M3 * ENERGYPLUS_SOIL_SPECIFIC_HEAT_J_KG_K;
/// Maximum persistent state-plus-scratch footprint per domain `[bytes]`.
pub const KIVA_MAX_DOMAIN_MEMORY_BYTES: usize = 8 * 1024;

const SECONDS_PER_DAY: f64 = 86_400.0;
const CELSIUS_TO_KELVIN: f64 = 273.15;
const ACCELERATED_INITIALIZATION_STEPS: u8 = 4;
const ACCELERATED_INITIALIZATION_DAYS: f64 = 30.0;
const INITIALIZATION_LEAD_DAYS: f64 = 120.0;
// EnergyPlus HeatBalanceKivaManager.cc:304-315 blends the heating and cooling
// indoor setpoints between these outdoor dry-bulb thresholds.
const SEASONAL_HEATING_BALANCE_OUTDOOR_C: f64 = 10.0;
const SEASONAL_COOLING_BALANCE_OUTDOOR_C: f64 = 15.0;
// HPXML's default 70 F / 75 F thermostat deadband (5 F), used to recover both
// seasonal setpoints when only one conditioned indoor temperature is known.
const SEASONAL_SETPOINT_BAND_C: f64 = 5.0 * 5.0 / 9.0;
// Damped Newton on the exterior-grade linearisation: the nonlinearity is only
// the ten grade-surface cells whose TARP natural-convection branch switches at
// the cell-to-air crossing. Each outer iteration solves the banded Cholesky
// Newton system with the analytic convection and radiation derivatives,
// falling back to the Picard derivative where the TARP derivative is singular
// or exceeds half the boundary conductance, and halving the relaxation factor
// when the residual stalls.
//
// The TARP/DOE-2 cusp can trap that baseline damping in two ways: a monotone
// folded-slope crawl that the stale rule misreads and dampens to `1/64`, and a
// sign-alternating Picard oscillation whose slowly decaying envelope keeps the
// stale rule from ever firing. A convergence failure therefore retries once
// from the untouched starting iterate with a direction-aware damping policy:
// over-relaxation capped at `4.0` through monotone same-sign progress, a
// midpoint-safe pullback on sign flips, and a windowed stagnation guard.
const SOLVER_TEMPERATURE_TOLERANCE_K: f64 = 1.0e-9;
const SOLVER_MAX_OUTER_ITERATIONS: usize = 500;
const SOLVER_MIN_OMEGA: f64 = 1.0 / 64.0;
const SOLVER_STALE_ITERATIONS: usize = 3;
const SOLVER_MAX_RESCUE_OMEGA: f64 = 4.0;
const SOLVER_MAX_RESCUE_STEP_K: f64 = 0.02;
const SOLVER_RESCUE_WINDOW: usize = 8;
const SOLVER_RESCUE_PROGRESS_FACTOR: f64 = 0.8;

/// Which damping policy an outer-iteration pass applies. `Baseline` is the
/// primary pass and runs unchanged; `DirectionAwareRescue` runs once from the
/// untouched starting iterate after a baseline non-convergence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DampingPolicy {
    Baseline,
    DirectionAwareRescue,
}

/// Exterior grade surface properties.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GradeProperties {
    /// Short-wave solar absorptance in `[0, 1]`.
    pub solar_absorptance: f64,
    /// Long-wave thermal emissivity in `[0, 1]`.
    pub thermal_emissivity: f64,
    /// Ground surface roughness length `[m]`.
    pub surface_roughness_m: f64,
}

impl Default for GradeProperties {
    fn default() -> Self {
        Self {
            solar_absorptance: DEFAULT_GRADE_SOLAR_ABSORPTANCE,
            thermal_emissivity: DEFAULT_GRADE_THERMAL_EMISSIVITY,
            surface_roughness_m: DEFAULT_GRADE_SURFACE_ROUGHNESS_M,
        }
    }
}

impl GradeProperties {
    /// Map the EnergyPlus ground surface roughness length to the HARES
    /// ASHRAE-2005 DOE-2 roughness class.
    #[must_use]
    pub fn roughness_class(&self) -> SurfaceRoughness {
        roughness_class_for_length(self.surface_roughness_m)
    }
}

fn roughness_class_for_length(length_m: f64) -> SurfaceRoughness {
    if length_m <= 0.0005 {
        SurfaceRoughness::VerySmooth
    } else if length_m <= 0.002 {
        SurfaceRoughness::Smooth
    } else if length_m <= 0.003 {
        SurfaceRoughness::MediumSmooth
    } else if length_m <= 0.012 {
        SurfaceRoughness::MediumRough
    } else if length_m <= 0.03 {
        SurfaceRoughness::Rough
    } else {
        SurfaceRoughness::VeryRough
    }
}

/// Foundation insulation configuration at the soil boundary.
///
/// Resistances are rated `m^2*K/W`; extents are metres. Supplying both an
/// exterior horizontal edge layer and a partial under-slab horizontal layer is
/// rejected because the reduced 2D kernel does not define the combined form.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct FoundationInsulation {
    /// Continuous insulation under the whole floor slab `[m^2*K/W]`.
    pub whole_slab_r_m2_k_w: f64,
    /// Vertical edge insulation extending downward from the slab perimeter.
    pub vertical_edge_insulation: Option<SlabEdgeInsulation>,
    /// Exterior horizontal edge insulation extending outward from the perimeter.
    pub horizontal_edge_insulation: Option<SlabEdgeInsulation>,
    /// Horizontal under-slab edge insulation extending inward from the
    /// perimeter.
    pub under_slab_horizontal_insulation: Option<SlabEdgeInsulation>,
    /// Below-grade basement wall insulation `[m^2*K/W]`.
    pub basement_wall_r_m2_k_w: f64,
}

/// Graded-mesh settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeshConfig {
    /// Minimum cell dimension `[m]`.
    pub minimum_cell_size_m: f64,
    /// Maximum growth ratio between consecutive x cells.
    pub x_growth_ratio: f64,
    /// Maximum growth ratio between consecutive z cells.
    pub z_growth_ratio: f64,
}

impl Default for MeshConfig {
    fn default() -> Self {
        Self {
            minimum_cell_size_m: KIVA_DEFAULT_MIN_CELL_SIZE_M,
            x_growth_ratio: KIVA_DEFAULT_X_GROWTH_RATIO,
            z_growth_ratio: KIVA_DEFAULT_Z_GROWTH_RATIO,
        }
    }
}

/// Validated inputs for constructing a [`GroundDomain2D`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GroundDomain2DConfig {
    /// Foundation floor area `[m^2]`.
    pub area_m2: f64,
    /// Exposed perimeter of the connected foundation group `[m]`.
    pub exposed_perimeter_m: f64,
    /// Below-grade wall depth below exterior grade `[m]`; zero for a
    /// slab-on-grade foundation.
    pub below_grade_depth_m: f64,
    /// Soil thermal conductivity `[W/(m*K)]`.
    pub soil_conductivity_w_m_k: f64,
    /// Soil thermal diffusivity `[m^2/day]`.
    pub soil_diffusivity_m2_per_day: f64,
    /// Optional soil volumetric heat capacity override `[J/(m^3*K)]`; when
    /// absent the physical value `k / alpha` is used.
    pub soil_volumetric_heat_capacity_j_m3_k: Option<f64>,
    /// Foundation boundary insulation.
    pub insulation: FoundationInsulation,
    /// Exterior grade surface properties.
    pub grade: GradeProperties,
    /// Graded-mesh settings.
    pub mesh: MeshConfig,
    /// Uniform initial soil temperature `[deg C]`.
    pub initial_temperature_c: f64,
}

impl GroundDomain2DConfig {
    /// Build a default-insulated, default-grade configuration.
    #[must_use]
    pub fn new(
        area_m2: f64,
        exposed_perimeter_m: f64,
        below_grade_depth_m: f64,
        soil_conductivity_w_m_k: f64,
        soil_diffusivity_m2_per_day: f64,
        initial_temperature_c: f64,
    ) -> Self {
        Self {
            area_m2,
            exposed_perimeter_m,
            below_grade_depth_m,
            soil_conductivity_w_m_k,
            soil_diffusivity_m2_per_day,
            soil_volumetric_heat_capacity_j_m3_k: None,
            insulation: FoundationInsulation::default(),
            grade: GradeProperties::default(),
            mesh: MeshConfig::default(),
            initial_temperature_c,
        }
    }
}

/// One daily sample of the weather history used for accelerated soil
/// initialisation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DailyWeather {
    /// Daily mean outdoor dry-bulb temperature `[deg C]`.
    pub outdoor_air_temp_c: f64,
    /// Daily effective sky temperature `[deg C]`.
    pub sky_temp_c: f64,
    /// Local wind speed at the 0.03 m grade centroid height `[m/s]`.
    pub local_wind_speed_m_s: f64,
}

/// Daily weather history for annual soil initialisation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WeatherHistory<'a> {
    /// Consecutive daily samples covering one year.
    pub days: &'a [DailyWeather],
}

impl WeatherHistory<'_> {
    /// Number of daily samples in the history.
    #[must_use]
    pub fn day_count(&self) -> usize {
        self.days.len()
    }

    /// Whether the history covers one annual cycle (365 or 366 days).
    #[must_use]
    pub fn is_annual(&self) -> bool {
        matches!(self.days.len(), 365 | 366)
    }
}

/// Options for the weather-history initialisation sequence.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WeatherHistoryInitialization {
    /// Simulation start day of year in `[1, day_count]`.
    pub start_day_of_year: f64,
    /// Foundation interior boundary temperature during initialisation `[deg C]`.
    pub indoor_temperature_c: f64,
    /// Indoor-air-to-soil-face resistance for the floor face during
    /// initialisation `[m^2*K/W]`.
    pub floor_surface_resistance_m2_k_w: f64,
    /// Indoor-air-to-soil-face resistance for the wall face during
    /// initialisation `[m^2*K/W]`.
    pub wall_surface_resistance_m2_k_w: f64,
}

/// Annual harmonic parameters for the explicitly approximate fallback.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HarmonicWeather {
    /// Annual mean ground temperature `[deg C]`.
    pub mean_ground_temp_c: f64,
    /// Surface temperature amplitude `[deg C]`.
    pub amplitude_c: f64,
    /// Day of year with minimum surface temperature.
    pub phase_day: f64,
    /// Day of year at which the profile is evaluated.
    pub day_of_year: f64,
}

/// Typed label describing how a domain was initialised.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitializationMode {
    /// Full annual weather-history warm-up.
    WeatherHistory,
    /// Explicitly approximate analytic harmonic profile for non-annual
    /// weather histories.
    ApproximateHarmonic,
}

/// Report returned by a domain initialisation call.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InitializationReport {
    /// Initialisation mode that produced the state.
    pub mode: InitializationMode,
    /// Day of year of a single-day steady-state baseline, when applicable.
    /// `None` for the annual-mean weather-history baseline.
    pub steady_state_day_of_year: Option<f64>,
    /// Number of accelerated implicit lead-in steps after the steady baseline.
    pub accelerated_steps: u8,
    /// Total nonlinear outer iterations across all initialization solves,
    /// including both the baseline and any direction-aware rescue pass run
    /// after a solve failed to converge within the baseline iteration limit.
    /// Zero for the approximate harmonic fallback.
    pub outer_iterations: usize,
}

/// Boundary condition at a foundation soil face.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FoundationFaceBoundary {
    /// Prescribed total heat flow into the soil `[W]`, positive into soil.
    Flux {
        /// Total heat flow across the whole face `[W]`.
        heat_flow_w: f64,
    },
    /// Linearised Robin boundary to a fixed temperature through a surface
    /// resistance.
    Temperature {
        /// External boundary temperature `[deg C]`.
        temperature_c: f64,
        /// Surface resistance from the external temperature to the soil-domain
        /// face plane `[m^2*K/W]`.
        surface_resistance_m2_k_w: f64,
    },
}

impl Default for FoundationFaceBoundary {
    fn default() -> Self {
        Self::Flux { heat_flow_w: 0.0 }
    }
}

/// Foundation soil face identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum FoundationFace {
    /// Horizontal floor/slab interface under the foundation floor.
    Floor,
    /// Vertical below-grade foundation wall interface.
    Wall,
}

/// Exterior grade forcing for one step.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GradeForcing {
    /// Outdoor dry-bulb temperature `[deg C]`.
    pub outdoor_air_temp_c: f64,
    /// Effective sky temperature `[deg C]`.
    pub sky_temp_c: f64,
    /// Global horizontal solar irradiance `[W/m^2]`.
    pub global_horizontal_solar_w_m2: f64,
    /// Local wind speed at the 0.03 m grade centroid height `[m/s]`.
    pub local_wind_speed_m_s: f64,
}

/// Deterministic exported state of a [`GroundDomain2D`].
///
/// In human-readable formats (JSON) the two temperature vectors encode as one
/// padded standard-base64 string of packed little-endian IEEE-754 bit
/// patterns, which is exact and far smaller than decimal number arrays;
/// non-finite values fail closed in both directions. Binary formats keep the
/// plain `Vec<f64>` encoding.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GroundDomainState {
    /// Active soil cell temperatures `[deg C]` in row-major order (z outer, x
    /// inner), skipping inactive foundation-cavity cells.
    #[serde(with = "ground_state_temperature_json")]
    pub cell_temperatures_c: Vec<f64>,
    /// Pending interface temperatures `[deg C]` in face order `Floor`, then `Wall`
    /// when the domain has a below-grade wall.
    #[serde(with = "ground_state_temperature_json")]
    pub pending_interface_temperatures_c: Vec<f64>,
}

/// Compact JSON wire for [`GroundDomainState`]'s temperature vectors: a
/// human-readable string of packed little-endian `f64` bit patterns in padded
/// standard base64, and the plain `Vec<f64>` encoding for binary formats.
mod ground_state_temperature_json {
    use std::cell::RefCell;
    use std::fmt;
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    use std::sync::OnceLock;

    use base64::Engine as _;
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    use base64::engine::general_purpose::STANDARD;
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    use base64::engine::{Simd, general_purpose::PAD};
    use serde::de::{Error as DeError, Visitor};
    use serde::{Deserialize, Deserializer, Serializer};

    /// Upper bound on the retained per-thread encoding buffers. Every domain
    /// inside the 8 KiB domain memory budget encodes well below this; larger
    /// synthetic payloads fall back to a fresh allocation.
    const REUSABLE_ENCODING_BUFFER_CAPACITY: usize = 8 * 1024;

    struct EncodingScratch {
        packed: Vec<u8>,
        encoded: Vec<u8>,
    }

    thread_local! {
        static ENCODING_SCRATCH: RefCell<EncodingScratch> = const {
            RefCell::new(EncodingScratch { packed: Vec::new(), encoded: Vec::new() })
        };
    }

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn standard_engine() -> &'static Simd {
        static ENGINE: OnceLock<Simd> = OnceLock::new();
        ENGINE.get_or_init(|| Simd::standard(PAD))
    }

    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    fn standard_engine() -> &'static base64::engine::general_purpose::GeneralPurpose {
        &STANDARD
    }

    pub(super) fn serialize<S: Serializer>(
        values: &[f64],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        if !serializer.is_human_readable() {
            return serde::Serialize::serialize(values, serializer);
        }
        if values.is_empty() {
            return serializer.serialize_str("");
        }
        for &value in values {
            if !value.is_finite() {
                return Err(serde::ser::Error::custom(format!(
                    "non-finite ground temperature {value} cannot be encoded in JSON"
                )));
            }
        }
        let packed_len = values
            .len()
            .checked_mul(8)
            .ok_or_else(|| serde::ser::Error::custom("ground temperature payload is too large"))?;
        let encoded_len = base64::encoded_len(packed_len, true)
            .ok_or_else(|| serde::ser::Error::custom("ground temperature payload is too large"))?;

        let mut serializer = Some(serializer);
        if encoded_len <= REUSABLE_ENCODING_BUFFER_CAPACITY {
            let reusable = ENCODING_SCRATCH
                .try_with(|cell| {
                    let mut scratch = cell.try_borrow_mut().ok()?;
                    let EncodingScratch { packed, encoded } = &mut *scratch;
                    let text = encode_temperatures_into(values, encoded_len, packed, encoded);
                    let serializer = serializer.take()?;
                    let result = serializer.serialize_str(text);
                    packed.clear();
                    encoded.clear();
                    Some(result)
                })
                .ok()
                .flatten();
            if let Some(result) = reusable {
                return result;
            }
        }
        let mut packed = Vec::new();
        let mut encoded = Vec::new();
        let text = encode_temperatures_into(values, encoded_len, &mut packed, &mut encoded);
        serializer
            .take()
            .expect("the reusable-buffer path leaves the serializer available on fallback")
            .serialize_str(text)
    }

    /// Pack `values` into little-endian bytes and encode their standard-base64
    /// text into `encoded` in one whole-slice pass. Only the final base64 block
    /// can carry padding, so the result is identical to encoding each chunk.
    fn encode_temperatures_into<'a>(
        values: &[f64],
        encoded_len: usize,
        packed: &mut Vec<u8>,
        encoded: &'a mut Vec<u8>,
    ) -> &'a str {
        packed.clear();
        packed.reserve_exact(values.len().saturating_mul(8));
        for &value in values {
            packed.extend_from_slice(&value.to_bits().to_le_bytes());
        }
        if encoded.len() < encoded_len {
            encoded.resize(encoded_len, 0);
        }
        let written = standard_engine()
            .encode_slice(packed, &mut encoded[..encoded_len])
            .expect("the output buffer holds the standard-base64 encoding");
        std::str::from_utf8(&encoded[..written]).expect("the standard base64 alphabet is ASCII")
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<f64>, D::Error> {
        if !deserializer.is_human_readable() {
            return Vec::<f64>::deserialize(deserializer);
        }
        deserializer.deserialize_str(PackedTemperaturesVisitor)
    }

    struct PackedTemperaturesVisitor;

    impl Visitor<'_> for PackedTemperaturesVisitor {
        type Value = Vec<f64>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a padded standard-base64 string of little-endian f64 bit patterns")
        }

        fn visit_str<E: DeError>(self, value: &str) -> Result<Self::Value, E> {
            if value.is_empty() {
                return Ok(Vec::new());
            }
            let packed = standard_engine().decode(value).map_err(|err| {
                E::custom(format!("invalid base64 ground temperature payload: {err}"))
            })?;
            let (chunks, remainder) = packed.as_chunks::<8>();
            if !remainder.is_empty() {
                return Err(E::custom(format!(
                    "ground temperature payload has {} bytes, not a multiple of 8",
                    packed.len()
                )));
            }
            let mut values = Vec::with_capacity(chunks.len());
            for &bytes in chunks {
                let value = f64::from_le_bytes(bytes);
                if !value.is_finite() {
                    return Err(E::custom(format!(
                        "ground temperature payload encodes non-finite value {value}"
                    )));
                }
                values.push(value);
            }
            Ok(values)
        }
    }
}

/// Observable result of one ADI step.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StepOutcome {
    /// Net energy entering the soil domain across all boundaries during the
    /// step `[J]`.
    pub net_boundary_energy_j: f64,
}

/// A validated one-step advance ready to commit infallibly.
///
/// Created by [`GroundDomain2D::prepare_advance`] and consumed by exactly one
/// call to [`GroundDomain2D::commit_advance`] or
/// [`GroundDomain2D::discard_advance`] on the same domain for the same step.
/// It owns the validated step size, staged face boundaries, and grade-boundary
/// values computed during preparation, so preparing another step on the same
/// domain cannot change the physics represented by this token. Callers must
/// commit or discard the token: dropping it without either loses the movable
/// grade-scratch buffers it owns, so the next preparation allocates
/// replacements. Committing or discarding returns those buffers to the
/// domain's reusable scratch.
#[derive(Debug)]
#[must_use = "a prepared step does nothing until it is committed or discarded"]
pub struct PreparedAdvance {
    dt_s: f64,
    face_boundaries: [FoundationFaceBoundary; 2],
    top_boundary_g: Vec<f64>,
    top_boundary_teff: Vec<f64>,
}

/// Error returned by [`GroundDomain2D`] validation and operations.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum Kiva2DError {
    /// An input value was not finite.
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
    /// A temperature was at or below absolute zero.
    #[error("{field} must be above absolute zero, got {value_c} C")]
    TemperatureBelowAbsoluteZero {
        /// Name of the offending temperature.
        field: &'static str,
        /// The invalid temperature.
        value_c: f64,
    },
    /// The below-grade wall depth reached or exceeded the domain depth.
    #[error(
        "below_grade_depth_m must be non-negative and less than {domain_depth_m} m, got {value}"
    )]
    BelowGradeDepthOutOfRange {
        /// The invalid depth.
        value: f64,
        /// Deep-ground domain depth `[m]`.
        domain_depth_m: f64,
    },
    /// Combined exterior horizontal and partial under-slab horizontal
    /// insulation is not defined by this reduced model.
    #[error(
        "exterior horizontal and partial under-slab edge insulation cannot be combined \
         by this ground domain"
    )]
    UnsupportedCombinedHorizontalInsulation,
    /// Weather history did not cover one annual cycle.
    #[error("weather history must contain 365 or 366 daily samples, got {days}")]
    NonAnnualWeatherHistory {
        /// Number of daily samples supplied.
        days: usize,
    },
    /// A weather sample value was not finite.
    #[error("weather sample {index} field {field} must be finite, got {value}")]
    NonFiniteWeatherSample {
        /// Zero-based sample index.
        index: usize,
        /// Name of the offending field.
        field: &'static str,
        /// The non-finite value.
        value: f64,
    },
    /// A weather sample value that must be non-negative was negative.
    #[error("weather sample {index} field {field} must be non-negative, got {value}")]
    NegativeWeatherSample {
        /// Zero-based sample index.
        index: usize,
        /// Name of the offending field.
        field: &'static str,
        /// The negative value.
        value: f64,
    },
    /// A face was requested that the domain geometry does not have.
    #[error("this ground domain has no below-grade wall face")]
    WallFaceAbsent,
    /// The persistent state-plus-scratch footprint would exceed the budget.
    #[error(
        "ground domain state and scratch footprint {bytes} bytes exceeds the {limit_bytes}-byte budget"
    )]
    MemoryBudgetExceeded {
        /// Required bytes.
        bytes: usize,
        /// Allowed bytes.
        limit_bytes: usize,
    },
    /// A restored cell-temperature vector had the wrong length.
    #[error("cell temperature count mismatch: expected {expected}, got {actual}")]
    CellTemperatureCountMismatch {
        /// Expected active cell count.
        expected: usize,
        /// Supplied count.
        actual: usize,
    },
    /// A restored pending-interface vector had the wrong length.
    #[error("pending interface temperature count mismatch: expected {expected}, got {actual}")]
    PendingInterfaceCountMismatch {
        /// Expected face count.
        expected: usize,
        /// Supplied count.
        actual: usize,
    },
    /// A restored cell temperature was not finite.
    #[error("cell temperature {index} must be finite, got {value}")]
    NonFiniteCellTemperature {
        /// Zero-based active-cell index.
        index: usize,
        /// The non-finite value.
        value: f64,
    },
    /// A restored pending interface temperature was not finite.
    #[error("pending interface temperature {index} must be finite, got {value}")]
    NonFinitePendingInterfaceTemperature {
        /// Zero-based face index.
        index: usize,
        /// The non-finite value.
        value: f64,
    },
    /// The nonlinear steady/implicit solver did not converge.
    #[error(
        "ground domain solver did not converge in {iterations} iterations (max delta {max_delta_k} K)"
    )]
    SolverDidNotConverge {
        /// Total iterations performed across baseline and rescue passes.
        iterations: usize,
        /// Final maximum temperature change per sweep `[K]`.
        max_delta_k: f64,
    },
    /// The banded Cholesky factorization met a non-positive or non-finite
    /// pivot.
    #[error(
        "ground domain banded Cholesky failed at row {index} in outer iteration {iteration}: pivot {pivot}"
    )]
    InvalidCholeskyPivot {
        /// Outer iteration during which the factorization failed, counting
        /// cumulatively across baseline and rescue passes.
        iteration: usize,
        /// Matrix row of the failing pivot.
        index: usize,
        /// The non-positive or non-finite pivot value.
        pivot: f64,
    },
}

#[derive(Debug, Clone)]
struct Geometry {
    nx: usize,
    nz: usize,
    ix_perimeter: usize,
    iz_floor: usize,
    active_cell_count: usize,
    face_count: usize,
    dx: Vec<f64>,
    dz: Vec<f64>,
    inv_rx: Vec<f64>,
    inv_rz: Vec<f64>,
    inv_dx: Vec<f64>,
    inv_dz: Vec<f64>,
    x_z_up_scale: Vec<f64>,
    x_z_down_scale: Vec<f64>,
    floor_insulation_r: Vec<f64>,
    grade_insulation_r: Vec<f64>,
    floor_cell_weights: Vec<f64>,
    wall_cell_weights: Vec<f64>,
    floor_weight_sum: f64,
    wall_weight_sum: f64,
    inv_rx_vertical: f64,
    vertical_edge_start_row: usize,
    vertical_edge_end_row: usize,
    soil_conductivity_w_m_k: f64,
    volumetric_heat_capacity_j_m3_k: f64,
    capacity_scale: f64,
    exposed_perimeter_m: f64,
    characteristic_length_m: f64,
    floor_face_length_m: f64,
    wall_face_length_m: f64,
    inv_floor_face_length_m: f64,
    inv_wall_face_length_m: f64,
    below_grade_depth_m: f64,
    basement_wall_r_m2_k_w: f64,
    grade_solar_absorptance: f64,
    grade_thermal_emissivity: f64,
    grade_roughness: SurfaceRoughness,
    soil_diffusivity_m2_per_day: f64,
}

/// Row-invariant L-shape and vertical-edge predicates shared by every active
/// cell of one row, so per-cell sweeps avoid repeated geometry checks.
#[derive(Clone, Copy)]
struct RowGeometry {
    iz: usize,
    ix_start: usize,
    has_vertical_edge: bool,
    has_above_row: bool,
    above_all_columns: bool,
    has_below_row: bool,
}

impl RowGeometry {
    /// Whether `(ix, iz - 1)` is active for an active cell `(ix, iz)` in this
    /// row. Below the floor every `x` has an above neighbour; in the wall and
    /// floor rows only the columns at or beyond the perimeter do.
    #[inline(always)]
    fn has_above(self, ix: usize, ix_perimeter: usize) -> bool {
        self.has_above_row && (self.above_all_columns || ix >= ix_perimeter)
    }
}

/// Exact-bit cache key for the ADI row-factorization tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StepFactorKey {
    dt_bits: u64,
    floor_boundary_key: u64,
    wall_boundary_key: u64,
}

/// One-dimensional Thomas factorization of a normalized ADI row or column.
#[derive(Debug, Clone, Default)]
struct RowFactors {
    cprime: Vec<f64>,
    inv_denom: Vec<f64>,
    /// Normalized lower (left-neighbour) coefficient for each cell; the
    /// trailing entry is zero so the right-neighbour coefficient of the last
    /// cell is always `-lower[k + 1]`.
    lower: Vec<f64>,
}

/// Precomputed ADI tridiagonal factors for the current step key.
#[derive(Debug, Clone)]
struct StepFactors {
    key: Option<StepFactorKey>,
    wall_robin_unit: f64,
    floor_robin_unit: Vec<f64>,
    x_wall: RowFactors,
    x_plain: RowFactors,
    x_vertical: RowFactors,
    z_e: Vec<f64>,
    z_inv_denom: Vec<f64>,
    floor_top_inv_denom: Vec<f64>,
}

/// Boundary values used repeatedly inside the ADI sweeps.
#[derive(Debug, Clone, Copy)]
struct StepBoundaryValues {
    floor_flux_w: Option<f64>,
    floor_temp_c: Option<f64>,
    wall_flux_w: Option<f64>,
    wall_temp_c: Option<f64>,
}

impl StepBoundaryValues {
    fn from_boundaries(floor: FoundationFaceBoundary, wall: FoundationFaceBoundary) -> Self {
        let (floor_flux_w, floor_temp_c) = match floor {
            FoundationFaceBoundary::Flux { heat_flow_w } => (Some(heat_flow_w), None),
            FoundationFaceBoundary::Temperature { temperature_c, .. } => {
                (None, Some(temperature_c))
            }
        };
        let (wall_flux_w, wall_temp_c) = match wall {
            FoundationFaceBoundary::Flux { heat_flow_w } => (Some(heat_flow_w), None),
            FoundationFaceBoundary::Temperature { temperature_c, .. } => {
                (None, Some(temperature_c))
            }
        };
        Self {
            floor_flux_w,
            floor_temp_c,
            wall_flux_w,
            wall_temp_c,
        }
    }
}

/// Prepared per-forcing constants for the exterior grade balance.
#[derive(Debug, Clone, Copy)]
struct GradeStepContext {
    t_air: f64,
    q_solar: f64,
    t_sky_k4: f64,
    eps_sigma: f64,
    four_eps_sigma: f64,
    forced_smooth_h: f64,
    roughness: SurfaceRoughness,
}

#[derive(Debug, Clone)]
struct State {
    temperatures: Vec<f64>,
    scratch_star: Vec<f64>,
    top_boundary_g: Vec<f64>,
    top_boundary_teff: Vec<f64>,
    face_boundaries: [FoundationFaceBoundary; 2],
    interface_temperatures: [f64; 2],
    cached_wind: Option<(u64, f64)>,
    step_factors: StepFactors,
}

/// Call-local banded Newton scratch reused across all solves of one
/// initialization sequence. It is deliberately kept off [`State`] so the
/// persistent domain footprint stays inside [`KIVA_MAX_DOMAIN_MEMORY_BYTES`].
struct BandedScratch {
    /// Lower-banded symmetric system matrix (diagonal offset 0, x-left 1,
    /// z-up `nx`).
    matrix: Vec<f64>,
    /// Cholesky factor of `matrix`, written from immutable `matrix`.
    factor: Vec<f64>,
    /// Reciprocal of each factor pivot, so the factor and solve sweeps scale
    /// by multiplication instead of division.
    inv_diag: Vec<f64>,
    rhs: Vec<f64>,
    /// State-independent right-hand side assembled once per solve.
    rhs_static: Vec<f64>,
    /// State-independent diagonal assembled once per solve; grade rows add
    /// the iterate-dependent conductance term per Newton iteration.
    diag_static: Vec<f64>,
    /// Grade-row Newton derivative correction, refreshed each iteration for
    /// the active grade columns and zero elsewhere.
    extra_diag: Vec<f64>,
    active: Vec<bool>,
}

impl BandedScratch {
    fn new(geometry: &Geometry) -> Self {
        let n = geometry.nx * geometry.nz;
        let stride = geometry.nx + 1;
        let mut active = vec![false; n];
        for iz in 0..geometry.nz {
            for ix in geometry.active_ix_start(iz)..geometry.nx {
                active[iz * geometry.nx + ix] = true;
            }
        }
        Self {
            matrix: vec![0.0; n * stride],
            factor: vec![0.0; n * stride],
            inv_diag: vec![0.0; n],
            rhs: vec![0.0; n],
            rhs_static: vec![0.0; n],
            diag_static: vec![0.0; n],
            extra_diag: vec![0.0; n],
            active,
        }
    }
}

/// Compact 2D finite-volume ground domain with Peaceman-Rachford ADI stepping.
#[derive(Debug, Clone)]
pub struct GroundDomain2D {
    /// Immutable mesh and property tables shared by clones; only `state` is
    /// deep-cloned so cloned domains stay independently mutable.
    geometry: Arc<Geometry>,
    state: State,
}

impl GroundDomain2D {
    /// Construct a validated ground domain.
    ///
    /// # Errors
    ///
    /// Returns [`Kiva2DError`] when geometry, soil, insulation, grade, or mesh
    /// inputs are invalid or when the resulting state-plus-scratch footprint
    /// would exceed the 8 KiB domain budget.
    pub fn new(config: &GroundDomain2DConfig) -> Result<Self, Kiva2DError> {
        validate_config(config)?;
        let geometry = build_geometry(config)?;
        let n = geometry.nx * geometry.nz;
        let mut temperatures = vec![0.0; n];
        for iz in 0..geometry.nz {
            for ix in geometry.active_ix_start(iz)..geometry.nx {
                temperatures[iz * geometry.nx + ix] = config.initial_temperature_c;
            }
        }
        let initial_interface = [config.initial_temperature_c, config.initial_temperature_c];
        let wall_line_len = if geometry.iz_floor > 0 {
            geometry.nx - geometry.ix_perimeter
        } else {
            0
        };
        let row_factors = |len: usize| RowFactors {
            cprime: vec![0.0; len],
            inv_denom: vec![0.0; len],
            lower: vec![0.0; len + 1],
        };
        let step_factors = StepFactors {
            key: None,
            wall_robin_unit: 0.0,
            floor_robin_unit: vec![0.0; geometry.ix_perimeter],
            x_wall: row_factors(wall_line_len),
            x_plain: row_factors(geometry.nx),
            x_vertical: if geometry.has_vertical_edge() {
                row_factors(geometry.nx)
            } else {
                RowFactors::default()
            },
            z_e: vec![0.0; geometry.nz],
            z_inv_denom: vec![0.0; geometry.nz],
            floor_top_inv_denom: vec![0.0; geometry.ix_perimeter],
        };
        let state = State {
            temperatures,
            scratch_star: vec![0.0; n],
            top_boundary_g: vec![0.0; geometry.nx],
            top_boundary_teff: vec![0.0; geometry.nx],
            face_boundaries: [
                FoundationFaceBoundary::default(),
                FoundationFaceBoundary::default(),
            ],
            interface_temperatures: initial_interface,
            cached_wind: None,
            step_factors,
        };
        let domain = Self {
            geometry: Arc::new(geometry),
            state,
        };
        let bytes = domain.memory_footprint_bytes();
        if bytes > KIVA_MAX_DOMAIN_MEMORY_BYTES {
            return Err(Kiva2DError::MemoryBudgetExceeded {
                bytes,
                limit_bytes: KIVA_MAX_DOMAIN_MEMORY_BYTES,
            });
        }
        Ok(domain)
    }

    /// Number of cells in the horizontal direction.
    #[must_use]
    pub fn nx(&self) -> usize {
        self.geometry.nx
    }

    /// Number of cells in the vertical direction.
    #[must_use]
    pub fn nz(&self) -> usize {
        self.geometry.nz
    }

    /// Active soil cell count.
    #[must_use]
    pub fn active_cell_count(&self) -> usize {
        self.geometry.active_cell_count
    }

    /// Number of foundation faces: 1 for slab-on-grade, 2 with a basement.
    #[must_use]
    pub fn face_count(&self) -> usize {
        self.geometry.face_count
    }

    /// Characteristic horizontal length `L_p = A / P_exposed` `[m]`.
    #[must_use]
    pub fn characteristic_length_m(&self) -> f64 {
        self.geometry.characteristic_length_m
    }

    /// Volumetric heat capacity actually used by the domain `[J/(m^3*K)]`.
    #[must_use]
    pub fn volumetric_heat_capacity_j_m3_k(&self) -> f64 {
        self.geometry.volumetric_heat_capacity_j_m3_k
    }

    /// Horizontal cell widths `[m]`.
    #[must_use]
    pub fn x_cell_widths_m(&self) -> &[f64] {
        &self.geometry.dx
    }

    /// Vertical cell depths `[m]`.
    #[must_use]
    pub fn z_cell_depths_m(&self) -> &[f64] {
        &self.geometry.dz
    }

    /// Whether the `(ix, iz)` cell is active soil.
    #[must_use]
    pub fn is_soil_cell(&self, ix: usize, iz: usize) -> bool {
        ix < self.geometry.nx
            && iz < self.geometry.nz
            && !(ix < self.geometry.ix_perimeter && iz < self.geometry.iz_floor)
    }

    /// Temperature of an active soil cell `[deg C]`.
    #[must_use]
    pub fn cell_temperature_c(&self, ix: usize, iz: usize) -> Option<f64> {
        if self.is_soil_cell(ix, iz) {
            Some(self.state.temperatures[iz * self.geometry.nx + ix])
        } else {
            None
        }
    }

    /// Persistent heap footprint of all arrays owned by the domain `[bytes]`.
    #[must_use]
    pub fn memory_footprint_bytes(&self) -> usize {
        let fixed_vecs = [
            self.geometry.dx.capacity(),
            self.geometry.dz.capacity(),
            self.geometry.inv_rx.capacity(),
            self.geometry.inv_rz.capacity(),
            self.geometry.inv_dx.capacity(),
            self.geometry.inv_dz.capacity(),
            self.geometry.x_z_up_scale.capacity(),
            self.geometry.x_z_down_scale.capacity(),
            self.geometry.floor_insulation_r.capacity(),
            self.geometry.grade_insulation_r.capacity(),
            self.geometry.floor_cell_weights.capacity(),
            self.geometry.wall_cell_weights.capacity(),
            self.state.temperatures.capacity(),
            self.state.scratch_star.capacity(),
            self.state.top_boundary_g.capacity(),
            self.state.top_boundary_teff.capacity(),
            self.state.step_factors.floor_robin_unit.capacity(),
            self.state.step_factors.x_wall.cprime.capacity(),
            self.state.step_factors.x_wall.inv_denom.capacity(),
            self.state.step_factors.x_wall.lower.capacity(),
            self.state.step_factors.x_plain.cprime.capacity(),
            self.state.step_factors.x_plain.inv_denom.capacity(),
            self.state.step_factors.x_plain.lower.capacity(),
            self.state.step_factors.x_vertical.cprime.capacity(),
            self.state.step_factors.x_vertical.inv_denom.capacity(),
            self.state.step_factors.x_vertical.lower.capacity(),
            self.state.step_factors.z_e.capacity(),
            self.state.step_factors.z_inv_denom.capacity(),
            self.state.step_factors.floor_top_inv_denom.capacity(),
        ];
        fixed_vecs.into_iter().sum::<usize>() * std::mem::size_of::<f64>()
    }

    /// Whether a face exists in this domain's geometry.
    #[must_use]
    pub fn face_exists(&self, face: FoundationFace) -> bool {
        matches!(face, FoundationFace::Floor) || self.geometry.below_grade_depth_m > 0.0
    }

    /// Set the boundary condition on a foundation face.
    ///
    /// # Errors
    ///
    /// Returns [`Kiva2DError`] for an absent wall face or invalid boundary
    /// values; live state is unchanged on error.
    pub fn set_face_boundary(
        &mut self,
        face: FoundationFace,
        boundary: FoundationFaceBoundary,
    ) -> Result<(), Kiva2DError> {
        let index = self.face_index(face)?;
        validate_face_boundary(boundary)?;
        self.state.face_boundaries[index] = boundary;
        Ok(())
    }

    /// Set a prescribed heat flow into the soil at a foundation face `[W]`.
    ///
    /// # Errors
    ///
    /// Returns [`Kiva2DError`] for an absent wall face or a non-finite heat
    /// flow.
    pub fn set_face_flux_w(
        &mut self,
        face: FoundationFace,
        heat_flow_w: f64,
    ) -> Result<(), Kiva2DError> {
        self.set_face_boundary(face, FoundationFaceBoundary::Flux { heat_flow_w })
    }

    /// Set a Robin boundary to a fixed temperature through a surface
    /// resistance `[m^2*K/W]`.
    ///
    /// # Errors
    ///
    /// Returns [`Kiva2DError`] for an absent wall face or invalid values.
    pub fn set_face_temperature_boundary(
        &mut self,
        face: FoundationFace,
        temperature_c: f64,
        surface_resistance_m2_k_w: f64,
    ) -> Result<(), Kiva2DError> {
        self.set_face_boundary(
            face,
            FoundationFaceBoundary::Temperature {
                temperature_c,
                surface_resistance_m2_k_w,
            },
        )
    }

    /// Current boundary condition on a foundation face.
    ///
    /// # Errors
    ///
    /// Returns [`Kiva2DError`] for an absent wall face.
    pub fn face_boundary(
        &self,
        face: FoundationFace,
    ) -> Result<FoundationFaceBoundary, Kiva2DError> {
        let index = self.face_index(face)?;
        Ok(self.state.face_boundaries[index])
    }

    /// Pending interface temperature of a foundation face `[deg C]`.
    ///
    /// # Errors
    ///
    /// Returns [`Kiva2DError`] for an absent wall face.
    pub fn face_temperature_c(&self, face: FoundationFace) -> Result<f64, Kiva2DError> {
        let index = self.face_index(face)?;
        Ok(self.state.interface_temperatures[index])
    }

    /// Area-weighted soil-cell temperature at a foundation face `[deg C]`.
    ///
    /// This is the temperature of the cells directly touching the face, before
    /// the uniform-flux gradient reconstruction used by
    /// [`Self::face_temperature_c`].
    ///
    /// # Errors
    ///
    /// Returns [`Kiva2DError`] for an absent wall face.
    pub fn face_cell_temperature_c(&self, face: FoundationFace) -> Result<f64, Kiva2DError> {
        self.face_index(face)?;
        let mut weighted_sum = 0.0;
        let area_sum = match face {
            FoundationFace::Floor => {
                let iz = self.geometry.iz_floor;
                for (ix, &weight) in self.geometry.floor_cell_weights.iter().enumerate() {
                    let idx = iz * self.geometry.nx + ix;
                    weighted_sum += self.state.temperatures[idx] * weight;
                }
                self.geometry.floor_weight_sum
            }
            FoundationFace::Wall => {
                let ix = self.geometry.ix_perimeter;
                for (iz, &weight) in self.geometry.wall_cell_weights.iter().enumerate() {
                    let idx = iz * self.geometry.nx + ix;
                    weighted_sum += self.state.temperatures[idx] * weight;
                }
                self.geometry.wall_weight_sum
            }
        };
        if area_sum <= 0.0 {
            return Err(Kiva2DError::NotPositive {
                field: "foundation_face_area_m2",
                value: area_sum,
            });
        }
        Ok(weighted_sum / area_sum)
    }

    /// Conductance between a face's area-weighted cell temperature and its
    /// uniform-flux face temperature `[W/K]`.
    ///
    /// With a prescribed flux `Q` into the soil, [`Self::face_temperature_c`]
    /// reconstructs the face temperature as `face_cell_temperature_c + Q / G`,
    /// where `G` is this conductance (including foundation insulation and the
    /// half-cell soil resistance).
    ///
    /// # Errors
    ///
    /// Returns [`Kiva2DError`] for an absent wall face.
    pub fn face_flux_conductance_w_k(&self, face: FoundationFace) -> Result<f64, Kiva2DError> {
        self.face_index(face)?;
        let mut area_sum = 0.0;
        let mut area_resistance_sum = 0.0;
        match face {
            FoundationFace::Floor => {
                let half_res = self.geometry.half_floor_cell_resistance_m2_k_w();
                for ix in 0..self.geometry.ix_perimeter {
                    let area = self.geometry.dx[ix] * self.geometry.exposed_perimeter_m;
                    let resistance = half_res + self.geometry.floor_insulation_r[ix];
                    area_sum += area;
                    area_resistance_sum += area * resistance;
                }
            }
            FoundationFace::Wall => {
                let half_res = self.geometry.half_wall_cell_resistance_m2_k_w();
                for iz in 0..self.geometry.iz_floor {
                    let area = self.geometry.dz[iz] * self.geometry.exposed_perimeter_m;
                    let resistance = half_res + self.geometry.basement_wall_r_m2_k_w;
                    area_sum += area;
                    area_resistance_sum += area * resistance;
                }
            }
        }
        if area_sum <= 0.0 || area_resistance_sum <= 0.0 {
            return Err(Kiva2DError::NotPositive {
                field: "foundation_face_area_m2",
                value: area_sum,
            });
        }
        Ok(area_sum * area_sum / area_resistance_sum)
    }

    /// Instantaneous heat flow into the soil at a foundation face `[W]`,
    /// positive into soil.
    ///
    /// # Errors
    ///
    /// Returns [`Kiva2DError`] for an absent wall face.
    pub fn face_heat_flow_w(&self, face: FoundationFace) -> Result<f64, Kiva2DError> {
        let index = self.face_index(face)?;
        match self.state.face_boundaries[index] {
            FoundationFaceBoundary::Flux { heat_flow_w } => Ok(heat_flow_w),
            FoundationFaceBoundary::Temperature {
                temperature_c,
                surface_resistance_m2_k_w,
            } => {
                let mut total = 0.0;
                match face {
                    FoundationFace::Floor => {
                        let iz = self.geometry.iz_floor;
                        for ix in 0..self.geometry.ix_perimeter {
                            let r_total = surface_resistance_m2_k_w
                                + self.geometry.floor_insulation_r[ix]
                                + self.geometry.half_floor_cell_resistance_m2_k_w();
                            let area = self.geometry.dx[ix] * self.geometry.exposed_perimeter_m;
                            let g = area / r_total;
                            let t_cell = self.state.temperatures[iz * self.geometry.nx + ix];
                            total += g * (temperature_c - t_cell);
                        }
                    }
                    FoundationFace::Wall => {
                        let ix = self.geometry.ix_perimeter;
                        for iz in 0..self.geometry.iz_floor {
                            let r_total = surface_resistance_m2_k_w
                                + self.geometry.basement_wall_r_m2_k_w
                                + self.geometry.half_wall_cell_resistance_m2_k_w();
                            let area = self.geometry.dz[iz] * self.geometry.exposed_perimeter_m;
                            let g = area / r_total;
                            let t_cell = self.state.temperatures[iz * self.geometry.nx + ix];
                            total += g * (temperature_c - t_cell);
                        }
                    }
                }
                Ok(total)
            }
        }
    }

    /// Total stored thermal energy relative to 0 C `[J]`.
    #[must_use]
    pub fn stored_energy_j(&self) -> f64 {
        let mut total = 0.0;
        for iz in 0..self.geometry.nz {
            for ix in self.geometry.active_ix_start(iz)..self.geometry.nx {
                let idx = iz * self.geometry.nx + ix;
                total += self.geometry.capacity(ix, iz) * self.state.temperatures[idx];
            }
        }
        total
    }

    /// Export the deterministic cell and pending-interface state.
    #[must_use]
    pub fn export_state(&self) -> GroundDomainState {
        let nx = self.geometry.nx;
        let mut cell_temperatures_c = Vec::with_capacity(self.geometry.active_cell_count);
        for iz in 0..self.geometry.nz {
            let start = self.geometry.active_ix_start(iz);
            let row = &self.state.temperatures[iz * nx + start..iz * nx + nx];
            cell_temperatures_c.extend_from_slice(row);
        }
        let pending_interface_temperatures_c =
            self.state.interface_temperatures[..self.geometry.face_count].to_vec();
        GroundDomainState {
            cell_temperatures_c,
            pending_interface_temperatures_c,
        }
    }

    /// Write the deterministic cell and pending-interface state into
    /// preallocated slices without allocating.
    ///
    /// # Errors
    ///
    /// Returns [`Kiva2DError`] when either slice has a length other than the
    /// domain's active-cell or face count.
    pub fn write_state_into(
        &self,
        cell_temperatures_c: &mut [f64],
        pending_interface_temperatures_c: &mut [f64],
    ) -> Result<(), Kiva2DError> {
        self.validate_state_slice_lengths(cell_temperatures_c, pending_interface_temperatures_c)?;
        let nx = self.geometry.nx;
        let mut flat_index = 0usize;
        for iz in 0..self.geometry.nz {
            let start = self.geometry.active_ix_start(iz);
            let row = &self.state.temperatures[iz * nx + start..iz * nx + nx];
            cell_temperatures_c[flat_index..flat_index + row.len()].copy_from_slice(row);
            flat_index += row.len();
        }
        for (index, value) in pending_interface_temperatures_c.iter_mut().enumerate() {
            *value = self.state.interface_temperatures[index];
        }
        Ok(())
    }

    /// Validate restored cell and pending-interface slices without mutating
    /// live state.
    ///
    /// # Errors
    ///
    /// Returns [`Kiva2DError`] for mismatched slice lengths or non-finite
    /// temperatures.
    pub fn validate_state_slices(
        &self,
        cell_temperatures_c: &[f64],
        pending_interface_temperatures_c: &[f64],
    ) -> Result<(), Kiva2DError> {
        self.validate_state_slice_lengths(cell_temperatures_c, pending_interface_temperatures_c)?;
        for (index, &value) in cell_temperatures_c.iter().enumerate() {
            if !value.is_finite() {
                return Err(Kiva2DError::NonFiniteCellTemperature { index, value });
            }
        }
        for (index, &value) in pending_interface_temperatures_c.iter().enumerate() {
            if !value.is_finite() {
                return Err(Kiva2DError::NonFinitePendingInterfaceTemperature { index, value });
            }
        }
        Ok(())
    }

    /// Restore cell and pending-interface state atomically from borrowed
    /// slices.
    ///
    /// Lengths and finiteness are validated completely before any live state
    /// is mutated, so a rejected payload leaves the domain bitwise unchanged.
    ///
    /// # Errors
    ///
    /// Returns [`Kiva2DError`] for mismatched slice lengths or non-finite
    /// temperatures.
    pub fn restore_state_slices(
        &mut self,
        cell_temperatures_c: &[f64],
        pending_interface_temperatures_c: &[f64],
    ) -> Result<(), Kiva2DError> {
        self.validate_state_slices(cell_temperatures_c, pending_interface_temperatures_c)?;
        self.apply_state_slices(cell_temperatures_c, pending_interface_temperatures_c);
        Ok(())
    }

    /// Install cell and pending-interface state already accepted by
    /// [`Self::validate_state_slices`] on this domain.
    ///
    /// A staged restore validates the state during preparation and commits it
    /// in an infallible, allocation-free phase, so this skips the repeated
    /// validation pass. Callers must still pass slices validated for this
    /// domain; a length mismatch fails the assertions rather than silently
    /// truncating or partially restoring the state.
    ///
    /// # Panics
    ///
    /// Panics when either state vector's length differs from this domain's
    /// validated cell or face count.
    pub fn restore_validated_state(&mut self, state: &GroundDomainState) {
        assert_eq!(
            state.cell_temperatures_c.len(),
            self.geometry.active_cell_count,
            "restore_validated_state requires cell temperatures validated for this domain"
        );
        assert_eq!(
            state.pending_interface_temperatures_c.len(),
            self.geometry.face_count,
            "restore_validated_state requires pending interfaces validated for this domain"
        );
        self.apply_state_slices(
            &state.cell_temperatures_c,
            &state.pending_interface_temperatures_c,
        );
    }

    fn apply_state_slices(
        &mut self,
        cell_temperatures_c: &[f64],
        pending_interface_temperatures_c: &[f64],
    ) {
        let nx = self.geometry.nx;
        let mut flat_index = 0usize;
        for iz in 0..self.geometry.nz {
            let start = self.geometry.active_ix_start(iz);
            let row_len = nx - start;
            self.state.temperatures[iz * nx + start..iz * nx + nx]
                .copy_from_slice(&cell_temperatures_c[flat_index..flat_index + row_len]);
            flat_index += row_len;
        }
        for (index, &value) in pending_interface_temperatures_c.iter().enumerate() {
            self.state.interface_temperatures[index] = value;
        }
    }

    /// Restore cell and pending-interface state atomically.
    ///
    /// Lengths and finiteness are validated completely before any live state
    /// is mutated, so a rejected payload leaves the domain bitwise unchanged.
    ///
    /// # Errors
    ///
    /// Returns [`Kiva2DError`] for mismatched vector lengths or non-finite
    /// temperatures.
    pub fn restore_state(&mut self, state: &GroundDomainState) -> Result<(), Kiva2DError> {
        self.restore_state_slices(
            &state.cell_temperatures_c,
            &state.pending_interface_temperatures_c,
        )
    }

    fn validate_state_slice_lengths(
        &self,
        cell_temperatures_c: &[f64],
        pending_interface_temperatures_c: &[f64],
    ) -> Result<(), Kiva2DError> {
        let expected_cells = self.geometry.active_cell_count;
        if cell_temperatures_c.len() != expected_cells {
            return Err(Kiva2DError::CellTemperatureCountMismatch {
                expected: expected_cells,
                actual: cell_temperatures_c.len(),
            });
        }
        let expected_faces = self.geometry.face_count;
        if pending_interface_temperatures_c.len() != expected_faces {
            return Err(Kiva2DError::PendingInterfaceCountMismatch {
                expected: expected_faces,
                actual: pending_interface_temperatures_c.len(),
            });
        }
        Ok(())
    }

    /// Solve the steady-state energy balance for the current face boundaries
    /// and grade forcing, updating the cell and pending-interface state.
    ///
    /// # Errors
    ///
    /// Returns [`Kiva2DError`] for invalid forcing or non-convergence.
    pub fn solve_steady_state(&mut self, forcing: &GradeForcing) -> Result<(), Kiva2DError> {
        validate_forcing(forcing)?;
        let mut scratch = BandedScratch::new(&self.geometry);
        self.solve_nonlinear_banded_with_scratch(None, forcing, &mut scratch)?;
        Ok(())
    }

    /// Advance the domain by one Peaceman-Rachford ADI step of `dt_s` seconds.
    ///
    /// Positive face heat flow enters the soil. The exterior grade surface
    /// balance is linearised at the start-of-step surface temperature and
    /// solved implicitly. The returned outcome reports the discrete net
    /// boundary energy entering the soil during the step. This composes
    /// [`Self::prepare_advance`] with the current face boundaries and
    /// [`Self::commit_advance`].
    ///
    /// # Errors
    ///
    /// Returns [`Kiva2DError`] for a non-positive/non-finite `dt_s` or invalid
    /// forcing. Validation completes before any committed state mutation.
    pub fn advance(
        &mut self,
        dt_s: f64,
        forcing: &GradeForcing,
    ) -> Result<StepOutcome, Kiva2DError> {
        let prepared = self.prepare_advance(dt_s, None, None, forcing)?;
        Ok(self.commit_advance(prepared))
    }

    /// Validate and prepare one ADI step without mutating committed state.
    ///
    /// Computes the grade-boundary values for the current soil temperatures
    /// into the returned token and validates `dt_s`, `forcing`, and any staged
    /// face fluxes. `floor_flux_w` and `wall_flux_w` replace the corresponding
    /// face boundary with a prescribed heat flow on commit when `Some`; `None`
    /// keeps the face's current boundary. Committed soil temperatures, pending
    /// interface temperatures, and face boundaries stay untouched until
    /// [`Self::commit_advance`].
    ///
    /// The token is a same-domain, one-step value: consume it with exactly one
    /// [`Self::commit_advance`] or [`Self::discard_advance`] on this domain
    /// for the step it was prepared for, before preparing another commit or
    /// dropping it. Dropping the token without either loses its movable
    /// grade-scratch buffers.
    ///
    /// # Errors
    ///
    /// Returns [`Kiva2DError`] for a non-positive/non-finite `dt_s`, invalid
    /// forcing, an absent wall face, or a non-finite staged heat flow.
    pub fn prepare_advance(
        &mut self,
        dt_s: f64,
        floor_flux_w: Option<f64>,
        wall_flux_w: Option<f64>,
        forcing: &GradeForcing,
    ) -> Result<PreparedAdvance, Kiva2DError> {
        validate_dt(dt_s)?;
        validate_forcing(forcing)?;
        let face_boundaries = self.staged_face_boundaries(floor_flux_w, wall_flux_w)?;
        self.ensure_grade_scratch();
        self.compute_step_grade_boundaries(forcing)?;
        Ok(PreparedAdvance {
            dt_s,
            face_boundaries,
            top_boundary_g: std::mem::take(&mut self.state.top_boundary_g),
            top_boundary_teff: std::mem::take(&mut self.state.top_boundary_teff),
        })
    }

    /// Commit a step prepared by [`Self::prepare_advance`] on the same domain.
    ///
    /// Consumes the one-step token, publishes the staged face boundaries, runs
    /// the prepared ADI sweep using the token's grade boundaries, returns those
    /// buffers to the domain's reusable scratch when free, and refreshes the
    /// pending interface temperatures. This phase is infallible. The token must
    /// come from this domain and be committed or discarded exactly once; a
    /// rejected preparation is discarded with [`Self::discard_advance`] so its
    /// scratch buffers also return.
    pub fn commit_advance(&mut self, prepared: PreparedAdvance) -> StepOutcome {
        let PreparedAdvance {
            dt_s,
            face_boundaries,
            top_boundary_g,
            top_boundary_teff,
        } = prepared;
        self.state.face_boundaries = face_boundaries;
        let outcome = self.step_adi(dt_s, &top_boundary_g, &top_boundary_teff);
        self.recycle_grade_scratch(top_boundary_g, top_boundary_teff);
        self.update_interface_temperatures();
        outcome
    }

    /// Discard a step prepared by [`Self::prepare_advance`] on the same domain
    /// without committing it, consuming the token and returning its reusable
    /// grade-boundary buffers to this domain.
    ///
    /// Discard is the failure path's counterpart to [`Self::commit_advance`]:
    /// always commit or discard a prepared token so its scratch buffers return.
    /// Committed soil temperatures, pending interface temperatures, and face
    /// boundaries are unchanged.
    pub fn discard_advance(&mut self, prepared: PreparedAdvance) {
        self.recycle_grade_scratch(prepared.top_boundary_g, prepared.top_boundary_teff);
    }

    fn ensure_grade_scratch(&mut self) {
        let nx = self.geometry.nx;
        if self.state.top_boundary_g.len() != nx {
            self.state.top_boundary_g = vec![0.0; nx];
        }
        if self.state.top_boundary_teff.len() != nx {
            self.state.top_boundary_teff = vec![0.0; nx];
        }
    }

    fn recycle_grade_scratch(&mut self, top_boundary_g: Vec<f64>, top_boundary_teff: Vec<f64>) {
        if self.state.top_boundary_g.is_empty() {
            self.state.top_boundary_g = top_boundary_g;
            self.state.top_boundary_teff = top_boundary_teff;
        }
    }

    fn staged_face_boundaries(
        &self,
        floor_flux_w: Option<f64>,
        wall_flux_w: Option<f64>,
    ) -> Result<[FoundationFaceBoundary; 2], Kiva2DError> {
        let mut boundaries = self.state.face_boundaries;
        if let Some(heat_flow_w) = floor_flux_w {
            let index = self.face_index(FoundationFace::Floor)?;
            let boundary = FoundationFaceBoundary::Flux { heat_flow_w };
            validate_face_boundary(boundary)?;
            boundaries[index] = boundary;
        }
        if let Some(heat_flow_w) = wall_flux_w {
            let index = self.face_index(FoundationFace::Wall)?;
            let boundary = FoundationFaceBoundary::Flux { heat_flow_w };
            validate_face_boundary(boundary)?;
            boundaries[index] = boundary;
        }
        Ok(boundaries)
    }

    /// Initialise the domain from one annual weather history: an annual-mean
    /// steady-state baseline (so the 40 m deep zero-flux column reflects the
    /// annual mean soil temperature regardless of start day), followed by four
    /// 30-day implicit lead-in steps covering `start_day - 120` through
    /// `start_day`. Each lead-in step uses the block-averaged daily weather
    /// (zero solar, matching EnergyPlus's Kiva initialization boundary
    /// conditions) and a seasonally estimated indoor boundary temperature.
    ///
    /// Foundation faces are temporarily held at the seasonal indoor boundary
    /// condition for the warm-up sequence and restored afterwards; their
    /// resulting soil interface temperatures are stored as pending interface
    /// state.
    ///
    /// # Errors
    ///
    /// Returns [`Kiva2DError`] for a non-annual or invalid history, invalid
    /// options, or solver non-convergence.
    pub fn initialize_from_weather_history(
        &mut self,
        history: &WeatherHistory<'_>,
        options: WeatherHistoryInitialization,
    ) -> Result<InitializationReport, Kiva2DError> {
        let days = history.days.len();
        if !matches!(days, 365 | 366) {
            return Err(Kiva2DError::NonAnnualWeatherHistory { days });
        }
        validate_weather_history(history)?;
        require_finite("start_day_of_year", options.start_day_of_year)?;
        if !(1.0..=days as f64).contains(&options.start_day_of_year) {
            return Err(Kiva2DError::OutOfRange {
                field: "start_day_of_year",
                value: options.start_day_of_year,
                min: 1.0,
                max: days as f64,
            });
        }
        require_finite("indoor_temperature_c", options.indoor_temperature_c)?;
        require_above_absolute_zero("indoor_temperature_c", options.indoor_temperature_c)?;
        for (field, value) in [
            (
                "floor_surface_resistance_m2_k_w",
                options.floor_surface_resistance_m2_k_w,
            ),
            (
                "wall_surface_resistance_m2_k_w",
                options.wall_surface_resistance_m2_k_w,
            ),
        ] {
            require_finite(field, value)?;
            require_non_negative(field, value)?;
        }

        let saved_boundaries = self.state.face_boundaries;
        let (heating_setpoint_c, cooling_setpoint_c) = seasonal_indoor_setpoints_c(
            history,
            options.start_day_of_year,
            options.indoor_temperature_c,
        );
        let set_indoor_temperature = |state: &mut State, indoor_temperature_c: f64| {
            state.face_boundaries[0] = FoundationFaceBoundary::Temperature {
                temperature_c: indoor_temperature_c,
                surface_resistance_m2_k_w: options.floor_surface_resistance_m2_k_w,
            };
            state.face_boundaries[1] = FoundationFaceBoundary::Temperature {
                temperature_c: indoor_temperature_c,
                surface_resistance_m2_k_w: options.wall_surface_resistance_m2_k_w,
            };
        };

        let result = (|| -> Result<InitializationReport, Kiva2DError> {
            let mut scratch = BandedScratch::new(&self.geometry);
            let annual_forcing = block_averaged_forcing(history, 1.0, days)?;
            // Anchor the zero-flux deep column to the annual mean dry-bulb
            // temperature, matching EnergyPlus's Kiva deep-ground anchor
            // (HeatBalanceKivaManager: deepGroundTemperature =
            // annualAverageDrybulbTemp). With no solar and the annual mean
            // sky equal to the mean dry bulb, the exterior grade equilibrium
            // is that deep temperature regardless of start day.
            let deep_ground_temperature_c = annual_forcing.outdoor_air_temp_c;
            let baseline_forcing = GradeForcing {
                outdoor_air_temp_c: deep_ground_temperature_c,
                sky_temp_c: deep_ground_temperature_c,
                global_horizontal_solar_w_m2: 0.0,
                local_wind_speed_m_s: annual_forcing.local_wind_speed_m_s,
            };
            validate_forcing(&baseline_forcing)?;
            let baseline_indoor_c = seasonal_indoor_temperature_c(
                heating_setpoint_c,
                cooling_setpoint_c,
                deep_ground_temperature_c,
            );
            set_indoor_temperature(&mut self.state, baseline_indoor_c);
            let mut outer_iterations =
                self.solve_nonlinear_banded_with_scratch(None, &baseline_forcing, &mut scratch)?;
            let mut day = wrap_day(options.start_day_of_year - INITIALIZATION_LEAD_DAYS, days);
            for _ in 0..ACCELERATED_INITIALIZATION_STEPS {
                let forcing =
                    block_averaged_forcing(history, day, ACCELERATED_INITIALIZATION_DAYS as usize)?;
                let indoor_c = seasonal_indoor_temperature_c(
                    heating_setpoint_c,
                    cooling_setpoint_c,
                    forcing.outdoor_air_temp_c,
                );
                set_indoor_temperature(&mut self.state, indoor_c);
                outer_iterations += self.solve_nonlinear_banded_with_scratch(
                    Some(ACCELERATED_INITIALIZATION_DAYS * SECONDS_PER_DAY),
                    &forcing,
                    &mut scratch,
                )?;
                day = wrap_day(day + ACCELERATED_INITIALIZATION_DAYS, days);
            }
            Ok(InitializationReport {
                mode: InitializationMode::WeatherHistory,
                steady_state_day_of_year: None,
                accelerated_steps: ACCELERATED_INITIALIZATION_STEPS,
                outer_iterations,
            })
        })();

        self.state.face_boundaries = saved_boundaries;
        result
    }

    /// Initialise the domain with the explicitly approximate 1D analytic
    /// harmonic ground temperature profile for non-annual weather.
    ///
    /// This fallback ignores foundation geometry and is labelled
    /// [`InitializationMode::ApproximateHarmonic`] rather than masquerading as
    /// full weather-history warm-up.
    ///
    /// # Errors
    ///
    /// Returns [`Kiva2DError`] for non-finite or out-of-range harmonic inputs.
    pub fn initialize_approximate_harmonic(
        &mut self,
        harmonic: &HarmonicWeather,
    ) -> Result<InitializationReport, Kiva2DError> {
        require_finite("mean_ground_temp_c", harmonic.mean_ground_temp_c)?;
        require_above_absolute_zero("mean_ground_temp_c", harmonic.mean_ground_temp_c)?;
        require_finite("amplitude_c", harmonic.amplitude_c)?;
        require_non_negative("amplitude_c", harmonic.amplitude_c)?;
        require_finite("phase_day", harmonic.phase_day)?;
        require_finite("day_of_year", harmonic.day_of_year)?;
        if !(1.0..=366.0).contains(&harmonic.day_of_year) {
            return Err(Kiva2DError::OutOfRange {
                field: "day_of_year",
                value: harmonic.day_of_year,
                min: 1.0,
                max: 366.0,
            });
        }
        let mut z_top = 0.0;
        for iz in 0..self.geometry.nz {
            let z_center = z_top + 0.5 * self.geometry.dz[iz];
            let temperature = kusuda_achenbach_temp(
                z_center,
                harmonic.day_of_year,
                harmonic.mean_ground_temp_c,
                harmonic.amplitude_c,
                harmonic.phase_day,
                self.geometry.soil_diffusivity_m2_per_day,
            );
            if !temperature.is_finite() {
                return Err(Kiva2DError::NonFinite {
                    field: "approximate_harmonic_temperature_c",
                    value: temperature,
                });
            }
            for ix in self.geometry.active_ix_start(iz)..self.geometry.nx {
                self.state.temperatures[iz * self.geometry.nx + ix] = temperature;
            }
            z_top += self.geometry.dz[iz];
        }
        self.update_interface_temperatures();
        Ok(InitializationReport {
            mode: InitializationMode::ApproximateHarmonic,
            steady_state_day_of_year: None,
            accelerated_steps: 0,
            outer_iterations: 0,
        })
    }

    fn face_index(&self, face: FoundationFace) -> Result<usize, Kiva2DError> {
        match face {
            FoundationFace::Floor => Ok(0),
            FoundationFace::Wall if self.geometry.below_grade_depth_m > 0.0 => Ok(1),
            FoundationFace::Wall => Err(Kiva2DError::WallFaceAbsent),
        }
    }

    fn compute_step_grade_boundaries(&mut self, forcing: &GradeForcing) -> Result<(), Kiva2DError> {
        let geometry = &self.geometry;
        let state = &mut self.state;
        let context = prepare_grade_context(geometry, state, forcing)?;
        let half_cell_resistance = 0.5 * geometry.dz[0] / geometry.soil_conductivity_w_m_k;
        for ix in geometry.ix_perimeter..geometry.nx {
            let t_ref = state.temperatures[ix];
            let area = geometry.dx[ix] * geometry.exposed_perimeter_m;
            let (g, t_eff) = grade_boundary_terms_prepared(
                &context,
                t_ref,
                area,
                half_cell_resistance,
                geometry.grade_insulation_r[ix],
            )?;
            state.top_boundary_g[ix] = g;
            state.top_boundary_teff[ix] = t_eff;
        }
        Ok(())
    }

    fn update_interface_temperatures(&mut self) {
        let floor_boundary = self.state.face_boundaries[0];
        self.state.interface_temperatures[0] =
            self.interface_temperature_for_face(FoundationFace::Floor, floor_boundary);
        if self.geometry.face_count > 1 {
            let wall_boundary = self.state.face_boundaries[1];
            self.state.interface_temperatures[1] =
                self.interface_temperature_for_face(FoundationFace::Wall, wall_boundary);
        }
    }

    fn interface_temperature_for_face(
        &self,
        face: FoundationFace,
        boundary: FoundationFaceBoundary,
    ) -> f64 {
        let mut weighted_sum = 0.0;
        let temperature_boundary = match boundary {
            FoundationFaceBoundary::Temperature {
                temperature_c,
                surface_resistance_m2_k_w,
            } => Some((temperature_c, surface_resistance_m2_k_w)),
            FoundationFaceBoundary::Flux { .. } => None,
        };
        let area_sum = match face {
            FoundationFace::Floor => {
                let iz = self.geometry.iz_floor;
                let half_res = self.geometry.half_floor_cell_resistance_m2_k_w();
                let face_area = self.geometry.floor_face_area_m2();
                let uniform_flux_density = match boundary {
                    FoundationFaceBoundary::Flux { heat_flow_w } => heat_flow_w / face_area,
                    FoundationFaceBoundary::Temperature { .. } => 0.0,
                };
                for (ix, &weight) in self.geometry.floor_cell_weights.iter().enumerate() {
                    let idx = iz * self.geometry.nx + ix;
                    let t_cell = self.state.temperatures[idx];
                    let insulation_r = self.geometry.floor_insulation_r[ix];
                    let flux_density = if let Some((temperature_c, surface_resistance_m2_k_w)) =
                        temperature_boundary
                    {
                        let r_total = surface_resistance_m2_k_w + insulation_r + half_res;
                        (temperature_c - t_cell) / r_total
                    } else {
                        uniform_flux_density
                    };
                    let t_face = t_cell + flux_density * (half_res + insulation_r);
                    weighted_sum += t_face * weight;
                }
                self.geometry.floor_weight_sum
            }
            FoundationFace::Wall => {
                let ix = self.geometry.ix_perimeter;
                let half_res = self.geometry.half_wall_cell_resistance_m2_k_w();
                let face_area = self.geometry.wall_face_area_m2();
                let insulation_r = self.geometry.basement_wall_r_m2_k_w;
                let uniform_flux_density = match boundary {
                    FoundationFaceBoundary::Flux { heat_flow_w } => heat_flow_w / face_area,
                    FoundationFaceBoundary::Temperature { .. } => 0.0,
                };
                for (iz, &weight) in self.geometry.wall_cell_weights.iter().enumerate() {
                    let idx = iz * self.geometry.nx + ix;
                    let t_cell = self.state.temperatures[idx];
                    let flux_density = if let Some((temperature_c, surface_resistance_m2_k_w)) =
                        temperature_boundary
                    {
                        let r_total = surface_resistance_m2_k_w + insulation_r + half_res;
                        (temperature_c - t_cell) / r_total
                    } else {
                        uniform_flux_density
                    };
                    let t_face = t_cell + flux_density * (half_res + insulation_r);
                    weighted_sum += t_face * weight;
                }
                self.geometry.wall_weight_sum
            }
        };
        debug_assert!(
            area_sum > 0.0 && area_sum.is_finite(),
            "construction validated positive finite foundation face weights"
        );
        weighted_sum / area_sum
    }

    fn step_adi(
        &mut self,
        dt_s: f64,
        top_boundary_g: &[f64],
        top_boundary_teff: &[f64],
    ) -> StepOutcome {
        let geometry = &self.geometry;
        let state = &mut self.state;
        let floor_boundary = state.face_boundaries[0];
        let wall_boundary = state.face_boundaries[1];
        ensure_step_factors(geometry, state, dt_s, floor_boundary, wall_boundary);
        let boundaries = StepBoundaryValues::from_boundaries(floor_boundary, wall_boundary);
        let inv_dt = 1.0 / dt_s;
        let nx = geometry.nx;
        let nz = geometry.nz;
        let ix_p = geometry.ix_perimeter;
        let iz_f = geometry.iz_floor;
        let State {
            temperatures,
            scratch_star,
            step_factors,
            ..
        } = state;
        let factors: &StepFactors = step_factors;
        let ctx = SweepContext {
            geometry,
            top_boundary_g,
            top_boundary_teff,
            factors,
            boundaries,
        };
        let wall_start = wall_start_boundary(geometry, boundaries, factors);

        // x-implicit half step: each active row is normalized by `dz[iz]`,
        // which factors its tridiagonal matrix into one of three 1D row
        // types whose Thomas factors are cached for the current step key.
        let bottom = nz - 1;
        let mut exceptional_rows = [0, iz_f, bottom];
        exceptional_rows.sort_unstable();
        let mut previous_row = usize::MAX;
        for iz in exceptional_rows {
            if iz == previous_row {
                continue;
            }
            previous_row = iz;
            let row = geometry.row_geometry(iz);
            let ix_start = row.ix_start;
            let line_len = nx - ix_start;
            let row_factors = if iz < iz_f {
                &ctx.factors.x_wall
            } else if row.has_vertical_edge {
                &ctx.factors.x_vertical
            } else {
                &ctx.factors.x_plain
            };
            let base = iz * nx;
            let row_temperatures = &temperatures[base + ix_start..base + nx];
            let row_scratch = &mut scratch_star[base + ix_start..base + nx];
            let mut previous_dprime = 0.0;
            for (k, scratch_slot) in row_scratch.iter_mut().enumerate() {
                let ix = ix_start + k;
                let rhs_delta = x_delta_rhs_unit(&ctx, temperatures, ix, row);
                let dprime =
                    (rhs_delta - row_factors.lower[k] * previous_dprime) * row_factors.inv_denom[k];
                *scratch_slot = dprime;
                previous_dprime = dprime;
            }
            let mut next_delta = 0.0;
            for k in (0..line_len).rev() {
                let delta = row_scratch[k] - row_factors.cprime[k] * next_delta;
                row_scratch[k] = row_temperatures[k] + delta;
                next_delta = delta;
            }
        }

        // Wall rows below grade (excluding the exceptional top row) share the
        // wall-row factors and active x range.
        if iz_f > 1 {
            x_sweep_group(
                geometry,
                temperatures,
                scratch_star,
                &ctx.factors.x_wall,
                1,
                iz_f,
                ix_p,
                wall_start,
            );
        }
        // Lower rows exclude the exceptional floor row, the top row, and the
        // bottom row handled with the generic boundary path above.
        let fast_start = if iz_f == 0 { 1 } else { iz_f + 1 };
        if fast_start < bottom {
            let v_start = fast_start.max(geometry.vertical_edge_start_row);
            let v_end = bottom.min(geometry.vertical_edge_end_row);
            if fast_start < v_start {
                x_sweep_group(
                    geometry,
                    temperatures,
                    scratch_star,
                    &ctx.factors.x_plain,
                    fast_start,
                    v_start,
                    0,
                    RowStartBoundary::None,
                );
            }
            if v_start < v_end {
                x_sweep_group(
                    geometry,
                    temperatures,
                    scratch_star,
                    &ctx.factors.x_vertical,
                    v_start,
                    v_end,
                    0,
                    RowStartBoundary::None,
                );
            }
            let plain_start = v_end.max(v_start).max(fast_start);
            if plain_start < bottom {
                x_sweep_group(
                    geometry,
                    temperatures,
                    scratch_star,
                    &ctx.factors.x_plain,
                    plain_start,
                    bottom,
                    0,
                    RowStartBoundary::None,
                );
            }
        }
        // Accumulate x-boundary Robin energy evaluated at T*.
        let mut x_robin_rate = 0.0;
        if geometry.below_grade_depth_m > 0.0
            && let Some(wall_temp_c) = boundaries.wall_temp_c
        {
            let wall_robin_unit = ctx.factors.wall_robin_unit;
            for iz in 0..iz_f {
                let g = geometry.dz[iz] * wall_robin_unit;
                let t_star = scratch_star[iz * nx + ix_p];
                x_robin_rate += g * (wall_temp_c - t_star);
            }
        }

        // Accumulate z-boundary Robin rate at T^n before overwriting.
        let mut z_robin_old_rate = 0.0;
        if let Some(floor_temp_c) = boundaries.floor_temp_c {
            for ix in 0..ix_p {
                let g = geometry.dx[ix] * ctx.factors.floor_robin_unit[ix];
                z_robin_old_rate += g * (floor_temp_c - temperatures[iz_f * nx + ix]);
            }
        }
        for ((&g, &t_eff), &t_soil) in ctx.top_boundary_g[ix_p..nx]
            .iter()
            .zip(ctx.top_boundary_teff[ix_p..nx].iter())
            .zip(temperatures[ix_p..nx].iter())
        {
            z_robin_old_rate += g * (t_eff - t_soil);
        }

        // z-implicit half step: each column is normalized by `dx[ix]`. Rows
        // below the top active row share one interior tridiagonal factor pair;
        // the time-varying grade top row and the floor top row are eliminated
        // last, then back-substitution runs in place in `temperatures`.
        let common_start = (iz_f + 1).max(1);
        for iz in (common_start..nz).rev() {
            let upper = if iz + 1 < nz {
                -0.5 * geometry.inv_rz[iz + 1]
            } else {
                0.0
            };
            let inv_denom = ctx.factors.z_inv_denom[iz];
            let star_row = &scratch_star[iz * nx..(iz + 1) * nx];
            let star_up = &scratch_star[(iz - 1) * nx..iz * nx];
            let star_down = if iz + 1 < nz {
                &scratch_star[(iz + 1) * nx..(iz + 2) * nx]
            } else {
                star_row
            };
            let (before, rest) = temperatures.split_at_mut((iz + 1) * nx);
            let out_row = &mut before[iz * nx..(iz + 1) * nx];
            let d_below: &[f64] = if rest.len() >= nx {
                &rest[..nx]
            } else {
                star_row
            };
            let row_factors = if geometry.row_has_vertical_edge(iz) {
                &ctx.factors.x_vertical
            } else {
                &ctx.factors.x_plain
            };
            let z_up_weight = 0.5 * geometry.inv_rz[iz];
            let z_down_weight = if iz + 1 < nz {
                0.5 * geometry.inv_rz[iz + 1]
            } else {
                0.0
            };
            z_sweep_fast_row(
                geometry,
                geometry.dz[iz],
                star_row,
                star_up,
                star_down,
                d_below,
                out_row,
                row_factors,
                0,
                z_up_weight,
                z_down_weight,
                upper,
                inv_denom,
                RowStartBoundary::None,
            );
        }

        if iz_f >= 1 {
            let floor_row = geometry.row_geometry(iz_f);
            let upper_floor = if iz_f + 1 < nz {
                -0.5 * geometry.inv_rz[iz_f + 1]
            } else {
                0.0
            };
            for ix in 0..ix_p {
                let rhs_delta = z_delta_rhs_unit(&ctx, scratch_star, ix, floor_row);
                let d_below = if iz_f + 1 < nz {
                    temperatures[(iz_f + 1) * nx + ix]
                } else {
                    0.0
                };
                temperatures[iz_f * nx + ix] =
                    (rhs_delta - upper_floor * d_below) * ctx.factors.floor_top_inv_denom[ix];
            }
            let inv_denom_common = ctx.factors.z_inv_denom[iz_f];
            for ix in ix_p..nx {
                let rhs_delta = z_delta_rhs_unit(&ctx, scratch_star, ix, floor_row);
                let d_below = if iz_f + 1 < nz {
                    temperatures[(iz_f + 1) * nx + ix]
                } else {
                    0.0
                };
                temperatures[iz_f * nx + ix] =
                    (rhs_delta - upper_floor * d_below) * inv_denom_common;
            }
            for iz in (1..iz_f).rev() {
                let upper = if iz + 1 < nz {
                    -0.5 * geometry.inv_rz[iz + 1]
                } else {
                    0.0
                };
                let inv_denom = ctx.factors.z_inv_denom[iz];
                let star_row = &scratch_star[iz * nx..(iz + 1) * nx];
                let star_up = &scratch_star[(iz - 1) * nx..iz * nx];
                let star_down = if iz + 1 < nz {
                    &scratch_star[(iz + 1) * nx..(iz + 2) * nx]
                } else {
                    star_row
                };
                let (before, rest) = temperatures.split_at_mut((iz + 1) * nx);
                let out_row = &mut before[iz * nx..(iz + 1) * nx];
                let d_below: &[f64] = if rest.len() >= nx {
                    &rest[..nx]
                } else {
                    star_row
                };
                let z_up_weight = 0.5 * geometry.inv_rz[iz];
                let z_down_weight = if iz + 1 < nz {
                    0.5 * geometry.inv_rz[iz + 1]
                } else {
                    0.0
                };
                z_sweep_fast_row(
                    geometry,
                    geometry.dz[iz],
                    star_row,
                    star_up,
                    star_down,
                    d_below,
                    out_row,
                    &ctx.factors.x_wall,
                    ix_p,
                    z_up_weight,
                    z_down_weight,
                    upper,
                    inv_denom,
                    wall_start,
                );
            }
        }

        // Top active row: grade columns use the time-varying grade boundary,
        // while slab floor columns use the cached floor top factor.
        let upper_top = if nz > 1 {
            -0.5 * geometry.inv_rz[1]
        } else {
            0.0
        };
        let top_row = geometry.row_geometry(0);
        if iz_f == 0 {
            for ix in 0..ix_p {
                let rhs_delta = z_delta_rhs_unit(&ctx, scratch_star, ix, top_row);
                let d_below = if nz > 1 { temperatures[nx + ix] } else { 0.0 };
                temperatures[ix] =
                    (rhs_delta - upper_top * d_below) * ctx.factors.floor_top_inv_denom[ix];
            }
        }
        let e_top_below = if nz > 1 { ctx.factors.z_e[1] } else { 0.0 };
        let neighbor_below = if nz > 1 { geometry.inv_rz[1] } else { 0.0 };
        for ix in ix_p..nx {
            let rhs_delta = z_delta_rhs_unit(&ctx, scratch_star, ix, top_row);
            let d_below = if nz > 1 { temperatures[nx + ix] } else { 0.0 };
            let grade_unit = ctx.top_boundary_g[ix] * geometry.inv_dx[ix];
            let diag = geometry.capacity_scale * geometry.dz[0] * inv_dt
                + 0.5 * (neighbor_below + grade_unit);
            let denom = diag - upper_top * e_top_below;
            temperatures[ix] = (rhs_delta - upper_top * d_below) / denom;
        }

        // Back-substitute the saved bottom-up relations in place.
        for iz in 1..nz {
            let e = ctx.factors.z_e[iz];
            let (above_rows, current) = temperatures.split_at_mut(iz * nx);
            let current_row = &mut current[..nx];
            let above_row = &above_rows[(iz - 1) * nx..iz * nx];
            let mut ix = ix_p;
            while ix + 1 < nx {
                let v0 = current_row[ix] - e * above_row[ix];
                let v1 = current_row[ix + 1] - e * above_row[ix + 1];
                current_row[ix] = v0;
                current_row[ix + 1] = v1;
                ix += 2;
            }
            if ix < nx {
                current_row[ix] -= e * above_row[ix];
            }
        }
        for iz in (iz_f + 1)..nz {
            let e = ctx.factors.z_e[iz];
            let (above_rows, current) = temperatures.split_at_mut(iz * nx);
            let current_row = &mut current[..nx];
            let above_row = &above_rows[(iz - 1) * nx..iz * nx];
            let mut ix = 0usize;
            while ix + 1 < ix_p {
                let v0 = current_row[ix] - e * above_row[ix];
                let v1 = current_row[ix + 1] - e * above_row[ix + 1];
                current_row[ix] = v0;
                current_row[ix + 1] = v1;
                ix += 2;
            }
            if ix < ix_p {
                current_row[ix] -= e * above_row[ix];
            }
        }
        for iz in 0..nz {
            let start = geometry.active_ix_start(iz);
            let active_row = &mut temperatures[iz * nx + start..(iz + 1) * nx];
            let star_active = &scratch_star[iz * nx + start..(iz + 1) * nx];
            let mut i = 0usize;
            while i + 1 < active_row.len() {
                let v0 = active_row[i] + star_active[i];
                let v1 = active_row[i + 1] + star_active[i + 1];
                active_row[i] = v0;
                active_row[i + 1] = v1;
                i += 2;
            }
            if i < active_row.len() {
                active_row[i] += star_active[i];
            }
        }

        // Accumulate z-boundary Robin rate at T^{n+1}.
        let mut z_robin_new_rate = 0.0;
        if let Some(floor_temp_c) = boundaries.floor_temp_c {
            for ix in 0..ix_p {
                let g = geometry.dx[ix] * ctx.factors.floor_robin_unit[ix];
                z_robin_new_rate += g * (floor_temp_c - temperatures[iz_f * nx + ix]);
            }
        }
        for ((&g, &t_eff), &t_soil) in ctx.top_boundary_g[ix_p..nx]
            .iter()
            .zip(ctx.top_boundary_teff[ix_p..nx].iter())
            .zip(temperatures[ix_p..nx].iter())
        {
            z_robin_new_rate += g * (t_eff - t_soil);
        }

        let flux_source_total = ctx.boundaries.floor_flux_w.unwrap_or(0.0)
            + if geometry.below_grade_depth_m > 0.0 {
                ctx.boundaries.wall_flux_w.unwrap_or(0.0)
            } else {
                0.0
            };
        let net_boundary_energy_j =
            dt_s * (x_robin_rate + 0.5 * (z_robin_old_rate + z_robin_new_rate) + flux_source_total);
        StepOutcome {
            net_boundary_energy_j,
        }
    }

    fn solve_nonlinear_banded_with_scratch(
        &mut self,
        dt_s: Option<f64>,
        forcing: &GradeForcing,
        scratch: &mut BandedScratch,
    ) -> Result<usize, Kiva2DError> {
        self.ensure_grade_scratch();
        let iterations = {
            let geometry = &self.geometry;
            let state = &mut self.state;
            solve_nonlinear_banded_system(geometry, state, dt_s, forcing, scratch)?
        };
        self.update_interface_temperatures();
        Ok(iterations)
    }
}

impl Geometry {
    fn active_ix_start(&self, iz: usize) -> usize {
        if iz < self.iz_floor {
            self.ix_perimeter
        } else {
            0
        }
    }

    fn capacity(&self, ix: usize, iz: usize) -> f64 {
        self.capacity_scale * self.dx[ix] * self.dz[iz]
    }

    fn has_vertical_edge(&self) -> bool {
        self.vertical_edge_start_row < self.vertical_edge_end_row
    }

    fn row_has_vertical_edge(&self, iz: usize) -> bool {
        iz >= self.vertical_edge_start_row && iz < self.vertical_edge_end_row
    }

    fn row_geometry(&self, iz: usize) -> RowGeometry {
        RowGeometry {
            iz,
            ix_start: self.active_ix_start(iz),
            has_vertical_edge: self.row_has_vertical_edge(iz),
            has_above_row: iz > 0,
            above_all_columns: iz > self.iz_floor,
            has_below_row: iz + 1 < self.nz,
        }
    }

    fn half_floor_cell_resistance_m2_k_w(&self) -> f64 {
        0.5 * self.dz[self.iz_floor] / self.soil_conductivity_w_m_k
    }

    fn half_wall_cell_resistance_m2_k_w(&self) -> f64 {
        0.5 * self.dx[self.ix_perimeter] / self.soil_conductivity_w_m_k
    }

    fn floor_robin_conductance(&self, ix: usize, boundary_r: f64) -> f64 {
        let resistance =
            boundary_r + self.floor_insulation_r[ix] + self.half_floor_cell_resistance_m2_k_w();
        (self.dx[ix] * self.exposed_perimeter_m) / resistance
    }

    fn wall_robin_conductance(&self, iz: usize, boundary_r: f64) -> f64 {
        let resistance =
            boundary_r + self.basement_wall_r_m2_k_w + self.half_wall_cell_resistance_m2_k_w();
        (self.dz[iz] * self.exposed_perimeter_m) / resistance
    }

    fn floor_face_area_m2(&self) -> f64 {
        self.floor_face_length_m * self.exposed_perimeter_m
    }

    fn wall_face_area_m2(&self) -> f64 {
        self.wall_face_length_m * self.exposed_perimeter_m
    }
}

fn validate_config(config: &GroundDomain2DConfig) -> Result<(), Kiva2DError> {
    require_finite("area_m2", config.area_m2)?;
    require_positive("area_m2", config.area_m2)?;
    require_finite("exposed_perimeter_m", config.exposed_perimeter_m)?;
    require_positive("exposed_perimeter_m", config.exposed_perimeter_m)?;
    require_finite("below_grade_depth_m", config.below_grade_depth_m)?;
    if config.below_grade_depth_m < 0.0 || config.below_grade_depth_m >= KIVA_DEEP_GROUND_DEPTH_M {
        return Err(Kiva2DError::BelowGradeDepthOutOfRange {
            value: config.below_grade_depth_m,
            domain_depth_m: KIVA_DEEP_GROUND_DEPTH_M,
        });
    }
    require_finite("soil_conductivity_w_m_k", config.soil_conductivity_w_m_k)?;
    require_positive("soil_conductivity_w_m_k", config.soil_conductivity_w_m_k)?;
    require_finite(
        "soil_diffusivity_m2_per_day",
        config.soil_diffusivity_m2_per_day,
    )?;
    require_positive(
        "soil_diffusivity_m2_per_day",
        config.soil_diffusivity_m2_per_day,
    )?;
    if let Some(capacity) = config.soil_volumetric_heat_capacity_j_m3_k {
        require_finite("soil_volumetric_heat_capacity_j_m3_k", capacity)?;
        require_positive("soil_volumetric_heat_capacity_j_m3_k", capacity)?;
    }
    let capacity = derived_capacity(config)?;
    if !capacity.is_finite() {
        return Err(Kiva2DError::NonFinite {
            field: "soil_volumetric_heat_capacity_j_m3_k",
            value: capacity,
        });
    }
    if capacity <= 0.0 {
        return Err(Kiva2DError::NotPositive {
            field: "soil_volumetric_heat_capacity_j_m3_k",
            value: capacity,
        });
    }
    validate_insulation(&config.insulation)?;
    validate_grade(&config.grade)?;
    validate_mesh(&config.mesh)?;
    require_finite("initial_temperature_c", config.initial_temperature_c)?;
    require_above_absolute_zero("initial_temperature_c", config.initial_temperature_c)?;
    Ok(())
}

fn derived_capacity(config: &GroundDomain2DConfig) -> Result<f64, Kiva2DError> {
    match config.soil_volumetric_heat_capacity_j_m3_k {
        Some(value) => Ok(value),
        None => {
            Ok(config.soil_conductivity_w_m_k * SECONDS_PER_DAY
                / config.soil_diffusivity_m2_per_day)
        }
    }
}

fn validate_insulation(insulation: &FoundationInsulation) -> Result<(), Kiva2DError> {
    require_finite("whole_slab_r_m2_k_w", insulation.whole_slab_r_m2_k_w)?;
    require_non_negative("whole_slab_r_m2_k_w", insulation.whole_slab_r_m2_k_w)?;
    require_finite("basement_wall_r_m2_k_w", insulation.basement_wall_r_m2_k_w)?;
    require_non_negative("basement_wall_r_m2_k_w", insulation.basement_wall_r_m2_k_w)?;
    for (extent_field, r_field, edge) in [
        (
            "vertical_edge_insulation.extent_m",
            "vertical_edge_insulation.r_m2_k_w",
            insulation.vertical_edge_insulation,
        ),
        (
            "horizontal_edge_insulation.extent_m",
            "horizontal_edge_insulation.r_m2_k_w",
            insulation.horizontal_edge_insulation,
        ),
        (
            "under_slab_horizontal_insulation.extent_m",
            "under_slab_horizontal_insulation.r_m2_k_w",
            insulation.under_slab_horizontal_insulation,
        ),
    ] {
        let Some(edge) = edge else {
            continue;
        };
        require_finite(extent_field, edge.extent_m)?;
        require_positive(extent_field, edge.extent_m)?;
        require_finite(r_field, edge.r_m2_k_w)?;
        require_non_negative(r_field, edge.r_m2_k_w)?;
    }
    if insulation.horizontal_edge_insulation.is_some()
        && insulation.under_slab_horizontal_insulation.is_some()
    {
        return Err(Kiva2DError::UnsupportedCombinedHorizontalInsulation);
    }
    Ok(())
}

fn validate_grade(grade: &GradeProperties) -> Result<(), Kiva2DError> {
    require_finite("grade.solar_absorptance", grade.solar_absorptance)?;
    if !(0.0..=1.0).contains(&grade.solar_absorptance) {
        return Err(Kiva2DError::OutOfRange {
            field: "grade.solar_absorptance",
            value: grade.solar_absorptance,
            min: 0.0,
            max: 1.0,
        });
    }
    require_finite("grade.thermal_emissivity", grade.thermal_emissivity)?;
    if !(0.0..=1.0).contains(&grade.thermal_emissivity) {
        return Err(Kiva2DError::OutOfRange {
            field: "grade.thermal_emissivity",
            value: grade.thermal_emissivity,
            min: 0.0,
            max: 1.0,
        });
    }
    require_finite("grade.surface_roughness_m", grade.surface_roughness_m)?;
    require_non_negative("grade.surface_roughness_m", grade.surface_roughness_m)?;
    Ok(())
}

fn validate_mesh(mesh: &MeshConfig) -> Result<(), Kiva2DError> {
    require_finite("mesh.minimum_cell_size_m", mesh.minimum_cell_size_m)?;
    require_positive("mesh.minimum_cell_size_m", mesh.minimum_cell_size_m)?;
    for (field, value) in [
        ("mesh.x_growth_ratio", mesh.x_growth_ratio),
        ("mesh.z_growth_ratio", mesh.z_growth_ratio),
    ] {
        require_finite(field, value)?;
        if !(1.0..=KIVA_MAX_GRID_GROWTH_RATIO).contains(&value) {
            return Err(Kiva2DError::OutOfRange {
                field,
                value,
                min: 1.0,
                max: KIVA_MAX_GRID_GROWTH_RATIO,
            });
        }
    }
    Ok(())
}

fn build_geometry(config: &GroundDomain2DConfig) -> Result<Geometry, Kiva2DError> {
    let characteristic_length_m = config.area_m2 / config.exposed_perimeter_m;
    let soil_conductivity_w_m_k = config.soil_conductivity_w_m_k;
    let volumetric_heat_capacity_j_m3_k = derived_capacity(config)?;

    let inward_slab = graded_widths(
        characteristic_length_m,
        config.mesh.minimum_cell_size_m,
        config.mesh.x_growth_ratio,
    );
    let ix_perimeter = inward_slab.len();
    let outward_grade = graded_widths(
        KIVA_FAR_FIELD_WIDTH_M,
        config.mesh.minimum_cell_size_m,
        config.mesh.x_growth_ratio,
    );
    let mut dx = Vec::with_capacity(ix_perimeter + outward_grade.len());
    dx.extend(inward_slab.iter().rev().copied());
    dx.extend(outward_grade);
    let nx = dx.len();

    let (dz, iz_floor) = if config.below_grade_depth_m == 0.0 {
        (
            graded_widths(
                KIVA_DEEP_GROUND_DEPTH_M,
                config.mesh.minimum_cell_size_m,
                config.mesh.z_growth_ratio,
            ),
            0,
        )
    } else {
        let above_floor = graded_widths(
            config.below_grade_depth_m,
            config.mesh.minimum_cell_size_m,
            config.mesh.z_growth_ratio,
        );
        let below_floor_minimum = config
            .mesh
            .minimum_cell_size_m
            .max(above_floor.last().copied().unwrap_or(0.0) / KIVA_MAX_GRID_GROWTH_RATIO);
        let below_floor = graded_widths(
            KIVA_DEEP_GROUND_DEPTH_M - config.below_grade_depth_m,
            below_floor_minimum,
            config.mesh.z_growth_ratio,
        );
        let iz_floor = above_floor.len();
        let mut dz = Vec::with_capacity(iz_floor + below_floor.len());
        dz.extend(above_floor);
        dz.extend(below_floor);
        (dz, iz_floor)
    };
    let nz = dz.len();
    let exposed_perimeter_m = config.exposed_perimeter_m;
    let mut inv_rx = vec![0.0; nx];
    for ix in 1..nx {
        let resistance = 0.5 * (dx[ix - 1] + dx[ix]) / soil_conductivity_w_m_k;
        inv_rx[ix] = exposed_perimeter_m / resistance;
    }
    let mut inv_rz = vec![0.0; nz];
    for iz in 1..nz {
        let resistance = 0.5 * (dz[iz - 1] + dz[iz]) / soil_conductivity_w_m_k;
        inv_rz[iz] = exposed_perimeter_m / resistance;
    }
    let inv_dx: Vec<f64> = dx.iter().map(|&width| 1.0 / width).collect();
    let inv_dz: Vec<f64> = dz.iter().map(|&depth| 1.0 / depth).collect();
    let mut x_z_up_scale = vec![0.0; nz];
    let mut x_z_down_scale = vec![0.0; nz];
    for iz in 0..nz {
        x_z_up_scale[iz] = 0.5 * inv_dz[iz] * inv_rz[iz];
        if iz + 1 < nz {
            x_z_down_scale[iz] = 0.5 * inv_dz[iz] * inv_rz[iz + 1];
        }
    }

    let x_centers: Vec<f64> = {
        let mut centers = Vec::with_capacity(nx);
        let mut x = 0.0;
        for width in &dx {
            centers.push(x + 0.5 * width);
            x += width;
        }
        centers
    };
    let mut floor_insulation_r = vec![config.insulation.whole_slab_r_m2_k_w; ix_perimeter];
    let mut grade_insulation_r = vec![0.0; nx];
    let perimeter_x = characteristic_length_m;
    if let Some(edge) = config.insulation.under_slab_horizontal_insulation {
        for ix in 0..ix_perimeter {
            if x_centers[ix] >= perimeter_x - edge.extent_m {
                floor_insulation_r[ix] += edge.r_m2_k_w;
            }
        }
    }
    if let Some(edge) = config.insulation.horizontal_edge_insulation {
        for ix in ix_perimeter..nx {
            if x_centers[ix] <= perimeter_x + edge.extent_m {
                grade_insulation_r[ix] += edge.r_m2_k_w;
            }
        }
    }

    let z_centers: Vec<f64> = {
        let mut centers = Vec::with_capacity(nz);
        let mut z = 0.0;
        for depth in &dz {
            centers.push(z + 0.5 * depth);
            z += depth;
        }
        centers
    };
    let (vertical_edge_r, vertical_edge_start_row, vertical_edge_end_row) =
        match config.insulation.vertical_edge_insulation {
            Some(edge) => {
                let start_row = iz_floor;
                let end_row = z_centers
                    .iter()
                    .take_while(|&&z| z <= config.below_grade_depth_m + edge.extent_m)
                    .count();
                (edge.r_m2_k_w, start_row, end_row)
            }
            None => (0.0, 0, 0),
        };

    let inv_rx_vertical = {
        let resistance = 0.5 * (dx[ix_perimeter - 1] + dx[ix_perimeter]) / soil_conductivity_w_m_k
            + vertical_edge_r;
        exposed_perimeter_m / resistance
    };

    let floor_face_length_m: f64 = dx[..ix_perimeter].iter().sum();
    let wall_face_length_m: f64 = dz[..iz_floor].iter().sum();
    let inv_floor_face_length_m = 1.0 / floor_face_length_m;
    let inv_wall_face_length_m = if wall_face_length_m > 0.0 {
        1.0 / wall_face_length_m
    } else {
        0.0
    };
    let floor_cell_weights: Vec<f64> = dx[..ix_perimeter]
        .iter()
        .map(|&width| width * inv_floor_face_length_m)
        .collect();
    let wall_cell_weights: Vec<f64> = dz[..iz_floor]
        .iter()
        .map(|&depth| depth * inv_wall_face_length_m)
        .collect();
    let face_count = if config.below_grade_depth_m > 0.0 {
        2
    } else {
        1
    };
    // Validate the face areas and area weights once here so the per-step
    // interface-temperature reconstruction is infallible on every constructed
    // domain and `advance` does no fallible work after its state mutation.
    let floor_face_area_m2 = floor_face_length_m * exposed_perimeter_m;
    require_finite("floor_face_area_m2", floor_face_area_m2)?;
    require_positive("floor_face_area_m2", floor_face_area_m2)?;
    let floor_weight_sum: f64 = floor_cell_weights.iter().sum();
    require_finite("floor_face_weights", floor_weight_sum)?;
    require_positive("floor_face_weights", floor_weight_sum)?;
    let wall_weight_sum: f64 = if face_count > 1 {
        let wall_face_area_m2 = wall_face_length_m * exposed_perimeter_m;
        require_finite("wall_face_area_m2", wall_face_area_m2)?;
        require_positive("wall_face_area_m2", wall_face_area_m2)?;
        let wall_weight_sum: f64 = wall_cell_weights.iter().sum();
        require_finite("wall_face_weights", wall_weight_sum)?;
        require_positive("wall_face_weights", wall_weight_sum)?;
        wall_weight_sum
    } else {
        0.0
    };
    let active_cell_count = nx * nz - ix_perimeter * iz_floor;

    Ok(Geometry {
        nx,
        nz,
        ix_perimeter,
        iz_floor,
        active_cell_count,
        face_count,
        dx,
        dz,
        inv_rx,
        inv_rz,
        inv_dx,
        inv_dz,
        x_z_up_scale,
        x_z_down_scale,
        floor_insulation_r,
        grade_insulation_r,
        floor_cell_weights,
        wall_cell_weights,
        floor_weight_sum,
        wall_weight_sum,
        inv_rx_vertical,
        vertical_edge_start_row,
        vertical_edge_end_row,
        soil_conductivity_w_m_k,
        volumetric_heat_capacity_j_m3_k,
        capacity_scale: volumetric_heat_capacity_j_m3_k * config.exposed_perimeter_m,
        exposed_perimeter_m,
        characteristic_length_m,
        floor_face_length_m,
        wall_face_length_m,
        inv_floor_face_length_m,
        inv_wall_face_length_m,
        below_grade_depth_m: config.below_grade_depth_m,
        basement_wall_r_m2_k_w: config.insulation.basement_wall_r_m2_k_w,
        grade_solar_absorptance: config.grade.solar_absorptance,
        grade_thermal_emissivity: config.grade.thermal_emissivity,
        grade_roughness: config.grade.roughness_class(),
        soil_diffusivity_m2_per_day: soil_conductivity_w_m_k / volumetric_heat_capacity_j_m3_k
            * SECONDS_PER_DAY,
    })
}

fn graded_widths(length_m: f64, minimum_cell_size_m: f64, growth_ratio: f64) -> Vec<f64> {
    if length_m <= 0.0 {
        return Vec::new();
    }
    if growth_ratio <= 1.0 {
        let count = ((length_m / minimum_cell_size_m).floor() as usize).max(1);
        let width = length_m / count as f64;
        return vec![width; count];
    }
    let ratio_limit = length_m / minimum_cell_size_m;
    let mut count = 1usize;
    let mut series = 1.0f64;
    let mut power = 1.0f64;
    loop {
        let next_power = power * growth_ratio;
        let next_series = series + next_power;
        if next_series <= ratio_limit {
            count += 1;
            series = next_series;
            power = next_power;
        } else {
            break;
        }
    }
    let first = length_m / series;
    let mut widths = Vec::with_capacity(count);
    let mut width = first;
    let mut accumulated = 0.0;
    for index in 0..count {
        if index + 1 == count {
            widths.push((length_m - accumulated).max(0.0));
        } else {
            widths.push(width);
            accumulated += width;
            width *= growth_ratio;
        }
    }
    widths
}

#[inline(always)]
fn x_face_factor(geometry: &Geometry, face_ix: usize, row_has_vertical_edge: bool) -> f64 {
    if row_has_vertical_edge && face_ix == geometry.ix_perimeter {
        geometry.inv_rx_vertical
    } else {
        geometry.inv_rx[face_ix]
    }
}

struct SweepContext<'a> {
    geometry: &'a Geometry,
    top_boundary_g: &'a [f64],
    top_boundary_teff: &'a [f64],
    factors: &'a StepFactors,
    boundaries: StepBoundaryValues,
}

#[derive(Debug, Clone, Copy)]
enum RowStartBoundary {
    None,
    Conductance { half_g: f64, temp_c: f64 },
    Source { half_q: f64 },
}

impl RowStartBoundary {
    #[inline(always)]
    fn unscaled_term(self, cell_temp_c: f64) -> f64 {
        match self {
            Self::None => 0.0,
            Self::Conductance { half_g, temp_c } => half_g * (temp_c - cell_temp_c),
            Self::Source { half_q } => half_q,
        }
    }

    #[inline(always)]
    fn z_term(self, cell_temp_c: f64, dz_inv_dx: f64) -> f64 {
        dz_inv_dx * self.unscaled_term(cell_temp_c)
    }
}

fn wall_start_boundary(
    geometry: &Geometry,
    boundaries: StepBoundaryValues,
    factors: &StepFactors,
) -> RowStartBoundary {
    if let Some(temp_c) = boundaries.wall_temp_c {
        RowStartBoundary::Conductance {
            half_g: 0.5 * factors.wall_robin_unit,
            temp_c,
        }
    } else if let Some(q) = boundaries.wall_flux_w {
        RowStartBoundary::Source {
            half_q: 0.5 * q * geometry.inv_wall_face_length_m,
        }
    } else {
        RowStartBoundary::None
    }
}

#[allow(clippy::too_many_arguments)]
#[inline]
fn z_sweep_fast_row(
    geometry: &Geometry,
    dz: f64,
    star_row: &[f64],
    star_up: &[f64],
    star_down: &[f64],
    d_below: &[f64],
    out_row: &mut [f64],
    row_factors: &RowFactors,
    ix_start: usize,
    z_up_weight: f64,
    z_down_weight: f64,
    upper: f64,
    inv_denom: f64,
    start_boundary: RowStartBoundary,
) {
    let nx = geometry.nx;
    let len = nx - ix_start;
    let star_active = &star_row[ix_start..nx];
    let up_active = &star_up[ix_start..nx];
    let down_active = &star_down[ix_start..nx];
    let below_active = &d_below[ix_start..nx];
    let inv_dx_active = &geometry.inv_dx[ix_start..nx];
    let out_active = &mut out_row[ix_start..nx];
    let lower = &row_factors.lower;

    let t0 = star_active[0];
    let dz_inv_dx0 = dz * inv_dx_active[0];
    let mut rhs0 = if len > 1 {
        -dz_inv_dx0 * lower[1] * (star_active[1] - t0)
    } else {
        0.0
    };
    rhs0 += z_up_weight * (up_active[0] - t0) + z_down_weight * (down_active[0] - t0);
    rhs0 += start_boundary.z_term(t0, dz_inv_dx0);
    out_active[0] = (rhs0 - upper * below_active[0]) * inv_denom;

    if len > 2 {
        let star_windows = star_active.windows(3);
        let up_mid = &up_active[1..len - 1];
        let down_mid = &down_active[1..len - 1];
        let below_mid = &below_active[1..len - 1];
        let inv_dx_mid = &inv_dx_active[1..len - 1];
        let lower_left = &lower[1..len - 1];
        let lower_right = &lower[2..len];
        let out_mid = &mut out_active[1..len - 1];
        for (((((((w, &u), &d), &below), &inv_dx_cell), &ll), &lr), slot) in star_windows
            .zip(up_mid.iter())
            .zip(down_mid.iter())
            .zip(below_mid.iter())
            .zip(inv_dx_mid.iter())
            .zip(lower_left.iter())
            .zip(lower_right.iter())
            .zip(out_mid.iter_mut())
        {
            let t_left = w[0];
            let t_old = w[1];
            let t_right = w[2];
            let dz_inv_dx = dz * inv_dx_cell;
            let mut rhs = dz_inv_dx * (-ll * (t_left - t_old) - lr * (t_right - t_old));
            rhs += z_up_weight * (u - t_old) + z_down_weight * (d - t_old);
            *slot = (rhs - upper * below) * inv_denom;
        }
    }

    if len > 1 {
        let k = len - 1;
        let t_last = star_active[k];
        let dz_inv_dx = dz * inv_dx_active[k];
        let mut rhs_last = -dz_inv_dx * lower[k] * (star_active[k - 1] - t_last);
        rhs_last +=
            z_up_weight * (up_active[k] - t_last) + z_down_weight * (down_active[k] - t_last);
        out_active[k] = (rhs_last - upper * below_active[k]) * inv_denom;
    }
}

#[allow(clippy::too_many_arguments)]
#[inline]
fn x_sweep_group(
    geometry: &Geometry,
    temperatures: &[f64],
    scratch_star: &mut [f64],
    row_factors: &RowFactors,
    iz_start: usize,
    iz_end: usize,
    ix_start: usize,
    start_boundary: RowStartBoundary,
) {
    if iz_start >= iz_end {
        return;
    }
    let nx = geometry.nx;
    let len = nx - ix_start;
    let lower = &row_factors.lower;
    let inv_denom = &row_factors.inv_denom;
    let cprime = &row_factors.cprime;
    let up_rows = &temperatures[(iz_start - 1) * nx..(iz_end - 1) * nx];
    let center_rows = &temperatures[iz_start * nx..iz_end * nx];
    let down_rows = &temperatures[(iz_start + 1) * nx..(iz_end + 1) * nx];
    let up_scales = &geometry.x_z_up_scale[iz_start..iz_end];
    let down_scales = &geometry.x_z_down_scale[iz_start..iz_end];
    let out_rows = &mut scratch_star[iz_start * nx..iz_end * nx];

    if len == 1 {
        let ix = ix_start;
        let dx = geometry.dx[ix];
        let inv = inv_denom[0];
        let boundary = start_boundary;
        for ((((up_row, center_row), down_row), (&zu, &zd)), out_row) in up_rows
            .chunks_exact(nx)
            .zip(center_rows.chunks_exact(nx))
            .zip(down_rows.chunks_exact(nx))
            .zip(up_scales.iter().zip(down_scales.iter()))
            .zip(out_rows.chunks_exact_mut(nx))
        {
            let t = center_row[ix];
            let rhs =
                dx * (zu * (up_row[ix] - t) + zd * (down_row[ix] - t)) + boundary.unscaled_term(t);
            out_row[ix] = center_row[ix] + rhs * inv;
        }
        return;
    }

    // k = 0: no left neighbour or previous dprime.
    {
        let ix = ix_start;
        let dx = geometry.dx[ix];
        let right_lower = lower[1];
        let inv = inv_denom[0];
        let boundary = start_boundary;
        for ((((up_row, center_row), down_row), (&zu, &zd)), out_row) in up_rows
            .chunks_exact(nx)
            .zip(center_rows.chunks_exact(nx))
            .zip(down_rows.chunks_exact(nx))
            .zip(up_scales.iter().zip(down_scales.iter()))
            .zip(out_rows.chunks_exact_mut(nx))
        {
            let t = center_row[ix];
            let rhs = dx * (zu * (up_row[ix] - t) + zd * (down_row[ix] - t))
                - right_lower * (center_row[ix + 1] - t)
                + boundary.unscaled_term(t);
            out_row[ix] = rhs * inv;
        }
    }
    // Middle cells: all four neighbours exist and previous dprime is present.
    for k in 1..len - 1 {
        let ix = ix_start + k;
        let dx = geometry.dx[ix];
        let left_lower = lower[k];
        let right_lower = lower[k + 1];
        let inv = inv_denom[k];
        for ((((up_row, center_row), down_row), (&zu, &zd)), out_row) in up_rows
            .chunks_exact(nx)
            .zip(center_rows.chunks_exact(nx))
            .zip(down_rows.chunks_exact(nx))
            .zip(up_scales.iter().zip(down_scales.iter()))
            .zip(out_rows.chunks_exact_mut(nx))
        {
            let t = center_row[ix];
            let rhs = dx * (zu * (up_row[ix] - t) + zd * (down_row[ix] - t))
                - left_lower * (center_row[ix - 1] - t)
                - right_lower * (center_row[ix + 1] - t);
            let previous = out_row[ix - 1];
            out_row[ix] = (rhs - left_lower * previous) * inv;
        }
    }
    // Last cell: no right neighbour.
    {
        let k = len - 1;
        let ix = ix_start + k;
        let dx = geometry.dx[ix];
        let left_lower = lower[k];
        let inv = inv_denom[k];
        for ((((up_row, center_row), down_row), (&zu, &zd)), out_row) in up_rows
            .chunks_exact(nx)
            .zip(center_rows.chunks_exact(nx))
            .zip(down_rows.chunks_exact(nx))
            .zip(up_scales.iter().zip(down_scales.iter()))
            .zip(out_rows.chunks_exact_mut(nx))
        {
            let t = center_row[ix];
            let rhs = dx * (zu * (up_row[ix] - t) + zd * (down_row[ix] - t))
                - left_lower * (center_row[ix - 1] - t);
            let previous = out_row[ix - 1];
            out_row[ix] = (rhs - left_lower * previous) * inv;
        }
    }
    // Backward substitution, k descending across rows.
    {
        let k = len - 1;
        let ix = ix_start + k;
        for (out_row, center_row) in out_rows
            .chunks_exact_mut(nx)
            .zip(center_rows.chunks_exact(nx))
        {
            out_row[ix] += center_row[ix];
        }
    }
    for k in (0..len - 1).rev() {
        let ix = ix_start + k;
        let cp = cprime[k];
        for (out_row, center_row) in out_rows
            .chunks_exact_mut(nx)
            .zip(center_rows.chunks_exact(nx))
        {
            let next_delta = out_row[ix + 1] - center_row[ix + 1];
            let delta = out_row[ix] - cp * next_delta;
            out_row[ix] = center_row[ix] + delta;
        }
    }
}

#[inline(always)]
fn x_delta_rhs_unit(
    ctx: &SweepContext<'_>,
    temperatures: &[f64],
    ix: usize,
    row: RowGeometry,
) -> f64 {
    let geometry = ctx.geometry;
    let nx = geometry.nx;
    let iz = row.iz;
    let idx = iz * nx + ix;
    let t_old = temperatures[idx];
    let dx = geometry.dx[ix];
    let dx_inv_dz = dx * geometry.inv_dz[iz];
    let mut sum = 0.0;
    if row.has_above(ix, geometry.ix_perimeter) {
        let g_unit = dx_inv_dz * geometry.inv_rz[iz];
        sum += 0.5 * g_unit * (temperatures[idx - nx] - t_old);
    }
    if row.has_below_row {
        let g_unit = dx_inv_dz * geometry.inv_rz[iz + 1];
        sum += 0.5 * g_unit * (temperatures[idx + nx] - t_old);
    }
    if ix > row.ix_start {
        let g_unit = x_face_factor(geometry, ix, row.has_vertical_edge);
        sum += 0.5 * g_unit * (temperatures[idx - 1] - t_old);
    }
    if ix + 1 < nx {
        let g_unit = x_face_factor(geometry, ix + 1, row.has_vertical_edge);
        sum += 0.5 * g_unit * (temperatures[idx + 1] - t_old);
    }
    if ix < geometry.ix_perimeter && iz == geometry.iz_floor {
        if let Some(t_floor) = ctx.boundaries.floor_temp_c {
            let g_unit = ctx.factors.floor_robin_unit[ix] * dx_inv_dz;
            sum += 0.5 * g_unit * (t_floor - t_old);
        } else if let Some(q) = ctx.boundaries.floor_flux_w {
            sum += 0.5 * q * dx_inv_dz * geometry.inv_floor_face_length_m;
        }
    } else if iz == 0 && ix >= geometry.ix_perimeter {
        let g_unit = ctx.top_boundary_g[ix] * geometry.inv_dz[0];
        sum += 0.5 * g_unit * (ctx.top_boundary_teff[ix] - t_old);
    }
    if ix == geometry.ix_perimeter && iz < geometry.iz_floor {
        if let Some(t_wall) = ctx.boundaries.wall_temp_c {
            sum += 0.5 * ctx.factors.wall_robin_unit * (t_wall - t_old);
        } else if let Some(q) = ctx.boundaries.wall_flux_w {
            sum += 0.5 * q * geometry.inv_wall_face_length_m;
        }
    }
    sum
}

#[inline(always)]
fn z_delta_rhs_unit(
    ctx: &SweepContext<'_>,
    scratch_star: &[f64],
    ix: usize,
    row: RowGeometry,
) -> f64 {
    let geometry = ctx.geometry;
    let nx = geometry.nx;
    let iz = row.iz;
    let idx = iz * nx + ix;
    let t_star = scratch_star[idx];
    let dz = geometry.dz[iz];
    let dz_inv_dx = dz * geometry.inv_dx[ix];
    let mut sum = 0.0;
    if ix > row.ix_start {
        let g_unit = dz_inv_dx * x_face_factor(geometry, ix, row.has_vertical_edge);
        sum += 0.5 * g_unit * (scratch_star[idx - 1] - t_star);
    } else if ix == geometry.ix_perimeter && iz < geometry.iz_floor {
        if let Some(t_wall) = ctx.boundaries.wall_temp_c {
            let g_unit = dz_inv_dx * ctx.factors.wall_robin_unit;
            sum += 0.5 * g_unit * (t_wall - t_star);
        } else if let Some(q) = ctx.boundaries.wall_flux_w {
            sum += 0.5 * dz_inv_dx * q * geometry.inv_wall_face_length_m;
        }
    }
    if ix + 1 < nx {
        let g_unit = dz_inv_dx * x_face_factor(geometry, ix + 1, row.has_vertical_edge);
        sum += 0.5 * g_unit * (scratch_star[idx + 1] - t_star);
    }
    if row.has_above(ix, geometry.ix_perimeter) {
        let g_unit = geometry.inv_rz[iz];
        sum += 0.5 * g_unit * (scratch_star[idx - nx] - t_star);
    }
    if row.has_below_row {
        let g_unit = geometry.inv_rz[iz + 1];
        sum += 0.5 * g_unit * (scratch_star[idx + nx] - t_star);
    }
    if ix < geometry.ix_perimeter && iz == geometry.iz_floor {
        if let Some(t_floor) = ctx.boundaries.floor_temp_c {
            sum += 0.5 * ctx.factors.floor_robin_unit[ix] * (t_floor - t_star);
        } else if let Some(q) = ctx.boundaries.floor_flux_w {
            sum += 0.5 * q * geometry.inv_floor_face_length_m;
        }
    } else if iz == 0 && ix >= geometry.ix_perimeter {
        let g_unit = ctx.top_boundary_g[ix] * geometry.inv_dx[ix];
        sum += 0.5 * g_unit * (ctx.top_boundary_teff[ix] - t_star);
    }
    sum
}

fn prepare_grade_context(
    geometry: &Geometry,
    state: &mut State,
    forcing: &GradeForcing,
) -> Result<GradeStepContext, Kiva2DError> {
    let t_sky_k = forcing.sky_temp_c + CELSIUS_TO_KELVIN;
    if t_sky_k <= 0.0 {
        return Err(Kiva2DError::TemperatureBelowAbsoluteZero {
            field: "forcing.sky_temp_c",
            value_c: forcing.sky_temp_c,
        });
    }
    let wind_bits = forcing.local_wind_speed_m_s.to_bits();
    let forced_smooth_h = match state.cached_wind {
        Some((bits, value)) if bits == wind_bits => value,
        _ => {
            let value = doe2_mowitt_windward_h(forcing.local_wind_speed_m_s);
            state.cached_wind = Some((wind_bits, value));
            value
        }
    };
    let t_sky_k2 = t_sky_k * t_sky_k;
    let t_sky_k4 = t_sky_k2 * t_sky_k2;
    Ok(GradeStepContext {
        t_air: forcing.outdoor_air_temp_c,
        q_solar: geometry.grade_solar_absorptance * forcing.global_horizontal_solar_w_m2,
        t_sky_k4,
        eps_sigma: geometry.grade_thermal_emissivity * STEFAN_BOLTZMANN,
        four_eps_sigma: 4.0 * geometry.grade_thermal_emissivity * STEFAN_BOLTZMANN,
        forced_smooth_h,
        roughness: geometry.grade_roughness,
    })
}

fn grade_boundary_terms_prepared(
    context: &GradeStepContext,
    t_ref_c: f64,
    cell_area_m2: f64,
    half_cell_resistance_m2_k_w: f64,
    insulation_r_m2_k_w: f64,
) -> Result<(f64, f64), Kiva2DError> {
    let t_ref_k = t_ref_c + CELSIUS_TO_KELVIN;
    if t_ref_k <= 0.0 {
        return Err(Kiva2DError::TemperatureBelowAbsoluteZero {
            field: "soil_temperature_c",
            value_c: t_ref_c,
        });
    }
    let delta_t_k = (t_ref_c - context.t_air).abs();
    let above_hotter = t_ref_c > context.t_air;
    let h_conv = doe2_exterior_convection_coefficient_with_abs_cos(
        0.0,
        1.0,
        delta_t_k,
        above_hotter,
        context.forced_smooth_h,
        context.roughness,
    );
    let t_ref_k2 = t_ref_k * t_ref_k;
    let t_ref_k3 = t_ref_k2 * t_ref_k;
    let t_ref_k4 = t_ref_k2 * t_ref_k2;
    let h_rad = context.four_eps_sigma * t_ref_k3;
    let h_total = h_conv + h_rad;
    if !h_total.is_finite() {
        return Err(Kiva2DError::NonFinite {
            field: "grade_surface_conductance_w_m2_k",
            value: h_total,
        });
    }
    if h_total <= 0.0 {
        return Err(Kiva2DError::NotPositive {
            field: "grade_surface_conductance_w_m2_k",
            value: h_total,
        });
    }
    let q_ref = context.q_solar
        + h_conv * (context.t_air - t_ref_c)
        + context.eps_sigma * (context.t_sky_k4 - t_ref_k4);
    let effective_temp_c = t_ref_c + q_ref / h_total;
    let resistance_base_m2_k_w = half_cell_resistance_m2_k_w + insulation_r_m2_k_w;
    let conductance_w_k = (cell_area_m2 * h_total) / (resistance_base_m2_k_w * h_total + 1.0);
    if !effective_temp_c.is_finite() || !conductance_w_k.is_finite() {
        return Err(Kiva2DError::NonFinite {
            field: "grade_boundary_terms",
            value: effective_temp_c,
        });
    }
    Ok((conductance_w_k, effective_temp_c))
}

/// Derivative of the grade-cell residual `g(T)(T - t_eff(T))` with respect to
/// the cell temperature, excluding the `g` term already on the matrix
/// diagonal. The TARP derivative is singular near the temperature crossing and
/// can exceed the boundary conductance; when the correction is non-finite or
/// outside half the boundary conductance, fall back to zero (a Picard step) so
/// the Jacobian remains positive definite and deterministic.
fn grade_boundary_newton_extra(
    context: &GradeStepContext,
    t_ref_c: f64,
    cell_area_m2: f64,
    half_cell_resistance_m2_k_w: f64,
    insulation_r_m2_k_w: f64,
    conductance_w_k: f64,
    effective_temp_c: f64,
) -> f64 {
    let t_ref_k = t_ref_c + CELSIUS_TO_KELVIN;
    if !(t_ref_k.is_finite() && t_ref_k > 0.0) {
        return 0.0;
    }
    let resistance_base = half_cell_resistance_m2_k_w + insulation_r_m2_k_w;
    let h_from_conductance = conductance_w_k / (cell_area_m2 - conductance_w_k * resistance_base);
    if !(h_from_conductance.is_finite() && h_from_conductance > 0.0) {
        return 0.0;
    }
    let sample = doe2_exterior_convection_and_derivative(
        0.0,
        1.0,
        context.forced_smooth_h,
        context.roughness.factor(),
        t_ref_c,
        context.t_air,
    );
    let dh_conv = sample.dh_dt_surface_w_m2_k2;
    if !dh_conv.is_finite() {
        return 0.0;
    }
    let t_ref_k2 = t_ref_k * t_ref_k;
    let h_rad = context.four_eps_sigma * t_ref_k2 * t_ref_k;
    let h_total = h_from_conductance;
    let h_conv = h_total - h_rad;
    let dh_total = dh_conv + 3.0 * h_rad / t_ref_k;
    let boundary_resistance_factor = resistance_base * h_total + 1.0;
    let dg_dh = cell_area_m2 / (boundary_resistance_factor * boundary_resistance_factor);
    let dg = dg_dh * dh_total;
    let q_ref = (effective_temp_c - t_ref_c) * h_total;
    let dq_ref = dh_conv * (context.t_air - t_ref_c) - h_conv - h_rad;
    let dteff = 1.0 + (dq_ref * h_total - q_ref * dh_total) / (h_total * h_total);
    let extra = dg * (t_ref_c - effective_temp_c) - conductance_w_k * dteff;
    if extra.is_finite() && extra.abs() <= 0.5 * conductance_w_k {
        extra
    } else {
        0.0
    }
}

fn boundary_factor_key(boundary: FoundationFaceBoundary) -> u64 {
    match boundary {
        FoundationFaceBoundary::Temperature {
            surface_resistance_m2_k_w,
            ..
        } => surface_resistance_m2_k_w.to_bits(),
        FoundationFaceBoundary::Flux { .. } => u64::MAX,
    }
}

fn ensure_step_factors(
    geometry: &Geometry,
    state: &mut State,
    dt_s: f64,
    floor_boundary: FoundationFaceBoundary,
    wall_boundary: FoundationFaceBoundary,
) {
    let key = StepFactorKey {
        dt_bits: dt_s.to_bits(),
        floor_boundary_key: boundary_factor_key(floor_boundary),
        wall_boundary_key: boundary_factor_key(wall_boundary),
    };
    if state.step_factors.key == Some(key) {
        return;
    }
    rebuild_step_factors(
        geometry,
        &mut state.step_factors,
        dt_s,
        floor_boundary,
        wall_boundary,
        key,
    );
}

fn build_x_row_factors(
    geometry: &Geometry,
    factors: &mut RowFactors,
    start_ix: usize,
    line_len: usize,
    use_vertical_edge: bool,
    wall_diag_at_first: f64,
    inv_dt: f64,
) {
    if line_len == 0 {
        return;
    }
    factors.lower[line_len] = 0.0;
    let mut previous_cprime = 0.0;
    for k in 0..line_len {
        let ix = start_ix + k;
        let left = if k > 0 {
            x_face_factor(geometry, ix, use_vertical_edge)
        } else {
            0.0
        };
        let right = if k + 1 < line_len {
            x_face_factor(geometry, ix + 1, use_vertical_edge)
        } else {
            0.0
        };
        let wall_diag = if k == 0 { wall_diag_at_first } else { 0.0 };
        let diag =
            geometry.capacity_scale * geometry.dx[ix] * inv_dt + 0.5 * (left + right + wall_diag);
        let lower = if k > 0 { -0.5 * left } else { 0.0 };
        let upper = if k + 1 < line_len { -0.5 * right } else { 0.0 };
        let denom = if k == 0 {
            diag
        } else {
            diag - lower * previous_cprime
        };
        debug_assert!(
            denom.is_finite() && denom > 0.0,
            "ADI x-row Thomas pivot must be positive and finite"
        );
        let cprime = if k + 1 < line_len { upper / denom } else { 0.0 };
        factors.cprime[k] = cprime;
        factors.inv_denom[k] = 1.0 / denom;
        factors.lower[k] = lower;
        previous_cprime = cprime;
    }
}

fn rebuild_step_factors(
    geometry: &Geometry,
    factors: &mut StepFactors,
    dt_s: f64,
    floor_boundary: FoundationFaceBoundary,
    wall_boundary: FoundationFaceBoundary,
    key: StepFactorKey,
) {
    let inv_dt = 1.0 / dt_s;
    let nx = geometry.nx;
    let nz = geometry.nz;
    let ix_p = geometry.ix_perimeter;
    let iz_f = geometry.iz_floor;
    factors.wall_robin_unit = match wall_boundary {
        FoundationFaceBoundary::Temperature {
            surface_resistance_m2_k_w,
            ..
        } => {
            let resistance = surface_resistance_m2_k_w
                + geometry.basement_wall_r_m2_k_w
                + geometry.half_wall_cell_resistance_m2_k_w();
            geometry.exposed_perimeter_m / resistance
        }
        FoundationFaceBoundary::Flux { .. } => 0.0,
    };
    match floor_boundary {
        FoundationFaceBoundary::Temperature {
            surface_resistance_m2_k_w,
            ..
        } => {
            let half_resistance = geometry.half_floor_cell_resistance_m2_k_w();
            for ix in 0..ix_p {
                let resistance =
                    surface_resistance_m2_k_w + geometry.floor_insulation_r[ix] + half_resistance;
                factors.floor_robin_unit[ix] = geometry.exposed_perimeter_m / resistance;
            }
        }
        FoundationFaceBoundary::Flux { .. } => factors.floor_robin_unit.fill(0.0),
    }
    let wall_robin_unit = factors.wall_robin_unit;
    if iz_f > 0 {
        build_x_row_factors(
            geometry,
            &mut factors.x_wall,
            ix_p,
            nx - ix_p,
            false,
            wall_robin_unit,
            inv_dt,
        );
    }
    build_x_row_factors(geometry, &mut factors.x_plain, 0, nx, false, 0.0, inv_dt);
    if geometry.has_vertical_edge() {
        build_x_row_factors(geometry, &mut factors.x_vertical, 0, nx, true, 0.0, inv_dt);
    }

    let mut e_next = 0.0;
    factors.z_e[0] = 0.0;
    factors.z_inv_denom[0] = 0.0;
    for iz in (1..nz).rev() {
        let upper = if iz + 1 < nz {
            -0.5 * geometry.inv_rz[iz + 1]
        } else {
            0.0
        };
        let lower = -0.5 * geometry.inv_rz[iz];
        let neighbor_sum = geometry.inv_rz[iz]
            + if iz + 1 < nz {
                geometry.inv_rz[iz + 1]
            } else {
                0.0
            };
        let diag = geometry.capacity_scale * geometry.dz[iz] * inv_dt + 0.5 * neighbor_sum;
        let denom = diag - upper * e_next;
        debug_assert!(
            denom.is_finite() && denom > 0.0,
            "ADI z-column Thomas pivot must be positive and finite"
        );
        let e = lower / denom;
        factors.z_e[iz] = e;
        factors.z_inv_denom[iz] = 1.0 / denom;
        e_next = e;
    }

    let neighbor_down = if iz_f + 1 < nz {
        geometry.inv_rz[iz_f + 1]
    } else {
        0.0
    };
    let upper_floor = if iz_f + 1 < nz {
        -0.5 * neighbor_down
    } else {
        0.0
    };
    let e_below = if iz_f + 1 < nz {
        factors.z_e[iz_f + 1]
    } else {
        0.0
    };
    for ix in 0..ix_p {
        let diag = geometry.capacity_scale * geometry.dz[iz_f] * inv_dt
            + 0.5 * (neighbor_down + factors.floor_robin_unit[ix]);
        let denom = diag - upper_floor * e_below;
        debug_assert!(
            denom.is_finite() && denom > 0.0,
            "ADI floor-top Thomas pivot must be positive and finite"
        );
        factors.floor_top_inv_denom[ix] = 1.0 / denom;
    }
    factors.key = Some(key);
}

fn solve_nonlinear_banded_system(
    geometry: &Geometry,
    state: &mut State,
    dt_s: Option<f64>,
    forcing: &GradeForcing,
    scratch: &mut BandedScratch,
) -> Result<usize, Kiva2DError> {
    solve_nonlinear_banded_system_with_max_iterations(
        geometry,
        state,
        dt_s,
        forcing,
        scratch,
        SOLVER_MAX_OUTER_ITERATIONS,
    )
}

/// Run the baseline pass, then, only on [`Kiva2DError::SolverDidNotConverge`],
/// one direction-aware rescue pass from the untouched starting iterate.
/// `max_iterations` bounds each pass; production passes
/// [`SOLVER_MAX_OUTER_ITERATIONS`] and the returned count sums both passes.
fn solve_nonlinear_banded_system_with_max_iterations(
    geometry: &Geometry,
    state: &mut State,
    dt_s: Option<f64>,
    forcing: &GradeForcing,
    scratch: &mut BandedScratch,
    max_iterations: usize,
) -> Result<usize, Kiva2DError> {
    let nx = geometry.nx;
    let nz = geometry.nz;
    let bw = nx;
    let stride = bw + 1;
    let inv_dt = dt_s.map_or(0.0, |dt| 1.0 / dt);
    let context = prepare_grade_context(geometry, state, forcing)?;
    state.scratch_star.copy_from_slice(&state.temperatures);
    let ix_p = geometry.ix_perimeter;
    let iz_f = geometry.iz_floor;
    let floor_boundary = state.face_boundaries[0];
    let wall_boundary = state.face_boundaries[1];

    // Assemble the state-independent matrix, diagonal, and right-hand side
    // once per solve in the exact arithmetic order the per-iteration
    // assembly used. Inactive cavity rows stay identity rows. Grade-row
    // boundary terms depend only on the Newton iterate and are applied
    // inside the iteration loop.
    {
        let BandedScratch {
            matrix,
            diag_static,
            rhs_static,
            ..
        } = scratch;
        let temperatures = &state.temperatures;
        for iz in 0..nz {
            let row = geometry.row_geometry(iz);
            let ix_start = row.ix_start;
            let base = iz * nx;
            let matrix_row = &mut matrix[base * stride..(base + nx) * stride];
            let diag_row = &mut diag_static[base..base + nx];
            let rhs_row = &mut rhs_static[base..base + nx];
            for ((cell_row, diag_slot), rhs_slot) in matrix_row[..ix_start * stride]
                .chunks_exact_mut(stride)
                .zip(diag_row[..ix_start].iter_mut())
                .zip(rhs_row[..ix_start].iter_mut())
            {
                cell_row[0] = 1.0;
                cell_row[1] = 0.0;
                cell_row[nx] = 0.0;
                *diag_slot = 0.0;
                *rhs_slot = 0.0;
            }
            let temperatures_row = &temperatures[base..base + nx];
            let is_wall_row = iz < iz_f;
            let is_floor_row = iz == iz_f;
            let is_grade_row = iz == 0;
            for (k, (((cell_row, diag_slot), rhs_slot), &t_old)) in matrix_row[ix_start * stride..]
                .chunks_exact_mut(stride)
                .zip(diag_row[ix_start..].iter_mut())
                .zip(rhs_row[ix_start..].iter_mut())
                .zip(temperatures_row[ix_start..].iter())
                .enumerate()
            {
                let ix = ix_start + k;
                cell_row[0] = 0.0;
                cell_row[1] = 0.0;
                cell_row[nx] = 0.0;
                let storage = geometry.capacity(ix, iz) * inv_dt;
                let mut diag = storage;
                let mut rhs_val = storage * t_old;
                if ix > ix_start {
                    let g = geometry.dz[iz] * x_face_factor(geometry, ix, row.has_vertical_edge);
                    diag += g;
                    cell_row[1] = -g;
                } else if ix == ix_p && is_wall_row {
                    match wall_boundary {
                        FoundationFaceBoundary::Flux { heat_flow_w } => {
                            rhs_val +=
                                heat_flow_w * geometry.dz[iz] * geometry.inv_wall_face_length_m;
                        }
                        FoundationFaceBoundary::Temperature {
                            temperature_c,
                            surface_resistance_m2_k_w,
                        } => {
                            let g = geometry.wall_robin_conductance(iz, surface_resistance_m2_k_w);
                            diag += g;
                            rhs_val += g * temperature_c;
                        }
                    }
                }
                if ix + 1 < nx {
                    let g =
                        geometry.dz[iz] * x_face_factor(geometry, ix + 1, row.has_vertical_edge);
                    diag += g;
                }
                if row.has_above(ix, ix_p) {
                    let g = geometry.dx[ix] * geometry.inv_rz[iz];
                    diag += g;
                    cell_row[nx] = -g;
                }
                if row.has_below_row {
                    let g = geometry.dx[ix] * geometry.inv_rz[iz + 1];
                    diag += g;
                }
                let floor_cell = ix < ix_p && is_floor_row;
                let grade_cell = is_grade_row && ix >= ix_p;
                if floor_cell {
                    match floor_boundary {
                        FoundationFaceBoundary::Flux { heat_flow_w } => {
                            rhs_val +=
                                heat_flow_w * geometry.dx[ix] * geometry.inv_floor_face_length_m;
                        }
                        FoundationFaceBoundary::Temperature {
                            temperature_c,
                            surface_resistance_m2_k_w,
                        } => {
                            let g = geometry.floor_robin_conductance(ix, surface_resistance_m2_k_w);
                            diag += g;
                            rhs_val += g * temperature_c;
                        }
                    }
                } else if grade_cell {
                    // Applied per Newton iteration from the current iterate.
                }
                cell_row[0] = diag;
                *diag_slot = diag;
                *rhs_slot = rhs_val;
            }
        }
    }
    scratch.rhs.fill(0.0);

    match solve_nonlinear_banded_attempt(
        geometry,
        state,
        &context,
        scratch,
        DampingPolicy::Baseline,
        max_iterations,
    ) {
        Ok(iterations) => Ok(iterations),
        Err(Kiva2DError::SolverDidNotConverge {
            iterations: baseline_iterations,
            max_delta_k: baseline_max_delta_k,
        }) => {
            tracing::debug!(
                baseline_iterations,
                baseline_max_delta_k,
                "kiva 2d banded solver did not converge; retrying with direction-aware rescue damping"
            );
            state.scratch_star.copy_from_slice(&state.temperatures);
            scratch.rhs.fill(0.0);
            match solve_nonlinear_banded_attempt(
                geometry,
                state,
                &context,
                scratch,
                DampingPolicy::DirectionAwareRescue,
                max_iterations,
            ) {
                Ok(rescue_iterations) => Ok(baseline_iterations + rescue_iterations),
                Err(Kiva2DError::SolverDidNotConverge {
                    iterations: rescue_iterations,
                    max_delta_k: rescue_max_delta_k,
                }) => {
                    tracing::debug!(
                        total_iterations = baseline_iterations + rescue_iterations,
                        rescue_max_delta_k,
                        "kiva 2d banded solver failed both passes and did not converge"
                    );
                    Err(Kiva2DError::SolverDidNotConverge {
                        iterations: baseline_iterations + rescue_iterations,
                        max_delta_k: rescue_max_delta_k,
                    })
                }
                Err(Kiva2DError::InvalidCholeskyPivot {
                    iteration,
                    index,
                    pivot,
                }) => Err(Kiva2DError::InvalidCholeskyPivot {
                    iteration: baseline_iterations + iteration,
                    index,
                    pivot,
                }),
                Err(error) => Err(error),
            }
        }
        Err(error) => Err(error),
    }
}

/// One pass of the nonlinear banded Newton outer loop under `policy`.
/// `Baseline` keeps the original damped-Newton arithmetic and stale-halving
/// rule byte-for-byte; `DirectionAwareRescue` additionally accelerates
/// monotone same-sign progress and pulls back on dominant-cell sign flips.
fn solve_nonlinear_banded_attempt(
    geometry: &Geometry,
    state: &mut State,
    context: &GradeStepContext,
    scratch: &mut BandedScratch,
    policy: DampingPolicy,
    max_iterations: usize,
) -> Result<usize, Kiva2DError> {
    let nx = geometry.nx;
    let nz = geometry.nz;
    let n = nx * nz;
    let bw = nx;
    let stride = bw + 1;
    let ix_p = geometry.ix_perimeter;
    let half_cell_resistance = 0.5 * geometry.dz[0] / geometry.soil_conductivity_w_m_k;
    let rescue = policy == DampingPolicy::DirectionAwareRescue;
    let mut omega = 1.0_f64;
    let mut best_delta = f64::INFINITY;
    let mut stale = 0usize;
    let mut last_delta = f64::INFINITY;
    let mut prev_dom_idx: Option<usize> = None;
    let mut prev_dom_step = 0.0_f64;
    let mut prev_applied_dom_step = 0.0_f64;
    let mut prev_max_delta = f64::INFINITY;
    let mut window_best = f64::INFINITY;
    let mut last_improve_iter = 0usize;
    let mut osc_count = 0usize;
    let mut same_sign_count = 0usize;
    for iteration in 1..=max_iterations {
        for ix in ix_p..nx {
            let idx = ix;
            let t_ref = state.scratch_star[idx];
            let area = geometry.dx[ix] * geometry.exposed_perimeter_m;
            let (g, t_eff) = grade_boundary_terms_prepared(
                context,
                t_ref,
                area,
                half_cell_resistance,
                geometry.grade_insulation_r[ix],
            )?;
            state.top_boundary_g[ix] = g;
            state.top_boundary_teff[ix] = t_eff;
            let extra = grade_boundary_newton_extra(
                context,
                t_ref,
                area,
                half_cell_resistance,
                geometry.grade_insulation_r[ix],
                g,
                t_eff,
            );
            scratch.extra_diag[idx] = extra;
            scratch.matrix[idx * stride] = (scratch.diag_static[idx] + g) + extra;
        }
        {
            let BandedScratch {
                matrix,
                rhs,
                rhs_static,
                extra_diag,
                ..
            } = scratch;
            let scratch_star = &state.scratch_star;
            let top_boundary_g = &state.top_boundary_g;
            let top_boundary_teff = &state.top_boundary_teff;
            for iz in 0..nz {
                let ix_start = geometry.active_ix_start(iz);
                let base = iz * nx;
                let matrix_row = &matrix[base * stride..(base + nx) * stride];
                let current_row = &scratch_star[base..base + nx];
                let rhs_static_row = &rhs_static[base..base + nx];
                let rhs_row = &mut rhs[base..base + nx];
                let extra_row = &extra_diag[base..base + nx];
                let up_row = (iz > 0).then(|| &scratch_star[base - nx..base]);
                let below_cells =
                    (iz + 1 < nz).then(|| &matrix[(base + nx) * stride..(base + 2 * nx) * stride]);
                let is_grade_row = iz == 0;
                // Newton right-hand side is `b - A T = b - J T + extra T`,
                // with the five-point stencil accumulated in the original
                // `(diag, x-left, z-up, x-right, z-down)` order.
                for (k, cell_row) in matrix_row[ix_start * stride..]
                    .chunks_exact(stride)
                    .enumerate()
                {
                    let ix = ix_start + k;
                    let t_ref = current_row[ix];
                    let mut jt = cell_row[0] * t_ref;
                    if ix > 0 {
                        jt += cell_row[1] * current_row[ix - 1];
                    }
                    if let Some(up) = up_row {
                        jt += cell_row[nx] * up[ix];
                    }
                    if ix + 1 < nx {
                        jt += matrix_row[(ix + 1) * stride + 1] * current_row[ix + 1];
                    }
                    if let Some(below) = below_cells {
                        jt += below[ix * stride + nx] * scratch_star[base + nx + ix];
                    }
                    let mut rhs_base = rhs_static_row[ix];
                    if is_grade_row && ix >= ix_p {
                        rhs_base += top_boundary_g[ix] * top_boundary_teff[ix];
                    }
                    rhs_row[ix] = rhs_base - jt + extra_row[ix] * t_ref;
                }
            }
        }
        banded_cholesky_factor(scratch, stride, bw, n, iteration)?;
        banded_cholesky_solve(
            &scratch.factor,
            &scratch.inv_diag,
            &scratch.active,
            stride,
            bw,
            n,
            &mut scratch.rhs,
        );
        let mut max_delta = 0.0;
        let mut dom_idx = 0usize;
        let mut dom_step = 0.0_f64;
        for iz in 0..nz {
            let start = iz * nx + geometry.active_ix_start(iz);
            let end = (iz + 1) * nx;
            for (offset, &delta) in scratch.rhs[start..end].iter().enumerate() {
                if !delta.is_finite() {
                    return Err(Kiva2DError::NonFinite {
                        field: "ground_domain_newton_step",
                        value: delta,
                    });
                }
                let magnitude = delta.abs();
                if magnitude > max_delta {
                    max_delta = magnitude;
                    if rescue {
                        dom_idx = start + offset;
                        dom_step = delta;
                    }
                }
            }
        }
        last_delta = max_delta;
        if max_delta <= SOLVER_TEMPERATURE_TOLERANCE_K {
            let State {
                temperatures,
                scratch_star,
                ..
            } = state;
            for iz in 0..nz {
                let start = iz * nx + geometry.active_ix_start(iz);
                let end = (iz + 1) * nx;
                for ((star_slot, temperature_slot), &delta) in scratch_star[start..end]
                    .iter_mut()
                    .zip(temperatures[start..end].iter_mut())
                    .zip(scratch.rhs[start..end].iter())
                {
                    let updated = *star_slot + delta;
                    *star_slot = updated;
                    *temperature_slot = updated;
                }
            }
            return Ok(iteration);
        }
        let mut effective_omega = omega;
        if rescue {
            // Windowed stagnation guard: halve after eight iterations without
            // `max_delta` falling below 80% of the window minimum, escaping
            // asymmetric cycles where neither sign-flip nor stale detection
            // fires. The direction-aware branch below still runs on the
            // updated `omega`.
            if max_delta < window_best * SOLVER_RESCUE_PROGRESS_FACTOR {
                window_best = max_delta;
                last_improve_iter = iteration;
            } else if iteration - last_improve_iter >= SOLVER_RESCUE_WINDOW {
                omega = (omega * 0.5).max(SOLVER_MIN_OMEGA);
                window_best = max_delta;
                last_improve_iter = iteration;
                osc_count = 0;
                same_sign_count = 0;
                stale = 0;
                best_delta = f64::INFINITY;
            }
            if let Some(prev_idx) = prev_dom_idx {
                let curr_at_prev = scratch.rhs[prev_idx];
                if prev_dom_step * curr_at_prev < 0.0 {
                    // Sign flip at the previously dominant cell: oscillation.
                    same_sign_count = 0;
                    if omega > 1.0 {
                        // Pull back so the applied step is half the previous
                        // applied step magnitude instead of plain halving
                        // `omega`, which would badly undershoot after a cusp
                        // overshoot.
                        omega = (0.5 * prev_applied_dom_step.abs()
                            / curr_at_prev.abs().max(f64::MIN_POSITIVE))
                        .clamp(SOLVER_MIN_OMEGA, 0.5);
                        osc_count = 0;
                        stale = 0;
                        best_delta = f64::INFINITY;
                    } else {
                        if max_delta >= 0.5 * prev_max_delta {
                            osc_count += 1;
                        } else {
                            osc_count = 0;
                        }
                        if osc_count >= SOLVER_STALE_ITERATIONS && omega > SOLVER_MIN_OMEGA {
                            omega = (omega * 0.5).max(SOLVER_MIN_OMEGA);
                            osc_count = 0;
                            stale = 0;
                            best_delta = f64::INFINITY;
                        }
                        if max_delta < best_delta * (1.0 - 1.0e-3) {
                            best_delta = max_delta;
                            stale = 0;
                        } else {
                            stale += 1;
                            if stale >= SOLVER_STALE_ITERATIONS && omega > SOLVER_MIN_OMEGA {
                                omega = (omega * 0.5).max(SOLVER_MIN_OMEGA);
                                stale = 0;
                                best_delta = f64::INFINITY;
                            }
                        }
                    }
                } else if prev_idx == dom_idx && prev_dom_step * curr_at_prev > 0.0 {
                    // Same dominant cell moving monotonically in one direction:
                    // monotone growth is progress through a folded slope, not
                    // divergence, so accelerate up to the rescue cap.
                    osc_count = 0;
                    stale = 0;
                    if max_delta >= 0.9 * prev_max_delta {
                        same_sign_count += 1;
                    } else {
                        same_sign_count = 0;
                    }
                    if same_sign_count >= SOLVER_STALE_ITERATIONS && omega < SOLVER_MAX_RESCUE_OMEGA
                    {
                        omega = (omega * 2.0).min(SOLVER_MAX_RESCUE_OMEGA);
                        same_sign_count = 0;
                    }
                } else {
                    // Dominant cell switched without a sign flip at the
                    // previous cell: fall back to the baseline stale rule.
                    osc_count = 0;
                    same_sign_count = 0;
                    if max_delta < best_delta * (1.0 - 1.0e-3) {
                        best_delta = max_delta;
                        stale = 0;
                    } else {
                        stale += 1;
                        if stale >= SOLVER_STALE_ITERATIONS && omega > SOLVER_MIN_OMEGA {
                            omega = (omega * 0.5).max(SOLVER_MIN_OMEGA);
                            stale = 0;
                            best_delta = f64::INFINITY;
                        }
                    }
                }
            }
            effective_omega = omega;
            if effective_omega > 1.0 {
                let capped = (SOLVER_MAX_RESCUE_STEP_K / max_delta.max(f64::MIN_POSITIVE)).max(1.0);
                effective_omega = effective_omega.min(capped);
            }
            prev_dom_idx = Some(dom_idx);
            prev_dom_step = dom_step;
            prev_max_delta = max_delta;
            prev_applied_dom_step = effective_omega * dom_step;
        }
        for iz in 0..nz {
            let start = iz * nx + geometry.active_ix_start(iz);
            let end = (iz + 1) * nx;
            for (star_slot, &delta) in state.scratch_star[start..end]
                .iter_mut()
                .zip(scratch.rhs[start..end].iter())
            {
                *star_slot += effective_omega * delta;
            }
        }
        if !rescue {
            if max_delta < best_delta * (1.0 - 1.0e-3) {
                best_delta = max_delta;
                stale = 0;
            } else {
                stale += 1;
                if stale >= SOLVER_STALE_ITERATIONS && omega > SOLVER_MIN_OMEGA {
                    omega = (omega * 0.5).max(SOLVER_MIN_OMEGA);
                    stale = 0;
                    best_delta = f64::INFINITY;
                }
            }
        }
    }
    Err(Kiva2DError::SolverDidNotConverge {
        iterations: max_iterations,
        max_delta_k: last_delta,
    })
}

/// Factor the lower-banded symmetric matrix from immutable `matrix` into
/// `factor` with reciprocal pivot diagonal `inv_diag`. The copy is factored
/// in place so the hot inner loops touch one contiguous buffer with no
/// per-entry activity branches (inactive rows and columns hold identity/zero
/// entries, so their terms are exact no-ops).
///
/// The reciprocal-diagonal scaling trades ~1-2 ULP of initialized-soil
/// round-off for removing divisions from the factor and solve inner loops;
/// assembly, residual, and iteration order are unchanged.
fn banded_cholesky_factor(
    scratch: &mut BandedScratch,
    stride: usize,
    bw: usize,
    n: usize,
    iteration: usize,
) -> Result<(), Kiva2DError> {
    let BandedScratch {
        matrix,
        factor,
        inv_diag,
        active,
        ..
    } = scratch;
    factor.copy_from_slice(&matrix[..]);
    for i in 0..n {
        if !active[i] {
            factor[i * stride] = 1.0;
            inv_diag[i] = 1.0;
            continue;
        }
        let k_start = i.saturating_sub(bw);
        let (before, from_i) = factor.split_at_mut(i * stride);
        let row_i = &mut from_i[..stride];
        for j in k_start..i {
            let offset = i - j;
            let mut sum = row_i[offset];
            let row_j = &before[j * stride..(j + 1) * stride];
            for (&left, &right) in row_i[offset + 1..i - k_start + 1]
                .iter()
                .rev()
                .zip(row_j[1..j - k_start + 1].iter().rev())
            {
                sum -= left * right;
            }
            row_i[offset] = sum * inv_diag[j];
        }
        let mut sum = row_i[0];
        for &value in row_i[1..i - k_start + 1].iter().rev() {
            sum -= value * value;
        }
        if !sum.is_finite() || sum <= 0.0 {
            return Err(Kiva2DError::InvalidCholeskyPivot {
                iteration,
                index: i,
                pivot: sum,
            });
        }
        let pivot = libm::sqrt(sum);
        row_i[0] = pivot;
        inv_diag[i] = 1.0 / pivot;
    }
    Ok(())
}

fn banded_cholesky_solve(
    factor: &[f64],
    inv_diag: &[f64],
    active: &[bool],
    stride: usize,
    bw: usize,
    n: usize,
    rhs: &mut [f64],
) {
    for i in 0..n {
        if !active[i] {
            continue;
        }
        let j_start = i.saturating_sub(bw);
        let row_i = &factor[i * stride..(i + 1) * stride];
        let mut sum = rhs[i];
        for (&coefficient, &rhs_j) in row_i[1..i - j_start + 1]
            .iter()
            .rev()
            .zip(rhs[j_start..i].iter())
        {
            sum -= coefficient * rhs_j;
        }
        rhs[i] = sum * inv_diag[i];
    }
    for i in (0..n).rev() {
        if !active[i] {
            continue;
        }
        let j_end = (i + bw + 1).min(n);
        let mut sum = rhs[i];
        if i + 1 < j_end {
            let first = (i + 1) * stride + 1;
            let last = (j_end - 1) * stride + (j_end - 1 - i);
            for (&coefficient, &rhs_j) in factor[first..=last]
                .iter()
                .step_by(stride + 1)
                .zip(rhs[i + 1..j_end].iter())
            {
                sum -= coefficient * rhs_j;
            }
        }
        rhs[i] = sum * inv_diag[i];
    }
}

fn validate_dt(dt_s: f64) -> Result<(), Kiva2DError> {
    require_finite("dt_s", dt_s)?;
    require_positive("dt_s", dt_s)
}

fn validate_forcing(forcing: &GradeForcing) -> Result<(), Kiva2DError> {
    require_finite("forcing.outdoor_air_temp_c", forcing.outdoor_air_temp_c)?;
    if forcing.outdoor_air_temp_c <= -CELSIUS_TO_KELVIN {
        return Err(Kiva2DError::TemperatureBelowAbsoluteZero {
            field: "forcing.outdoor_air_temp_c",
            value_c: forcing.outdoor_air_temp_c,
        });
    }
    require_finite("forcing.sky_temp_c", forcing.sky_temp_c)?;
    if forcing.sky_temp_c <= -CELSIUS_TO_KELVIN {
        return Err(Kiva2DError::TemperatureBelowAbsoluteZero {
            field: "forcing.sky_temp_c",
            value_c: forcing.sky_temp_c,
        });
    }
    require_finite(
        "forcing.global_horizontal_solar_w_m2",
        forcing.global_horizontal_solar_w_m2,
    )?;
    require_non_negative(
        "forcing.global_horizontal_solar_w_m2",
        forcing.global_horizontal_solar_w_m2,
    )?;
    require_finite("forcing.local_wind_speed_m_s", forcing.local_wind_speed_m_s)?;
    require_non_negative("forcing.local_wind_speed_m_s", forcing.local_wind_speed_m_s)?;
    Ok(())
}

fn validate_face_boundary(boundary: FoundationFaceBoundary) -> Result<(), Kiva2DError> {
    match boundary {
        FoundationFaceBoundary::Flux { heat_flow_w } => {
            require_finite("face.heat_flow_w", heat_flow_w)
        }
        FoundationFaceBoundary::Temperature {
            temperature_c,
            surface_resistance_m2_k_w,
        } => {
            require_finite("face.temperature_c", temperature_c)?;
            require_above_absolute_zero("face.temperature_c", temperature_c)?;
            require_finite("face.surface_resistance_m2_k_w", surface_resistance_m2_k_w)?;
            require_non_negative("face.surface_resistance_m2_k_w", surface_resistance_m2_k_w)
        }
    }
}

fn validate_weather_history(history: &WeatherHistory<'_>) -> Result<(), Kiva2DError> {
    for (index, sample) in history.days.iter().enumerate() {
        for (field, value) in [
            ("outdoor_air_temp_c", sample.outdoor_air_temp_c),
            ("sky_temp_c", sample.sky_temp_c),
            ("local_wind_speed_m_s", sample.local_wind_speed_m_s),
        ] {
            if !value.is_finite() {
                return Err(Kiva2DError::NonFiniteWeatherSample {
                    index,
                    field,
                    value,
                });
            }
        }
        if sample.local_wind_speed_m_s < 0.0 {
            return Err(Kiva2DError::NegativeWeatherSample {
                index,
                field: "local_wind_speed_m_s",
                value: sample.local_wind_speed_m_s,
            });
        }
        if sample.outdoor_air_temp_c <= -CELSIUS_TO_KELVIN {
            return Err(Kiva2DError::TemperatureBelowAbsoluteZero {
                field: "weather.outdoor_air_temp_c",
                value_c: sample.outdoor_air_temp_c,
            });
        }
        if sample.sky_temp_c <= -CELSIUS_TO_KELVIN {
            return Err(Kiva2DError::TemperatureBelowAbsoluteZero {
                field: "weather.sky_temp_c",
                value_c: sample.sky_temp_c,
            });
        }
    }
    Ok(())
}

fn wrap_day(day: f64, days: usize) -> f64 {
    let period = days as f64;
    let zero_based = (day - 1.0).rem_euclid(period);
    zero_based + 1.0
}

fn day_index(history: &WeatherHistory<'_>, day: f64) -> usize {
    let days = history.days.len();
    (((wrap_day(day, days) - 1.0).floor() as isize).rem_euclid(days as isize)) as usize
}

/// Average the daily weather over `span_days` consecutive days starting at
/// `start_day`, wrapping across the annual boundary.
fn block_averaged_forcing(
    history: &WeatherHistory<'_>,
    start_day: f64,
    span_days: usize,
) -> Result<GradeForcing, Kiva2DError> {
    let mut outdoor = 0.0;
    let mut sky = 0.0;
    let mut wind = 0.0;
    for offset in 0..span_days {
        let sample = history.days[day_index(history, start_day + offset as f64)];
        outdoor += sample.outdoor_air_temp_c;
        sky += sample.sky_temp_c;
        wind += sample.local_wind_speed_m_s;
    }
    let count = span_days as f64;
    let forcing = GradeForcing {
        outdoor_air_temp_c: outdoor / count,
        sky_temp_c: sky / count,
        // The daily history carries no solar channel; like EnergyPlus's Kiva
        // initialization boundary conditions, the warm-up uses zero solar
        // flux and leaves the transient simulation to supply live GHI.
        global_horizontal_solar_w_m2: 0.0,
        local_wind_speed_m_s: wind / count,
    };
    validate_forcing(&forcing)?;
    Ok(forcing)
}

/// Weight of the heating setpoint in EnergyPlus's outdoor-temperature blend
/// between the heating (10 C) and cooling (15 C) balance points.
fn seasonal_heating_weight(outdoor_air_temp_c: f64) -> f64 {
    ((SEASONAL_COOLING_BALANCE_OUTDOOR_C - outdoor_air_temp_c)
        / (SEASONAL_COOLING_BALANCE_OUTDOOR_C - SEASONAL_HEATING_BALANCE_OUTDOOR_C))
        .clamp(0.0, 1.0)
}

fn seasonal_indoor_temperature_c(
    heating_setpoint_c: f64,
    cooling_setpoint_c: f64,
    outdoor_air_temp_c: f64,
) -> f64 {
    let weight = seasonal_heating_weight(outdoor_air_temp_c);
    heating_setpoint_c * weight + cooling_setpoint_c * (1.0 - weight)
}

/// Recover the heating and cooling setpoints around the supplied indoor
/// temperature using the season selected at `start_day_of_year` and the
/// HPXML default thermostat deadband.
fn seasonal_indoor_setpoints_c(
    history: &WeatherHistory<'_>,
    start_day_of_year: f64,
    indoor_temperature_c: f64,
) -> (f64, f64) {
    let start_outdoor_c = history.days[day_index(history, start_day_of_year)].outdoor_air_temp_c;
    let heating_weight = seasonal_heating_weight(start_outdoor_c);
    let heating_setpoint_c =
        indoor_temperature_c - SEASONAL_SETPOINT_BAND_C * (1.0 - heating_weight);
    (
        heating_setpoint_c,
        heating_setpoint_c + SEASONAL_SETPOINT_BAND_C,
    )
}

fn require_finite(field: &'static str, value: f64) -> Result<(), Kiva2DError> {
    if value.is_finite() {
        Ok(())
    } else {
        Err(Kiva2DError::NonFinite { field, value })
    }
}

fn require_positive(field: &'static str, value: f64) -> Result<(), Kiva2DError> {
    if value > 0.0 {
        Ok(())
    } else {
        Err(Kiva2DError::NotPositive { field, value })
    }
}

fn require_non_negative(field: &'static str, value: f64) -> Result<(), Kiva2DError> {
    if value >= 0.0 {
        Ok(())
    } else {
        Err(Kiva2DError::Negative { field, value })
    }
}

fn require_above_absolute_zero(field: &'static str, value_c: f64) -> Result<(), Kiva2DError> {
    if value_c > -CELSIUS_TO_KELVIN {
        Ok(())
    } else {
        Err(Kiva2DError::TemperatureBelowAbsoluteZero { field, value_c })
    }
}

#[cfg(test)]
mod solver_tests {
    use super::*;

    fn slab_domain(indoor_c: f64) -> GroundDomain2D {
        let config = GroundDomain2DConfig::new(140.0, 50.0, 0.0, 1.5, 0.05, 10.0);
        let mut domain = GroundDomain2D::new(&config).expect("valid slab domain");
        domain
            .set_face_boundary(
                FoundationFace::Floor,
                FoundationFaceBoundary::Temperature {
                    temperature_c: indoor_c,
                    surface_resistance_m2_k_w: 0.17,
                },
            )
            .expect("floor boundary");
        domain
    }

    fn crossing_forcing() -> GradeForcing {
        GradeForcing {
            outdoor_air_temp_c: 13.0,
            sky_temp_c: 3.0,
            global_horizontal_solar_w_m2: 0.0,
            local_wind_speed_m_s: 0.7,
        }
    }

    fn solve_with_cap(
        domain: &mut GroundDomain2D,
        dt_s: Option<f64>,
        forcing: &GradeForcing,
        max_iterations: usize,
    ) -> Result<usize, Kiva2DError> {
        let mut scratch = BandedScratch::new(domain.geometry.as_ref());
        solve_nonlinear_banded_system_with_max_iterations(
            domain.geometry.as_ref(),
            &mut domain.state,
            dt_s,
            forcing,
            &mut scratch,
            max_iterations,
        )
    }

    fn temperature_bits(domain: &GroundDomain2D) -> Vec<u64> {
        domain
            .state
            .temperatures
            .iter()
            .map(|temperature| temperature.to_bits())
            .collect()
    }

    #[test]
    fn double_failure_reports_combined_iterations_and_preserves_temperatures() {
        let forcing = crossing_forcing();
        let mut domain = slab_domain(25.56171);
        let before = temperature_bits(&domain);
        let error = solve_with_cap(&mut domain, None, &forcing, 2)
            .expect_err("two iterations cannot converge at the TARP fold pinch");
        match error {
            Kiva2DError::SolverDidNotConverge {
                iterations,
                max_delta_k,
            } => {
                assert_eq!(
                    iterations, 4,
                    "combined baseline and rescue iterations must be reported honestly"
                );
                assert!(max_delta_k > SOLVER_TEMPERATURE_TOLERANCE_K);
                assert!(max_delta_k.is_finite());
            }
            other => panic!("expected SolverDidNotConverge, got {other}"),
        }
        assert_eq!(
            temperature_bits(&domain),
            before,
            "a failed double pass must leave temperatures bitwise unchanged"
        );
    }

    #[test]
    fn non_finite_interior_temperature_fails_on_the_newton_step() {
        let forcing = crossing_forcing();
        let mut domain = slab_domain(25.56171);
        let last = domain.state.temperatures.len() - 1;
        domain.state.temperatures[last] = f64::NAN;
        let before = temperature_bits(&domain);
        let error = solve_with_cap(&mut domain, None, &forcing, SOLVER_MAX_OUTER_ITERATIONS)
            .expect_err("a non-finite interior temperature must fail closed");
        match error {
            Kiva2DError::NonFinite { field, value } => {
                assert_eq!(field, "ground_domain_newton_step");
                assert!(value.is_nan());
            }
            other => panic!("expected NonFinite, got {other}"),
        }
        assert_eq!(
            temperature_bits(&domain),
            before,
            "a non-finite failure must leave temperatures bitwise unchanged"
        );
    }

    #[test]
    fn negative_dt_s_fails_on_the_baseline_pass_without_retrying() {
        let forcing = crossing_forcing();
        let mut domain = slab_domain(25.56171);
        let before = temperature_bits(&domain);
        let error = solve_with_cap(
            &mut domain,
            Some(-1.0),
            &forcing,
            SOLVER_MAX_OUTER_ITERATIONS,
        )
        .expect_err("a negative time step must fail a Cholesky pivot");
        match error {
            Kiva2DError::InvalidCholeskyPivot { iteration, .. } => {
                assert_eq!(
                    iteration, 1,
                    "a baseline pivot failure must propagate without entering the rescue pass"
                );
            }
            other => panic!("expected InvalidCholeskyPivot, got {other}"),
        }
        assert_eq!(
            temperature_bits(&domain),
            before,
            "a pivot failure must leave temperatures bitwise unchanged"
        );
    }

    #[test]
    fn rescued_steady_state_has_small_raw_newton_residual() {
        let forcing = crossing_forcing();
        let mut domain = slab_domain(25.56171);
        let iterations = solve_with_cap(&mut domain, None, &forcing, SOLVER_MAX_OUTER_ITERATIONS)
            .expect("the TARP fold pinch must converge through the rescue pass");
        assert!(
            iterations > SOLVER_MAX_OUTER_ITERATIONS,
            "the pinch witness must require the rescue pass, got {iterations} iterations"
        );
        // Near the Picard-clamped TARP cusp the Jacobian changes across one
        // committed step, so the raw Newton step measured at the returned
        // state can exceed the per-step 1e-9 K stopping tolerance by an order
        // of magnitude; it must still be a tiny physical residual, proving
        // convergence was not declared on an artificially damped step.
        let residual = solve_with_cap(&mut domain, None, &forcing, 1)
            .expect_err("a single-step pass reports the raw Newton step at the returned state");
        match residual {
            Kiva2DError::SolverDidNotConverge {
                iterations,
                max_delta_k,
            } => {
                assert_eq!(iterations, 2);
                assert!(
                    max_delta_k < 1.0e-7,
                    "raw Newton residual at the rescued state must be tiny, got {max_delta_k:e} K"
                );
            }
            other => panic!("expected SolverDidNotConverge, got {other}"),
        }
    }
}
