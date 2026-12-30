//! ASHRAE Simple interior, DOE-2 exterior, and OpenStudio-HPXML standard
//! combined air-film resistance calculations.
//!
//! Interior convection uses the ASHRAE "Simple" algorithm (fixed h_conv
//! values by surface orientation, convection-only, with radiative component
//! already subtracted per ASHRAE 1985 Table 1). Exterior convection composes
//! the TARP natural-convection correlation with the DOE-2 MoWITT forced-
//! convection correlations (windward/horizontal and leeward) and the
//! surface-roughness correction factor. Declared HPXML assembly R-value
//! stripping uses the OpenStudio-HPXML v1.9 combined standard `AirFilm` table
//! (`materials.rb`), keyed by boundary type, tilt, `FloorOrCeiling`, and
//! exterior adjacency.
//!
//! All inputs and outputs are in SI units.
//!
//! # References
//! - EnergyPlus ERM 26.1: Inside Surface Heat Balance: TARP Algorithm.
//! - EnergyPlus ConvectionCoefficients.cc `CalcASHRAESimpleIntConvCoeff`,
//!   `CalcDOE2Windward`, `CalcDOE2Leeward`, and `CalcDOE2Forced`.
//! - EnergyPlus ERM 26.1: Outside Surface Heat Balance: DOE-2 Exterior Convection.
//! - OpenStudio-HPXML v1.9 `HPXMLtoOpenStudio/resources/materials.rb`
//!   (`AirFilm` standard combined film constants and sloped-roof correlations).
//! - OCHRE reference implementation `calculate_film_resistances`.
//! - Walton, G. N. 1983. TARP Reference Manual, NBSSIR 83-2655, pp 79.
//! - ASHRAE Handbook of Fundamentals 1985, p. 23.2, Table 1.
//! - ASHRAE HoF 2021 Ch. 15, Table 1 (fenestration film coefficients).
//! - Engineers Edge surface heat transfer coefficients (citing ASHRAE
//!   peak-load convention): 34.0 W/(m²·°C) winter, 22.7 W/(m²·°C) summer.

use hares_types::HaresError;

use crate::infiltration::wind_incidence_angle_deg;
use crate::units::r_value_ip_to_si;

/// Combined exterior film coefficient [W/(m²·K)] — ASHRAE conventional
/// (convective + radiative) peak-load value at ~15 mph (6.7 m/s) wind for
/// opaque outer surfaces. Commonly applied to fenestration in simplified
/// load-calculation contexts as a fallback when explicit film resistance is
/// unavailable.
///
/// This is **not** the NFRC 100 / ISO 15099 convective boundary condition
/// (26 W/(m²·K) at 5.5 m/s wind, formula h_cv = 4 + 4·V). The 34 W/(m²·K)
/// value is the ASHRAE conventional combined coefficient used for peak
/// heating load calculations. See ASHRAE HoF 2021 Ch. 15, Table 1.
///
/// Used in `hares-envelope::thermal_solver::longwave` as the fallback
/// exterior film coefficient for window longwave radiation correction, and
/// in `hares-core::dwelling::solver_builder` as the fallback when a
/// computed exterior film resistance is unavailable.
pub const H_OUT_ASHRAE_PEAK: f64 = 34.0;

/// Zone height ordering for TARP above/below determination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZoneLabel {
    Ground,      // GND
    Foundation,  // FND
    Conditioned, // LIV
    Garage,      // GAR
    Attic,       // ATC
    Outdoor,     // EXT
}

impl ZoneLabel {
    /// Ordinal height rank (0 = lowest, 5 = highest / outdoor).
    ///
    /// Matches the `zone_order` list in the OCHRE reference implementation.
    pub fn height_order(self) -> u8 {
        match self {
            Self::Ground => 0,
            Self::Foundation => 1,
            Self::Conditioned => 2,
            Self::Garage => 3,
            Self::Attic => 4,
            Self::Outdoor => 5,
        }
    }
}

/// Surface roughness factor for DOE-2 exterior forced convection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SurfaceRoughness {
    VeryRough,
    Rough,
    MediumRough,
    MediumSmooth,
    Smooth,
    VerySmooth,
}

impl SurfaceRoughness {
    /// DOE-2 roughness correction factor `r_f`.
    ///
    /// Scales the excess convection coefficient `(h_glass - h_natural)`.
    pub fn factor(self) -> f64 {
        match self {
            Self::VeryRough => 2.17,
            Self::Rough => 1.67,
            Self::MediumRough => 1.52,
            Self::MediumSmooth => 1.13,
            Self::Smooth => 1.11,
            Self::VerySmooth => 1.00,
        }
    }
}

/// The HPXML element whose material an outside surface's roughness comes
/// from: `Siding` on a wall or rim joist, `RoofType` on a roof, `Type` on a
/// foundation wall.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutsideLayer {
    Siding,
    Roof,
    FoundationWall,
}

impl OutsideLayer {
    /// The material OS-HPXML v1.12.0 gives this layer when the HPXML names
    /// none, and where it does so.
    fn os_hpxml_default(self) -> (&'static str, &'static str) {
        match self {
            Self::Siding => ("wood siding", "defaults.rb:1338, :1379"),
            Self::Roof => ("asphalt or fiberglass shingles", "defaults.rb:1268"),
            Self::FoundationWall => ("solid concrete", "defaults.rb:1431-1433"),
        }
    }

    /// The values of this layer's HPXML element that name no material.
    fn names_no_material(self, value: &str) -> bool {
        match self {
            Self::Siding => matches!(value, "none" | "other" | "unknown" | "not present"),
            Self::Roof => matches!(value, "other" | "no one major type" | "cool roof"),
            Self::FoundationWall => false,
        }
    }
}

/// One HPXML outside material and the EnergyPlus record its roughness comes
/// from.
#[derive(Debug, Clone, Copy)]
pub struct MaterialRoughness {
    pub layer: OutsideLayer,
    /// The HPXML enumeration value.
    pub material: &'static str,
    /// The record's name in EnergyPlus v24.2.0's
    /// `datasets/ASHRAE_2005_HOF_Materials.idf`, or the source that stands
    /// in for one.
    pub record: &'static str,
    /// The line of the record's name in that file; 0 where the source is
    /// not a dataset record.
    pub line: u32,
    pub class: SurfaceRoughness,
}

const fn row(
    layer: OutsideLayer,
    material: &'static str,
    record: &'static str,
    line: u32,
    class: SurfaceRoughness,
) -> MaterialRoughness {
    MaterialRoughness {
        layer,
        material,
        record,
        line,
        class,
    }
}

/// Every HPXML outside material and its roughness class.
///
/// One rule: a material takes the roughness of the record that names it in
/// EnergyPlus v24.2.0's `datasets/ASHRAE_2005_HOF_Materials.idf`, searched
/// family by family: the siding records (`Siding:`, lines 2022-2077) for a
/// siding; the shingle records (`Shingles:`, 2002-2017) and then the roofing
/// records (1887-1912) for a roof; then the exterior finish layers (F06-F15,
/// 116-188), the masonry records (M01-M09, 332-396) and the concrete
/// records (1018-1218). Where the material is a kind of a named one, it
/// takes that record: vinyl and aluminum siding are the hollow-backed
/// siding, fiber-cement siding the cement siding, composite shingle siding
/// and generic shingles the asphalt shingles, a single-ply sheeting the
/// built-up roofing (the roofing family's only membrane), concrete tiles
/// the slate or tile layer. A green roof has no record and takes
/// `Material:RoofVegetation`'s default roughness (v24.2.0
/// `idd/Energy+.idd.in`, lines 5064-5072).
///
/// The Engineering Reference's Walton table lists stucco and brick as its
/// Very Rough and Rough examples; the dataset's stucco (F07) is Smooth and
/// its brick (M01) Medium Rough, and the dataset is followed. Every row
/// departs from OS-HPXML v1.12.0, which gives every surface `Rough`
/// (`model.rb:49`, `:95`).
pub const MATERIAL_ROUGHNESS: &[MaterialRoughness] = {
    use OutsideLayer::{FoundationWall as F, Roof as R, Siding as S};
    use SurfaceRoughness::*;
    &[
        row(
            S,
            "wood siding",
            "Siding: Wood - bevel 13 by 200mm - lapped",
            2047,
            Rough,
        ),
        row(S, "stucco", "F07 25mm stucco", 124, Smooth),
        row(S, "synthetic stucco", "F06 EIFS finish", 116, Smooth),
        row(S, "vinyl siding", "Siding: Hollow-backed", 2062, Smooth),
        row(S, "aluminum siding", "Siding: Hollow-backed", 2062, Smooth),
        row(S, "brick veneer", "M01 100mm brick", 332, MediumRough),
        row(S, "stone veneer", "F10 25mm stone", 148, MediumRough),
        row(
            S,
            "asbestos siding",
            "Siding: Asbestos-cement 6.4mm",
            2022,
            VeryRough,
        ),
        row(
            S,
            "fiber cement siding",
            "Siding: Asbestos-cement 6.4mm",
            2022,
            VeryRough,
        ),
        row(
            S,
            "composite shingle siding",
            "Asphalt shingles",
            1897,
            VeryRough,
        ),
        row(
            S,
            "masonite siding",
            "Siding: Hardboard 11mm",
            2037,
            MediumSmooth,
        ),
        row(
            R,
            "asphalt or fiberglass shingles",
            "Asphalt shingles",
            1897,
            VeryRough,
        ),
        row(R, "shingles", "Asphalt shingles", 1897, VeryRough),
        row(
            R,
            "wood shingles or shakes",
            "Shingles: Wood 400mm - 190-mm exposure",
            2007,
            MediumRough,
        ),
        row(R, "slate or tile shingles", "Slate - 13mm", 1907, VeryRough),
        row(R, "concrete tiles", "F14 Slate or tile", 180, VeryRough),
        row(R, "metal surfacing", "F08 Metal surface", 132, Smooth),
        row(
            R,
            "plastic/rubber/synthetic sheeting",
            "Built-up roofing - 10mm",
            1902,
            VeryRough,
        ),
        row(
            R,
            "expanded polystyrene sheathing",
            "Insulation: Expanded polystyrene - molded beads - 16kg/m3 density",
            810,
            VeryRough,
        ),
        row(
            R,
            "concrete",
            "Concrete: Sand and gravel or stone aggregate concretes - 2400 kg/m3 - 51mm",
            1018,
            MediumRough,
        ),
        row(
            R,
            "green roof",
            "Material:RoofVegetation (Energy+.idd.in:5064-5072)",
            0,
            MediumRough,
        ),
        row(
            F,
            "solid concrete",
            "Concrete: Sand and gravel or stone aggregate concretes - 2400 kg/m3 - 51mm",
            1018,
            MediumRough,
        ),
        row(
            F,
            "concrete block",
            "M05 200mm concrete block",
            364,
            MediumRough,
        ),
        row(
            F,
            "concrete block foam core",
            "M05 200mm concrete block",
            364,
            MediumRough,
        ),
        row(
            F,
            "concrete block perlite core",
            "M05 200mm concrete block",
            364,
            MediumRough,
        ),
        row(
            F,
            "concrete block vermiculite core",
            "M05 200mm concrete block",
            364,
            MediumRough,
        ),
        row(
            F,
            "concrete block solid core",
            "M05 200mm concrete block",
            364,
            MediumRough,
        ),
        row(F, "double brick", "M01 100mm brick", 332, MediumRough),
        row(
            F,
            "wood",
            "Siding: Wood - plywood 9.5mm - lapped",
            2057,
            Rough,
        ),
    ]
};

/// The roughness class of an outside surface whose `layer` is `material`
/// ([`MATERIAL_ROUGHNESS`]), with a warning when the HPXML names no
/// material: the layer then takes the material OS-HPXML v1.12.0 defaults
/// an absent element to (wood siding, asphalt shingles, solid concrete).
/// An explicit value that names no material ("other", "unknown", "not
/// present", "none", "no one major type", "cool roof") is treated as
/// absent; OS-HPXML itself defaults only an absent element.
///
/// # Errors
///
/// A `material` that is not a value of the layer's HPXML element.
pub fn outside_layer_roughness(
    layer: OutsideLayer,
    material: Option<&str>,
) -> Result<(SurfaceRoughness, Option<String>), HaresError> {
    let (default, source) = layer.os_hpxml_default();
    let (material, warning) = match material {
        Some(value) if !layer.names_no_material(value) => (value, None),
        given => (
            default,
            Some(match given {
                None => format!(
                    "the outside {layer:?} layer names no material; its roughness is that of \
                     OS-HPXML's default for an absent element, {default} ({source})"
                ),
                Some(value) => format!(
                    "the outside {layer:?} layer's '{value}' names no material; it is treated \
                     as absent and takes the roughness of OS-HPXML's default for an absent \
                     element, {default} ({source})"
                ),
            }),
        ),
    };
    let row = MATERIAL_ROUGHNESS
        .iter()
        .find(|row| row.layer == layer && row.material == material)
        .ok_or_else(|| {
            HaresError::Physics(format!(
                "outside material '{material}' is not an HPXML value for a {layer:?}"
            ))
        })?;
    Ok((row.class, warning))
}

/// Typical zone temperatures [°C] for each [`ZoneLabel`] variant.
///
/// Anchor values: Ground = `avg_ground_c`, Conditioned = 20 °C,
/// Outdoor = `avg_ambient_c + 5`.  Foundation, Garage, and Attic are linearly
/// interpolated between adjacent anchors, matching the behaviour of
/// `pandas.Series.interpolate()` in the OCHRE reference.
///
/// Returns `[ground, foundation, conditioned, garage, attic, outdoor]`.
pub fn typical_zone_temps(avg_ground_c: f64, avg_ambient_c: f64) -> [f64; 6] {
    let t_ground = avg_ground_c;
    let t_conditioned = 20.0_f64;
    let t_outdoor = avg_ambient_c + 5.0;

    // Linear interpolation between the three anchors:
    //   Ground(0) -- Foundation(1) -- Conditioned(2) -- Garage(3) -- Attic(4) -- Outdoor(5)
    let t_foundation = t_ground + (t_conditioned - t_ground) * (1.0 / 2.0);
    let t_garage = t_conditioned + (t_outdoor - t_conditioned) * (1.0 / 3.0);
    let t_attic = t_conditioned + (t_outdoor - t_conditioned) * (2.0 / 3.0);

    [
        t_ground,
        t_foundation,
        t_conditioned,
        t_garage,
        t_attic,
        t_outdoor,
    ]
}

/// TARP natural-convection correlation constants
/// (Walton 1983, NBSSIR 83-2655, p. 79).
const TARP_VERTICAL_TILT_TOL_DEG: f64 = 1e-9;
const TARP_VERTICAL_COEFF: f64 = 1.31;
const TARP_UPWARD_NUMERATOR: f64 = 9.482;
const TARP_UPWARD_DENOM_OFFSET: f64 = 7.238;
const TARP_DOWNWARD_NUMERATOR: f64 = 1.810;
const TARP_DOWNWARD_DENOM_OFFSET: f64 = 1.382;

/// Lowest allowed interior convection coefficient [W/(m^2*K)].
///
/// EnergyPlus DataHeatBalance.hh `LowHConvLimit = 0.1`: the detailed
/// interior TARP coefficient is clamped from below so a zero or near-zero
/// surface-air difference never divides by a vanishing film resistance.
pub const TARP_LOW_H_CONV_LIMIT_W_M2_K: f64 = 0.1;

#[inline]
fn tarp_is_vertical(tilt_deg: f64) -> bool {
    (tilt_deg - 90.0).abs() < TARP_VERTICAL_TILT_TOL_DEG
}

/// Upward (enhanced) TARP natural-convection prefactor [W/(m^2*K^(4/3))]
/// for a non-vertical surface with precomputed `abs_cos_tilt = |cos(tilt)|`.
///
/// Used by the interior-convection projection and [`ExteriorConvectionPrepared`] so
/// they share the Walton (1983) upward constants with
/// [`tarp_h_natural_with_abs_cos`].
#[must_use]
#[inline]
pub fn tarp_upward_coeff(abs_cos_tilt: f64) -> f64 {
    TARP_UPWARD_NUMERATOR / (TARP_UPWARD_DENOM_OFFSET - abs_cos_tilt)
}

/// Downward (reduced) TARP natural-convection prefactor [W/(m^2*K^(4/3))]
/// for a non-vertical surface with precomputed `abs_cos_tilt = |cos(tilt)|`.
#[inline]
fn tarp_downward_coeff(abs_cos_tilt: f64) -> f64 {
    TARP_DOWNWARD_NUMERATOR / (TARP_DOWNWARD_DENOM_OFFSET + abs_cos_tilt)
}

/// Prepared interior TARP natural-convection slopes for one static surface
/// orientation, matching EnergyPlus `CalcASHRAEDetailedIntConvCoeff`
/// (`ConvectionCoefficients.cc` `CalcASHRAETARPNatural`).
///
/// EnergyPlus selects the enhanced (unstable) branch when
/// `(T_air - T_surface) * cos(tilt_outward) > 0`, which is the same as a
/// negative `(T_surface - T_air) * cos(tilt_outward)` product, and uses the
/// reduced (stable) branch otherwise. A vertical surface always uses the
/// vertical `1.31` slope. The evaluated coefficient is clamped from below at
/// [`TARP_LOW_H_CONV_LIMIT_W_M2_K`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InteriorConvectionPrepared {
    vertical: bool,
    surface_warmer_slope_w_m2_k43: f64,
    surface_cooler_slope_w_m2_k43: f64,
}

impl InteriorConvectionPrepared {
    /// Precompute the interior TARP slopes for a surface whose outward-normal
    /// tilt from horizontal is `tilt_deg` (HPXML convention: 0 roof, 90 wall,
    /// 180 floor).
    #[must_use]
    pub fn new(tilt_deg: f64) -> Self {
        let signed_cos_tilt = libm::cos(tilt_deg.to_radians());
        Self::from_signed_cos_tilt(tilt_deg, signed_cos_tilt)
    }

    /// [`Self::new`] with a caller-precomputed outward-normal
    /// `signed_cos_tilt = cos(tilt_deg.to_radians())`.
    #[must_use]
    pub fn from_signed_cos_tilt(tilt_deg: f64, signed_cos_tilt: f64) -> Self {
        let vertical = tarp_is_vertical(tilt_deg);
        let abs_cos_tilt = signed_cos_tilt.abs();
        let enhanced = tarp_upward_coeff(abs_cos_tilt);
        let reduced = tarp_downward_coeff(abs_cos_tilt);
        let (surface_warmer_slope_w_m2_k43, surface_cooler_slope_w_m2_k43) =
            if vertical || signed_cos_tilt == 0.0 {
                (TARP_VERTICAL_COEFF, TARP_VERTICAL_COEFF)
            } else if signed_cos_tilt < 0.0 {
                // Floor-like outward normal points down: a warmer surface
                // drives the enhanced (unstable) branch.
                (enhanced, reduced)
            } else {
                // Ceiling/roof-like outward normal points up: a cooler
                // surface drives the enhanced (unstable) branch.
                (reduced, enhanced)
            };
        Self {
            vertical,
            surface_warmer_slope_w_m2_k43,
            surface_cooler_slope_w_m2_k43,
        }
    }

    /// Whether the surface uses the vertical TARP branch.
    #[must_use]
    #[inline(always)]
    pub fn is_vertical(&self) -> bool {
        self.vertical
    }

    /// Slope [W/(m^2*K^(4/3))] for a surface warmer than the zone air.
    #[must_use]
    #[inline(always)]
    pub fn surface_warmer_slope_w_m2_k43(&self) -> f64 {
        self.surface_warmer_slope_w_m2_k43
    }

    /// Slope [W/(m^2*K^(4/3))] for a surface cooler than the zone air.
    #[must_use]
    #[inline(always)]
    pub fn surface_cooler_slope_w_m2_k43(&self) -> f64 {
        self.surface_cooler_slope_w_m2_k43
    }

    /// Slope [W/(m^2*K^(4/3))] selected by the signed surface-air difference.
    #[must_use]
    #[inline(always)]
    pub fn slope_for_delta_t(&self, delta_t_k: f64) -> f64 {
        if self.vertical {
            TARP_VERTICAL_COEFF
        } else if delta_t_k < 0.0 {
            self.surface_cooler_slope_w_m2_k43
        } else {
            self.surface_warmer_slope_w_m2_k43
        }
    }

    /// Detailed interior TARP coefficient [W/(m^2*K)] at the signed
    /// surface-to-air difference `delta_t_k`, clamped at
    /// [`TARP_LOW_H_CONV_LIMIT_W_M2_K`].
    #[must_use]
    pub fn h_w_m2_k(&self, delta_t_k: f64) -> f64 {
        if !delta_t_k.is_finite() {
            return f64::NAN;
        }
        let h = self.slope_for_delta_t(delta_t_k) * libm::cbrt(delta_t_k.abs());
        h.max(TARP_LOW_H_CONV_LIMIT_W_M2_K)
    }
}

/// TARP natural convection coefficient h [W/(m²·K)].
///
/// - Vertical surface (`tilt_deg == 90`): `h = 1.31 · ΔT^(1/3)`
/// - Non-vertical, warm side above (`above_hotter = true`):
///   `h = 9.482 · ΔT^(1/3) / (7.238 − |cos(tilt)|)` (enhanced)
/// - Non-vertical, warm side below (`above_hotter = false`):
///   `h = 1.810 · ΔT^(1/3) / (1.382 + |cos(tilt)|)` (reduced)
///
/// `delta_t_k` must be non-negative; `tilt_deg` is measured from horizontal.
pub fn tarp_h_natural(tilt_deg: f64, delta_t_k: f64, above_hotter: bool) -> f64 {
    let abs_cos_tilt = libm::cos(tilt_deg.to_radians()).abs();
    tarp_h_natural_with_abs_cos(tilt_deg, abs_cos_tilt, delta_t_k, above_hotter)
}

/// [`tarp_h_natural`] with the tilt's `|cos(tilt)|` supplied by the caller.
///
/// Static-tilt solvers precompute `libm::cos(tilt_deg.to_radians()).abs()`
/// once per surface and reuse it every step; this entry point lets them feed
/// that value in while keeping the correlation's arithmetic in one place.
/// `abs_cos_tilt` must equal `libm::cos(tilt_deg.to_radians()).abs()` for the
/// same `tilt_deg` (the caller's precomputation contract); the result is then
/// bit-for-bit identical to [`tarp_h_natural`]. `tilt_deg` still selects the
/// vertical branch, so a precomputed value is never evaluated alone.
#[inline]
pub fn tarp_h_natural_with_abs_cos(
    tilt_deg: f64,
    abs_cos_tilt: f64,
    delta_t_k: f64,
    above_hotter: bool,
) -> f64 {
    let cbrt_dt = libm::cbrt(delta_t_k);
    if tarp_is_vertical(tilt_deg) {
        TARP_VERTICAL_COEFF * cbrt_dt
    } else if above_hotter {
        // Keep `(a * cbrt_dt) / denom` operation order so `tarp_h_natural`
        // stays bit-identical to the Walton (1983) reference formula.
        TARP_UPWARD_NUMERATOR * cbrt_dt / (TARP_UPWARD_DENOM_OFFSET - abs_cos_tilt)
    } else {
        TARP_DOWNWARD_NUMERATOR * cbrt_dt / (TARP_DOWNWARD_DENOM_OFFSET + abs_cos_tilt)
    }
}

/// ASHRAE "Simple" interior convection coefficient h_conv [W/(m²·K)].
///
/// Fixed convection-only values by surface orientation, derived from
/// ASHRAE 1985 Table 1 surface conductances (ε = 0.9) with the radiative
/// component subtracted.  These are the default interior convection
/// coefficients in EnergyPlus (`CalcASHRAESimpleIntConvCoeff`).
///
/// The value is a pure function of the boundary's tilt, frozen at the
/// winter regime the comparative cases verify: the correlation's enhanced
/// branch fires when the surface's warm side is BELOW it. For a
/// roof-class surface (the outward normal up, the interior face pointing
/// down at the zone's warm air) the buoyant rise into the cold face
/// drives the strong coefficient; for a floor-class surface (the outward
/// normal down) the warm zone air sits ABOVE the face, a stable
/// stratification that reduces the coefficient. E+'s per-step form
/// evaluates `(T_zone − T_surface) · cos(tilt_outward) > 0` for the same
/// branches (ConvectionCoefficients.cc `CalcASHRAESimpleIntConvCoeff`);
/// the frozen geometric rule evaluates the sign of the tilt factor alone,
/// which is the per-step form's winter regime for every horizontal
/// classification.
///
/// | Orientation                      | h_conv [W/(m²·K)] |
/// |----------------------------------|-------------------|
/// | Vertical (67.5–112.5°)           | 3.076             |
/// | Horizontal, warm side below      | 4.040             |
/// | Horizontal, warm side above      | 0.948             |
/// | Tilted, warm side below          | 3.870             |
/// | Tilted, warm side above          | 2.281             |
///
/// # References
/// - EnergyPlus ConvectionCoefficients.cc:1829-1885 (`DeltaTempCosTilt =
///   (Tamb - Tsurf) * cosTilt`; enhanced > 0, reduced < 0; surface tilts
///   are with respect to the OUTWARD normal).
/// - Walton, G. N. 1983. TARP Reference Manual, NBSSIR 83-2655, p 79.
/// - ASHRAE Handbook of Fundamentals 1985, p. 23.2, Table 1.
pub fn ashrae_simple_interior_h_conv(tilt_deg: f64) -> f64 {
    let cos_tilt = libm::cos(tilt_deg.to_radians());
    let abs_cos = cos_tilt.abs();
    if abs_cos < 0.3827 {
        3.076
    } else if abs_cos >= 0.9239 {
        if cos_tilt > 0.0 { 4.040 } else { 0.948 }
    } else if cos_tilt > 0.0 {
        3.870
    } else {
        2.281
    }
}

// ── OpenStudio-HPXML v1.9 combined standard air films ───────────────────────

/// The HPXML boundary type a standard combined air film is keyed by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AirFilmBoundaryType {
    Wall,
    RimJoist,
    Door,
    FoundationWall,
    Roof,
    Floor,
    Slab,
    Window,
    Skylight,
}

/// Orientation of a horizontal `Floor` boundary in the OpenStudio-HPXML
/// `FloorOrCeiling` sense.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AirFilmFloorOrCeiling {
    Floor,
    Ceiling,
}

/// The boundary key for the OpenStudio-HPXML v1.9 combined standard air film.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StandardAirFilmBoundary {
    pub boundary_type: AirFilmBoundaryType,
    /// Surface tilt in degrees from horizontal (0 horizontal, 90 vertical).
    pub tilt_deg: f64,
    /// `FloorOrCeiling` for a `Floor` boundary; ignored for other types.
    pub floor_or_ceiling: Option<AirFilmFloorOrCeiling>,
    /// Whether the boundary's exterior face is outdoors. An exterior wall or
    /// floor takes `AirFilmOutside` on that face; an inter-zone boundary
    /// takes an interior film on both faces.
    pub exterior_adjacent: bool,
}

// OpenStudio-HPXML v1.9 `materials.rb` standard film resistances in
// hr*ft^2*F/Btu. IP correlations and averages are evaluated before each
// face's conversion to SI m^2*K/W; the converted face values are then summed.
const AIR_FILM_OUTSIDE_IP: f64 = 0.197;
const AIR_FILM_VERTICAL_IP: f64 = 0.68;
const AIR_FILM_FLAT_ENHANCED_IP: f64 = 0.61;
const AIR_FILM_FLAT_REDUCED_IP: f64 = 0.92;

fn air_film_outside() -> f64 {
    r_value_ip_to_si(AIR_FILM_OUTSIDE_IP)
}

fn air_film_vertical() -> f64 {
    r_value_ip_to_si(AIR_FILM_VERTICAL_IP)
}

fn air_film_flat_reduced() -> f64 {
    r_value_ip_to_si(AIR_FILM_FLAT_REDUCED_IP)
}

fn air_film_floor_average() -> f64 {
    r_value_ip_to_si((AIR_FILM_FLAT_REDUCED_IP + AIR_FILM_FLAT_ENHANCED_IP) / 2.0)
}

/// `Material.AirFilmSlopeEnhanced(roof_pitch)` in hr*ft^2*F/Btu.
fn air_film_slope_enhanced_ip(roof_pitch_deg: f64) -> f64 {
    0.002 * libm::exp(0.0398 * roof_pitch_deg) + 0.608
}

/// `Material.AirFilmSlopeReduced(roof_pitch)` in hr*ft^2*F/Btu.
fn air_film_slope_reduced_ip(roof_pitch_deg: f64) -> f64 {
    0.32 * libm::exp(-0.0154 * roof_pitch_deg) + 0.6
}

/// `Material.AirFilmRoof(roof_pitch)` in m^2*K/W: the average of the
/// enhanced and reduced slope correlations before the SI conversion.
fn air_film_roof(roof_pitch_deg: f64) -> f64 {
    let enhanced_ip = air_film_slope_enhanced_ip(roof_pitch_deg);
    let reduced_ip = air_film_slope_reduced_ip(roof_pitch_deg);
    r_value_ip_to_si((enhanced_ip + reduced_ip) / 2.0)
}

/// Combined standard air film resistance [m^2*K/W] for one boundary,
/// using the OpenStudio-HPXML v1.9 (`materials.rb`) standard `AirFilm`
/// correlations.
///
/// The table is keyed by the actual boundary type, tilt, `FloorOrCeiling`,
/// and exterior adjacency rather than a zone label:
///
/// - Walls, rim joists, and doors: `AirFilmVertical` on the interior face
///   plus `AirFilmOutside` on an exterior face when `exterior_adjacent`,
///   else `AirFilmVertical` on both. The foundation-wall and window variants
///   use the same vertical arithmetic; production declared-R conversion
///   excludes typed or ground foundation walls and all fenestration because
///   those paths have separate film contracts.
/// - Roofs: `AirFilmRoof(tilt)` on the interior face (`AirFilmSlopeEnhanced`
///   and `AirFilmSlopeReduced` averaged) plus `AirFilmOutside` on the
///   exterior face. The skylight variant uses the same arithmetic, but
///   production fenestration bypasses declared-R film stripping.
/// - Floors with `FloorOrCeiling::Ceiling`: `AirFilmFloorAverage` on both
///   faces (the average of `AirFilmFlatEnhanced` and `AirFilmFlatReduced`).
/// - Floors with `FloorOrCeiling::Floor`: `AirFilmFlatReduced` on the
///   interior face, and `AirFilmOutside` on an exterior face when
///   `exterior_adjacent`, else `AirFilmFlatReduced`.
/// - Slabs: `AirFilmFlatReduced` on the interior face only; the ground-side
///   face carries no air film.
///
/// A `Floor` without an explicit `floor_or_ceiling` takes the ceiling branch
/// on a tilt up to vertical (`tilt_deg <= 90`) and the floor branch above
/// vertical.
#[must_use]
pub fn standard_combined_air_film_r(boundary: StandardAirFilmBoundary) -> f64 {
    match boundary.boundary_type {
        AirFilmBoundaryType::Wall
        | AirFilmBoundaryType::RimJoist
        | AirFilmBoundaryType::Door
        | AirFilmBoundaryType::FoundationWall
        | AirFilmBoundaryType::Window => {
            let exterior = if boundary.exterior_adjacent {
                air_film_outside()
            } else {
                air_film_vertical()
            };
            air_film_vertical() + exterior
        }
        AirFilmBoundaryType::Roof | AirFilmBoundaryType::Skylight => {
            air_film_roof(boundary.tilt_deg) + air_film_outside()
        }
        AirFilmBoundaryType::Floor => {
            let orientation = boundary.floor_or_ceiling.unwrap_or({
                if boundary.tilt_deg <= 90.0 {
                    AirFilmFloorOrCeiling::Ceiling
                } else {
                    AirFilmFloorOrCeiling::Floor
                }
            });
            match orientation {
                AirFilmFloorOrCeiling::Ceiling => {
                    let average = air_film_floor_average();
                    average + average
                }
                AirFilmFloorOrCeiling::Floor => {
                    let exterior = if boundary.exterior_adjacent {
                        air_film_outside()
                    } else {
                        air_film_flat_reduced()
                    };
                    air_film_flat_reduced() + exterior
                }
            }
        }
        AirFilmBoundaryType::Slab => air_film_flat_reduced(),
    }
}

/// EnergyPlus `Windward` horizontal-surface cosine threshold: `|cos(tilt)| >= 0.98`.
pub const DOE2_HORIZONTAL_COS_TILT_THRESHOLD: f64 = 0.98;

/// Whether a surface with precomputed `cos_tilt = cos(tilt)` satisfies
/// EnergyPlus's `Windward` horizontal-surface test (`|cos(tilt)| >= 0.98`).
#[inline]
#[must_use]
pub fn doe2_is_horizontal_from_cos_tilt(cos_tilt: f64) -> bool {
    cos_tilt.abs() >= DOE2_HORIZONTAL_COS_TILT_THRESHOLD
}

/// EnergyPlus `Windward` horizontal-surface test: `|cos(tilt)| >= 0.98`.
///
/// A sufficiently horizontal surface is always treated as windward regardless
/// of wind direction (EnergyPlus ConvectionCoefficients.cc `Windward`). Tilt is
/// measured from horizontal for the outward normal.
#[inline]
#[must_use]
pub fn doe2_is_horizontal(tilt_deg: f64) -> bool {
    doe2_is_horizontal_from_cos_tilt(libm::cos(tilt_deg.to_radians()))
}

/// EnergyPlus's inclusive wind-incidence limit for a windward surface [°].
const DOE2_WINDWARD_INCIDENCE_LIMIT_DEG: f64 = 90.001;

/// DOE-2 MoWITT windward/horizontal forced-convection coefficient [W/(m²·K)].
///
/// `3.26 * V^0.89` (EnergyPlus ConvectionCoefficients.cc
/// `CalcMoWITTForcedWindward`, used directly for horizontal surfaces and for
/// windward non-horizontal surfaces). A zero or negative wind speed gives
/// zero forced convection.
#[inline]
#[must_use]
pub fn doe2_mowitt_windward_h(wind_speed_m_s: f64) -> f64 {
    if wind_speed_m_s <= 0.0 {
        0.0
    } else {
        3.26 * libm::pow(wind_speed_m_s, 0.89)
    }
}

/// DOE-2 MoWITT leeward forced-convection coefficient [W/(m²·K)].
///
/// `3.55 * V^0.617` (EnergyPlus ConvectionCoefficients.cc
/// `CalcMoWITTForcedLeeward`). A zero or negative wind speed gives zero forced
/// convection.
#[inline]
#[must_use]
pub fn doe2_mowitt_leeward_h(wind_speed_m_s: f64) -> f64 {
    if wind_speed_m_s <= 0.0 {
        0.0
    } else {
        3.55 * libm::pow(wind_speed_m_s, 0.617)
    }
}

/// DOE-2 MoWITT smooth forced convection for a surface's windward/leeward
/// exposure [W/(m²·K)].
///
/// A horizontal surface (`|cos(tilt)| >= 0.98`) always takes the
/// windward/horizontal correlation, matching EnergyPlus `Windward`; a
/// non-horizontal surface takes the windward branch when `windward` and the
/// leeward branch otherwise. The branch helper treats incidence up to 90.001°
/// as windward, matching EnergyPlus's inclusive boundary tolerance.
#[inline]
#[must_use]
pub fn doe2_mowitt_forced_h(tilt_deg: f64, wind_speed_m_s: f64, windward: bool) -> f64 {
    if doe2_is_horizontal(tilt_deg) || windward {
        doe2_mowitt_windward_h(wind_speed_m_s)
    } else {
        doe2_mowitt_leeward_h(wind_speed_m_s)
    }
}

/// Direction-agnostic annual-average DOE-2 smooth forced convection
/// [W/(m²·K)] for the construction-time baseline film.
///
/// Horizontal surfaces take the windward/horizontal correlation; other
/// surfaces average the windward and leeward coefficients, since the annual
/// average wind carries no direction. The live per-step solver replaces this
/// baseline with the actual windward or leeward branch at the current wind
/// direction.
fn doe2_static_forced_h(tilt_deg: f64, wind_speed_m_s: f64) -> f64 {
    let windward_h = doe2_mowitt_forced_h(tilt_deg, wind_speed_m_s, true);
    if doe2_is_horizontal(tilt_deg) {
        windward_h
    } else {
        0.5 * (windward_h + doe2_mowitt_forced_h(tilt_deg, wind_speed_m_s, false))
    }
}

/// DOE-2 exterior convection coefficient [W/(m²·K)] from TARP natural
/// convection and the smooth MoWITT forced term.
///
/// Matches EnergyPlus's total exterior `Hn + CalcDOE2Forced` composition:
/// `h_natural` is the TARP natural coefficient at `delta_t_k` and
/// `above_hotter`; the smooth total is `sqrt(h_natural² + h_forced_smooth²)`;
/// the roughness multiplier scales the forced excess `h_smooth - h_natural`;
/// the returned coefficient is `h_natural + h_forced`.
#[inline]
#[must_use]
pub fn doe2_exterior_convection_coefficient(
    tilt_deg: f64,
    delta_t_k: f64,
    above_hotter: bool,
    forced_smooth_h: f64,
    roughness: SurfaceRoughness,
) -> f64 {
    let h_natural = tarp_h_natural(tilt_deg, delta_t_k, above_hotter);
    let h_smooth = (h_natural * h_natural + forced_smooth_h * forced_smooth_h).sqrt();
    let h_forced = roughness.factor() * (h_smooth - h_natural);
    h_natural + h_forced
}

/// [`doe2_exterior_convection_coefficient`] with the tilt's `|cos(tilt)|`
/// supplied by the caller.
///
/// Static-orientation solvers precompute `libm::cos(tilt_deg.to_radians()).abs()`
/// once for a surface and reuse it every step; this entry point keeps the DOE-2
/// composition in one place while letting that caller avoid a repeated
/// transcendental. `abs_cos_tilt` must equal
/// `libm::cos(tilt_deg.to_radians()).abs()` for the same `tilt_deg`; the result
/// is then bit-for-bit identical to [`doe2_exterior_convection_coefficient`].
#[inline]
#[must_use]
pub(crate) fn doe2_exterior_convection_coefficient_with_abs_cos(
    tilt_deg: f64,
    abs_cos_tilt: f64,
    delta_t_k: f64,
    above_hotter: bool,
    forced_smooth_h: f64,
    roughness: SurfaceRoughness,
) -> f64 {
    let h_natural = tarp_h_natural_with_abs_cos(tilt_deg, abs_cos_tilt, delta_t_k, above_hotter);
    let h_smooth = (h_natural * h_natural + forced_smooth_h * forced_smooth_h).sqrt();
    let h_forced = roughness.factor() * (h_smooth - h_natural);
    h_natural + h_forced
}

/// Live DOE-2 exterior convection coefficient and its analytic derivative
/// with respect to the exterior surface temperature.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExteriorConvectionSample {
    /// Total exterior convection coefficient `h` [W/(m^2*K)].
    pub h_w_m2_k: f64,
    /// Analytic derivative `dh/dT_surface` [W/(m^2*K^2)].
    ///
    /// At `T_surface == T_air` the TARP natural-convection term has a
    /// cube-root singularity and this derivative is `NaN`; callers fall back
    /// to a bracketed bisection step rather than trusting a non-finite Newton
    /// step.
    pub dh_dt_surface_w_m2_k2: f64,
}

/// Live exterior convection coefficient and its derivative with respect to
/// the signed cube root of `T_surface - T_air`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExteriorConvectionCubeRootSample {
    /// Total exterior convection coefficient `h` [W/(m^2*K)].
    pub h_w_m2_k: f64,
    /// Analytic derivative `dh/d(delta^(1/3))` [W/(m^2*K^(4/3))].
    ///
    /// Non-finite at `T_surface == T_air`, where the enhanced and reduced
    /// one-sided natural-convection slopes can differ and the skin residual's
    /// Newton step is singular.
    pub dh_d_delta_cuberoot_w_m2_k4_3: f64,
}

/// Per-surface, per-step DOE-2 exterior-convection composition constants.
///
/// Precomputes the signed-cube-root natural-convection slopes and forced term
/// so the exterior-skin inner solve can evaluate the live coefficient and its
/// derivative from `y = cbrt(T_surface - T_air)` without a cube-root
/// transcendental, tilt branch, or division per iteration. The composition
/// matches [`doe2_exterior_convection_and_derivative`] to floating-point
/// rounding.
#[derive(Debug, Clone, Copy)]
pub struct ExteriorConvectionPrepared {
    natural_slope_pos: f64,
    natural_slope_neg: f64,
    forced_square: f64,
    roughness_factor: f64,
}

impl ExteriorConvectionPrepared {
    /// Precompute the tilt slopes and forced-convection term for one surface.
    ///
    /// `signed_cos_tilt` must equal `libm::cos(tilt_deg.to_radians())` for the
    /// same `tilt_deg` (the caller's precomputation contract, matching
    /// [`tarp_h_natural_with_abs_cos`]).
    #[must_use]
    #[inline]
    pub fn new(
        tilt_deg: f64,
        signed_cos_tilt: f64,
        forced_smooth_h: f64,
        roughness_factor: f64,
    ) -> Self {
        let vertical = tarp_is_vertical(tilt_deg);
        let abs_cos_tilt = signed_cos_tilt.abs();
        let enhanced = tarp_upward_coeff(abs_cos_tilt);
        let reduced = tarp_downward_coeff(abs_cos_tilt);
        let natural_slope_pos = if vertical {
            TARP_VERTICAL_COEFF
        } else if signed_cos_tilt > 0.0 {
            enhanced
        } else {
            reduced
        };
        let natural_slope_neg = if vertical {
            TARP_VERTICAL_COEFF
        } else if signed_cos_tilt < 0.0 {
            enhanced
        } else {
            reduced
        };
        Self {
            natural_slope_pos,
            natural_slope_neg,
            forced_square: forced_smooth_h * forced_smooth_h,
            roughness_factor,
        }
    }

    /// Replaces the smooth forced-convection term while keeping the
    /// construction-time natural-convection slopes.
    #[must_use]
    #[inline]
    pub fn with_forced_smooth_h(self, forced_smooth_h: f64) -> Self {
        Self {
            forced_square: forced_smooth_h * forced_smooth_h,
            ..self
        }
    }

    /// Natural-convection coefficient and signed derivative with respect to
    /// the signed cube-root coordinate.
    #[must_use]
    #[inline(always)]
    fn natural_terms(&self, delta_cuberoot_c: f64) -> (f64, f64) {
        if delta_cuberoot_c > 0.0 {
            let slope = self.natural_slope_pos;
            (slope * delta_cuberoot_c, slope)
        } else if delta_cuberoot_c < 0.0 {
            let slope = self.natural_slope_neg;
            (slope * -delta_cuberoot_c, -slope)
        } else {
            (0.0, f64::NAN)
        }
    }

    /// Natural-convection slopes when the composition has no forced term and
    /// preserves the natural coefficient unchanged, so callers can evaluate
    /// the same natural-only rule without rechecking the forced composition.
    #[must_use]
    #[inline(always)]
    pub fn natural_slopes_if_unforced(&self) -> Option<(f64, f64)> {
        (self.forced_square == 0.0 && self.roughness_factor.is_finite())
            .then_some((self.natural_slope_pos, self.natural_slope_neg))
    }

    /// The prepared natural-convection slopes, regardless of the forced term.
    #[must_use]
    #[inline(always)]
    pub fn natural_slopes(&self) -> (f64, f64) {
        (self.natural_slope_pos, self.natural_slope_neg)
    }

    /// Total exterior convection coefficient only, for calls that do not need
    /// the derivative (bracket endpoint checks and post-solve injection).
    #[must_use]
    #[inline(always)]
    pub fn h_at_delta_cuberoot(&self, delta_cuberoot_c: f64) -> f64 {
        let (h_natural, _) = self.natural_terms(delta_cuberoot_c);
        if self.forced_square == 0.0 && self.roughness_factor.is_finite() {
            return h_natural;
        }
        let h_smooth = (h_natural * h_natural + self.forced_square).sqrt();
        h_natural + self.roughness_factor * (h_smooth - h_natural)
    }

    /// Evaluate the coefficient and derivative at signed
    /// `y = cbrt(T_surface - T_air)`.
    #[must_use]
    #[inline(always)]
    pub fn sample_at_delta_cuberoot(
        &self,
        delta_cuberoot_c: f64,
    ) -> ExteriorConvectionCubeRootSample {
        let (h_natural, dh_natural_dy) = self.natural_terms(delta_cuberoot_c);
        if self.forced_square == 0.0 && self.roughness_factor.is_finite() {
            let dh_total_dy = if delta_cuberoot_c != 0.0 && h_natural > 0.0 {
                dh_natural_dy
            } else {
                f64::NAN
            };
            return ExteriorConvectionCubeRootSample {
                h_w_m2_k: h_natural,
                dh_d_delta_cuberoot_w_m2_k4_3: dh_total_dy,
            };
        }
        let h_smooth = (h_natural * h_natural + self.forced_square).sqrt();
        let h_total = h_natural + self.roughness_factor * (h_smooth - h_natural);

        let dh_total_dy = if delta_cuberoot_c == 0.0 {
            f64::NAN
        } else {
            let dh_smooth_dy = if h_smooth > 0.0 {
                (h_natural / h_smooth) * dh_natural_dy
            } else {
                f64::NAN
            };
            if dh_smooth_dy.is_finite() {
                dh_natural_dy + self.roughness_factor * (dh_smooth_dy - dh_natural_dy)
            } else {
                f64::NAN
            }
        };

        ExteriorConvectionCubeRootSample {
            h_w_m2_k: h_total,
            dh_d_delta_cuberoot_w_m2_k4_3: dh_total_dy,
        }
    }
}

/// Shared windward rule given a precomputed horizontal classification.
#[inline]
fn doe2_is_windward_for_horizontal(
    is_horizontal: bool,
    azimuth_deg: f64,
    wind_dir_deg: f64,
) -> bool {
    is_horizontal
        || wind_incidence_angle_deg(azimuth_deg, wind_dir_deg) <= DOE2_WINDWARD_INCIDENCE_LIMIT_DEG
}

/// Whether a surface is windward for the live DOE-2 MoWITT forced-convection
/// branch.
///
/// A horizontal surface (`|cos(tilt)| >= 0.98`) is always treated as
/// windward, matching EnergyPlus `Windward`. A non-horizontal surface is
/// windward when the wind blows toward its outward normal, i.e. the
/// incidence angle from [`wind_incidence_angle_deg`] is at most 90.001 degrees.
/// Grazing wind at exactly 90 degrees therefore takes the windward branch.
#[inline]
#[must_use]
pub fn doe2_surface_is_windward(tilt_deg: f64, azimuth_deg: f64, wind_dir_deg: f64) -> bool {
    doe2_is_windward_for_horizontal(doe2_is_horizontal(tilt_deg), azimuth_deg, wind_dir_deg)
}

/// Live DOE-2 MoWITT smooth forced convection [W/(m^2*K)] for the current
/// wind speed and direction.
///
/// `wind_speed_m_s` is the meteorological wind speed, corrected by the
/// surface's `local_wind_factor` before the MoWITT correlation is evaluated.
#[inline]
#[must_use]
pub fn doe2_live_forced_h(
    tilt_deg: f64,
    azimuth_deg: f64,
    wind_dir_deg: f64,
    wind_speed_m_s: f64,
    local_wind_factor: f64,
) -> f64 {
    doe2_live_forced_h_for_surface(
        doe2_is_horizontal(tilt_deg),
        azimuth_deg,
        wind_dir_deg,
        wind_speed_m_s,
        local_wind_factor,
    )
}

/// [`doe2_live_forced_h`] with the surface's horizontal flag precomputed from
/// its tilt, so the per-step hot loop does not re-evaluate the tilt cosine.
#[inline]
#[must_use]
pub fn doe2_live_forced_h_for_surface(
    is_horizontal: bool,
    azimuth_deg: f64,
    wind_dir_deg: f64,
    wind_speed_m_s: f64,
    local_wind_factor: f64,
) -> f64 {
    let local_wind_speed_m_s = wind_speed_m_s * local_wind_factor;
    if doe2_is_windward_for_horizontal(is_horizontal, azimuth_deg, wind_dir_deg) {
        doe2_mowitt_windward_h(local_wind_speed_m_s)
    } else {
        doe2_mowitt_leeward_h(local_wind_speed_m_s)
    }
}

/// Live DOE-2 exterior convection coefficient from dynamic TARP buoyancy and
/// the MoWITT forced term, with its analytic derivative.
///
/// The TARP natural coefficient is evaluated at the live `T_surface - T_air`
/// magnitude and the signed outward `cos(tilt)` branch rule (enhanced when
/// `(T_surface - T_air) * cos(tilt) > 0`, otherwise reduced). The smooth
/// total is `sqrt(h_natural^2 + forced_smooth_h^2)` and the roughness
/// multiplier scales the forced excess:
/// `h = h_natural + r_f * (h_smooth - h_natural)`.
///
/// The derivative with respect to `T_surface` is analytic: the natural
/// coefficient `c * |dT|^(1/3)` has derivative `h_natural / (3 * dT)` away
/// from `dT = 0`, and the forced composition differentiates through
/// `h_smooth`. At `dT == 0` the cube-root derivative is singular and the
/// returned derivative is `NaN`, signalling the caller to bisect.
#[inline]
#[must_use]
pub fn doe2_exterior_convection_and_derivative(
    tilt_deg: f64,
    signed_cos_tilt: f64,
    forced_smooth_h: f64,
    roughness_factor: f64,
    surface_temp_c: f64,
    air_temp_c: f64,
) -> ExteriorConvectionSample {
    let delta_t_k = surface_temp_c - air_temp_c;
    let delta_cuberoot_c = if delta_t_k < 0.0 {
        -libm::cbrt(-delta_t_k)
    } else {
        libm::cbrt(delta_t_k)
    };
    let prepared = ExteriorConvectionPrepared::new(
        tilt_deg,
        signed_cos_tilt,
        forced_smooth_h,
        roughness_factor,
    );
    let sample = prepared.sample_at_delta_cuberoot(delta_cuberoot_c);
    let dh_dt_surface_w_m2_k2 = if delta_t_k == 0.0 || delta_cuberoot_c == 0.0 {
        f64::NAN
    } else {
        sample.dh_d_delta_cuberoot_w_m2_k4_3 / (3.0 * delta_cuberoot_c * delta_cuberoot_c)
    };
    ExteriorConvectionSample {
        h_w_m2_k: sample.h_w_m2_k,
        dh_dt_surface_w_m2_k2,
    }
}

/// Static baseline exterior film resistances for a building envelope boundary
/// [m²·K/W].
///
/// Returns `(r_interior, r_exterior)`.
///
/// Interior resistance uses the ASHRAE Simple interior convention. Exterior
/// resistance composes TARP natural convection with the DOE-2 MoWITT forced
/// correlations and roughness multiplier when `exterior_zone` is
/// [`ZoneLabel::Outdoor`]; otherwise it equals the interior resistance or zero
/// for ground contact.
///
/// # Parameters
/// - `tilt_deg` -- surface tilt in degrees from horizontal (0 = floor/ceiling,
///   90 = vertical wall).
/// - `interior_zone` / `exterior_zone` -- zones bounding the surface.
/// - `avg_wind_speed_m_s` -- annual-average local wind speed at the surface
///   centroid [m/s], already terrain- and height-corrected.
/// - `avg_ground_temp_c` -- annual average ground temperature [°C].
/// - `avg_ambient_temp_c` -- annual average outdoor dry-bulb temperature [°C].
/// - `roughness` -- surface roughness class for the DOE-2 `r_f` factor.
pub fn film_resistances(
    tilt_deg: f64,
    interior_zone: ZoneLabel,
    exterior_zone: ZoneLabel,
    avg_wind_speed_m_s: f64,
    avg_ground_temp_c: f64,
    avg_ambient_temp_c: f64,
    roughness: SurfaceRoughness,
) -> (f64, f64) {
    let temps = typical_zone_temps(avg_ground_temp_c, avg_ambient_temp_c);
    let t_int = temps[interior_zone.height_order() as usize];
    let t_ext = temps[exterior_zone.height_order() as usize];

    // EnergyPlus CalcASHRAETARPNatural selects enhanced convection when
    // `Tsurf - Tamb` and the outward `cos(tilt)` have the same sign. The
    // static baseline uses the interior zone's typical temperature as Tsurf.
    // The interior film's frozen regime does not read this flag: its
    // horizontal branches key on the tilt's geometry.
    let surface_minus_air = t_int - t_ext;
    let cos_tilt = libm::cos(tilt_deg.to_radians());
    let above_hotter_ext =
        (surface_minus_air > 0.0 && cos_tilt > 0.0) || (surface_minus_air < 0.0 && cos_tilt < 0.0);

    // ASHRAE "Simple" interior convection algorithm — fixed h_conv [W/(m²·K)]
    // by surface orientation, with the radiative component already subtracted.
    //
    // EnergyPlus ConvectionCoefficients.cc CalcASHRAESimpleIntConvCoeff returns
    // these convection-only values derived from ASHRAE 1985 Table 1 surface
    // conductances at ε = 0.9, minus the radiative component
    // (1.02 × 0.9 = 0.918 BTU/h·ft²·°F), converted to SI.
    //
    // Vertical: h_conv = 3.076 W/(m²·K), which is OCHRE's frozen TARP value
    // (1.31·12.9^(1/3) = 3.0723, envelope.py:374) to within 0.12%. The
    // horizontal and tilted values are NOT OCHRE's: its frozen film is the
    // TARP model at the clamped ΔT of 12.9 K (1.782 horizontal reduced
    // against 0.948 here, 3.566 horizontal enhanced against 4.040); the
    // divergence is registered in docs/alignment/DIVERGENCES.md. Combined
    // with h_rad ≈ 5.14 at ε = 0.9, T_ref = 293.15 K, the vertical total
    // h_si = 8.22 is consistent with ASHRAE 140-2017 Table 25 (h_si = 8.29).
    // The frozen horizontal regime is the winter one, keyed on the tilt's
    // geometry (see the function's doc): a roof-class boundary freezes the
    // enhanced coefficient, a floor-class boundary the reduced one.
    //
    // References:
    // - Walton, G. N. 1983. TARP Reference Manual, NBSSIR 83-2655, p 79.
    // - ASHRAE Handbook of Fundamentals 1985, p. 23.2, Table 1.
    // - EnergyPlus ConvectionCoefficients.cc:1829-1885.
    // - ASHRAE 140-2017 §5.3.1.9, Table 25.
    let h_conv = ashrae_simple_interior_h_conv(tilt_deg);

    let r_int = 1.0 / h_conv;

    let r_ext = if exterior_zone == ZoneLabel::Outdoor {
        let delta_t_unfloored = (t_ext - t_int).abs();
        // The ΔT floor's firing is counted, never silent: the TARP
        // natural-convection model evaluates at no less than 0.1 K, the
        // same delivered film resistance the 1.0 W/(m2 K) floor below
        // protects.
        #[cfg(feature = "observe")]
        if delta_t_unfloored < 0.1 {
            hares_types::clamp_census::record(
                hares_types::clamp_census::ClampSite::FilmDeltaTFloor,
            );
        }
        let delta_t = delta_t_unfloored.max(0.1);
        let forced_smooth_h = doe2_static_forced_h(tilt_deg, avg_wind_speed_m_s);
        // Floor the exterior convection coefficient to 1.0 W/(m²·K) — the
        // natural convection floor for a vertical surface at ΔT ≈ 0.4°C
        // (ASHRAE HoF 2021 Ch. 4 §4.2). At zero wind and ΔT → 0, the DOE-2
        // model produces h_natural + h_forced → 0; dividing by near-zero
        // produces numerically unstable film resistance that causes the window
        // exterior LWR T_eff correction to diverge (h_out appears in the
        // denominator at longwave.rs:106). A minimum of 1.0 protects all
        // consumers of exterior film resistance, not just the window path.
        // The floor's firing is counted, never silent.
        let h_ext_unfloored = doe2_exterior_convection_coefficient(
            tilt_deg,
            delta_t,
            above_hotter_ext,
            forced_smooth_h,
            roughness,
        );
        #[cfg(feature = "observe")]
        if h_ext_unfloored < 1.0 {
            hares_types::clamp_census::record(
                hares_types::clamp_census::ClampSite::ExteriorFilmFloor,
            );
        }
        let h_ext = h_ext_unfloored.max(1.0);
        1.0 / h_ext
    } else if exterior_zone == ZoneLabel::Ground {
        // The ground is a fixed-temperature node in solid contact with
        // the face: no convective exterior film. The engine's own slab
        // path (conversions.rs) and the ASHRAE/E+ reference tables carry
        // the same zero.
        0.0
    } else {
        r_int
    };

    (r_int, r_ext)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::test_utils::approx_eq;

    fn assert_approx(actual: f64, expected: f64, tol: f64) {
        approx_eq(actual, expected, tol);
    }

    fn standard_film(
        boundary_type: AirFilmBoundaryType,
        tilt_deg: f64,
        floor_or_ceiling: Option<AirFilmFloorOrCeiling>,
        exterior_adjacent: bool,
    ) -> f64 {
        standard_combined_air_film_r(StandardAirFilmBoundary {
            boundary_type,
            tilt_deg,
            floor_or_ceiling,
            exterior_adjacent,
        })
    }

    /// The six verified OpenStudio-HPXML v1.9 combined standard air film SI
    /// oracles, pinned to their stated precision.
    #[test]
    fn openstudio_hpxml_standard_air_film_oracles() {
        let pitch_6_12 = libm::atan(6.0 / 12.0).to_degrees();
        let cases = [
            (
                "exterior wall",
                standard_film(AirFilmBoundaryType::Wall, 90.0, None, true),
                0.15445,
                5e-6,
            ),
            (
                "inter-zone vertical wall",
                standard_film(AirFilmBoundaryType::Wall, 90.0, None, false),
                0.23951,
                5e-6,
            ),
            (
                "attic ceiling",
                standard_film(
                    AirFilmBoundaryType::Floor,
                    0.0,
                    Some(AirFilmFloorOrCeiling::Ceiling),
                    false,
                ),
                0.26945,
                5e-6,
            ),
            (
                "floor over garage",
                standard_film(
                    AirFilmBoundaryType::Floor,
                    180.0,
                    Some(AirFilmFloorOrCeiling::Floor),
                    false,
                ),
                0.32404,
                5e-6,
            ),
            (
                "flat roof",
                standard_film(AirFilmBoundaryType::Roof, 0.0, None, true),
                0.16942,
                5e-6,
            ),
            (
                "6:12 sloped roof",
                standard_film(AirFilmBoundaryType::Roof, pitch_6_12, None, true),
                0.160288,
                5e-7,
            ),
        ];
        for (label, actual, expected, tolerance) in cases {
            assert!(
                (actual - expected).abs() <= tolerance,
                "{label}: expected {expected}, got {actual}"
            );
        }
    }

    /// Boundary type and exterior adjacency dispatch: the vertical opaque
    /// boundary types share the wall films, while roofs and floors take their
    /// own correlations and a slab has no exterior air film.
    #[test]
    fn standard_air_film_dispatches_by_boundary_type_and_exterior_adjacency() {
        let wall_exterior = standard_film(AirFilmBoundaryType::Wall, 90.0, None, true);
        for boundary_type in [
            AirFilmBoundaryType::RimJoist,
            AirFilmBoundaryType::Door,
            AirFilmBoundaryType::FoundationWall,
            AirFilmBoundaryType::Window,
        ] {
            assert_eq!(
                standard_film(boundary_type, 90.0, None, true).to_bits(),
                wall_exterior.to_bits(),
                "{boundary_type:?} exterior face matches the exterior wall film"
            );
            assert_eq!(
                standard_film(boundary_type, 90.0, None, false).to_bits(),
                standard_film(AirFilmBoundaryType::Wall, 90.0, None, false).to_bits(),
                "{boundary_type:?} inter-zone face matches the inter-zone wall film"
            );
        }
        assert!(wall_exterior < standard_film(AirFilmBoundaryType::Wall, 90.0, None, false));

        let flat_roof = standard_film(AirFilmBoundaryType::Roof, 0.0, None, true);
        assert_ne!(flat_roof.to_bits(), wall_exterior.to_bits());
        assert_eq!(
            standard_film(AirFilmBoundaryType::Skylight, 0.0, None, true).to_bits(),
            flat_roof.to_bits(),
            "a skylight uses the roof correlation at its tilt"
        );

        let slab = standard_film(AirFilmBoundaryType::Slab, 180.0, None, false);
        assert_approx(slab, r_value_ip_to_si(AIR_FILM_FLAT_REDUCED_IP), 1e-15);
        assert!(slab < standard_film(AirFilmBoundaryType::Wall, 90.0, None, false));
    }

    /// Tilt selects the roof's flat and sloped exponential correlations and
    /// the horizontal floor/ceiling branches; exterior adjacency selects the
    /// outside film on a floor's exterior face.
    #[test]
    fn standard_air_film_dispatches_by_tilt_floor_or_ceiling_and_adjacency() {
        let flat_roof = standard_film(AirFilmBoundaryType::Roof, 0.0, None, true);
        let sloped_roof = standard_film(AirFilmBoundaryType::Roof, 26.565_051_177, None, true);
        let vertical_roof = standard_film(AirFilmBoundaryType::Roof, 90.0, None, true);
        assert!(flat_roof > sloped_roof);
        assert!(sloped_roof > vertical_roof);
        assert!(
            (vertical_roof - standard_film(AirFilmBoundaryType::Wall, 90.0, None, true)).abs()
                < 1e-4,
            "the slope correlation meets the vertical film at 90 degrees"
        );

        let ceiling = standard_film(
            AirFilmBoundaryType::Floor,
            0.0,
            Some(AirFilmFloorOrCeiling::Ceiling),
            false,
        );
        assert_eq!(
            ceiling.to_bits(),
            standard_film(
                AirFilmBoundaryType::Floor,
                0.0,
                Some(AirFilmFloorOrCeiling::Ceiling),
                true,
            )
            .to_bits(),
            "a ceiling takes the floor-average film on both faces regardless of adjacency"
        );
        let floor_interior = standard_film(
            AirFilmBoundaryType::Floor,
            180.0,
            Some(AirFilmFloorOrCeiling::Floor),
            false,
        );
        let floor_exterior = standard_film(
            AirFilmBoundaryType::Floor,
            180.0,
            Some(AirFilmFloorOrCeiling::Floor),
            true,
        );
        assert!(ceiling < floor_interior);
        assert!(floor_exterior < floor_interior);
        assert_eq!(
            standard_film(AirFilmBoundaryType::Floor, 0.0, None, false).to_bits(),
            ceiling.to_bits(),
            "an unset FloorOrCeiling resolves to a ceiling at horizontal tilt 0"
        );
        assert_eq!(
            standard_film(AirFilmBoundaryType::Floor, 180.0, None, false).to_bits(),
            floor_interior.to_bits(),
            "an unset FloorOrCeiling resolves to a floor at downward tilt 180"
        );
    }

    #[test]
    fn vertical_surface_natural_h_and_resistance() {
        // h = 1.31 * 12.9^(1/3) ≈ 3.0723; R = 1/h ≈ 0.3255
        let h = tarp_h_natural(90.0, 12.9, true);
        let expected_h = 1.31 * 12.9_f64.cbrt();
        assert_approx(h, expected_h, 1e-10);
        assert_approx(1.0 / h, 1.0 / expected_h, 1e-6);
    }

    #[test]
    fn enhanced_tilt_above_hotter() {
        // tilt=0 (horizontal), above_hotter=true → enhanced formula
        // h = 9.482 * 12.9^(1/3) / (7.238 - |cos(0 rad)|)
        //   = 9.482 * 12.9^(1/3) / (7.238 - 1.0)
        let h = tarp_h_natural(0.0, 12.9, true);
        let expected_h = 9.482 * 12.9_f64.cbrt() / (7.238 - 0.0_f64.to_radians().cos().abs());
        assert_approx(h, expected_h, 1e-10);
    }

    #[test]
    fn film_resistances_typical_wall_outdoor() {
        // Interior: ASHRAE Simple gives h_conv = 3.076 for vertical surface.
        // Exterior: TARP natural at ΔT = 5.0°C + DOE-2 forced at 2 m/s.
        let (r_int, r_ext) = film_resistances(
            90.0,
            ZoneLabel::Conditioned,
            ZoneLabel::Outdoor,
            2.0,
            10.0,
            10.0,
            SurfaceRoughness::Rough,
        );
        let h_conv = 3.076_f64;
        let h_rad = crate::constants::linearised_h_rad(0.9, 293.15);
        assert_approx(r_int, 1.0 / h_conv, 1e-10);
        assert!(
            r_int > 1.0 / (h_conv + h_rad),
            "conv-only r_int={r_int} must be > combined {:.4}",
            1.0 / (h_conv + h_rad)
        );
        let delta_t = 5.0_f64;
        let h_natural = 1.31 * libm::cbrt(delta_t);
        let windward = 3.26 * libm::pow(2.0_f64, 0.89);
        let leeward = 3.55 * libm::pow(2.0_f64, 0.617);
        let forced_smooth = 0.5 * (windward + leeward);
        let h_glass = libm::sqrt(h_natural * h_natural + forced_smooth * forced_smooth);
        let h_forced = 1.67 * (h_glass - h_natural);
        assert_approx(r_ext, 1.0 / (h_natural + h_forced), 1e-6);
        assert!(r_ext < r_int, "r_ext={r_ext} should be < r_int={r_int}");
    }

    /// Outdoor TARP natural convection follows EnergyPlus's signed
    /// `Tsurf - Tamb` and outward `cos(tilt)` branch rule in both temperature
    /// directions. Zero wind isolates the natural-convection branch.
    #[test]
    fn outdoor_horizontal_natural_convection_follows_temperature_and_tilt() {
        for (label, tilt_deg, avg_ambient_c, enhanced) in [
            ("winter roof", 0.0, 10.0, true),
            ("summer roof", 0.0, 30.0, false),
            ("winter floor", 180.0, 10.0, false),
            ("summer floor", 180.0, 30.0, true),
        ] {
            let (_, r_ext) = film_resistances(
                tilt_deg,
                ZoneLabel::Conditioned,
                ZoneLabel::Outdoor,
                0.0,
                10.0,
                avg_ambient_c,
                SurfaceRoughness::Rough,
            );
            let t_surface = 20.0;
            let t_air = avg_ambient_c + 5.0;
            let delta_t = (t_surface - t_air).abs();
            let abs_cos_tilt = libm::cos(tilt_deg.to_radians()).abs();
            let expected_h = if enhanced {
                9.482 * libm::cbrt(delta_t) / (7.238 - abs_cos_tilt)
            } else {
                1.810 * libm::cbrt(delta_t) / (1.382 + abs_cos_tilt)
            };
            assert!(
                (r_ext - 1.0 / expected_h).abs() <= 1e-12,
                "{label}: expected h={expected_h}, got h={}",
                1.0 / r_ext
            );
        }
    }

    #[test]
    fn film_resistances_interior_boundary_no_forced_convection() {
        // LIV interior, ATC exterior -- not outdoor, so r_ext == r_int.
        let (r_int, r_ext) = film_resistances(
            90.0,
            ZoneLabel::Conditioned,
            ZoneLabel::Attic,
            2.0,
            10.0,
            10.0,
            SurfaceRoughness::Rough,
        );
        assert_approx(r_int, r_ext, 1e-15);
    }

    #[test]
    fn interior_film_resistance_is_convection_only() {
        // ASHRAE Simple gives h_conv = 3.076 for vertical surface,
        // matching E+ CalcASHRAESimpleIntConvCoeff.
        // Linearized h_rad = 4·ε·σ·T_ref³ ≈ 5.14 W/(m²·K) at ε=0.9, T=20°C.
        // In Option 2 (EnergyPlus/TRNSYS/ESP-r), R_film = 1/h_conv (conv-only).
        // h_rad is carried by the star-mesh radiation conductances in the
        // A-matrix, not by R_film.
        let (r_int, _) = film_resistances(
            90.0,
            ZoneLabel::Conditioned,
            ZoneLabel::Outdoor,
            2.0,
            10.0,
            10.0,
            SurfaceRoughness::Rough,
        );
        let h_conv = 3.076_f64;
        let h_rad = crate::constants::linearised_h_rad(0.9, 293.15);
        let r_conv_only = 1.0 / h_conv;
        let r_combined = 1.0 / (h_conv + h_rad);

        assert_approx(r_int, r_conv_only, 1e-10);
        assert!(
            r_int > r_combined + 0.1,
            "conv-only R_film ({r_int:.4}) must be significantly larger than combined ({r_combined:.4})"
        );
        assert!(
            (r_int - 0.325).abs() < 0.01,
            "vertical wall conv-only R_film ≈ 0.325, got {r_int:.4}"
        );
    }

    #[test]
    fn exterior_film_resistance_is_convection_only_no_h_rad() {
        // Exterior film resistance for outdoor-facing surfaces uses
        // TARP natural + DOE-2 forced (no h_rad). Exterior LWR is
        // handled by the explicit exterior longwave solver.
        let (_, r_ext) = film_resistances(
            90.0,
            ZoneLabel::Conditioned,
            ZoneLabel::Outdoor,
            2.0,
            10.0,
            10.0,
            SurfaceRoughness::Rough,
        );
        let delta_t = 5.0_f64;
        let h_natural = 1.31 * libm::cbrt(delta_t);
        let forced_smooth =
            0.5 * (3.26 * libm::pow(2.0_f64, 0.89) + 3.55 * libm::pow(2.0_f64, 0.617));
        let h_glass = libm::sqrt(h_natural * h_natural + forced_smooth * forced_smooth);
        let h_forced = 1.67 * (h_glass - h_natural);
        let r_expected = 1.0 / (h_natural + h_forced);
        assert_approx(r_ext, r_expected, 1e-6);
    }

    #[test]
    fn ashrae_simple_vertical_returns_3_076() {
        assert_approx(ashrae_simple_interior_h_conv(90.0), 3.076, 1e-10);
    }

    // The frozen horizontal regime is geometric: the enhanced coefficient
    // belongs to the roof-class surface (the outward normal up, the
    // interior face pointing down at the zone's warm air, E+'s winter
    // branch) and the reduced coefficient to the floor-class surface (the
    // warm zone air above a face pointing up, the stable stratification).
    // Source: EnergyPlus ConvectionCoefficients.cc CalcASHRAESimpleIntConvCoeff,
    // DeltaTempCosTilt = (Tamb - Tsurf) * cosTilt with the OUTWARD cosTilt.
    #[test]
    fn ashrae_simple_horizontal_roof_class_freezes_enhanced() {
        let h = ashrae_simple_interior_h_conv(0.0);
        assert_approx(h, 4.040, 1e-10);
    }

    #[test]
    fn ashrae_simple_horizontal_floor_class_freezes_reduced() {
        let h = ashrae_simple_interior_h_conv(180.0);
        assert_approx(h, 0.948, 1e-10);
    }

    /// The ceiling under an attic freezes the ASHRAE Simple horizontal
    /// values by its geometry: the boundary's outward normal points up
    /// into the attic, so the interior face points down at the zone's warm
    /// air: the correlation's enhanced winter branch,
    /// h = 4.040 W/(m²·K), R ≈ 0.2475 m²·K/W on both faces. E+'s per-step
    /// form (ConvectionCoefficients.cc CalcASHRAESimpleIntConvCoeff,
    /// `DeltaTempCosTilt = (Tamb - Tsurf) * cosTilt` at the OUTWARD
    /// cosTilt) evaluates enhanced whenever the zone air is warmer than
    /// the face, the heating regime this frozen value carries.
    /// OCHRE's frozen film instead freezes the TARP model at the clamped
    /// ΔT of 12.9 K (h = 1.782, R ≈ 0.561, its committed winter oracle
    /// output's "Attic Floor ... Film Coefficient" columns), and
    /// OS-HPXML v1.12.0 runs the TARP model per step (simcontrols.rb:24-25).
    /// This test fails if the frozen films silently take OCHRE's values;
    /// the divergence of record is docs/alignment/DIVERGENCES.md's.
    #[test]
    fn the_attic_floor_s_frozen_films_are_the_ashrae_simple_horizontal_values() {
        let (r_int, r_ext) = film_resistances(
            0.0,
            ZoneLabel::Conditioned,
            ZoneLabel::Attic,
            2.0,  // wind: never read away from the outdoors
            10.0, // typical ground
            10.0, // typical ambient: the attic interpolates to 16.67
            SurfaceRoughness::Rough,
        );
        assert_approx(r_int, 1.0 / 4.040, 1e-9);
        assert_approx(r_ext, 1.0 / 4.040, 1e-9);
    }

    /// The raised floor's frozen interior film is the ASHRAE Simple
    /// horizontal reduced value: the boundary's outward normal points down
    /// at the ground, so the interior face points up at the zone's warm
    /// air: the stable stratification E+'s per-step form evaluates
    /// reduced at (the zone air warmer than the face, `DeltaTempCosTilt =
    /// (Tamb - Tsurf) * cosTilt < 0` at the outward cosTilt −1), winter
    /// and summer alike.
    #[test]
    fn the_raised_floor_s_frozen_film_is_the_reduced_horizontal_value() {
        let (r_int, _) = film_resistances(
            180.0,
            ZoneLabel::Conditioned,
            ZoneLabel::Ground,
            2.0,
            10.0,
            10.0,
            SurfaceRoughness::Rough,
        );
        assert_approx(r_int, 1.0 / 0.948, 1e-9);
    }

    /// When delta_t=0, all TARP formulas produce h=0 (cbrt(0)=0).
    /// This is physically correct: no temperature difference means no
    /// buoyancy-driven convection.
    #[test]
    fn tarp_h_natural_zero_delta_t_returns_zero() {
        let h_vert = tarp_h_natural(90.0, 0.0, true);
        assert_approx(h_vert, 0.0, 1e-15);

        let h_horiz_above = tarp_h_natural(0.0, 0.0, true);
        assert_approx(h_horiz_above, 0.0, 1e-15);

        let h_horiz_below = tarp_h_natural(0.0, 0.0, false);
        assert_approx(h_horiz_below, 0.0, 1e-15);
    }

    /// `tarp_h_natural_with_abs_cos` is the precomputed-tilt form of
    /// `tarp_h_natural`. Compare both entry points bit for bit against an
    /// independent Walton (1983) TARP reference implementation using `libm`
    /// and the original arithmetic order across the tilt, delta-T, and
    /// warm-side-sign grid, so neither helper can silently drift.
    #[test]
    fn tarp_h_natural_with_abs_cos_matches_tarp_h_natural_bit_for_bit() {
        let walton_1983_reference = |tilt_deg: f64, delta_t_k: f64, above_hotter: bool| -> f64 {
            let cbrt_dt = libm::cbrt(delta_t_k);
            if (tilt_deg - 90.0).abs() < 1e-9 {
                1.31 * cbrt_dt
            } else {
                let cos_tilt = libm::cos(tilt_deg.to_radians()).abs();
                if above_hotter {
                    9.482 * cbrt_dt / (7.238 - cos_tilt)
                } else {
                    1.810 * cbrt_dt / (1.382 + cos_tilt)
                }
            }
        };

        let tilts = [
            90.0_f64,
            90.0 + 5e-10, // inside the 1e-9 vertical branch
            90.0 - 5e-10,
            90.0 + 2e-9, // just outside it, on the correlation's branches
            90.0 - 2e-9,
            0.0,
            15.0,
            30.0,
            45.0,
            60.0,
            120.0,
            135.0,
            165.0,
            180.0,
        ];
        let delta_ts = [0.0, 0.1, 1.0, 5.0, 12.9, 40.0];
        for tilt_deg in tilts {
            let abs_cos_tilt = libm::cos(tilt_deg.to_radians()).abs();
            for delta_t_k in delta_ts {
                for above_hotter in [true, false] {
                    let expected = walton_1983_reference(tilt_deg, delta_t_k, above_hotter);
                    assert_eq!(
                        tarp_h_natural_with_abs_cos(
                            tilt_deg,
                            abs_cos_tilt,
                            delta_t_k,
                            above_hotter
                        )
                        .to_bits(),
                        expected.to_bits(),
                        "precomputed helper: tilt {tilt_deg}, delta_t {delta_t_k}, above_hotter {above_hotter}"
                    );
                    assert_eq!(
                        tarp_h_natural(tilt_deg, delta_t_k, above_hotter).to_bits(),
                        expected.to_bits(),
                        "direct entry point: tilt {tilt_deg}, delta_t {delta_t_k}, above_hotter {above_hotter}"
                    );
                }
            }
            if (tilt_deg - 90.0).abs() >= 1e-9 {
                assert_eq!(
                    tarp_upward_coeff(abs_cos_tilt).to_bits(),
                    tarp_h_natural_with_abs_cos(tilt_deg, abs_cos_tilt, 1.0, true).to_bits(),
                    "upward prefactor matches unit-delta-T TARP at tilt {tilt_deg}"
                );
            }
        }
    }

    #[test]
    fn doe2_exterior_convection_with_abs_cos_matches_direct_entry_point_bit_for_bit() {
        let tilts = [0.0_f64, 15.0, 45.0, 90.0, 120.0, 180.0];
        let delta_ts = [0.0, 0.1, 2.0, 12.9, 40.0];
        let winds = [0.0, 0.05, 2.5, 8.0];
        let roughnesses = [
            SurfaceRoughness::VeryRough,
            SurfaceRoughness::Rough,
            SurfaceRoughness::MediumRough,
            SurfaceRoughness::MediumSmooth,
            SurfaceRoughness::Smooth,
            SurfaceRoughness::VerySmooth,
        ];
        for tilt_deg in tilts {
            let abs_cos_tilt = libm::cos(tilt_deg.to_radians()).abs();
            for delta_t_k in delta_ts {
                for wind in winds {
                    let forced_smooth_h = doe2_mowitt_windward_h(wind);
                    for above_hotter in [true, false] {
                        for roughness in roughnesses {
                            assert_eq!(
                                doe2_exterior_convection_coefficient_with_abs_cos(
                                    tilt_deg,
                                    abs_cos_tilt,
                                    delta_t_k,
                                    above_hotter,
                                    forced_smooth_h,
                                    roughness,
                                )
                                .to_bits(),
                                doe2_exterior_convection_coefficient(
                                    tilt_deg,
                                    delta_t_k,
                                    above_hotter,
                                    forced_smooth_h,
                                    roughness,
                                )
                                .to_bits(),
                                "tilt {tilt_deg}, delta_t {delta_t_k}, wind {wind}, above_hotter {above_hotter}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn typical_zone_temps_known_anchors_and_interpolation() {
        let temps = typical_zone_temps(10.0, 10.0);
        // Anchors
        assert_approx(
            temps[ZoneLabel::Ground.height_order() as usize],
            10.0,
            1e-12,
        );
        assert_approx(
            temps[ZoneLabel::Conditioned.height_order() as usize],
            20.0,
            1e-12,
        );
        assert_approx(
            temps[ZoneLabel::Outdoor.height_order() as usize],
            15.0,
            1e-12,
        );
        // Interpolated: Foundation = 10 + (20-10)*(1/2) = 15
        assert_approx(
            temps[ZoneLabel::Foundation.height_order() as usize],
            15.0,
            1e-12,
        );
        // Garage = 20 + (15-20)*(1/3) = 20 - 5/3 ≈ 18.333...
        assert_approx(
            temps[ZoneLabel::Garage.height_order() as usize],
            20.0 + (15.0 - 20.0) / 3.0,
            1e-12,
        );
        // Attic = 20 + (15-20)*(2/3) = 20 - 10/3 ≈ 16.666...
        assert_approx(
            temps[ZoneLabel::Attic.height_order() as usize],
            20.0 + (15.0 - 20.0) * 2.0 / 3.0,
            1e-12,
        );
    }

    // --- outside material roughness tests ---

    /// Every HPXML siding, roof and foundation wall material takes the
    /// roughness of its EnergyPlus v24.2.0 `ASHRAE_2005_HOF_Materials.idf`
    /// record, transcribed here from the dataset (record name, line of the
    /// name, its Roughness field). Each HPXML enumeration value is listed
    /// once, so a material the table drops, or a record it changes, fails.
    #[test]
    fn every_hpxml_material_takes_its_energyplus_roughness() {
        use OutsideLayer::{FoundationWall as F, Roof as R, Siding as S};
        use SurfaceRoughness::*;
        let expected: &[(OutsideLayer, &str, &str, u32, SurfaceRoughness)] = &[
            (
                S,
                "wood siding",
                "Siding: Wood - bevel 13 by 200mm - lapped",
                2047,
                Rough,
            ),
            (S, "stucco", "F07 25mm stucco", 124, Smooth),
            (S, "synthetic stucco", "F06 EIFS finish", 116, Smooth),
            (S, "vinyl siding", "Siding: Hollow-backed", 2062, Smooth),
            (S, "aluminum siding", "Siding: Hollow-backed", 2062, Smooth),
            (S, "brick veneer", "M01 100mm brick", 332, MediumRough),
            (S, "stone veneer", "F10 25mm stone", 148, MediumRough),
            (
                S,
                "asbestos siding",
                "Siding: Asbestos-cement 6.4mm",
                2022,
                VeryRough,
            ),
            (
                S,
                "fiber cement siding",
                "Siding: Asbestos-cement 6.4mm",
                2022,
                VeryRough,
            ),
            (
                S,
                "composite shingle siding",
                "Asphalt shingles",
                1897,
                VeryRough,
            ),
            (
                S,
                "masonite siding",
                "Siding: Hardboard 11mm",
                2037,
                MediumSmooth,
            ),
            (
                R,
                "asphalt or fiberglass shingles",
                "Asphalt shingles",
                1897,
                VeryRough,
            ),
            (R, "shingles", "Asphalt shingles", 1897, VeryRough),
            (
                R,
                "wood shingles or shakes",
                "Shingles: Wood 400mm - 190-mm exposure",
                2007,
                MediumRough,
            ),
            (R, "slate or tile shingles", "Slate - 13mm", 1907, VeryRough),
            (R, "concrete tiles", "F14 Slate or tile", 180, VeryRough),
            (R, "metal surfacing", "F08 Metal surface", 132, Smooth),
            (
                R,
                "plastic/rubber/synthetic sheeting",
                "Built-up roofing - 10mm",
                1902,
                VeryRough,
            ),
            (
                R,
                "expanded polystyrene sheathing",
                "Insulation: Expanded polystyrene - molded beads - 16kg/m3 density",
                810,
                VeryRough,
            ),
            (
                R,
                "concrete",
                "Concrete: Sand and gravel or stone aggregate concretes - 2400 kg/m3 - 51mm",
                1018,
                MediumRough,
            ),
            (
                R,
                "green roof",
                "Material:RoofVegetation (Energy+.idd.in:5064-5072)",
                0,
                MediumRough,
            ),
            (
                F,
                "solid concrete",
                "Concrete: Sand and gravel or stone aggregate concretes - 2400 kg/m3 - 51mm",
                1018,
                MediumRough,
            ),
            (
                F,
                "concrete block",
                "M05 200mm concrete block",
                364,
                MediumRough,
            ),
            (
                F,
                "concrete block foam core",
                "M05 200mm concrete block",
                364,
                MediumRough,
            ),
            (
                F,
                "concrete block perlite core",
                "M05 200mm concrete block",
                364,
                MediumRough,
            ),
            (
                F,
                "concrete block vermiculite core",
                "M05 200mm concrete block",
                364,
                MediumRough,
            ),
            (
                F,
                "concrete block solid core",
                "M05 200mm concrete block",
                364,
                MediumRough,
            ),
            (F, "double brick", "M01 100mm brick", 332, MediumRough),
            (
                F,
                "wood",
                "Siding: Wood - plywood 9.5mm - lapped",
                2057,
                Rough,
            ),
        ];
        assert_eq!(
            MATERIAL_ROUGHNESS.len(),
            expected.len(),
            "one row per material"
        );
        for &(layer, material, record, line, class) in expected {
            let row = MATERIAL_ROUGHNESS
                .iter()
                .find(|row| row.layer == layer && row.material == material)
                .unwrap_or_else(|| panic!("{layer:?} '{material}' has no row"));
            assert_eq!((row.record, row.line), (record, line), "{material}");
            let (got, warning) = outside_layer_roughness(layer, Some(material)).unwrap();
            assert_eq!(got, class, "{material}");
            assert!(warning.is_none(), "{material} names its material");
        }
    }

    /// A layer that names no material takes the material OS-HPXML defaults
    /// it to, with a warning: wood siding (Rough), asphalt shingles (Very
    /// Rough), solid concrete (Medium Rough). Not a blanket Rough.
    #[test]
    fn a_layer_without_a_material_takes_os_hpxml_default_material() {
        use OutsideLayer::{FoundationWall, Roof, Siding};
        for (layer, given, class, default) in [
            (Siding, None, SurfaceRoughness::Rough, "wood siding"),
            (
                Siding,
                Some("not present"),
                SurfaceRoughness::Rough,
                "wood siding",
            ),
            (
                Siding,
                Some("other"),
                SurfaceRoughness::Rough,
                "wood siding",
            ),
            (Roof, None, SurfaceRoughness::VeryRough, "asphalt"),
            (
                Roof,
                Some("cool roof"),
                SurfaceRoughness::VeryRough,
                "asphalt",
            ),
            (
                Roof,
                Some("no one major type"),
                SurfaceRoughness::VeryRough,
                "asphalt",
            ),
            (
                FoundationWall,
                None,
                SurfaceRoughness::MediumRough,
                "solid concrete",
            ),
        ] {
            let (got, warning) = outside_layer_roughness(layer, given).unwrap();
            assert_eq!(got, class, "{layer:?} {given:?}");
            let warning = warning.expect("a defaulted material is a warning");
            assert!(warning.contains(default), "{warning}");
        }
    }

    /// A value outside a layer's HPXML enumeration is an error, including a
    /// material of another layer.
    #[test]
    fn a_material_outside_the_layer_enumeration_is_an_error() {
        for (layer, material) in [
            (OutsideLayer::Siding, "diamond plate"),
            (OutsideLayer::Siding, "metal surfacing"),
            (OutsideLayer::Roof, "wood siding"),
            (OutsideLayer::FoundationWall, "stucco"),
        ] {
            let err = outside_layer_roughness(layer, Some(material)).unwrap_err();
            assert!(err.to_string().contains(material), "{err}");
        }
    }

    #[test]
    fn smooth_gives_higher_r_ext_than_rough_at_same_wind() {
        // Smooth (Rf=1.11) produces less forced convection, so a higher
        // exterior R, than Rough (Rf=1.67).
        let (_, r_smooth) = film_resistances(
            90.0,
            ZoneLabel::Conditioned,
            ZoneLabel::Outdoor,
            4.0,
            10.0,
            10.0,
            SurfaceRoughness::Smooth,
        );
        let (_, r_rough) = film_resistances(
            90.0,
            ZoneLabel::Conditioned,
            ZoneLabel::Outdoor,
            4.0,
            10.0,
            10.0,
            SurfaceRoughness::Rough,
        );
        assert!(
            r_smooth > r_rough,
            "Smooth R_ext={r_smooth:.6} must exceed Rough R_ext={r_rough:.6}"
        );
    }

    #[test]
    fn very_rough_gives_lower_r_ext_than_rough_at_same_wind() {
        // VeryRough (Rf=2.17) produces more forced convection, so a lower
        // exterior R, than Rough (Rf=1.67).
        let (_, r_very_rough) = film_resistances(
            90.0,
            ZoneLabel::Conditioned,
            ZoneLabel::Outdoor,
            4.0,
            10.0,
            10.0,
            SurfaceRoughness::VeryRough,
        );
        let (_, r_rough) = film_resistances(
            90.0,
            ZoneLabel::Conditioned,
            ZoneLabel::Outdoor,
            4.0,
            10.0,
            10.0,
            SurfaceRoughness::Rough,
        );
        assert!(
            r_very_rough < r_rough,
            "VeryRough R_ext={r_very_rough:.6} must be less than Rough R_ext={r_rough:.6}"
        );
    }

    /// Integration: at minimum delta_t (0.1 °C, clamped from zero) and zero wind
    /// speed, the DOE-2 exterior model produces h_natural + h_forced ≈ 0.608
    /// W/(m²·K). The 1.0 W/(m²·K) floor ensures r_ext = 1.0 / 1.0 = 1.0
    /// rather than 1.0 / 0.608 ≈ 1.645 (or worse, 1.0 / 0 → ∞).
    ///
    /// Without the floor, near-zero exterior convection coefficients produce
    /// numerically unstable film resistance that flows into the window exterior
    /// LWR T_eff correction (h_out in the denominator at longwave.rs:106),
    /// yielding unphysical correction factors.
    #[test]
    fn doe2_exterior_floor_at_zero_wind_min_delta_t() {
        use super::*;
        use crate::test_utils::approx_eq;

        // avg_ambient_c = 15.0 → t_outdoor = 20.0 = t_conditioned → delta_t = 0.1 (clamped)
        let (r_int, r_ext) = film_resistances(
            90.0,
            ZoneLabel::Conditioned,
            ZoneLabel::Outdoor,
            0.0,  // zero wind speed
            10.0, // avg_ground (irrelevant — not Outdoor)
            15.0, // avg_ambient → t_outdoor = 20.0
            SurfaceRoughness::Smooth,
        );

        // At ΔT = 0.1 °C, vertical surface: h_natural = 1.31 × 0.1^(1/3) ≈ 0.608
        // At zero wind: h_glass = sqrt(h_natural² + 0) = h_natural, forced = 0
        // h_natural + h_forced ≈ 0.608 < 1.0 → floor to 1.0 → r_ext = 1.0
        let expected_r_ext = 1.0;
        approx_eq(r_ext, expected_r_ext, 1e-10);

        // Interior should not be affected — h_conv for vertical ≈ 3.076 → r_int ≈ 0.325
        let expected_r_int = 1.0 / 3.076;
        approx_eq(r_int, expected_r_int, 0.001);

        // Without the floor, r_ext would be ≈ 1.645 (1 / 0.608); our result is smaller.
        assert!(
            r_ext < 1.1,
            "with floor, r_ext={r_ext:.6} should be ≤ 1.0; without floor it would be ~1.645"
        );

        // Now verify at typical wind (2 m/s) the floor does NOT override valid values.
        let (_, r_ext_typical) = film_resistances(
            90.0,
            ZoneLabel::Conditioned,
            ZoneLabel::Outdoor,
            2.0,
            10.0,
            10.0,
            SurfaceRoughness::Rough,
        );
        // At 2 m/s, ΔT = 5.0 (t_outdoor = 15.0), h_natural ≈ 2.24, total > 1.0
        // r_ext should be much less than 1.0 (typical exterior R at moderate wind)
        assert!(
            r_ext_typical < 0.5,
            "at 2 m/s wind, r_ext={r_ext_typical:.6} should be well below 1.0 — \
             floor must not override valid values"
        );
    }

    /// DOE-2 MoWITT forced convection dispatches windward/horizontal and
    /// leeward branches and stays zero at zero wind. The horizontal branch is
    /// selected by |cos(tilt)| >= 0.98 regardless of the windward flag.
    #[test]
    fn doe2_mowitt_forced_convection_branches() {
        let wind = 3.0_f64;
        let windward = 3.26 * libm::pow(wind, 0.89);
        let leeward = 3.55 * libm::pow(wind, 0.617);
        assert_approx(doe2_mowitt_windward_h(wind), windward, 1e-12);
        assert_approx(doe2_mowitt_leeward_h(wind), leeward, 1e-12);

        // Vertical wall: windward and leeward branches differ.
        assert_approx(doe2_mowitt_forced_h(90.0, wind, true), windward, 1e-12);
        assert_approx(doe2_mowitt_forced_h(90.0, wind, false), leeward, 1e-12);
        assert!(windward > leeward);

        // Horizontal surfaces (tilt 0 and 180) always take the
        // windward/horizontal correlation.
        for tilt in [0.0, 180.0] {
            assert!(
                doe2_is_horizontal(tilt),
                "tilt {tilt} must take the horizontal branch"
            );
            assert_approx(doe2_mowitt_forced_h(tilt, wind, false), windward, 1e-12);
        }
        // A clearly pitched roof is not horizontal and follows the exposure.
        assert!(!doe2_is_horizontal(26.565));
        assert_approx(doe2_mowitt_forced_h(26.565, wind, false), leeward, 1e-12);

        // Zero wind produces zero forced convection on every branch.
        for (tilt, windward) in [(90.0, true), (90.0, false), (0.0, false)] {
            assert_eq!(doe2_mowitt_forced_h(tilt, 0.0, windward), 0.0);
        }
    }

    /// The DOE-2 exterior film composition scales only the forced excess by
    /// the roughness factor r_f and leaves zero wind at the natural
    /// coefficient.
    #[test]
    fn doe2_exterior_composition_scales_roughness_and_zero_wind() {
        let tilt = 90.0;
        let delta_t = 5.0;
        let forced_smooth = doe2_mowitt_forced_h(tilt, 2.0, true);
        let h_natural = tarp_h_natural(tilt, delta_t, true);
        let h_smooth = libm::sqrt(h_natural * h_natural + forced_smooth * forced_smooth);

        for roughness in [
            SurfaceRoughness::VeryRough,
            SurfaceRoughness::Rough,
            SurfaceRoughness::MediumRough,
            SurfaceRoughness::MediumSmooth,
            SurfaceRoughness::Smooth,
            SurfaceRoughness::VerySmooth,
        ] {
            let expected = h_natural + roughness.factor() * (h_smooth - h_natural);
            let actual =
                doe2_exterior_convection_coefficient(tilt, delta_t, true, forced_smooth, roughness);
            assert_approx(actual, expected, 1e-12);
        }

        for roughness in [SurfaceRoughness::VeryRough, SurfaceRoughness::Smooth] {
            let h = doe2_exterior_convection_coefficient(tilt, delta_t, true, 0.0, roughness);
            assert_approx(h, tarp_h_natural(tilt, delta_t, true), 1e-12);
        }
    }

    /// The static baseline is direction-agnostic: horizontal surfaces use the
    /// windward correlation, while a vertical wall averages windward and
    /// leeward, so the two tilts differ at the same wind speed.
    #[test]
    fn static_baseline_averages_windward_and_leeward_on_vertical_surfaces() {
        let wind = 4.0_f64;
        let vertical = doe2_static_forced_h(90.0, wind);
        let expected_average = 0.5 * (doe2_mowitt_windward_h(wind) + doe2_mowitt_leeward_h(wind));
        assert_approx(vertical, expected_average, 1e-12);
        let horizontal = doe2_static_forced_h(0.0, wind);
        assert_approx(horizontal, doe2_mowitt_windward_h(wind), 1e-12);
        assert!(horizontal > vertical);
    }

    /// The clamp census counts the exterior film coefficient's floor: at
    /// zero wind and a ΔT just above the TARP model's 0.1 K floor (so
    /// the counted ΔT site stays silent) the DOE-2 model's convection
    /// coefficient lands below 1.0 W/(m²·K) and the floor holds it
    /// there. A firing that went uncounted fails the probe.
    #[cfg(feature = "observe")]
    #[test]
    fn clamp_census_counts_the_exterior_film_floor() {
        use hares_types::clamp_census::{self, ClampSite};

        // Drain whatever an earlier test left on this thread's tally:
        // the probe asserts its own firing.
        let _ = clamp_census::take();

        // The zero-wind, near-equal-temperature conditions the floor
        // exists for: avg_ambient 14.89 puts the outdoor anchor at
        // 19.89, ΔT = 0.11 K, and the DOE-2 model produces
        // h ≈ 0.63 < 1.0.
        let (_, r_ext) = film_resistances(
            90.0,
            ZoneLabel::Conditioned,
            ZoneLabel::Outdoor,
            0.0,
            10.0,
            14.89,
            SurfaceRoughness::Smooth,
        );
        assert_approx(r_ext, 1.0, 1e-10);

        let census = clamp_census::take();
        assert_eq!(
            census.count(ClampSite::ExteriorFilmFloor),
            1,
            "the floored exterior film records its clamp"
        );
        assert_eq!(census.total(), 1, "no other site fires in this probe");
    }

    /// The clamp census counts the TARP model's ΔT floor: a surface
    /// within 0.1 K of its zone evaluates the natural-convection model
    /// at the floor, and the firing is recorded. At 4 m/s wind the
    /// exterior film's own 1.0 W/(m²·K) floor stays silent, so the
    /// probe's total pins the ΔT site alone. A firing that went
    /// uncounted fails the probe.
    #[cfg(feature = "observe")]
    #[test]
    fn clamp_census_counts_the_film_delta_t_floor() {
        use hares_types::clamp_census::{self, ClampSite};

        // Drain whatever an earlier test left on this thread's tally:
        // the probe asserts its own firing.
        let _ = clamp_census::take();

        // avg_ambient 15.0 puts the outdoor anchor at 20.0, the
        // conditioned zone's own temperature: ΔT = 0.0, floored to
        // 0.1 K.
        let (_, r_ext) = film_resistances(
            90.0,
            ZoneLabel::Conditioned,
            ZoneLabel::Outdoor,
            4.0,
            10.0,
            15.0,
            SurfaceRoughness::Smooth,
        );
        assert!(
            r_ext < 1.0,
            "at 4 m/s wind the film resistance stays below the floored 1.0 W/(m2 K): {r_ext}"
        );

        let census = clamp_census::take();
        assert_eq!(
            census.count(ClampSite::FilmDeltaTFloor),
            1,
            "the floored film ΔT records its clamp"
        );
        assert_eq!(census.total(), 1, "no other site fires in this probe");
    }
    /// Live DOE-2 forced convection selects windward/leeward from the wind
    /// incidence angle and applies the construction local wind factor.
    #[test]
    fn live_forced_convection_switches_between_windward_and_leeward() {
        let wind = 4.0_f64;
        let windward = doe2_mowitt_windward_h(wind);
        let leeward = doe2_mowitt_leeward_h(wind);
        assert!(windward > leeward);

        // South-facing wall (azimuth 180) with wind from the south (180):
        // windward branch; wind from the north (0): leeward branch.
        assert!(doe2_surface_is_windward(90.0, 180.0, 180.0));
        assert!(!doe2_surface_is_windward(90.0, 180.0, 0.0));
        assert_approx(
            doe2_live_forced_h(90.0, 180.0, 180.0, wind, 1.0),
            windward,
            1e-12,
        );
        assert_approx(
            doe2_live_forced_h(90.0, 180.0, 0.0, wind, 1.0),
            leeward,
            1e-12,
        );

        // A horizontal surface takes the windward/horizontal branch from any
        // direction.
        for wind_dir in [0.0, 90.0, 180.0, 270.0] {
            assert!(doe2_surface_is_windward(0.0, 180.0, wind_dir));
            assert_approx(
                doe2_live_forced_h(0.0, 180.0, wind_dir, wind, 1.0),
                windward,
                1e-12,
            );
        }

        // The local wind factor scales the wind speed before the correlation.
        let local_wind = 0.5 * wind;
        assert_approx(
            doe2_live_forced_h(90.0, 180.0, 180.0, wind, 0.5),
            doe2_mowitt_windward_h(local_wind),
            1e-12,
        );
        assert_eq!(doe2_live_forced_h(90.0, 180.0, 180.0, 0.0, 0.5), 0.0);
    }

    /// EnergyPlus treats the right-angle wind-incidence boundary as windward
    /// (with its 0.001 degree tolerance), not as leeward.
    #[test]
    fn grazing_wind_at_the_windward_boundary_uses_the_windward_branch() {
        let wind = 4.0_f64;
        let expected = doe2_mowitt_windward_h(wind);
        assert!(doe2_surface_is_windward(90.0, 180.0, 90.0));
        assert!(doe2_surface_is_windward(90.0, 180.0, 89.999));
        assert_approx(
            doe2_live_forced_h(90.0, 180.0, 90.0, wind, 1.0),
            expected,
            1e-12,
        );
        assert!(!doe2_surface_is_windward(90.0, 180.0, 89.998));
    }

    /// The live exterior composition matches the analytic TARP + MoWITT
    /// formula and its analytic derivative matches central finite differences
    /// away from the zero-delta cube-root singularity.
    #[test]
    fn live_exterior_convection_matches_finite_difference_derivative() {
        let h_step = 1e-5_f64;
        for tilt_deg in [0.0_f64, 26.565, 90.0, 180.0] {
            let signed_cos_tilt = libm::cos(tilt_deg.to_radians());
            for forced in [0.0_f64, 4.0] {
                for roughness_factor in [1.0_f64, 1.67] {
                    for delta_t in [-20.0_f64, -4.0, 4.0, 20.0] {
                        let air_temp_c = 10.0;
                        let surface_temp_c = air_temp_c + delta_t;
                        let sample = doe2_exterior_convection_and_derivative(
                            tilt_deg,
                            signed_cos_tilt,
                            forced,
                            roughness_factor,
                            surface_temp_c,
                            air_temp_c,
                        );
                        let plus = doe2_exterior_convection_and_derivative(
                            tilt_deg,
                            signed_cos_tilt,
                            forced,
                            roughness_factor,
                            surface_temp_c + h_step,
                            air_temp_c,
                        )
                        .h_w_m2_k;
                        let minus = doe2_exterior_convection_and_derivative(
                            tilt_deg,
                            signed_cos_tilt,
                            forced,
                            roughness_factor,
                            surface_temp_c - h_step,
                            air_temp_c,
                        )
                        .h_w_m2_k;
                        let fd = (plus - minus) / (2.0 * h_step);
                        let tolerance = 1e-5 * sample.dh_dt_surface_w_m2_k2.abs().max(1.0);
                        assert!(
                            (sample.dh_dt_surface_w_m2_k2 - fd).abs() <= tolerance,
                            "tilt {tilt_deg}, forced {forced}, rf {roughness_factor}, delta {delta_t}: \
                             analytic {} vs finite difference {fd}",
                            sample.dh_dt_surface_w_m2_k2
                        );

                        // Independent composition oracle.
                        let above_hotter = delta_t * signed_cos_tilt > 0.0;
                        let h_natural = tarp_h_natural_with_abs_cos(
                            tilt_deg,
                            signed_cos_tilt.abs(),
                            delta_t.abs(),
                            above_hotter,
                        );
                        let h_smooth = libm::sqrt(h_natural * h_natural + forced * forced);
                        let expected = h_natural + roughness_factor * (h_smooth - h_natural);
                        assert!(
                            (sample.h_w_m2_k - expected).abs() <= 1e-12,
                            "tilt {tilt_deg}, delta {delta_t}: h {} vs {expected}",
                            sample.h_w_m2_k
                        );
                    }
                }
            }
        }
    }

    /// Signed `cos(tilt)` selects the enhanced TARP branch with the live
    /// surface-to-air delta: a warm roof (cos +1, delta > 0) is enhanced while
    /// a warm downward-facing floor (cos -1, delta > 0) is reduced, and the
    /// relation reverses when the surface is colder than the air.
    #[test]
    fn live_exterior_convection_uses_signed_cos_tilt_for_buoyancy_branch() {
        let warm_roof = doe2_exterior_convection_and_derivative(
            0.0,
            libm::cos(0.0_f64.to_radians()),
            0.0,
            1.67,
            25.0,
            10.0,
        )
        .h_w_m2_k;
        let warm_floor = doe2_exterior_convection_and_derivative(
            180.0,
            libm::cos(180.0_f64.to_radians()),
            0.0,
            1.67,
            25.0,
            10.0,
        )
        .h_w_m2_k;
        assert!(warm_roof > warm_floor);

        let cold_roof = doe2_exterior_convection_and_derivative(
            0.0,
            libm::cos(0.0_f64.to_radians()),
            0.0,
            1.67,
            5.0,
            10.0,
        )
        .h_w_m2_k;
        let cold_floor = doe2_exterior_convection_and_derivative(
            180.0,
            libm::cos(180.0_f64.to_radians()),
            0.0,
            1.67,
            5.0,
            10.0,
        )
        .h_w_m2_k;
        assert!(cold_floor > cold_roof);
    }

    /// At `T_surface == T_air` the TARP natural term is zero (the coefficient
    /// remains the roughness-scaled forced term), while its cube-root
    /// derivative is singular and reported as non-finite so the solver
    /// bisects.
    #[test]
    fn live_exterior_convection_zero_delta_handles_derivative_singularity() {
        let forced = 5.0_f64;
        let roughness_factor = 1.67_f64;
        for tilt_deg in [0.0_f64, 90.0, 180.0] {
            let sample = doe2_exterior_convection_and_derivative(
                tilt_deg,
                libm::cos(tilt_deg.to_radians()),
                forced,
                roughness_factor,
                12.0,
                12.0,
            );
            assert!(sample.h_w_m2_k.is_finite());
            assert_approx(sample.h_w_m2_k, roughness_factor * forced, 1e-12);
            assert!(
                !sample.dh_dt_surface_w_m2_k2.is_finite(),
                "tilt {tilt_deg}: zero-delta derivative must be non-finite"
            );
        }
        // Even at zero wind the coefficient is finite (zero natural, zero forced).
        let calm = doe2_exterior_convection_and_derivative(90.0, 0.0, 0.0, 1.67, 12.0, 12.0);
        assert_eq!(calm.h_w_m2_k, 0.0);
        assert!(!calm.dh_dt_surface_w_m2_k2.is_finite());
    }
    /// Vertical interior TARP uses the fixed 1.31 slope on both temperature
    /// signs and clamps near zero delta-T at the EnergyPlus low limit.
    #[test]
    fn interior_tarp_vertical_clamps_low_h_and_ignores_delta_sign() {
        let prepared = InteriorConvectionPrepared::new(90.0);
        assert!(prepared.is_vertical());
        for delta_t in [-27.0_f64, -8.0, -1.0, 1.0, 8.0, 27.0] {
            let expected = (1.31 * libm::cbrt(delta_t.abs())).max(TARP_LOW_H_CONV_LIMIT_W_M2_K);
            let h = prepared.h_w_m2_k(delta_t);
            assert!(
                (h - expected).abs() <= 1e-12,
                "vertical delta {delta_t}: h {h} vs {expected}"
            );
        }
        assert_eq!(prepared.h_w_m2_k(0.0), TARP_LOW_H_CONV_LIMIT_W_M2_K);
        assert_eq!(prepared.h_w_m2_k(1e-12), TARP_LOW_H_CONV_LIMIT_W_M2_K);
    }

    /// Horizontal floor (tilt 180) uses enhanced upward convection when the
    /// surface is warmer than the zone, and reduced downward convection when
    /// it is cooler.
    #[test]
    fn interior_tarp_floor_selects_enhanced_upward_and_reduced_downward() {
        let floor = InteriorConvectionPrepared::new(180.0);
        let delta_t = 4.0_f64;
        let warmer_expected = 9.482 * libm::cbrt(delta_t) / (7.238 - 1.0);
        let cooler_expected = 1.810 * libm::cbrt(delta_t) / (1.382 + 1.0);
        let warmer = floor.h_w_m2_k(delta_t);
        let cooler = floor.h_w_m2_k(-delta_t);
        assert!(
            (warmer - warmer_expected).abs() <= 1e-12,
            "floor warmer: {warmer} vs {warmer_expected}"
        );
        assert!(
            (cooler - cooler_expected).abs() <= 1e-12,
            "floor cooler: {cooler} vs {cooler_expected}"
        );
        assert!(warmer > cooler);
    }

    /// Horizontal ceiling/roof (tilt 0) reverses the floor branch selection:
    /// a cooler roof is enhanced, a warmer roof is reduced.
    #[test]
    fn interior_tarp_roof_selects_enhanced_when_cooler_and_reduced_when_warmer() {
        let roof = InteriorConvectionPrepared::new(0.0);
        let delta_t = 9.0_f64;
        let cooler_expected = 9.482 * libm::cbrt(delta_t) / (7.238 - 1.0);
        let warmer_expected = 1.810 * libm::cbrt(delta_t) / (1.382 + 1.0);
        let cooler = roof.h_w_m2_k(-delta_t);
        let warmer = roof.h_w_m2_k(delta_t);
        assert!(
            (cooler - cooler_expected).abs() <= 1e-12,
            "roof cooler: {cooler} vs {cooler_expected}"
        );
        assert!(
            (warmer - warmer_expected).abs() <= 1e-12,
            "roof warmer: {warmer} vs {warmer_expected}"
        );
        assert!(cooler > warmer);
    }

    /// Tilted surfaces follow the same signed-cosine branch rule, and every
    /// orientation clamps to the low limit near zero delta-T.
    #[test]
    fn interior_tarp_tilted_surfaces_clamp_near_zero_and_preserve_sign_flip() {
        for tilt_deg in [0.0_f64, 30.0, 45.0, 90.0, 135.0, 180.0] {
            let prepared = InteriorConvectionPrepared::new(tilt_deg);
            for delta_t in [0.0_f64, 1e-12, 1e-6, 1e-4] {
                assert_eq!(
                    prepared.h_w_m2_k(delta_t),
                    TARP_LOW_H_CONV_LIMIT_W_M2_K,
                    "tilt {tilt_deg} near-zero warmer delta {delta_t}"
                );
                assert_eq!(
                    prepared.h_w_m2_k(-delta_t),
                    TARP_LOW_H_CONV_LIMIT_W_M2_K,
                    "tilt {tilt_deg} near-zero cooler delta {delta_t}"
                );
            }
            let large_positive = prepared.h_w_m2_k(12.0);
            let large_negative = prepared.h_w_m2_k(-12.0);
            if (tilt_deg - 90.0).abs() > 1e-9 {
                let test_point = prepared.slope_for_delta_t(1.0);
                let expected_warmer =
                    (test_point * libm::cbrt(12.0)).max(TARP_LOW_H_CONV_LIMIT_W_M2_K);
                assert!(
                    (large_positive - expected_warmer).abs() <= 1e-12,
                    "tilt {tilt_deg}: warmer h {large_positive} vs {expected_warmer}"
                );
                assert_ne!(
                    large_positive.to_bits(),
                    large_negative.to_bits(),
                    "tilt {tilt_deg}: non-vertical sign flip must swap TARP branches"
                );
            } else {
                assert_eq!(large_positive.to_bits(), large_negative.to_bits());
            }
        }
    }
}
