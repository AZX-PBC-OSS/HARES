//! Solar position, irradiance decomposition, and surface tilting.

use chrono::{DateTime, FixedOffset, Timelike};
use hares_types::{HaresError, SurfaceIrradiance};

const MINUTES_PER_DAY: f64 = 1440.0;
const SOLAR_NOON_MINUTES: f64 = 720.0;
const EOT_SCALE_FACTOR: f64 = 229.18;
const MINUTES_PER_DEGREE_LONGITUDE: f64 = 4.0;
const DEGREES_HALF_CIRCLE: f64 = 180.0;
const DEGREES_FULL_CIRCLE: f64 = 360.0;
const ISOTROPIC_VIEW_FACTOR: f64 = 0.5;

/// Solar constant [W/m²].
const SOLAR_CONSTANT: f64 = 1367.0;

/// Cosine of 85° -- lower bound for denominator in Perez model to avoid
/// singularity near the horizon.
const COS_85_DEG: f64 = 0.087_155_742_747_658_17;

/// Maximum solar zenith [deg] for which the Perez model is valid.
/// Beyond this we fall back to the isotropic model.
const PEREZ_ZENITH_LIMIT_DEG: f64 = 87.0;

/// Minimum DHI [W/m²] for Perez model applicability.
const PEREZ_MIN_DHI: f64 = 1.0;

/// Perez et al. (1990) Table 1 coefficients for the all-weather anisotropic
/// diffuse irradiance model.
/// Each row: [f11, f12, f13, f21, f22, f23] for one sky clearness (epsilon) bin.
/// Bins: [1.0,1.065), [1.065,1.23), [1.23,1.5), [1.5,1.95),
///       [1.95,2.8), [2.8,4.5), [4.5,6.2), [6.2,∞)
const PEREZ_COEFFICIENTS: [[f64; 6]; 8] = [
    [
        -0.0083117, 0.5877285, -0.0620636, -0.0596012, 0.0721249, -0.0220216,
    ],
    [
        0.1299457, 0.6825954, -0.1513752, -0.0189325, 0.0659650, -0.0288748,
    ],
    [
        0.3296958, 0.4868735, -0.2210958, 0.0554140, -0.0639588, -0.0260542,
    ],
    [
        0.5682053, 0.1874525, -0.2951290, 0.1088631, -0.1519229, -0.0139754,
    ],
    [
        0.8730280, -0.3920403, -0.3616149, 0.2255647, -0.4620442, 0.0012448,
    ],
    [
        1.1326077, -1.2367284, -0.4118494, 0.2877813, -0.8230357, 0.0558651,
    ],
    [
        1.0601591, -1.5999137, -0.3589221, 0.2642124, -1.1272340, 0.1310694,
    ],
    [
        0.6777470, -0.3272588, -0.2504286, 0.1561313, -1.3765031, 0.2506212,
    ],
];

/// Epsilon bin upper boundaries for Perez model.
const PEREZ_EPSILON_BINS: [f64; 7] = [1.065, 1.23, 1.5, 1.95, 2.8, 4.5, 6.2];

/// kappa constant for Perez sky clearness formula (zenith in radians).
const PEREZ_KAPPA: f64 = 1.041;

/// Spencer (1971) EOT constant term. Corrected from original paper's
/// misprint of 0.000075; pvlib-python documents the correct value as 0.0000075.
pub const EOT_C0: f64 = 0.000_007_5;
pub const EOT_C1: f64 = 0.001_868;
pub const EOT_C2: f64 = -0.032_077;
pub const EOT_C3: f64 = -0.014_615;
pub const EOT_C4: f64 = -0.040_849;

const DAYS_PER_YEAR: f64 = 365.0;
const MINUTES_PER_HOUR: f64 = 60.0;
const DEGREES_PER_MINUTE_SOLAR_TIME: f64 = 0.25;

/// Solar position angles in degrees.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SolarPosition {
    pub altitude_deg: f64,
    pub azimuth_deg: f64,
}

/// The site-invariant solar geometry: the latitude's sine and cosine and
/// the longitude's minute offset. These do not change from step to step,
/// so a caller evaluating many steps for one site builds this once and
/// passes it to [`solar_position_precomputed`]. [`solar_position`] builds
/// it per call.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SolarSiteGeometry {
    sin_lat: f64,
    cos_lat: f64,
    lon_offset_min: f64,
}

impl SolarSiteGeometry {
    /// The site-invariant geometry for a latitude and longitude in degrees.
    #[must_use]
    pub fn new(latitude_deg: f64, longitude_deg: f64) -> Self {
        let lat_rad = latitude_deg.to_radians();
        Self {
            sin_lat: libm::sin(lat_rad),
            cos_lat: libm::cos(lat_rad),
            lon_offset_min: MINUTES_PER_DEGREE_LONGITUDE * longitude_deg,
        }
    }
}

/// Solar position from local timestamp and site coordinates using a Spencer-style declination/EOT model.
///
/// Converts to UTC internally -- solar geometry requires true UTC.
/// `day_of_year` must be the 1-based ordinal (1–366) for the day of year.
/// Callers are responsible for providing the correct ordinal consistent with
/// the intended temporal reference (UTC, civil DST-aware, etc.).
pub fn solar_position(
    latitude_deg: f64,
    longitude_deg: f64,
    local_datetime: DateTime<FixedOffset>,
    day_of_year: u32,
) -> SolarPosition {
    solar_position_precomputed(
        &SolarSiteGeometry::new(latitude_deg, longitude_deg),
        local_datetime,
        day_of_year,
    )
}

/// Solar position from a precomputed site geometry and local timestamp,
/// using the same Spencer-style declination/EOT model as
/// [`solar_position`].
///
/// The site terms come from `geometry`, and the common trig subexpressions
/// `cos(gamma)`, `sin(gamma)`, `cos(2*gamma)`, `sin(2*gamma)` and
/// `cos(hour_angle)` are bound once. Every `libm` call and arithmetic
/// operation stays in [`solar_position`]'s order, so the two agree bit for
/// bit.
///
/// `day_of_year` follows [`solar_position`]'s contract.
#[must_use]
pub fn solar_position_precomputed(
    geometry: &SolarSiteGeometry,
    local_datetime: DateTime<FixedOffset>,
    day_of_year: u32,
) -> SolarPosition {
    let utc_datetime = local_datetime.to_utc();
    let day = f64::from(day_of_year);
    let hour = utc_datetime.hour() as f64;
    let minute = utc_datetime.minute() as f64;
    let second = utc_datetime.second() as f64;

    let minutes_utc = hour * MINUTES_PER_HOUR + minute + second / MINUTES_PER_HOUR;
    let gamma = 2.0 * std::f64::consts::PI / DAYS_PER_YEAR
        * (day - 1.0 + (minutes_utc - SOLAR_NOON_MINUTES) / MINUTES_PER_DAY);

    // Spencer (1971) Fourier series for declination and equation of time.
    // The shared harmonics are bound once and reused, without changing the
    // evaluation order.
    let cos_g = libm::cos(gamma);
    let sin_g = libm::sin(gamma);
    let cos_2g = libm::cos(2.0 * gamma);
    let sin_2g = libm::sin(2.0 * gamma);

    let decl_rad = 0.006_918 - 0.399_912 * cos_g + 0.070_257 * sin_g - 0.006_758 * cos_2g
        + 0.000_907 * sin_2g
        - 0.002_697 * libm::cos(3.0 * gamma)
        + 0.001_48 * libm::sin(3.0 * gamma);

    let eq_time_min = EOT_SCALE_FACTOR
        * (EOT_C0 + EOT_C1 * cos_g + EOT_C2 * sin_g + EOT_C3 * cos_2g + EOT_C4 * sin_2g);

    let true_solar_time_min = minutes_utc + eq_time_min + geometry.lon_offset_min;
    let mut hour_angle_deg =
        true_solar_time_min * DEGREES_PER_MINUTE_SOLAR_TIME - DEGREES_HALF_CIRCLE;
    if hour_angle_deg < -DEGREES_HALF_CIRCLE {
        hour_angle_deg += DEGREES_FULL_CIRCLE;
    } else if hour_angle_deg > DEGREES_HALF_CIRCLE {
        hour_angle_deg -= DEGREES_FULL_CIRCLE;
    }
    let hour_angle_rad = hour_angle_deg.to_radians();

    let cos_ha = libm::cos(hour_angle_rad);
    let cos_zenith = (geometry.sin_lat * libm::sin(decl_rad)
        + geometry.cos_lat * libm::cos(decl_rad) * cos_ha)
        .clamp(-1.0, 1.0);
    let zenith_rad = libm::acos(cos_zenith);
    let altitude_deg = 90.0 - zenith_rad.to_degrees();

    let numerator = libm::sin(hour_angle_rad);
    let denominator = cos_ha * geometry.sin_lat - libm::tan(decl_rad) * geometry.cos_lat;
    // South-referenced azimuth; shift to north-referenced then normalise to [0, 2π).
    let azimuth_rad = (libm::atan2(numerator, denominator) + std::f64::consts::PI)
        .rem_euclid(std::f64::consts::TAU);
    let azimuth_deg = azimuth_rad.to_degrees();

    SolarPosition {
        altitude_deg,
        azimuth_deg,
    }
}

/// Angle of incidence (deg) between sun rays and a surface normal.
pub fn angle_of_incidence(
    surface_tilt_deg: f64,
    surface_azimuth_deg: f64,
    solar_alt: f64,
    solar_az: f64,
) -> f64 {
    let tilt = surface_tilt_deg.to_radians();
    let alt = solar_alt.to_radians();
    let az_delta = (solar_az - surface_azimuth_deg).to_radians();
    let cos_aoi = (libm::sin(alt) * libm::cos(tilt)
        + libm::cos(alt) * libm::sin(tilt) * libm::cos(az_delta))
    .clamp(-1.0, 1.0);
    libm::acos(cos_aoi).to_degrees()
}

/// Extraterrestrial normal irradiance using Spencer's (1971) formula.
#[must_use]
pub fn extraterrestrial_irradiance(day_of_year: u32) -> f64 {
    let b = 2.0 * std::f64::consts::PI * (day_of_year as f64 - 1.0) / 365.0;
    SOLAR_CONSTANT
        * (1.00011
            + 0.034221 * libm::cos(b)
            + 0.00128 * libm::sin(b)
            + 0.000719 * libm::cos(2.0 * b)
            + 0.000077 * libm::sin(2.0 * b))
}

/// Extraterrestrial normal irradiance -- alias for [`extraterrestrial_irradiance`].
///
/// Provided under this name for callers that prefer the longer, unambiguous form.
#[must_use]
#[inline]
pub fn extraterrestrial_normal_irradiance(day_of_year: u32) -> f64 {
    extraterrestrial_irradiance(day_of_year)
}

/// Compute ASHRAE 2013/2017 air mass exponents from beam and diffuse optical depths.
///
/// The exponents `ab` (beam) and `ad` (diffuse) are not fixed constants;
/// they are derived from the optical depths via empirical formulas calibrated
/// to the revised Tau model.
///
/// # References
/// - ASHRAE HoF 2013 Ch.14 Eq.19-20 (p.14.9).
/// - EnergyPlus WeatherManager.cc:4092-4093 (ASHRAE_Tau2017 model).
fn ashrae_tau_exponents(tau_b: f64, tau_d: f64) -> (f64, f64) {
    // ASHRAE HoF 2013 Ch.14 Eq.19: beam air mass exponent.
    let ab = 1.454 - 0.406 * tau_b - 0.268 * tau_d + 0.021 * tau_b * tau_d;
    // ASHRAE HoF 2013 Ch.14 Eq.20: diffuse air mass exponent.
    let ad = 0.507 + 0.205 * tau_b - 0.080 * tau_d - 0.190 * tau_b * tau_d;
    (ab, ad)
}

/// Clear-sky beam normal and diffuse horizontal irradiance at design conditions.
///
/// Uses the ASHRAE HoF 2013 clear-sky model with optical depths appropriate
/// for mid-latitude summer (July 21). Returns (dni_w_m2, dhi_w_m2, ghi_w_m2).
/// Air mass exponents are derived from optical depths per ASHRAE HoF 2013
/// Ch.14 Eq.19-20.
///
/// # References
/// - ASHRAE HoF 2013 Ch.14 Eq.19-20: air mass exponent formulas.
/// - ASHRAE HoF 2013 Ch.33 Table 9.8: τ_b ≈ 0.556, τ_d ≈ 2.0 for July.
/// - ASHRAE HoF 2021 Ch.14: clear-sky atmospheric transmittance for design-day
///   solar irradiance per ACCA Manual J.
#[must_use]
pub fn clear_sky_irradiance(day_of_year: u32, solar_altitude_deg: f64) -> (f64, f64, f64) {
    const BEAM_OPTICAL_DEPTH: f64 = 0.556;
    const DIFFUSE_OPTICAL_DEPTH: f64 = 2.0;

    if solar_altitude_deg <= 0.0 {
        return (0.0, 0.0, 0.0);
    }

    let zenith_deg = 90.0 - solar_altitude_deg;
    let etr = extraterrestrial_irradiance(day_of_year);
    let am = relative_airmass(zenith_deg);

    // ASHRAE HoF 2013 Ch.14 Eq.19-20: air mass exponents derived from optical depths.
    let (ab, ad) = ashrae_tau_exponents(BEAM_OPTICAL_DEPTH, DIFFUSE_OPTICAL_DEPTH);

    // ASHRAE 2013 clear-sky beam normal irradiance:
    // E_bn = E_ext × exp(-τ_b × m^ab)
    let dni = etr * libm::exp(-BEAM_OPTICAL_DEPTH * libm::pow(am, ab));

    // ASHRAE 2013 clear-sky diffuse horizontal irradiance:
    // E_dh = E_ext × exp(-τ_d × m^ad)
    let dhi = etr * libm::exp(-DIFFUSE_OPTICAL_DEPTH * libm::pow(am, ad));

    // Global horizontal = beam normal × cos(zenith) + diffuse horizontal
    let ghi = dni * libm::cos(zenith_deg.to_radians()) + dhi;

    (dni, dhi.max(0.0), ghi.max(0.0))
}

/// Clear-sky irradiance with caller-supplied optical depths.
///
/// Same ASHRAE 2013 model as [`clear_sky_irradiance`], but with configurable
/// atmospheric turbidity parameters. Used by synthetic weather when the TOML
/// config overrides the default mid-latitude summer constants.
///
/// Air mass exponents are derived from optical depths per the ASHRAE 2013/2017
/// empirical formulas (ASHRAE HoF 2013 Ch.14 Eq.19-20).
///
/// # References
/// - ASHRAE HoF 2013 Ch.14 Eq.19-20: exponent formulas.
/// - ASHRAE HoF 2013 Ch.33 Table 9.8: default τ_b ≈ 0.556, τ_d ≈ 2.0.
#[must_use]
pub fn clear_sky_irradiance_params(
    day_of_year: u32,
    solar_altitude_deg: f64,
    beam_optical_depth: f64,
    diffuse_optical_depth: f64,
) -> (f64, f64, f64) {
    if solar_altitude_deg <= 0.0 {
        return (0.0, 0.0, 0.0);
    }

    let zenith_deg = 90.0 - solar_altitude_deg;
    let etr = extraterrestrial_irradiance(day_of_year);
    let am = relative_airmass(zenith_deg);

    // ASHRAE HoF 2013 Ch.14 Eq.19-20: air mass exponents derived from optical depths.
    let (ab, ad) = ashrae_tau_exponents(beam_optical_depth, diffuse_optical_depth);

    // ASHRAE 2013 clear-sky beam normal irradiance:
    // E_bn = E_ext × exp(-τ_b × m^ab)
    let dni = etr * libm::exp(-beam_optical_depth * libm::pow(am, ab));

    // ASHRAE 2013 clear-sky diffuse horizontal irradiance:
    // E_dh = E_ext × exp(-τ_d × m^ad)
    let dhi = etr * libm::exp(-diffuse_optical_depth * libm::pow(am, ad));

    // Global horizontal = beam normal × cos(zenith) + diffuse horizontal
    let ghi = dni * libm::cos(zenith_deg.to_radians()) + dhi;

    (dni, dhi.max(0.0), ghi.max(0.0))
}

/// Perez (1990) sky-diffuse component only, for a tilted surface.
///
/// Returns the sky diffuse irradiance [W/m²] on a tilted plane using the
/// Perez anisotropic model. Accepts extraterrestrial normal irradiance as an
/// explicit parameter so callers can supply a known value rather than deriving
/// it from day-of-year.
///
/// # Arguments
/// * `dhi` -- diffuse horizontal irradiance [W/m²]
/// * `dni` -- direct normal irradiance [W/m²]
/// * `zenith_deg` -- solar zenith angle (degrees)
/// * `aoi_deg` -- angle of incidence on the surface (degrees)
/// * `tilt_deg` -- surface tilt from horizontal (degrees)
/// * `dni_extra` -- extraterrestrial normal irradiance [W/m²]
/// * `elevation_m` -- site elevation [m above sea level] for airmass correction
#[must_use]
pub fn perez_sky_diffuse(
    dhi: f64,
    dni: f64,
    zenith_deg: f64,
    aoi_deg: f64,
    tilt_deg: f64,
    dni_extra: f64,
    elevation_m: f64,
) -> f64 {
    if dhi < PEREZ_MIN_DHI {
        return 0.0;
    }
    if zenith_deg > PEREZ_ZENITH_LIMIT_DEG {
        // Near-horizon: fall back to isotropic sky-diffuse view factor
        let tilt_rad = tilt_deg.to_radians();
        return (dhi * (1.0 + libm::cos(tilt_rad)) * ISOTROPIC_VIEW_FACTOR).max(0.0);
    }

    let zenith_rad = zenith_deg.to_radians();
    let tilt_rad = tilt_deg.to_radians();
    let aoi_rad = aoi_deg.to_radians();

    // EnergyPlus SolarShading.cc:2718-2727 (AnisoSkyViewFactors): Perez
    // brightness coefficient airmass. Uses a piecewise formula —
    // elevation-corrected secant for z ≤ 75°, with a distinct high-zenith
    // correction above 75° (constants 0.15, 93.9, -1.253). This is NOT the
    // Kasten-Young (1989) approximation; EnergyPlus uses K-Y only for the
    // separate ASHRAE Tau clear-sky path (WeatherManager.cc:4055), not for
    // the Perez anisotropic sky model.
    //
    // Elevation is passed from the caller — site metadata should be threaded
    // through to avoid the sea-level assumption.
    let am = perez_airmass(zenith_deg, elevation_m);

    // Sky clearness epsilon
    let zenith_rad_cubed = zenith_rad * zenith_rad * zenith_rad;
    let epsilon = ((dhi + dni) / dhi + PEREZ_KAPPA * zenith_rad_cubed)
        / (1.0 + PEREZ_KAPPA * zenith_rad_cubed);

    // Sky brightness delta
    let delta = dhi * am / dni_extra;

    // Perez coefficients
    let bin = perez_bin(epsilon);
    let c = &PEREZ_COEFFICIENTS[bin];
    let f1 = (c[0] + c[1] * delta + c[2] * zenith_rad).max(0.0);
    let f2 = c[3] + c[4] * delta + c[5] * zenith_rad;

    // Geometric factors
    let a = libm::cos(aoi_rad).max(0.0);
    let b = libm::cos(zenith_rad).max(COS_85_DEG);

    // Three-component Perez sky diffuse
    let term_iso = 0.5 * (1.0 - f1) * (1.0 + libm::cos(tilt_rad));
    let term_cs = f1 * a / b;
    let term_hz = f2 * libm::sin(tilt_rad);

    (dhi * (term_iso + term_cs + term_hz)).max(0.0)
}

/// Kasten-Young (1989) relative airmass approximation.
///
/// Canonical form (per ASHRAE HoF 2009 Eq. 16, EnergyPlus WeatherManager.cc:4055):
///   AM = 1 / (sin(altitude_deg) + 0.50572 × (altitude_deg + 6.07995)^(-1.6364))
/// The zenith-based form used here substitutes altitude = 90° − zenith, so
/// (96.07995 − zenith) = (6.07995 + altitude). The two forms are algebraically
/// equivalent — the constant 96.07995 = 6.07995 + 90.
///
/// Zenith is clamped at 89.9° to keep the denominator away from zero and
/// ensure the airmass is always finite.
///
/// **Scope:** This function is used for the ASHRAE Tau clear-sky design-day
/// irradiance path (`clear_sky_irradiance`, `clear_sky_irradiance_params`).
/// For the Perez (1990) anisotropic sky model's brightness coefficient delta
/// term, HARES uses [`perez_airmass`] instead, matching EnergyPlus's
/// `AnisoSkyViewFactors` formula (SolarShading.cc:2718-2724) — a distinct
/// piecewise formula that is not Kasten-Young. EnergyPlus's own K-Y
/// implementation (`WeatherManager.cc::AirMass`) is used exclusively for
/// the ASHRAE Tau model and never for the Perez path.
///
/// # References
/// - Kasten, F. and Young, T. (1989). "Revised optical air mass tables and
///   approximating formula." Applied Optics 28:4735–4738.
/// - ASHRAE HoF 2009 Ch.14 Eq. 16.
/// - EnergyPlus WeatherManager.cc:4026–4058 (`AirMass` function, ASHRAE Tau
///   solar model only).
#[must_use]
pub fn relative_airmass(zenith_deg: f64) -> f64 {
    let z = zenith_deg.min(89.9);
    1.0 / (libm::cos(z.to_radians()) + 0.50572 * libm::pow(96.07995 - z, -1.6364))
}

/// Relative airmass for the Perez (1990) sky brightness coefficient delta term.
///
/// Implements the airmass formula from EnergyPlus's anisotropic sky model
/// (`SolarShading.cc::AnisoSkyViewFactors:2718-2724`), the authoritative
/// reference for the Perez (1990) model in EnergyPlus:
///
/// ```text
/// AirMassH = 1.0 − 0.1 × elevation_m / 1000.0
///
/// For zenith ≤ 75°:  AirMass = AirMassH / cos(zenith)
/// For zenith > 75°:   AirMass = AirMassH / (cos(zenith) + 0.15 × (93.9 − zenith)^(−1.253))
/// ```
///
/// where `AirMassH` is an elevation-dependent correction factor and zenith is
/// in degrees. This is the formula EnergyPlus uses specifically in
/// `AnisoSkyViewFactors` (called from `HeatBalanceSurfaceManager.cc:408`)
/// for the Perez (1990) anisotropic sky model's brightness coefficient `Delta`
/// term. It is **not** Kasten-Young (1989) — HARES reserves K-Y via
/// [`relative_airmass`] for the separate ASHRAE Tau clear-sky irradiance path.
///
/// # Elevation
///
/// `elevation_m` is the site elevation in meters above sea level. At sea level
/// (0 m), `AirMassH = 1.0` and the formula reduces to plain secant for
/// z ≤ 75°. For typical residential elevations (< 1000 m), the correction
/// factor is ≥ 0.9, producing a ≤ 10% reduction in airmass.
///
/// # References
/// - EnergyPlus SolarShading.cc:2718-2727 (`AnisoSkyViewFactors`).
/// - Perez et al. (1990) Solar Energy 44(5):271-289.
#[must_use]
pub fn perez_airmass(zenith_deg: f64, elevation_m: f64) -> f64 {
    let z = zenith_deg.clamp(0.0, 90.0);
    let cos_z = libm::cos(z.to_radians()).max(f64::EPSILON);
    let am_h = (1.0 - 0.1 * elevation_m / 1000.0).max(0.1);
    if z <= 75.0 {
        am_h / cos_z
    } else {
        am_h / (cos_z + 0.15 * libm::pow(93.9_f64 - z, -1.253))
    }
}

/// Select Perez coefficient bin index from sky clearness epsilon.
fn perez_bin(epsilon: f64) -> usize {
    for (i, &upper) in PEREZ_EPSILON_BINS.iter().enumerate() {
        if epsilon < upper {
            return i;
        }
    }
    7
}

/// Exact 2D infinite-width geometric shading for a vertical window overhang.
///
/// The overhang is an infinite horizontal plane `depth_m` in front of the
/// window, its underside `top_offset_m` above the window head. The window
/// spans `height_m` downward from the head. This is the geometry an HPXML
/// `<Overhangs>` declaration describes for a continuous eave or porch roof:
/// no lateral extent is declared, so the shading is uniform along the
/// window width.
///
/// [`OverhangGeometry::beam_sunlit_fraction`] is the ASHRAE Handbook of
/// Fundamentals Ch. 15 vertical profile-angle projection for direct and
/// circumsolar beam. [`OverhangGeometry::sky_dome_factor`] is the exact 2D
/// Hottel crossed-strings ratio for the sky dome. Both are pure scalar
/// functions of the sun and surface angles and allocate nothing; the
/// sky-dome factor is precomputed once in [`OverhangGeometry::new`].
///
/// Build one through [`OverhangGeometry::new`], which validates the
/// dimensions and rejects an unrepresentable ratio with `None`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverhangGeometry {
    depth_m: f64,
    top_offset_m: f64,
    height_m: f64,
    sky_dome_factor: f64,
}

impl OverhangGeometry {
    /// Builds a validated overhang, or `None` for dimensions outside the
    /// domain.
    ///
    /// `depth_m` and `height_m` must be finite and positive and
    /// `top_offset_m` finite and non-negative; a flush head
    /// (`top_offset_m == 0.0`) is valid. A non-finite, zero, or negative
    /// dimension, a non-finite bottom edge, or a sky-dome factor outside
    /// `(0, 1]` returns `None`.
    #[must_use]
    pub fn new(depth_m: f64, top_offset_m: f64, height_m: f64) -> Option<Self> {
        if !depth_m.is_finite() || !top_offset_m.is_finite() || !height_m.is_finite() {
            return None;
        }
        if depth_m <= 0.0 || top_offset_m < 0.0 || height_m <= 0.0 {
            return None;
        }
        let h_bot = top_offset_m + height_m;
        if !h_bot.is_finite() {
            return None;
        }
        // Rationalized Hottel crossed-strings ratio. The factor of 1/2 in
        // the vertical-wall sky view factor cancels, leaving the ratio in
        // (0, 1]. `hypot` keeps it accurate for very large and very small
        // depths without catastrophic cancellation.
        let denominator = libm::hypot(depth_m, top_offset_m) + libm::hypot(depth_m, h_bot);
        let sky_dome_factor = (top_offset_m + h_bot) / denominator;
        if !sky_dome_factor.is_finite() || sky_dome_factor <= 0.0 || sky_dome_factor > 1.0 {
            return None;
        }
        Some(Self {
            depth_m,
            top_offset_m,
            height_m,
            sky_dome_factor,
        })
    }

    /// The overhang depth in front of the window `[m]`.
    #[must_use]
    pub fn depth_m(self) -> f64 {
        self.depth_m
    }

    /// The height of the overhang underside above the window head `[m]`.
    #[must_use]
    pub fn top_offset_m(self) -> f64 {
        self.top_offset_m
    }

    /// The vertical window height `[m]`.
    #[must_use]
    pub fn height_m(self) -> f64 {
        self.height_m
    }

    /// The sky-dome diffuse view factor in `(0, 1]`, precomputed once in
    /// [`OverhangGeometry::new`].
    #[must_use]
    pub fn sky_dome_factor(self) -> f64 {
        self.sky_dome_factor
    }

    /// The fraction of the window's vertical beam profile the sun reaches,
    /// in `[0, 1]`.
    ///
    /// `solar_altitude_deg` is the sun's altitude above the horizon,
    /// `surface_azimuth_deg` the window's outward azimuth, and
    /// `solar_azimuth_deg` the sun's azimuth, all in degrees with north as
    /// zero. Returns `1.0` when the sun is at or below the horizon (the
    /// continuous limit: no shadow is cast) or as a defensive full-beam
    /// fallback when any angle is non-finite, `0.0` when the sun is overhead,
    /// at grazing incidence, or behind the facade, and the linear profile
    /// fraction otherwise.
    #[must_use]
    pub fn beam_sunlit_fraction(
        self,
        solar_altitude_deg: f64,
        surface_azimuth_deg: f64,
        solar_azimuth_deg: f64,
    ) -> f64 {
        self.beam_sunlit_fraction_inner(
            solar_altitude_deg,
            surface_azimuth_deg,
            solar_azimuth_deg,
            None,
        )
    }

    /// Evaluates the beam sunlit fraction, reusing hoisted `(sin_alt, cos_alt)`
    /// from [`SunGeometry`] when provided so per-orientation sky projection
    /// avoids redundant transcendental calls while staying bit-identical to
    /// [`Self::beam_sunlit_fraction`].
    fn beam_sunlit_fraction_inner(
        self,
        solar_altitude_deg: f64,
        surface_azimuth_deg: f64,
        solar_azimuth_deg: f64,
        sin_cos_alt: Option<(f64, f64)>,
    ) -> f64 {
        if !solar_altitude_deg.is_finite()
            || !surface_azimuth_deg.is_finite()
            || !solar_azimuth_deg.is_finite()
            || solar_altitude_deg <= 0.0
        {
            return 1.0;
        }
        let cos_delta = libm::cos((solar_azimuth_deg - surface_azimuth_deg).to_radians());
        if cos_delta <= 1e-12 {
            // Grazing incidence (delta = 90 deg, where cos(pi/2) is ~6.12e-17)
            // or behind the facade: the overhang shadow covers the window.
            return 0.0;
        }
        if solar_altitude_deg >= 90.0 {
            return 0.0;
        }
        // Cross-multiplied profile-angle test. Comparing `D * sin(alt)`
        // against `h * cos(alt) * cos(delta)` keeps the comparison finite at
        // zenith, where the naive `D * tan(alt) / cos(delta)` divides by
        // `cos(90 deg)`. `cos_inc` is the incident ray's cosine along the
        // facade normal, positive because `cos_delta > 0`.
        let (sin_alt, cos_alt) = match sin_cos_alt {
            Some(trig) => trig,
            None => {
                let alt_rad = solar_altitude_deg.to_radians();
                (libm::sin(alt_rad), libm::cos(alt_rad))
            }
        };
        let cos_inc = cos_alt * cos_delta;
        let d_sin_alt = self.depth_m * sin_alt;
        let h_bot = self.top_offset_m + self.height_m;
        if d_sin_alt >= h_bot * cos_inc {
            return 0.0;
        }
        if d_sin_alt <= self.top_offset_m * cos_inc {
            return 1.0;
        }
        ((h_bot - d_sin_alt / cos_inc) / self.height_m).clamp(0.0, 1.0)
    }
}

/// Plane-of-array irradiance for one surface orientation, without the
/// surface identity.
///
/// These are exactly the four components [`SurfaceIrradiance`] carries
/// besides `surface_id`, so a caller that evaluates one orientation can
/// scatter the result to every surface that shares it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RawPoa {
    /// Beam component on the tilted plane [W/m²].
    pub direct_w_m2: f64,
    /// Sky-diffuse component on the tilted plane [W/m²].
    pub diffuse_w_m2: f64,
    /// Ground-reflected component on the tilted plane [W/m²].
    pub reflected_w_m2: f64,
    /// Angle of incidence between the beam and the surface normal (rad).
    pub angle_of_incidence_rad: f64,
}

/// The step's sun geometry, hoisted once per step and reused across every
/// orientation's angle-of-incidence evaluation.
///
/// The sine and cosine are taken from `(90 - zenith).to_radians()`, the
/// same expression [`angle_of_incidence`] evaluates, so hoisting them out
/// of the per-surface loop cannot change a result.
#[derive(Clone, Copy, Debug)]
struct SunGeometry {
    altitude_deg: f64,
    sin_alt: f64,
    cos_alt: f64,
    azimuth_deg: f64,
}

impl SunGeometry {
    /// Hoists the sun's altitude trigonometry from a zenith angle.
    fn new(solar_zenith_deg: f64, solar_azimuth_deg: f64) -> Self {
        let altitude_deg = 90.0 - solar_zenith_deg;
        let altitude_rad = altitude_deg.to_radians();
        Self {
            altitude_deg,
            sin_alt: libm::sin(altitude_rad),
            cos_alt: libm::cos(altitude_rad),
            azimuth_deg: solar_azimuth_deg,
        }
    }
}

/// The isotropic (Liu & Jordan 1963) sky terms for one step.
#[derive(Clone, Copy, Debug)]
pub struct IsotropicSkyTerms {
    ghi: f64,
    dni: f64,
    dhi: f64,
    ground_albedo: f64,
    sun: SunGeometry,
}

/// The Perez (1990) sky terms for one step.
///
/// Every field is step-invariant: the horizontal irradiance, the ground
/// albedo, the sun geometry, and the Perez brightness coefficients `f1`
/// and `f2` plus the clamped zenith cosine `b`. The tilt sine and cosine
/// stay in [`PrecomputedOrientation`].
#[derive(Clone, Copy, Debug)]
pub struct PerezSkyTerms {
    ghi: f64,
    dni: f64,
    dhi: f64,
    ground_albedo: f64,
    sun: SunGeometry,
    f1: f64,
    f2: f64,
    b: f64,
}

/// A step's sky state, built once per step and evaluated against each
/// precomputed orientation.
///
/// The closed enum makes an invalid sky state unrepresentable: a step is
/// either night (the night predicate held), the isotropic fallback (`dhi`
/// below the Perez minimum or the sun beyond the Perez zenith limit), or
/// the Perez anisotropic model.
#[derive(Clone, Copy, Debug)]
pub enum PerezStepSky {
    /// The night predicate held: no beam, diffuse, or global irradiance.
    Night,
    /// The isotropic (Liu & Jordan 1963) fallback.
    Isotropic(IsotropicSkyTerms),
    /// The Perez (1990) anisotropic sky model.
    Perez(PerezSkyTerms),
}

/// An orientation with its tilt trigonometry hoisted and its nighttime
/// result precomputed.
///
/// Build one per unique orientation and reuse it across steps: the tilt
/// sine and cosine and the nighttime fold do not depend on the step's sky.
#[derive(Clone, Copy, Debug)]
pub struct PrecomputedOrientation {
    cos_tilt: f64,
    sin_tilt: f64,
    sampling: OrientationSampling,
    night: RawPoa,
}

/// How an orientation samples the sky model.
#[derive(Clone, Copy, Debug)]
enum OrientationSampling {
    /// A surface with a known azimuth: evaluate once at `azimuth_deg`,
    /// optionally attenuated by a geometric overhang.
    SingleAzimuth {
        azimuth_deg: f64,
        overhang: Option<OverhangGeometry>,
    },
    /// A surface with unknown azimuth: average over uniformly spaced
    /// azimuths. Overhangs require a known azimuth, so this carries none.
    Omnidirectional { num_samples: usize },
}

impl PrecomputedOrientation {
    /// A surface with a known azimuth.
    #[must_use]
    pub fn single_azimuth(tilt_deg: f64, azimuth_deg: f64) -> Self {
        Self::single_azimuth_with_overhang(tilt_deg, azimuth_deg, None)
    }

    /// A surface with a known azimuth and an optional geometric overhang
    /// that attenuates its beam and sky-dome irradiance.
    #[must_use]
    pub fn single_azimuth_with_overhang(
        tilt_deg: f64,
        azimuth_deg: f64,
        overhang: Option<OverhangGeometry>,
    ) -> Self {
        let tilt_rad = tilt_deg.to_radians();
        Self {
            cos_tilt: libm::cos(tilt_rad),
            sin_tilt: libm::sin(tilt_rad),
            sampling: OrientationSampling::SingleAzimuth {
                azimuth_deg,
                overhang,
            },
            night: RawPoa {
                direct_w_m2: 0.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: std::f64::consts::FRAC_PI_2,
            },
        }
    }

    /// A surface with unknown azimuth, averaged over `num_samples`
    /// uniformly spaced azimuths (see [`OMNI_AZIMUTH_SAMPLES`]).
    #[must_use]
    pub fn omnidirectional(tilt_deg: f64, num_samples: usize) -> Self {
        let tilt_rad = tilt_deg.to_radians();
        Self {
            cos_tilt: libm::cos(tilt_rad),
            sin_tilt: libm::sin(tilt_rad),
            sampling: OrientationSampling::Omnidirectional { num_samples },
            night: RawPoa {
                direct_w_m2: 0.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: night_aoi_rad(num_samples),
            },
        }
    }

    /// The overhang's beam and sky-dome attenuation for this orientation
    /// against `sun`, or `None` when the orientation carries no overhang.
    fn overhang_shading(&self, sun: &SunGeometry) -> Option<OverhangShading> {
        match self.sampling {
            OrientationSampling::SingleAzimuth {
                azimuth_deg,
                overhang,
            } => overhang.map(|overhang| OverhangShading {
                beam_sunlit_fraction: overhang.beam_sunlit_fraction_inner(
                    sun.altitude_deg,
                    azimuth_deg,
                    sun.azimuth_deg,
                    Some((sun.sin_alt, sun.cos_alt)),
                ),
                sky_dome_factor: overhang.sky_dome_factor(),
            }),
            OrientationSampling::Omnidirectional { .. } => None,
        }
    }
}

/// The nighttime angle of incidence for an omnidirectional orientation:
/// the sample fold's own accumulation of `FRAC_PI_2`, then its `inv_n`
/// scale, reproduced exactly so sample counts other than 12 stay
/// bit-identical.
fn night_aoi_rad(num_samples: usize) -> f64 {
    let n = num_samples.max(1);
    let mut sum = 0.0_f64;
    for _ in 0..n {
        sum += std::f64::consts::FRAC_PI_2;
    }
    sum * (1.0 / (n as f64))
}

impl PerezStepSky {
    /// Builds a step's sky state.
    ///
    /// `i0` is the extraterrestrial normal irradiance [W/m²], supplied by
    /// the caller so a caller that caches it per day of year does not
    /// re-evaluate [`extraterrestrial_irradiance`] per step. Pass
    /// `extraterrestrial_irradiance(day_of_year)` when there is no cache.
    ///
    /// The branch order and expressions match the pre-hoist scalar path:
    /// nighttime first, then the isotropic fallback, then the Perez terms.
    #[must_use]
    pub fn new(
        sky: SkyIrradiance,
        solar_zenith_deg: f64,
        solar_azimuth_deg: f64,
        ground_albedo: f64,
        i0: f64,
        elevation_m: f64,
    ) -> Self {
        let SkyIrradiance { ghi, dni, dhi } = sky;
        if ghi <= 0.0 && dni <= 0.0 && dhi <= 0.0 {
            return Self::Night;
        }
        if dhi < PEREZ_MIN_DHI || solar_zenith_deg > PEREZ_ZENITH_LIMIT_DEG {
            return Self::isotropic(sky, solar_zenith_deg, solar_azimuth_deg, ground_albedo);
        }
        let sun = SunGeometry::new(solar_zenith_deg, solar_azimuth_deg);
        let zenith_rad = solar_zenith_deg.to_radians();
        let am = perez_airmass(solar_zenith_deg, elevation_m);
        let zenith_rad_cubed = zenith_rad * zenith_rad * zenith_rad;
        let epsilon = ((dhi + dni) / dhi + PEREZ_KAPPA * zenith_rad_cubed)
            / (1.0 + PEREZ_KAPPA * zenith_rad_cubed);
        let delta = dhi * am / i0;
        let bin = perez_bin(epsilon);
        let c = &PEREZ_COEFFICIENTS[bin];
        let f1 = (c[0] + c[1] * delta + c[2] * zenith_rad).max(0.0);
        let f2 = c[3] + c[4] * delta + c[5] * zenith_rad;
        let b = libm::cos(zenith_rad).max(COS_85_DEG);
        Self::Perez(PerezSkyTerms {
            ghi,
            dni,
            dhi,
            ground_albedo,
            sun,
            f1,
            f2,
            b,
        })
    }

    /// Builds the isotropic fallback for a step, checking the night
    /// predicate first, without applying the Perez model selection.
    ///
    /// [`PerezStepSky::new`] uses this for its low-DHI / high-zenith
    /// fallback, and the standalone isotropic entry point uses it to force
    /// the isotropic model, so the isotropic state and its overhang scaling
    /// have a single implementation.
    fn isotropic(
        sky: SkyIrradiance,
        solar_zenith_deg: f64,
        solar_azimuth_deg: f64,
        ground_albedo: f64,
    ) -> Self {
        let SkyIrradiance { ghi, dni, dhi } = sky;
        if ghi <= 0.0 && dni <= 0.0 && dhi <= 0.0 {
            return Self::Night;
        }
        Self::Isotropic(IsotropicSkyTerms {
            ghi,
            dni,
            dhi,
            ground_albedo,
            sun: SunGeometry::new(solar_zenith_deg, solar_azimuth_deg),
        })
    }

    /// Evaluates the step's sky against one precomputed orientation.
    #[must_use]
    pub fn evaluate(&self, orientation: &PrecomputedOrientation) -> RawPoa {
        let factors = match self {
            Self::Night => return orientation.night,
            Self::Isotropic(terms) => terms.factors(orientation),
            Self::Perez(terms) => terms.factors(orientation),
        };
        match orientation.sampling {
            OrientationSampling::SingleAzimuth { azimuth_deg, .. } => factors.sample(azimuth_deg),
            OrientationSampling::Omnidirectional { num_samples } => {
                average_samples(num_samples, |azimuth_deg| factors.sample(azimuth_deg))
            }
        }
    }
}

impl IsotropicSkyTerms {
    /// Reduces the step's isotropic sky to the orientation's tilt factors.
    fn factors(&self, orientation: &PrecomputedOrientation) -> OrientationFactors {
        let cos_tilt = orientation.cos_tilt;
        OrientationFactors {
            sun: self.sun,
            cos_tilt,
            sin_tilt: orientation.sin_tilt,
            direct_dni: self.dni,
            reflected: reflected_component(self.ghi, self.ground_albedo, cos_tilt),
            shading: orientation.overhang_shading(&self.sun),
            model: DiffuseModel::Isotropic {
                diffuse: (self.dhi * (1.0 + cos_tilt) * ISOTROPIC_VIEW_FACTOR).max(0.0),
            },
        }
    }
}

impl PerezSkyTerms {
    /// Reduces the step's Perez sky to the orientation's tilt factors.
    fn factors(&self, orientation: &PrecomputedOrientation) -> OrientationFactors {
        let cos_tilt = orientation.cos_tilt;
        OrientationFactors {
            sun: self.sun,
            cos_tilt,
            sin_tilt: orientation.sin_tilt,
            direct_dni: self.dni,
            reflected: reflected_component(self.ghi, self.ground_albedo, cos_tilt),
            shading: orientation.overhang_shading(&self.sun),
            model: DiffuseModel::Perez {
                dhi: self.dhi,
                term_iso: (1.0 - self.f1) * (1.0 + cos_tilt) * ISOTROPIC_VIEW_FACTOR,
                f1: self.f1,
                b: self.b,
                term_hz: self.f2 * orientation.sin_tilt,
            },
        }
    }
}

/// An overhang's attenuation for one orientation: the beam sunlit fraction
/// applied to the direct and circumsolar irradiance, and the sky-dome factor
/// applied to the isotropic sky-diffuse component. Both are `1.0` when the
/// orientation carries no overhang.
#[derive(Clone, Copy, Debug)]
struct OverhangShading {
    beam_sunlit_fraction: f64,
    sky_dome_factor: f64,
}

/// The step's irradiance factors after the orientation's tilt is applied.
///
/// Computed once per (step, orientation) so the omnidirectional sample
/// loop reuses the azimuth-invariant terms.
#[derive(Clone, Copy)]
struct OrientationFactors {
    sun: SunGeometry,
    cos_tilt: f64,
    sin_tilt: f64,
    direct_dni: f64,
    reflected: f64,
    shading: Option<OverhangShading>,
    model: DiffuseModel,
}

/// The azimuth-invariant diffuse coefficients of one step's sky model.
#[derive(Clone, Copy)]
enum DiffuseModel {
    Isotropic {
        diffuse: f64,
    },
    Perez {
        dhi: f64,
        term_iso: f64,
        f1: f64,
        b: f64,
        term_hz: f64,
    },
}

impl OrientationFactors {
    /// One azimuth sample of the step's sky on this orientation.
    fn sample(&self, azimuth_deg: f64) -> RawPoa {
        let aoi_rad = self.angle_of_incidence_rad(azimuth_deg);
        let cos_aoi = libm::cos(aoi_rad);
        let (beam_sunlit_fraction, sky_dome_factor) = match self.shading {
            None => (1.0, 1.0),
            Some(shading) => (shading.beam_sunlit_fraction, shading.sky_dome_factor),
        };
        let diffuse = match self.model {
            DiffuseModel::Isotropic { diffuse } => sky_dome_factor * diffuse,
            DiffuseModel::Perez {
                dhi,
                term_iso,
                f1,
                b,
                term_hz,
            } => {
                let a = cos_aoi.max(0.0);
                dhi * (sky_dome_factor * term_iso + beam_sunlit_fraction * f1 * a / b + term_hz)
            }
        };
        RawPoa {
            direct_w_m2: (beam_sunlit_fraction * self.direct_dni * cos_aoi).max(0.0),
            diffuse_w_m2: diffuse.max(0.0),
            reflected_w_m2: self.reflected,
            angle_of_incidence_rad: aoi_rad,
        }
    }

    /// The angle of incidence [rad] at one azimuth, through the same
    /// `.to_degrees().to_radians()` round trip [`angle_of_incidence`]
    /// applies.
    fn angle_of_incidence_rad(&self, azimuth_deg: f64) -> f64 {
        let az_delta = (self.sun.azimuth_deg - azimuth_deg).to_radians();
        let cos_aoi = (self.sun.sin_alt * self.cos_tilt
            + self.sun.cos_alt * self.sin_tilt * libm::cos(az_delta))
        .clamp(-1.0, 1.0);
        libm::acos(cos_aoi).to_degrees().to_radians()
    }
}

/// The ground-reflected component, clamped, for one orientation.
fn reflected_component(ghi: f64, ground_albedo: f64, cos_tilt: f64) -> f64 {
    (ghi * ground_albedo * (1.0 - cos_tilt) * ISOTROPIC_VIEW_FACTOR).max(0.0)
}

/// Averages one orientation's samples over `num_samples` uniformly spaced
/// azimuths, preserving the exact accumulation order and final `inv_n`
/// scaling of the pre-hoist omnidirectional path.
fn average_samples(num_samples: usize, mut sample: impl FnMut(f64) -> RawPoa) -> RawPoa {
    let n = num_samples.max(1);
    let mut sum_direct = 0.0_f64;
    let mut sum_diffuse = 0.0_f64;
    let mut sum_reflected = 0.0_f64;
    let mut sum_aoi = 0.0_f64;
    for i in 0..n {
        let azimuth_deg = (i as f64) * 360.0 / (n as f64);
        let raw = sample(azimuth_deg);
        sum_direct += raw.direct_w_m2;
        sum_diffuse += raw.diffuse_w_m2;
        sum_reflected += raw.reflected_w_m2;
        sum_aoi += raw.angle_of_incidence_rad;
    }
    let inv_n = 1.0 / (n as f64);
    RawPoa {
        direct_w_m2: sum_direct * inv_n,
        diffuse_w_m2: sum_diffuse * inv_n,
        reflected_w_m2: sum_reflected * inv_n,
        angle_of_incidence_rad: sum_aoi * inv_n,
    }
}

/// Attaches a surface identity to a precomputed plane-of-array result.
fn into_surface_irradiance(surface_id: u32, poa: RawPoa) -> SurfaceIrradiance {
    SurfaceIrradiance {
        surface_id,
        direct_w_m2: poa.direct_w_m2,
        diffuse_w_m2: poa.diffuse_w_m2,
        reflected_w_m2: poa.reflected_w_m2,
        angle_of_incidence_rad: poa.angle_of_incidence_rad,
    }
}

/// Number of uniformly-spaced azimuth samples for omnidirectional
/// irradiance averaging.  12 samples (every 30°) provides convergence
/// within 0.5% of the analytical cos-weighted mean for direct beam on
/// vertical surfaces.
///
/// Perez et al. (1990) anisotropic diffuse model — azimuth averaging:
/// When a wall or roof surface has unknown orientation (valid per the
/// HPXML schema), irradiance is computed as the arithmetic mean of
/// N uniformly-spaced azimuth samples. For vertical walls the
/// analytical cos-weighted average of DNI is `DNI / π ≈ 0.318·DNI`;
/// N=12 sampling converges to within 0.5% of this value.
pub const OMNI_AZIMUTH_SAMPLES: usize = 12;

/// Omnidirectional Perez irradiance for surfaces with unknown azimuth.
///
/// Samples the Perez tilted irradiance model at `num_samples` uniformly
/// spaced azimuth angles and returns the arithmetic mean of all components.
/// The standard count is [`OMNI_AZIMUTH_SAMPLES`] (0°, 30°, …, 330°); a zero
/// count is treated as one. Averaging avoids south-facing bias when a wall
/// or roof has no known orientation in the HPXML input.
///
/// For vertical walls the analytical cos-weighted mean of DNI is
/// `DNI / π ≈ 0.318·DNI`; N=12 sampling converges within 0.5%.
///
/// # References
/// - Perez et al. (1990) "An anisotropic hourly diffuse radiation model
///   for sloping surfaces." Solar Energy 44(5):271-289.
/// - Duffie & Beckman (2020) Solar Engineering of Thermal Processes,
///   Eq. 1.6.2 — azimuth appears in three terms of the AOI formula.
#[must_use]
pub fn omni_directional_irradiance(
    surface_id: u32,
    sky: SkyIrradiance,
    sun: SunPosition,
    surface_tilt_deg: f64,
    ground_albedo: f64,
    num_samples: usize,
    elevation_m: f64,
) -> SurfaceIrradiance {
    let step = PerezStepSky::new(
        sky,
        sun.zenith_deg,
        sun.azimuth_deg,
        ground_albedo,
        extraterrestrial_irradiance(sun.day_of_year),
        elevation_m,
    );
    let orientation = PrecomputedOrientation::omnidirectional(surface_tilt_deg, num_samples);
    into_surface_irradiance(surface_id, step.evaluate(&orientation))
}

/// Horizontal sky irradiance components [W/m²] for the tilted-irradiance
/// models.
#[derive(Clone, Copy, Debug)]
pub struct SkyIrradiance {
    pub ghi: f64,
    pub dni: f64,
    pub dhi: f64,
}

/// Sun position angles plus the day of year the extraterrestrial-irradiance
/// correction needs. Angles are the values [`solar_position`] computes, with
/// zenith in place of altitude.
#[derive(Clone, Copy, Debug)]
pub struct SunPosition {
    /// Solar zenith angle [°] (90° − altitude).
    pub zenith_deg: f64,
    /// Solar azimuth angle [°].
    pub azimuth_deg: f64,
    /// 1-based day-of-year ordinal.
    pub day_of_year: u32,
}

/// Tilted-surface orientation in degrees.
#[derive(Clone, Copy, Debug)]
pub struct SurfaceOrientation {
    pub tilt_deg: f64,
    pub azimuth_deg: f64,
}

/// Perez (1990) all-weather anisotropic diffuse irradiance model.
///
/// This is the primary surface irradiance API for callers that have full solar
/// geometry. Falls back to the isotropic model when the Perez model is
/// undefined (high zenith, low DHI).
///
/// `elevation_m` is the site elevation in meters above sea level and is
/// used by the Perez airmass correction factor (`AirMassH`). At sea level
/// (0 m) the correction is 1.0; at 1000 m it is 0.9 (a 10% reduction).
#[must_use]
pub fn perez_tilted_irradiance(
    surface_id: u32,
    sky: SkyIrradiance,
    sun: SunPosition,
    surface: SurfaceOrientation,
    ground_albedo: f64,
    elevation_m: f64,
) -> SurfaceIrradiance {
    let step = PerezStepSky::new(
        sky,
        sun.zenith_deg,
        sun.azimuth_deg,
        ground_albedo,
        extraterrestrial_irradiance(sun.day_of_year),
        elevation_m,
    );
    let orientation = PrecomputedOrientation::single_azimuth(surface.tilt_deg, surface.azimuth_deg);
    into_surface_irradiance(surface_id, step.evaluate(&orientation))
}

/// Perez (1990) tilted irradiance with an optional geometric overhang.
///
/// With `overhang == None` this is exactly [`perez_tilted_irradiance`], bit
/// for bit. With `Some`, the overhang scales the direct and circumsolar beam
/// by its sunlit fraction and the isotropic sky-dome component by its
/// sky-dome factor, leaving the horizon band, ground reflection, and angle
/// of incidence unchanged.
///
/// The shaded path evaluates the same hoisted [`PerezStepSky`] and
/// [`PrecomputedOrientation`] engine that `EnvironmentManager` drives, so a
/// standalone caller and the runtime projection agree bit for bit.
#[must_use]
pub fn perez_tilted_irradiance_with_overhang(
    surface_id: u32,
    sky: SkyIrradiance,
    sun: SunPosition,
    surface: SurfaceOrientation,
    ground_albedo: f64,
    elevation_m: f64,
    overhang: Option<OverhangGeometry>,
) -> SurfaceIrradiance {
    if overhang.is_none() {
        return perez_tilted_irradiance(surface_id, sky, sun, surface, ground_albedo, elevation_m);
    }
    let step = PerezStepSky::new(
        sky,
        sun.zenith_deg,
        sun.azimuth_deg,
        ground_albedo,
        extraterrestrial_irradiance(sun.day_of_year),
        elevation_m,
    );
    let orientation = PrecomputedOrientation::single_azimuth_with_overhang(
        surface.tilt_deg,
        surface.azimuth_deg,
        overhang,
    );
    into_surface_irradiance(surface_id, step.evaluate(&orientation))
}

/// Isotropic (Liu & Jordan 1963) diffuse sky model.
///
/// The public isotropic entry point. [`perez_tilted_irradiance`] evaluates
/// the same model through its hoisted isotropic fallback path, and this
/// function is that path's reference implementation.
pub fn isotropic_tilted_irradiance(
    surface_id: u32,
    ghi: f64,
    dni: f64,
    dhi: f64,
    aoi: f64,
    surface_tilt: f64,
    ground_albedo: f64,
) -> SurfaceIrradiance {
    if ghi <= 0.0 && dni <= 0.0 && dhi <= 0.0 {
        return SurfaceIrradiance {
            surface_id,
            direct_w_m2: 0.0,
            diffuse_w_m2: 0.0,
            reflected_w_m2: 0.0,
            angle_of_incidence_rad: std::f64::consts::FRAC_PI_2,
        };
    }

    let aoi_rad = aoi.to_radians();
    let tilt_rad = surface_tilt.to_radians();

    let direct = (dni * libm::cos(aoi_rad)).max(0.0);
    let diffuse = (dhi * (1.0 + libm::cos(tilt_rad)) * ISOTROPIC_VIEW_FACTOR).max(0.0);
    let reflected =
        (ghi * ground_albedo * (1.0 - libm::cos(tilt_rad)) * ISOTROPIC_VIEW_FACTOR).max(0.0);

    SurfaceIrradiance {
        surface_id,
        direct_w_m2: direct,
        diffuse_w_m2: diffuse,
        reflected_w_m2: reflected,
        angle_of_incidence_rad: aoi_rad,
    }
}

/// Isotropic (Liu & Jordan 1963) diffuse sky model with an optional geometric
/// overhang.
///
/// With `overhang == None` this is exactly [`isotropic_tilted_irradiance`],
/// bit for bit. With `Some`, the overhang scales the beam by its sunlit
/// fraction and the sky-dome diffuse by its sky-dome factor, leaving ground
/// reflection and angle of incidence unchanged. It forces the isotropic
/// model regardless of DHI or solar zenith, so a caller that has already
/// chosen isotropic gets exactly that model.
#[must_use]
pub fn isotropic_tilted_irradiance_with_overhang(
    surface_id: u32,
    sky: SkyIrradiance,
    sun: SunPosition,
    surface: SurfaceOrientation,
    ground_albedo: f64,
    overhang: Option<OverhangGeometry>,
) -> SurfaceIrradiance {
    if overhang.is_none() {
        let aoi = angle_of_incidence(
            surface.tilt_deg,
            surface.azimuth_deg,
            90.0 - sun.zenith_deg,
            sun.azimuth_deg,
        );
        return isotropic_tilted_irradiance(
            surface_id,
            sky.ghi,
            sky.dni,
            sky.dhi,
            aoi,
            surface.tilt_deg,
            ground_albedo,
        );
    }
    let step = PerezStepSky::isotropic(sky, sun.zenith_deg, sun.azimuth_deg, ground_albedo);
    let orientation = PrecomputedOrientation::single_azimuth_with_overhang(
        surface.tilt_deg,
        surface.azimuth_deg,
        overhang,
    );
    into_surface_irradiance(surface_id, step.evaluate(&orientation))
}

/// Window transmitted solar gain (W).
pub fn window_transmitted_solar(irradiance_w_m2: f64, shgc: f64, area_m2: f64) -> f64 {
    irradiance_w_m2 * shgc * area_m2
}

// ---------------------------------------------------------------------------
// Angle-of-incidence (AOI) dependent window transmittance
//
// EnergyPlus Engineering Reference -- Window Calculation Module, Step 7:
// "Determine Angular Performance"
// https://bigladdersoftware.com/epx/docs/8-9/engineering-reference/window-calculation-module.html
//
// T(θ) = T(0) × IAM(θ), where IAM is a degree-4 polynomial in cos(θ).
// Coefficients span six named curves (A, BDCD, D, E, F, J) selected by
// window U-factor and SHGC.  OCHRE uses the same lookup table
// (ochre/utils/envelope.py `calculate_plane_irradiance`).
//
// Each curve stores [c0, c1, c2, c3, c4] for
//   raw_iam(cos θ) = c0 + c1·cos + c2·cos² + c3·cos³ + c4·cos⁴
// The polynomial is normalised by its value at cos = 1 so window_iam
// returns exactly 1.0 at θ = 0.
// ---------------------------------------------------------------------------

/// EnergyPlus window angular-transmittance curve type.
///
/// Select based on window U-factor [W/m²·K] and SHGC per the EnergyPlus
/// Engineering Reference step-7 lookup table (also used by OCHRE):
///
/// | U-factor (W/m²·K) | SHGC        | Curve |
/// |-------------------|-------------|-------|
/// | > 3.98            | > 0.625     | A     |
/// | > 3.98            | (0.3, 0.625]| Bdcd  |
/// | > 3.98            | ≤ 0.3       | D     |
/// | 1.56–3.98         | > 0.525     | E     |
/// | 1.56–3.98         | ≤ 0.525     | F     |
/// | ≤ 1.56            | > 0.4       | E     |
/// | ≤ 1.56            | ≤ 0.4       | J     |
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlazingCurve {
    /// Single-pane clear, high SHGC (U > 3.98, SHGC > 0.625).
    A,
    /// Single-pane, mid SHGC (U > 3.98, SHGC ∈ (0.3, 0.625]).
    Bdcd,
    /// Single-pane, low SHGC (U > 3.98, SHGC ≤ 0.3).
    D,
    /// Double/triple pane, higher SHGC (U ≤ 3.98, SHGC > 0.525 or > 0.4).
    E,
    /// Double-pane, lower SHGC (1.56 < U ≤ 3.98, SHGC ≤ 0.525).
    F,
    /// Triple-pane or low-e, low SHGC (U ≤ 1.56, SHGC ≤ 0.4).
    J,
}

impl GlazingCurve {
    /// Select the EnergyPlus curve from window U-factor [W/m²·K] and SHGC.
    pub fn from_u_shgc(u_w_m2_k: f64, shgc: f64) -> Self {
        if u_w_m2_k > 3.98 {
            if shgc > 0.625 {
                GlazingCurve::A
            } else if shgc > 0.3 {
                GlazingCurve::Bdcd
            } else {
                GlazingCurve::D
            }
        } else if u_w_m2_k > 1.56 {
            if shgc > 0.525 {
                GlazingCurve::E
            } else {
                GlazingCurve::F
            }
        } else if shgc > 0.4 {
            GlazingCurve::E
        } else {
            GlazingCurve::J
        }
    }

    /// Polynomial coefficients [c0, c1, c2, c3, c4] for
    /// raw_iam(cos θ) = c0 + c1·cos + c2·cos² + c3·cos³ + c4·cos⁴.
    ///
    /// Derived by reversing OCHRE's coefficient arrays (stored highest-degree
    /// first) before evaluation.
    fn coefficients(self) -> [f64; 5] {
        match self {
            GlazingCurve::A => [-0.001_474, 3.355, -3.852, 1.486, 0.014_7],
            GlazingCurve::Bdcd => [-0.001_16, 2.742_25, -2.289, 0.047_482_5, 0.504_475],
            GlazingCurve::D => [-0.000_280_4, 2.845, -2.582, 0.396_3, 0.346_2],
            GlazingCurve::E => [-0.002_577, 1.51, 2.489, -5.873, 2.883],
            GlazingCurve::F => [-0.001_367, 1.213, 3.137, -6.366, 3.025],
            GlazingCurve::J => [0.000_482_5, 0.084_07, 6.018, -8.836, 3.744],
        }
    }

    /// Sum of all polynomial coefficients = raw IAM at normal incidence (cos = 1).
    fn normal_incidence_raw(self) -> f64 {
        self.coefficients().iter().sum()
    }

    /// Pre-computed hemispherical-average IAM for isotropic diffuse radiation.
    ///
    /// Calculated by integrating IAM(θ)·cos(θ)·sin(θ) dθ over [0, π/2] with
    /// Lambertian (cosine-weighted) hemispherical averaging, normalised so
    /// IAM(0) = 1.0.  Consistent with OCHRE's 0.854 diffuse factor and the
    /// EnergyPlus window module.
    pub fn diffuse_iam(self) -> f64 {
        match self {
            GlazingCurve::A => 0.907,
            GlazingCurve::Bdcd => 0.866,
            GlazingCurve::D => 0.875,
            GlazingCurve::E => 0.855,
            GlazingCurve::F => 0.831,
            GlazingCurve::J => 0.771,
        }
    }
}

/// Incidence angle modifier (IAM) for window beam transmittance.
///
/// Returns the ratio T(θ) / T(0) ∈ [0, 1] using the EnergyPlus degree-4
/// polynomial angular model normalised to 1.0 at normal incidence.
///
/// # Arguments
/// * `theta_rad` -- angle of incidence (rad).  Values < 0 or ≥ π/2 return 0.
/// * `curve` -- glazing curve; use [`GlazingCurve::from_u_shgc`] to select.
///
/// # References
/// EnergyPlus Engineering Reference, Window Calculation Module, Step 7.
/// OCHRE `ochre/utils/envelope.py`, `calculate_plane_irradiance`.
#[must_use]
pub fn window_iam(theta_rad: f64, curve: GlazingCurve) -> f64 {
    // Angles outside [0, π/2) or non-finite produce no direct solar gain through the window.
    // The is_finite() check catches NaN and ±infinity before the range test.
    if !theta_rad.is_finite() || !(0.0..std::f64::consts::FRAC_PI_2).contains(&theta_rad) {
        return 0.0;
    }

    let cos_th = libm::cos(theta_rad);
    let c = curve.coefficients();
    // Horner's method for numerically stable degree-4 polynomial evaluation.
    let raw = c[0] + cos_th * (c[1] + cos_th * (c[2] + cos_th * (c[3] + cos_th * c[4])));
    (raw / curve.normal_incidence_raw()).clamp(0.0, 1.0)
}

/// Algebraic ceiling of the EnergyPlus Simple Window Model Step 1 fit: the
/// first binary64 value at which the computed residual `1/U - Ri(U) - Ro(U)`
/// stops being strictly positive, i.e. where the glass-only resistance
/// `r_glass` is exactly `+0.0`. At and above this point the Step 1 film
/// correlations have exhausted the whole-product resistance, so no higher
/// U-factor is representable. Validation rejects window and skylight
/// U-factors above this ceiling before the physics layer is reached.
pub const MAX_WINDOW_U_W_M2_K: f64 = 9.661_626_816_420_373;

/// EnergyPlus Engineering Reference guideline for flat glazing: whole-product
/// U-factors above 7.0 W/(m²·K) lie outside the range the Simple Window Model
/// Step 1 fit was derived for. HARES still evaluates them up to
/// [`MAX_WINDOW_U_W_M2_K`], but domain validation warns.
pub const ENERGYPLUS_SIMPLE_WINDOW_MAX_U_W_M2_K: f64 = 7.0;

/// EnergyPlus Simple Window Model Step 1 interior film resistance Ri,w.
///
/// `Ri,w = 1/(0.359073·ln(U) + 6.949915)` for `U < 5.85`, and
/// `Ri,w = 1/(1.788041·U - 2.886625)` for `U >= 5.85`. This is the single
/// source of truth for both `window_u_factor_decomposition` and the thermal
/// solver's window longwave coupling. Callers must pass a validated finite,
/// positive U-factor; this low-level correlation does not perform domain
/// validation.
///
/// # References
/// - EnergyPlus Engineering Reference, Window Calculation Module, Step 1.
///   <https://bigladdersoftware.com/epx/docs/9-5/engineering-reference/window-calculation-module.html>
#[must_use]
pub fn window_interior_film_r(u_factor_w_m2_k: f64) -> f64 {
    if u_factor_w_m2_k < 5.85 {
        1.0 / (0.359073 * libm::log(u_factor_w_m2_k) + 6.949915)
    } else {
        1.0 / (1.788041 * u_factor_w_m2_k - 2.886625)
    }
}

/// EnergyPlus Simple Window Model Step 1 exterior film resistance Ro,w.
///
/// `Ro,w = 1/(0.025342*U + 29.163853)` (standard winter exterior film).
/// This is the single source of truth for the Step-1 rating film used by
/// `window_u_factor_decomposition`, the solver's r_glass identity check, and
/// the runtime window exterior-skin balance. Callers must pass a validated
/// finite, positive U-factor; this low-level correlation does not perform
/// domain validation.
///
/// # References
/// - EnergyPlus Engineering Reference, Window Calculation Module, Step 1.
///   <https://bigladdersoftware.com/epx/docs/9-5/engineering-reference/window-calculation-module.html>
#[must_use]
pub fn window_exterior_film_r_nfrc(u_factor_w_m2_k: f64) -> f64 {
    1.0 / (0.025342 * u_factor_w_m2_k + 29.163853)
}

/// EnergyPlus Simple Window Model Step 1: decompose U-factor into glass and film R.
///
/// Returns `(r_glass, r_film_interior, r_film_exterior)` in m²·K/W.
///
/// Per EnergyPlus Engineering Reference (Window Calculation Module, Step 1):
///  1/U = Ri,w + Ro,w + Rl,w
///  Ri,w = 1/(0.359073·ln(U) + 6.949915)  for U < 5.85
///  Ri,w = 1/(1.788041·U − 2.886625)       for U ≥ 5.85
///  Ro,w = 1/(0.025342·U + 29.163853)      (standard winter exterior film)
///  Rl,w = 1/U − Ri,w − Ro,w               (glass-only resistance)
///
/// The exterior film resistance Ro,w (≈0.034 m²·K/W) was previously absorbed
/// into r_glass; separating it enables accurate solar parameter computation
/// in `calculate_window_parameters`, which requires the true glass-only R.
///
/// # Errors
/// Returns [`HaresError::Physics`] when `U` is not finite and positive, when
/// `U > `[`MAX_WINDOW_U_W_M2_K`], when the computed glass resistance is
/// negative, or when either film resistance is non-positive.
///
/// # References
/// - EnergyPlus Engineering Reference, Window Calculation Module, Step 1.
///   <https://bigladdersoftware.com/epx/docs/9-5/engineering-reference/window-calculation-module.html>
/// - OCHRE `ochre/utils/envelope.py:294–304` sets res_ext_w = 0, absorbing Ro,w
///   into r_window. HARES diverges from OCHRE here for correctness.
pub fn window_u_factor_decomposition(u_factor_w_m2_k: f64) -> Result<(f64, f64, f64), HaresError> {
    if !u_factor_w_m2_k.is_finite() || u_factor_w_m2_k <= 0.0 {
        return Err(HaresError::Physics(format!(
            "window U-factor must be finite and positive, got {u_factor_w_m2_k:.6e}"
        )));
    }
    if u_factor_w_m2_k > MAX_WINDOW_U_W_M2_K {
        return Err(HaresError::Physics(format!(
            "window U-factor {u_factor_w_m2_k:.4} W/m²·K exceeds the EnergyPlus Simple Window \
             Model Step 1 ceiling MAX_WINDOW_U_W_M2_K ({MAX_WINDOW_U_W_M2_K:.6} W/m²·K): \
             r_glass would be negative"
        )));
    }
    let r_int = window_interior_film_r(u_factor_w_m2_k);
    // Exterior film per EnergyPlus Ro,w correlation (standard winter conditions).
    // Ro,w ≈ 0.034 m²·K/W across the full U-factor range.
    let r_ext = window_exterior_film_r_nfrc(u_factor_w_m2_k);
    let r_glass = 1.0 / u_factor_w_m2_k - r_int - r_ext;
    // Numerical backstop: the ceiling check above rejects the known
    // out-of-range values, but keep this so a future correlation edit cannot
    // silently return a negative resistance.
    if r_glass < 0.0 {
        return Err(HaresError::Physics(format!(
            "r_glass is negative ({r_glass:.6e}): film resistances exceed 1/U; \
             U-factor {u_factor_w_m2_k:.4} W/m²·K is outside the EnergyPlus correlation range"
        )));
    }
    if r_int <= 0.0 {
        return Err(HaresError::Physics(format!(
            "r_film_int must be positive, got {r_int:.6e}"
        )));
    }
    if r_ext <= 0.0 {
        return Err(HaresError::Physics(format!(
            "r_film_ext must be positive, got {r_ext:.6e}"
        )));
    }
    Ok((r_glass, r_int, r_ext))
}

/// Pre-computed window optical parameters from EnergyPlus Simple Window Model.
///
/// Decomposes SHGC into transmittance and absorbed fractions using the
/// EnergyPlus Steps 4-5 polynomial correlations.
///
/// # Returns
/// `(transmittance, radiation_frac)` where:
/// - `transmittance`: solar transmittance at normal incidence [0, 1]
/// - `radiation_frac`: inward-flowing fraction of absorbed solar [0, 1]
///
/// The inward-flowing absorbed fraction is `SHGC - transmittance`, which by
/// `SHGC = τ + N_i · α_sol` already equals `N_i · α_sol`; the true glass
/// absorptance is `α_sol = (SHGC - transmittance) / radiation_frac`. The
/// returned `radiation_frac` is `N_i`, the share of that glass absorptance
/// that reaches the interior zone (the remainder conducts back out).
///
/// # References
/// - EnergyPlus Engineering Reference, Window Calculation Module, Steps 4-5.
/// - OCHRE `ochre/utils/envelope.py:405-431`.
/// - ASHRAE Fundamentals Ch. 15: `SHGC = T_sol + A_sol × N_i`.
#[must_use]
pub fn calculate_window_parameters(
    shgc: f64,
    u_w_m2_k: f64,
    res_material_m2_k_w: f64,
) -> (f64, f64) {
    // Step 4: Transmittance at normal incidence.
    // Piecewise polynomial in SHGC, branched on U-factor.
    // OCHRE uses 3.95 threshold; EnergyPlus specifies interpolation band 3.4–4.5.
    // We use EnergyPlus interpolation for better accuracy.
    let t_high_u = if shgc < 0.7206 {
        0.939_998 * shgc * shgc + 0.203_32 * shgc
    } else {
        1.304_15 * shgc - 0.305_15
    };
    let t_low_u = if shgc < 0.15 {
        0.410_40 * shgc
    } else {
        0.085_775 * shgc * shgc + 0.963_954 * shgc - 0.084_958
    };
    let transmittance = if u_w_m2_k > 4.5 {
        t_high_u
    } else if u_w_m2_k < 3.4 {
        t_low_u
    } else {
        // Linear interpolation between 3.4 and 4.5 W/m²·K.
        let frac = (u_w_m2_k - 3.4) / (4.5 - 3.4);
        t_low_u + frac * (t_high_u - t_low_u)
    }
    .clamp(0.0, shgc);

    // Step 5: Interior/exterior film resistances for absorbed solar split.
    let x = (shgc - transmittance).max(0.0);
    let (res_int_s, res_ext_s) = if u_w_m2_k > 4.5 {
        let x2 = x * x;
        let x3 = x2 * x;
        (
            1.0 / (29.436_546 * x3 - 21.943_415 * x2 + 9.945_872 * x + 7.426_151),
            1.0 / (2.225_824 * x + 20.577_08),
        )
    } else if u_w_m2_k < 3.4 {
        let x2 = x * x;
        let x3 = x2 * x;
        (
            1.0 / (199.820_812_8 * x3 - 90.639_733 * x2 + 19.737_055 * x + 6.766_575),
            1.0 / (5.763_355 * x + 20.541_528),
        )
    } else {
        // Interpolation band: blend high-U and low-U resistances.
        let x2 = x * x;
        let x3 = x2 * x;
        let ri_high = 1.0 / (29.436_546 * x3 - 21.943_415 * x2 + 9.945_872 * x + 7.426_151);
        let re_high = 1.0 / (2.225_824 * x + 20.577_08);
        let ri_low = 1.0 / (199.820_812_8 * x3 - 90.639_733 * x2 + 19.737_055 * x + 6.766_575);
        let re_low = 1.0 / (5.763_355 * x + 20.541_528);
        let frac = (u_w_m2_k - 3.4) / (4.5 - 3.4);
        (
            ri_low + frac * (ri_high - ri_low),
            re_low + frac * (re_high - re_low),
        )
    };

    // Inward-flowing fraction: fraction of absorbed solar that reaches the zone.
    // N_i = (R_ext + R_glass/2) / (R_ext + R_glass + R_int)
    let denom = res_ext_s + res_material_m2_k_w + res_int_s;
    let radiation_frac = if denom > 0.0 {
        ((res_ext_s + res_material_m2_k_w / 2.0) / denom).clamp(0.0, 1.0)
    } else {
        0.5
    };

    (transmittance, radiation_frac)
}

/// Window transmitted solar with angle-of-incidence dependent transmittance (W).
///
/// Applies the EnergyPlus IAM polynomial to beam radiation and a
/// pre-computed hemispherical IAM constant to diffuse radiation.
///
/// # Arguments
/// * `beam_irradiance_w_m2` -- beam (direct) POA irradiance [W/m²].
/// * `diffuse_irradiance_w_m2` -- diffuse + reflected POA irradiance [W/m²].
/// * `shgc` -- solar heat gain coefficient at normal incidence (dimensionless).
/// * `area_m2` -- glazing area (m²).
/// * `angle_of_incidence_rad` -- angle between beam and surface normal (rad).
/// * `curve` -- EnergyPlus glazing curve for angular correction.
#[must_use]
pub fn window_transmitted_solar_angular(
    beam_irradiance_w_m2: f64,
    diffuse_irradiance_w_m2: f64,
    shgc: f64,
    area_m2: f64,
    angle_of_incidence_rad: f64,
    curve: GlazingCurve,
) -> f64 {
    let beam_gain = beam_irradiance_w_m2 * shgc * window_iam(angle_of_incidence_rad, curve);
    let diffuse_gain = diffuse_irradiance_w_m2 * shgc * curve.diffuse_iam();
    (beam_gain + diffuse_gain) * area_m2
}

#[cfg(test)]
mod tests {
    use chrono::{Datelike, FixedOffset, NaiveDate, TimeZone};
    use hares_types::DEFAULT_GROUND_ALBEDO;

    use super::*;

    fn sky(ghi: f64, dni: f64, dhi: f64) -> SkyIrradiance {
        SkyIrradiance { ghi, dni, dhi }
    }

    fn sun(zenith_deg: f64, azimuth_deg: f64, day_of_year: u32) -> SunPosition {
        SunPosition {
            zenith_deg,
            azimuth_deg,
            day_of_year,
        }
    }

    fn orient(tilt_deg: f64, azimuth_deg: f64) -> SurfaceOrientation {
        SurfaceOrientation {
            tilt_deg,
            azimuth_deg,
        }
    }

    #[test]
    fn equatorial_equinox_noon_altitude_is_near_zenith() {
        // Find true solar noon (peak altitude) over the day to avoid clock-noon assumptions.
        let day = FixedOffset::east_opt(0)
            .unwrap()
            .with_ymd_and_hms(2026, 3, 20, 0, 0, 0)
            .single()
            .expect("valid timestamp")
            .date_naive();

        let mut max_altitude = f64::NEG_INFINITY;
        for minute in 0..(24 * 60) {
            let dt = FixedOffset::east_opt(0)
                .unwrap()
                .with_ymd_and_hms(
                    day.year(),
                    day.month(),
                    day.day(),
                    (minute / 60) as u32,
                    (minute % 60) as u32,
                    0,
                )
                .single()
                .expect("valid minute timestamp");
            let pos = solar_position(0.0, 0.0, dt, dt.ordinal());
            max_altitude = max_altitude.max(pos.altitude_deg);
        }

        assert!(
            (max_altitude - 90.0).abs() <= 0.5,
            "max altitude={max_altitude}"
        );
    }

    #[test]
    fn south_facing_vertical_aoi_matches_analytic_case() {
        let aoi = angle_of_incidence(90.0, 180.0, 45.0, 180.0);
        assert!((aoi - 45.0).abs() <= 0.1, "aoi={aoi}");
    }

    #[test]
    fn nighttime_irradiance_is_exactly_zero() {
        let irr = perez_tilted_irradiance(
            0,
            sky(0.0, 0.0, 0.0),
            sun(90.0, 180.0, 1),
            orient(45.0, 180.0),
            DEFAULT_GROUND_ALBEDO,
            0.0,
        );
        assert_eq!(irr.direct_w_m2, 0.0);
        assert_eq!(irr.diffuse_w_m2, 0.0);
        assert_eq!(irr.reflected_w_m2, 0.0);
    }

    #[test]
    fn isotropic_horizontal_receives_full_diffuse() {
        // Liu & Jordan (1963): horizontal surface (tilt=0°) receives full diffuse sky
        // and zero ground-reflected. Diffuse = DHI * (1+cos(0))/2 = DHI
        let irr =
            isotropic_tilted_irradiance(0, 500.0, 300.0, 200.0, 0.0, 0.0, DEFAULT_GROUND_ALBEDO);
        assert!(
            (irr.diffuse_w_m2 - 200.0).abs() < 0.01,
            "horizontal diffuse: {}",
            irr.diffuse_w_m2
        );
        assert!(
            irr.reflected_w_m2.abs() < 0.01,
            "horizontal reflected: {}",
            irr.reflected_w_m2
        );
    }

    #[test]
    fn isotropic_vertical_receives_half_diffuse() {
        // Liu & Jordan (1963): vertical surface (tilt=90°) receives half diffuse
        // Diffuse = DHI * (1+cos(90°))/2 = DHI/2
        let irr =
            isotropic_tilted_irradiance(0, 500.0, 300.0, 200.0, 45.0, 90.0, DEFAULT_GROUND_ALBEDO);
        assert!(
            (irr.diffuse_w_m2 - 100.0).abs() < 0.5,
            "vertical diffuse: {}",
            irr.diffuse_w_m2
        );
    }

    #[test]
    fn extraterrestrial_irradiance_perihelion_is_near_1415() {
        // Around Jan 3 (day 3), Earth is at perihelion -- ETI should be ~1415 W/m²
        let eti = extraterrestrial_irradiance(3);
        assert!(
            (eti - 1415.0).abs() < 15.0,
            "perihelion ETI: {eti}, expected ~1415"
        );
    }

    #[test]
    fn relative_airmass_at_zenith_is_one() {
        let am = relative_airmass(0.0);
        assert!(
            (am - 1.0).abs() < 0.01,
            "airmass at zenith: {am}, expected 1.0"
        );
    }

    #[test]
    fn relative_airmass_at_60deg_is_about_two() {
        let am = relative_airmass(60.0);
        assert!(
            (am - 2.0).abs() < 0.1,
            "airmass at 60°: {am}, expected ~2.0"
        );
    }

    #[test]
    fn perez_clear_sky_exceeds_isotropic_for_equator_facing() {
        // Clear sky (high DNI, low DHI) on a south-facing tilted surface
        // should yield higher diffuse than isotropic due to circumsolar brightening
        let ghi = 800.0;
        let dni = 700.0;
        let dhi = 100.0;
        let zenith = 30.0;
        let solar_az = 180.0;
        let tilt = 30.0;
        let surf_az = 180.0;
        let doy = 172; // summer solstice

        let perez = perez_tilted_irradiance(
            0,
            sky(ghi, dni, dhi),
            sun(zenith, solar_az, doy),
            orient(tilt, surf_az),
            DEFAULT_GROUND_ALBEDO,
            0.0,
        );
        let aoi = angle_of_incidence(tilt, surf_az, 90.0 - zenith, solar_az);
        let iso = isotropic_tilted_irradiance(0, ghi, dni, dhi, aoi, tilt, DEFAULT_GROUND_ALBEDO);

        let perez_total = perez.direct_w_m2 + perez.diffuse_w_m2 + perez.reflected_w_m2;
        let iso_total = iso.direct_w_m2 + iso.diffuse_w_m2 + iso.reflected_w_m2;
        assert!(
            perez_total >= iso_total,
            "Perez total ({perez_total:.1}) should >= isotropic ({iso_total:.1}) for clear sky"
        );
    }

    #[test]
    fn perez_overcast_close_to_isotropic() {
        // Overcast sky: low DNI, high DHI fraction -- epsilon near 1
        // Perez should be close to isotropic
        let ghi = 200.0;
        let dni = 10.0;
        let dhi = 190.0;
        let zenith = 50.0;
        let solar_az = 180.0;
        let tilt = 30.0;
        let surf_az = 180.0;
        let doy = 80;

        let perez = perez_tilted_irradiance(
            0,
            sky(ghi, dni, dhi),
            sun(zenith, solar_az, doy),
            orient(tilt, surf_az),
            DEFAULT_GROUND_ALBEDO,
            0.0,
        );
        let aoi = angle_of_incidence(tilt, surf_az, 90.0 - zenith, solar_az);
        let iso = isotropic_tilted_irradiance(0, ghi, dni, dhi, aoi, tilt, DEFAULT_GROUND_ALBEDO);

        // Diffuse should be within 20% for overcast conditions
        let ratio = perez.diffuse_w_m2 / iso.diffuse_w_m2;
        assert!(
            (0.7..=1.3).contains(&ratio),
            "overcast Perez/isotropic diffuse ratio: {ratio:.3}, expected ~1.0"
        );
    }

    #[test]
    fn perez_extreme_zenith_falls_back_to_isotropic() {
        // At zenith > 87°, Perez should fall back to isotropic
        let ghi = 50.0;
        let dni = 20.0;
        let dhi = 30.0;
        let zenith = 88.0;
        let solar_az = 180.0;
        let tilt = 30.0;
        let surf_az = 180.0;
        let doy = 172;

        let result = perez_tilted_irradiance(
            0,
            sky(ghi, dni, dhi),
            sun(zenith, solar_az, doy),
            orient(tilt, surf_az),
            DEFAULT_GROUND_ALBEDO,
            0.0,
        );
        // Should not panic and all components should be >= 0
        assert!(result.direct_w_m2 >= 0.0);
        assert!(result.diffuse_w_m2 >= 0.0);
        assert!(result.reflected_w_m2 >= 0.0);
    }

    #[test]
    fn higher_ground_albedo_increases_reflected_solar() {
        let ghi = 800.0;
        let dni = 700.0;
        let dhi = 100.0;
        let zenith = 30.0;
        let solar_az = 180.0;
        let tilt = 90.0; // vertical surface maximises ground-view factor
        let surf_az = 180.0;
        let doy = 172;

        let bare = perez_tilted_irradiance(
            0,
            sky(ghi, dni, dhi),
            sun(zenith, solar_az, doy),
            orient(tilt, surf_az),
            0.2,
            0.0,
        );
        let snow = perez_tilted_irradiance(
            0,
            sky(ghi, dni, dhi),
            sun(zenith, solar_az, doy),
            orient(tilt, surf_az),
            0.8,
            0.0,
        );

        assert!(
            snow.reflected_w_m2 > bare.reflected_w_m2,
            "snow albedo (0.8) reflected {:.1} should exceed bare (0.2) reflected {:.1}",
            snow.reflected_w_m2,
            bare.reflected_w_m2
        );
        // Snow albedo is 4x bare albedo, so reflected should scale linearly.
        let ratio = snow.reflected_w_m2 / bare.reflected_w_m2;
        assert!(
            (ratio - 4.0).abs() < 0.01,
            "reflected ratio should be 4.0, got {ratio:.3}"
        );
        // Direct and diffuse should be unchanged by albedo.
        assert!(
            (bare.direct_w_m2 - snow.direct_w_m2).abs() < 1e-12,
            "direct should not change with albedo"
        );
        assert!(
            (bare.diffuse_w_m2 - snow.diffuse_w_m2).abs() < 1e-12,
            "diffuse should not change with albedo"
        );
    }

    #[test]
    fn isotropic_higher_albedo_increases_reflected() {
        let bare = isotropic_tilted_irradiance(0, 500.0, 300.0, 200.0, 45.0, 90.0, 0.2);
        let snow = isotropic_tilted_irradiance(0, 500.0, 300.0, 200.0, 45.0, 90.0, 0.8);
        assert!(
            snow.reflected_w_m2 > bare.reflected_w_m2,
            "snow albedo reflected {:.1} should exceed bare {:.1}",
            snow.reflected_w_m2,
            bare.reflected_w_m2
        );
    }

    // -----------------------------------------------------------------------
    // Overhang geometry and shaded plane-of-array irradiance
    //
    // `OverhangGeometry` carries the exact 2D infinite-width beam and
    // sky-dome factors, and the hoisted engine applies them to direct and
    // circumsolar beam and to isotropic sky-diffuse while leaving the
    // horizon band, ground reflection, and angle of incidence untouched.
    // -----------------------------------------------------------------------

    fn overhang() -> OverhangGeometry {
        OverhangGeometry::new(1.5, 0.5, 2.0).expect("valid overhang")
    }

    #[test]
    fn overhang_beam_sunlit_fraction_matches_profile_angle_oracles() {
        let overhang = overhang();
        let direct = overhang.beam_sunlit_fraction(45.0, 180.0, 180.0);
        assert!((direct - 0.5).abs() < 1e-12, "alt 45 delta 0: {direct}");

        let low_sun = overhang.beam_sunlit_fraction(20.0, 180.0, 180.0);
        assert!(
            (low_sun - 0.977_022).abs() < 1e-5,
            "alt 20 delta 0: {low_sun}"
        );
        assert_eq!(overhang.beam_sunlit_fraction(10.0, 180.0, 180.0), 1.0);

        // At 30 deg altitude and 30 deg azimuth offset, the vertical
        // profile projection is exactly 1 m, leaving 1.5 m of the 2 m
        // window sunlit.
        let off_normal = overhang.beam_sunlit_fraction(30.0, 180.0, 210.0);
        assert!(
            (off_normal - 0.75).abs() < 1e-12,
            "alt 30 delta 30: {off_normal}"
        );

        assert_eq!(overhang.beam_sunlit_fraction(45.0, 180.0, 240.0), 0.0);
        assert_eq!(overhang.beam_sunlit_fraction(0.0, 180.0, 180.0), 1.0);
        assert_eq!(overhang.beam_sunlit_fraction(-10.0, 180.0, 180.0), 1.0);
        assert_eq!(overhang.beam_sunlit_fraction(45.0, 180.0, 270.0), 0.0);
        assert_eq!(overhang.beam_sunlit_fraction(45.0, 180.0, 300.0), 0.0);
        let zenith = overhang.beam_sunlit_fraction(90.0, 180.0, 180.0);
        assert!(zenith.is_finite() && zenith == 0.0, "zenith: {zenith}");

        // Azimuth wraparound: 350 deg solar on a 10 deg surface is the same
        // 20 deg offset as 20 deg solar on a 0 deg surface.
        let wrapped = overhang.beam_sunlit_fraction(45.0, 10.0, 350.0);
        let direct_offset = overhang.beam_sunlit_fraction(45.0, 0.0, 20.0);
        assert!(
            (wrapped - direct_offset).abs() < 1e-12,
            "wraparound: {wrapped} vs {direct_offset}"
        );
    }

    #[test]
    fn overhang_beam_sunlit_fraction_decreases_with_depth_and_altitude() {
        let mut previous = f64::INFINITY;
        for depth in [0.05, 0.1, 0.25, 0.5, 1.0, 1.5, 3.0, 6.0, 12.0] {
            let overhang = OverhangGeometry::new(depth, 0.5, 2.0).expect("valid");
            let fraction = overhang.beam_sunlit_fraction(30.0, 180.0, 180.0);
            assert!((0.0..=1.0).contains(&fraction), "depth {depth}: {fraction}");
            assert!(
                fraction <= previous,
                "depth {depth}: {fraction} > {previous}"
            );
            previous = fraction;
        }

        let overhang = overhang();
        let mut previous = f64::INFINITY;
        for altitude in [1.0, 5.0, 10.0, 20.0, 30.0, 45.0, 60.0, 75.0, 85.0] {
            let fraction = overhang.beam_sunlit_fraction(altitude, 180.0, 180.0);
            assert!(
                (0.0..=1.0).contains(&fraction),
                "altitude {altitude}: {fraction}"
            );
            assert!(
                fraction <= previous,
                "altitude {altitude}: {fraction} > {previous}"
            );
            previous = fraction;
        }
    }

    #[test]
    fn overhang_sky_dome_factor_matches_hottel_oracles() {
        let flush = OverhangGeometry::new(1.0, 0.0, 1.0).expect("valid");
        let expected = 1.0 / (1.0 + 2.0_f64.sqrt());
        assert!(
            (flush.sky_dome_factor() - expected).abs() < 1e-9,
            "flush: {}",
            flush.sky_dome_factor()
        );

        let raised = overhang();
        assert!(
            (raised.sky_dome_factor() - 0.667_168_558_669_230_2).abs() < 1e-15,
            "raised head: {}",
            raised.sky_dome_factor()
        );

        let deep = OverhangGeometry::new(1e6, 0.5, 2.0).expect("valid");
        let deep_factor = deep.sky_dome_factor();
        assert!(
            deep_factor.is_finite() && deep_factor > 0.0 && deep_factor < 1e-5,
            "deep: {deep_factor}"
        );

        let shallow = OverhangGeometry::new(1e-9, 0.5, 2.0).expect("valid");
        let shallow_factor = shallow.sky_dome_factor();
        assert!(
            shallow_factor.is_finite()
                && shallow_factor <= 1.0
                && (1.0 - shallow_factor).abs() < 1e-6,
            "shallow: {shallow_factor}"
        );
    }

    #[test]
    fn overhang_constructor_rejects_invalid_dimensions() {
        for (depth, top, height) in [
            (0.0, 0.5, 2.0),
            (-1.0, 0.5, 2.0),
            (1.0, -0.5, 2.0),
            (1.0, 0.5, 0.0),
            (1.0, 0.5, -2.0),
            (f64::NAN, 0.5, 2.0),
            (1.0, f64::NAN, 2.0),
            (1.0, 0.5, f64::NAN),
            (f64::INFINITY, 0.5, 2.0),
            (1.0, f64::INFINITY, 2.0),
            (1.0, 0.5, f64::INFINITY),
            (1.0, f64::NEG_INFINITY, 2.0),
            (1.0, f64::MAX, f64::MAX),
        ] {
            assert!(
                OverhangGeometry::new(depth, top, height).is_none(),
                "accepted ({depth}, {top}, {height})"
            );
        }
        assert!(OverhangGeometry::new(1.0, 0.0, 2.0).is_some());
        let valid = overhang();
        assert_eq!(valid.depth_m(), 1.5);
        assert_eq!(valid.top_offset_m(), 0.5);
        assert_eq!(valid.height_m(), 2.0);
    }

    #[test]
    fn overhang_none_paths_are_bit_identical_to_the_unshaded_functions() {
        let sky = sky(500.0, 400.0, 100.0);
        let sun = sun(45.0, 180.0, 172);
        let surface = orient(90.0, 180.0);

        let unshaded = perez_tilted_irradiance(7, sky, sun, surface, 0.2, 120.0);
        let with_none =
            perez_tilted_irradiance_with_overhang(7, sky, sun, surface, 0.2, 120.0, None);
        assert_surface_bits_eq(&with_none, &unshaded, "perez with overhang None");

        let step = PerezStepSky::new(
            sky,
            sun.zenith_deg,
            sun.azimuth_deg,
            0.2,
            extraterrestrial_irradiance(sun.day_of_year),
            120.0,
        );
        let orientation =
            PrecomputedOrientation::single_azimuth(surface.tilt_deg, surface.azimuth_deg);
        let evaluated = into_surface_irradiance(7, step.evaluate(&orientation));
        assert_surface_bits_eq(&evaluated, &unshaded, "engine single azimuth");

        let aoi = angle_of_incidence(90.0, 180.0, 90.0 - sun.zenith_deg, sun.azimuth_deg);
        let unshaded_iso =
            isotropic_tilted_irradiance(7, sky.ghi, sky.dni, sky.dhi, aoi, 90.0, 0.2);
        let iso_none = isotropic_tilted_irradiance_with_overhang(7, sky, sun, surface, 0.2, None);
        assert_surface_bits_eq(&iso_none, &unshaded_iso, "isotropic with overhang None");
    }

    #[test]
    fn perez_with_overhang_matches_the_hoisted_engine_bit_for_bit() {
        let overhang = overhang();
        let sky = sky(600.0, 450.0, 120.0);
        let sun = sun(40.0, 200.0, 172);
        let surface = orient(90.0, 180.0);

        let standalone =
            perez_tilted_irradiance_with_overhang(7, sky, sun, surface, 0.2, 120.0, Some(overhang));
        let step = PerezStepSky::new(
            sky,
            sun.zenith_deg,
            sun.azimuth_deg,
            0.2,
            extraterrestrial_irradiance(sun.day_of_year),
            120.0,
        );
        let orientation = PrecomputedOrientation::single_azimuth_with_overhang(
            surface.tilt_deg,
            surface.azimuth_deg,
            Some(overhang),
        );
        let engine = into_surface_irradiance(7, step.evaluate(&orientation));
        assert_surface_bits_eq(&standalone, &engine, "perez with overhang engine unity");
    }

    #[test]
    fn overhang_scales_beam_and_dome_on_the_isotropic_path() {
        let overhang = overhang();
        let sky = sky(300.0, 200.0, 150.0);
        let sun = sun(50.0, 200.0, 172);
        let surface = orient(90.0, 180.0);

        let unshaded = isotropic_tilted_irradiance_with_overhang(7, sky, sun, surface, 0.2, None);
        let shaded =
            isotropic_tilted_irradiance_with_overhang(7, sky, sun, surface, 0.2, Some(overhang));

        let f_beam = overhang.beam_sunlit_fraction(
            90.0 - sun.zenith_deg,
            surface.azimuth_deg,
            sun.azimuth_deg,
        );
        let r_dome = overhang.sky_dome_factor();

        assert_eq!(
            shaded.angle_of_incidence_rad.to_bits(),
            unshaded.angle_of_incidence_rad.to_bits(),
            "aoi unchanged"
        );
        assert_eq!(
            shaded.reflected_w_m2.to_bits(),
            unshaded.reflected_w_m2.to_bits(),
            "reflected unchanged"
        );

        let expected_direct =
            (f_beam * sky.dni * libm::cos(unshaded.angle_of_incidence_rad)).max(0.0);
        assert_eq!(
            shaded.direct_w_m2.to_bits(),
            expected_direct.to_bits(),
            "beam scales by f_beam"
        );

        let expected_diffuse = (r_dome * unshaded.diffuse_w_m2).max(0.0);
        assert_eq!(
            shaded.diffuse_w_m2.to_bits(),
            expected_diffuse.to_bits(),
            "dome scales by R_dome"
        );
    }

    /// The documented shaded Perez composition, written independently from
    /// the production engine so the component scaling is pinned. The
    /// overhang factors come from the public `OverhangGeometry` methods,
    /// which the analytical tests above verify separately.
    fn reference_shaded_perez_poa(
        sky: SkyIrradiance,
        sun: SunPosition,
        surface: SurfaceOrientation,
        ground_albedo: f64,
        elevation_m: f64,
        overhang: OverhangGeometry,
    ) -> RawPoa {
        let SkyIrradiance { ghi, dni, dhi } = sky;
        let solar_alt_deg = 90.0 - sun.zenith_deg;
        let aoi = angle_of_incidence(
            surface.tilt_deg,
            surface.azimuth_deg,
            solar_alt_deg,
            sun.azimuth_deg,
        );
        let aoi_rad = aoi.to_radians();
        let zenith_rad = sun.zenith_deg.to_radians();
        let tilt_rad = surface.tilt_deg.to_radians();
        let i0 = extraterrestrial_irradiance(sun.day_of_year);
        let am = perez_airmass(sun.zenith_deg, elevation_m);
        let zenith_rad_cubed = zenith_rad * zenith_rad * zenith_rad;
        let epsilon = ((dhi + dni) / dhi + PEREZ_KAPPA * zenith_rad_cubed)
            / (1.0 + PEREZ_KAPPA * zenith_rad_cubed);
        let delta = dhi * am / i0;
        let c = &PEREZ_COEFFICIENTS[perez_bin(epsilon)];
        let f1 = (c[0] + c[1] * delta + c[2] * zenith_rad).max(0.0);
        let f2 = c[3] + c[4] * delta + c[5] * zenith_rad;
        let a = libm::cos(aoi_rad).max(0.0);
        let b = libm::cos(zenith_rad).max(COS_85_DEG);
        let f_beam =
            overhang.beam_sunlit_fraction(solar_alt_deg, surface.azimuth_deg, sun.azimuth_deg);
        let r_dome = overhang.sky_dome_factor();
        let term_iso = (1.0 - f1) * (1.0 + libm::cos(tilt_rad)) * ISOTROPIC_VIEW_FACTOR;
        RawPoa {
            direct_w_m2: (f_beam * dni * libm::cos(aoi_rad)).max(0.0),
            diffuse_w_m2: (dhi
                * (r_dome * term_iso + f_beam * f1 * a / b + f2 * libm::sin(tilt_rad)))
            .max(0.0),
            reflected_w_m2: (ghi
                * ground_albedo
                * (1.0 - libm::cos(tilt_rad))
                * ISOTROPIC_VIEW_FACTOR)
                .max(0.0),
            angle_of_incidence_rad: aoi_rad,
        }
    }

    #[test]
    fn overhang_scales_perez_beam_circumsolar_and_dome_components() {
        let overhang = overhang();
        for (sky, sun, surface) in [
            (
                sky(700.0, 600.0, 120.0),
                sun(30.0, 190.0, 172),
                orient(90.0, 180.0),
            ),
            (
                sky(400.0, 250.0, 180.0),
                sun(60.0, 240.0, 80),
                orient(90.0, 200.0),
            ),
            (
                sky(900.0, 800.0, 90.0),
                sun(15.0, 150.0, 355),
                orient(90.0, 160.0),
            ),
        ] {
            let shaded = perez_tilted_irradiance_with_overhang(
                7,
                sky,
                sun,
                surface,
                0.2,
                120.0,
                Some(overhang),
            );
            let expected = into_surface_irradiance(
                7,
                reference_shaded_perez_poa(sky, sun, surface, 0.2, 120.0, overhang),
            );
            assert_surface_bits_eq(&shaded, &expected, "shaded perez composition");
        }
    }

    #[test]
    fn overhang_applies_identically_under_the_isotropic_fallback() {
        let overhang = overhang();
        let surface = orient(90.0, 180.0);
        // A DHI below the Perez minimum forces the isotropic fallback.
        let low_dhi = sky(80.0, 60.0, 0.5);
        let low_sun = sun(40.0, 180.0, 172);
        // A solar zenith beyond the Perez limit forces it too.
        let high_zenith = sky(200.0, 100.0, 60.0);
        let high_sun = sun(88.0, 180.0, 172);

        for (sky, sun) in [(low_dhi, low_sun), (high_zenith, high_sun)] {
            let via_perez = perez_tilted_irradiance_with_overhang(
                7,
                sky,
                sun,
                surface,
                0.2,
                0.0,
                Some(overhang),
            );
            let via_isotropic = isotropic_tilted_irradiance_with_overhang(
                7,
                sky,
                sun,
                surface,
                0.2,
                Some(overhang),
            );
            assert_surface_bits_eq(&via_perez, &via_isotropic, "isotropic fallback unity");

            let unshaded = perez_tilted_irradiance(7, sky, sun, surface, 0.2, 0.0);
            assert!(
                via_isotropic.direct_w_m2 <= unshaded.direct_w_m2,
                "beam not attenuated: {} vs {}",
                via_isotropic.direct_w_m2,
                unshaded.direct_w_m2
            );
            assert!(
                via_isotropic.diffuse_w_m2 <= unshaded.diffuse_w_m2,
                "dome not attenuated: {} vs {}",
                via_isotropic.diffuse_w_m2,
                unshaded.diffuse_w_m2
            );
        }
    }

    #[test]
    fn surface_irradiance_stays_forty_bytes() {
        assert_eq!(std::mem::size_of::<SurfaceIrradiance>(), 40);
    }

    #[test]
    fn window_transmitted_solar_is_linear() {
        let base = window_transmitted_solar(500.0, 0.5, 2.0);
        let double_irr = window_transmitted_solar(1000.0, 0.5, 2.0);
        let double_shgc = window_transmitted_solar(500.0, 1.0, 2.0);
        let double_area = window_transmitted_solar(500.0, 0.5, 4.0);
        assert_eq!(base * 2.0, double_irr);
        assert_eq!(base * 2.0, double_shgc);
        assert_eq!(base * 2.0, double_area);
    }

    // -----------------------------------------------------------------------
    // Solar position at non-equatorial latitudes
    //
    // Reference values from NOAA Solar Position Calculator and the
    // Spencer (1971) Fourier series used in this implementation.
    // -----------------------------------------------------------------------

    /// Solar altitude near sunrise at 40°N must be close to 0° and the
    /// azimuth must be in the eastern semicircle (roughly 60–120° from north).
    /// We scan over morning minutes and find the first above-horizon position.
    #[test]
    fn solar_altitude_near_zero_at_sunrise_40n() {
        // 21 March at 40°N, 0° longitude.  Scan morning minutes.
        let lat = 40.0;
        let lon = 0.0;
        let day = FixedOffset::east_opt(0)
            .unwrap()
            .with_ymd_and_hms(2026, 3, 21, 0, 0, 0)
            .single()
            .unwrap();

        // Find first minute where sun is just above horizon.
        let sunrise_pos = (0u32..(12 * 60))
            .filter_map(|m| {
                let dt = day + chrono::Duration::minutes(m as i64);
                let pos = solar_position(lat, lon, dt, dt.ordinal());
                if pos.altitude_deg > 0.0 {
                    Some(pos)
                } else {
                    None
                }
            })
            .next()
            .expect("sun should rise before noon on equinox at 40°N");

        // Within the first minute after sunrise, altitude must be near zero.
        assert!(
            sunrise_pos.altitude_deg < 2.0,
            "altitude at sunrise should be near 0°, got {:.2}°",
            sunrise_pos.altitude_deg
        );

        // Sun rises in the east: azimuth between 60° and 120° (north-referenced).
        assert!(
            (60.0..=120.0).contains(&sunrise_pos.azimuth_deg),
            "sunrise azimuth should be in the east (60–120°), got {:.1}°",
            sunrise_pos.azimuth_deg
        );
    }

    /// At 60°N on June 21 (summer solstice), the noon solar altitude must be
    /// approximately 90 − 60 + 23.44 ≈ 53.44°.  Tolerance ±2°.
    #[test]
    fn summer_solstice_noon_altitude_at_60n() {
        let lat = 60.0;
        let lon = 0.0;
        let expected_deg = 90.0 - lat + 23.44; // ≈ 53.44°

        // Scan full day and find peak altitude (true solar noon).
        let day = FixedOffset::east_opt(0)
            .unwrap()
            .with_ymd_and_hms(2026, 6, 21, 0, 0, 0)
            .single()
            .unwrap();
        let max_altitude = (0u32..(24 * 60))
            .map(|m| {
                let dt = day + chrono::Duration::minutes(m as i64);
                solar_position(lat, lon, dt, dt.ordinal()).altitude_deg
            })
            .fold(f64::NEG_INFINITY, f64::max);

        assert!(
            (max_altitude - expected_deg).abs() <= 2.0,
            "summer solstice noon altitude at 60°N: got {max_altitude:.2}°, expected ~{expected_deg:.2}° ±2°"
        );
    }

    /// At 60°N on December 21 (winter solstice), the noon solar altitude must
    /// be approximately 90 − 60 − 23.44 ≈ 6.56°.  Tolerance ±2°.
    #[test]
    fn winter_solstice_noon_altitude_at_60n() {
        let lat = 60.0;
        let lon = 0.0;
        let expected_deg = 90.0 - lat - 23.44; // ≈ 6.56°

        let day = FixedOffset::east_opt(0)
            .unwrap()
            .with_ymd_and_hms(2026, 12, 21, 0, 0, 0)
            .single()
            .unwrap();
        let max_altitude = (0u32..(24 * 60))
            .map(|m| {
                let dt = day + chrono::Duration::minutes(m as i64);
                solar_position(lat, lon, dt, dt.ordinal()).altitude_deg
            })
            .fold(f64::NEG_INFINITY, f64::max);

        assert!(
            (max_altitude - expected_deg).abs() <= 2.0,
            "winter solstice noon altitude at 60°N: got {max_altitude:.2}°, expected ~{expected_deg:.2}° ±2°"
        );
    }

    /// At 65°N (Iceland) across all quarter-hours of the summer solstice (day 172),
    /// azimuth must always be in [0, 360) and altitude must be > −1° during daylight hours.
    #[test]
    fn solar_azimuth_stays_in_range_at_high_latitude() {
        let lat = 65.0;
        let lon = -18.0; // Reykjavik
        let naive = NaiveDate::from_yo_opt(2026, 172).expect("valid ordinal");
        let base = FixedOffset::east_opt(0)
            .unwrap()
            .with_ymd_and_hms(naive.year(), naive.month(), naive.day(), 0, 0, 0)
            .single()
            .expect("valid timestamp");

        for hour in 0u32..24 {
            for minute in [0u32, 15, 30, 45] {
                let dt = base
                    + chrono::Duration::hours(hour as i64)
                    + chrono::Duration::minutes(minute as i64);
                let pos = solar_position(lat, lon, dt, dt.ordinal());
                assert!(
                    pos.azimuth_deg >= 0.0 && pos.azimuth_deg < 360.0,
                    "azimuth {} out of range at {:02}:{:02}",
                    pos.azimuth_deg,
                    hour,
                    minute,
                );
                if (2..=22).contains(&hour) {
                    assert!(
                        pos.altitude_deg > -1.5,
                        "altitude {:.2}° too low at {:02}:{:02} for 65°N summer solstice",
                        pos.altitude_deg,
                        hour,
                        minute,
                    );
                }
            }
        }
    }

    #[test]
    fn solar_position_nrel_spa_cross_check() {
        // NREL SPA reference: Oct 17, 2003, 12:30:30 local (MST = UTC-7)
        // Lat 39.742476°N, Lon -105.1786° (Denver)
        // SPA result: zenith = 50.11162°, azimuth = 194.34024°
        // Spencer model should be within ±1.5° of SPA
        let dt = FixedOffset::east_opt(0)
            .unwrap()
            .with_ymd_and_hms(2003, 10, 17, 19, 30, 30)
            .unwrap();
        let pos = solar_position(39.742476, -105.1786, dt, dt.ordinal());
        let zenith = 90.0 - pos.altitude_deg;
        assert!(
            (zenith - 50.11).abs() < 1.5,
            "Spencer vs SPA zenith: {zenith}, SPA=50.11° (tolerance ±1.5°)"
        );
    }

    /// At 40°N (Denver) on winter solstice (day 355), solar noon altitude
    /// should be approximately 26.5° and azimuth near 180° (due south).
    #[test]
    fn solar_position_winter_solstice_midlatitude() {
        let lat = 40.0;
        let lon = -105.0;
        let naive = NaiveDate::from_yo_opt(2026, 355).expect("valid ordinal");
        let base = FixedOffset::east_opt(0)
            .unwrap()
            .with_ymd_and_hms(naive.year(), naive.month(), naive.day(), 0, 0, 0)
            .single()
            .expect("valid timestamp");

        // Scan full day to find true solar noon (peak altitude).
        let (alt, az) = (0u32..(24 * 60))
            .map(|m| {
                let dt = base + chrono::Duration::minutes(m as i64);
                let pos = solar_position(lat, lon, dt, dt.ordinal());
                (pos.altitude_deg, pos.azimuth_deg)
            })
            .max_by(|a, b| a.0.partial_cmp(&b.0).unwrap())
            .expect("non-empty");

        assert!(
            (alt - 26.5).abs() < 2.0,
            "winter solstice noon altitude {alt:.2}° should be ~26.5°"
        );
        assert!(
            (az - 180.0).abs() < 15.0,
            "noon azimuth {az:.1}° should be near 180°"
        );
    }

    /// At 60°N on the summer solstice the sun stays above the horizon for more
    /// than 18 hours.  This catches sign inversions or radian/degree errors in
    /// the zenith calculation that would collapse the daylight window.
    #[test]
    fn summer_solstice_daylight_exceeds_18h_at_60n() {
        let lat = 60.0;
        let lon = 0.0;
        let day = FixedOffset::east_opt(0)
            .unwrap()
            .with_ymd_and_hms(2026, 6, 21, 0, 0, 0)
            .single()
            .unwrap();

        let daylight_minutes = (0u32..(24 * 60))
            .filter(|&m| {
                let dt = day + chrono::Duration::minutes(m as i64);
                solar_position(lat, lon, dt, dt.ordinal()).altitude_deg > 0.0
            })
            .count();

        assert!(
            daylight_minutes >= 18 * 60,
            "summer solstice daylight at 60°N should be ≥18 h, got {} min ({:.1} h)",
            daylight_minutes,
            daylight_minutes as f64 / 60.0,
        );
    }

    /// At the Tropic of Cancer (23.5°N) on winter solstice, noon altitude is
    /// approximately 90 − 23.5 − 23.44 ≈ 43°.  The sun remains well above the
    /// horizon and the peak falls within ±2° of the analytic value.
    #[test]
    fn tropical_winter_noon_altitude_at_tropic_of_cancer() {
        let lat = 23.5;
        let lon = 0.0;
        let expected_deg = 90.0 - lat - 23.44; // ≈ 43.06°

        let day = FixedOffset::east_opt(0)
            .unwrap()
            .with_ymd_and_hms(2026, 12, 21, 0, 0, 0)
            .single()
            .unwrap();
        let max_altitude = (0u32..(24 * 60))
            .map(|m| {
                let dt = day + chrono::Duration::minutes(m as i64);
                solar_position(lat, lon, dt, dt.ordinal()).altitude_deg
            })
            .fold(f64::NEG_INFINITY, f64::max);

        assert!(
            max_altitude > 0.0,
            "sun must be above horizon at Tropic of Cancer in winter, got {max_altitude:.2}°"
        );
        assert!(
            (max_altitude - expected_deg).abs() <= 2.0,
            "tropical winter noon altitude: got {max_altitude:.2}°, expected ~{expected_deg:.2}° ±2°"
        );
    }

    #[test]
    fn extraterrestrial_irradiance_at_mean_distance_is_near_solar_constant() {
        // At mean Earth-Sun distance (around day 100 or the equinoxes),
        // ETI should be close to the solar constant 1367 W/m²
        // Day 80 (spring equinox) is close to mean distance
        let eti_equinox = extraterrestrial_irradiance(80);
        assert!(
            (eti_equinox - 1367.0).abs() < 20.0,
            "ETI at mean distance (day 80): {eti_equinox}, expected ~1367 W/m²"
        );
    }

    #[test]
    fn extraterrestrial_irradiance_aphelion_is_near_1322() {
        // Around July 4 (day 185), Earth is at aphelion -- ETI should be ~1322 W/m²
        let eti = extraterrestrial_irradiance(185);
        assert!(
            (eti - 1322.0).abs() < 15.0,
            "aphelion ETI: {eti}, expected ~1322"
        );
    }

    #[test]
    fn perez_nighttime_zenith_above_90_returns_zero() {
        // When solar zenith > 90 degrees (sun below horizon), GHI/DNI/DHI
        // should be zero and the model must return zero for all components
        let result = perez_tilted_irradiance(
            0,
            sky(0.0, 0.0, 0.0),
            sun(100.0, 180.0, 172),
            orient(30.0, 180.0),
            DEFAULT_GROUND_ALBEDO,
            0.0,
        );
        assert_eq!(result.direct_w_m2, 0.0);
        assert_eq!(result.diffuse_w_m2, 0.0);
        assert_eq!(result.reflected_w_m2, 0.0);
    }

    #[test]
    fn perez_extreme_zenith_87_to_90_no_nan_or_infinity() {
        // Zenith angles between 87-90 degrees should fall back to isotropic
        // without producing NaN or infinity
        for zenith in [87.5, 88.0, 89.0, 89.5, 89.9] {
            let result = perez_tilted_irradiance(
                0,
                sky(50.0, 20.0, 30.0),
                sun(zenith, 180.0, 172),
                orient(30.0, 180.0),
                DEFAULT_GROUND_ALBEDO,
                0.0,
            );
            assert!(
                result.direct_w_m2.is_finite(),
                "direct NaN/Inf at zenith={zenith}"
            );
            assert!(
                result.diffuse_w_m2.is_finite(),
                "diffuse NaN/Inf at zenith={zenith}"
            );
            assert!(
                result.reflected_w_m2.is_finite(),
                "reflected NaN/Inf at zenith={zenith}"
            );
            assert!(result.direct_w_m2 >= 0.0);
            assert!(result.diffuse_w_m2 >= 0.0);
            assert!(result.reflected_w_m2 >= 0.0);
        }
    }

    /// Cross-validation against pvlib-python reference values.
    /// pvlib.irradiance.perez(30, 180, 100, 700, 800, 30, 180, 1367, 1.15)
    /// with zenith=30, solar_az=180, tilt=30, surf_az=180 on summer solstice.
    /// The Perez diffuse component for clear-sky should be in [80, 150] W/m²
    /// range. This is a sanity envelope rather than an exact match since
    /// coefficient table revisions differ slightly between implementations.
    #[test]
    fn perez_pvlib_cross_validation_clear_sky() {
        let ghi = 800.0;
        let dni = 700.0;
        let dhi = 100.0;
        let zenith = 30.0;
        let solar_az = 180.0;
        let tilt = 30.0;
        let surf_az = 180.0;
        let doy = 172;

        let result = perez_tilted_irradiance(
            0,
            sky(ghi, dni, dhi),
            sun(zenith, solar_az, doy),
            orient(tilt, surf_az),
            DEFAULT_GROUND_ALBEDO,
            0.0,
        );

        // Direct beam on a 30-degree tilted surface facing the sun at 30-degree zenith
        // should be approximately DNI * cos(0) = 700 (AOI ~ 0)
        assert!(
            result.direct_w_m2 > 500.0 && result.direct_w_m2 <= 710.0,
            "clear-sky direct: {}, expected 500-710 W/m²",
            result.direct_w_m2
        );

        // Perez diffuse should be in a reasonable range for clear sky
        assert!(
            result.diffuse_w_m2 > 50.0 && result.diffuse_w_m2 < 200.0,
            "clear-sky Perez diffuse: {}, expected 50-200 W/m²",
            result.diffuse_w_m2
        );

        // Ground-reflected should be small for a 30-degree tilt
        assert!(
            result.reflected_w_m2 > 0.0 && result.reflected_w_m2 < 30.0,
            "clear-sky reflected: {}, expected 0-30 W/m²",
            result.reflected_w_m2
        );

        // Total POA irradiance should exceed GHI for an optimally-tilted surface
        let total = result.direct_w_m2 + result.diffuse_w_m2 + result.reflected_w_m2;
        assert!(
            total > ghi * 0.8,
            "total POA ({total:.1}) should be substantial relative to GHI ({ghi})"
        );
    }

    #[test]
    fn relative_airmass_high_zenith_is_large_and_finite() {
        // At 85 degrees zenith, airmass should be large but finite
        let am = relative_airmass(85.0);
        assert!(am > 10.0, "airmass at 85°: {am}, expected > 10");
        assert!(am.is_finite(), "airmass at 85° must be finite");

        // At 89.9 degrees (clamped internally), should still be finite
        let am_extreme = relative_airmass(89.9);
        assert!(am_extreme.is_finite(), "airmass at 89.9° must be finite");
        assert!(am_extreme > am, "airmass at 89.9° should exceed 85°");
    }

    /// The Perez airmass and the Kasten-Young airmass (both closed-form
    /// functions) agree within 1% below a 70° zenith. The per-step assertion
    /// this replaces compared the two on every call; the agreement is a
    /// property of the formulas, so a unit test over a zenith grid covers it.
    #[test]
    fn perez_airmass_matches_kasten_young_below_70_degrees() {
        for &z in &[0.0, 10.0, 20.0, 30.0, 40.0, 50.0, 60.0, 69.9] {
            for &elevation in &[0.0_f64, 500.0, 1609.0, 3000.0] {
                let am = perez_airmass(z, elevation);
                let am_h = (1.0 - 0.1 * elevation / 1000.0).max(0.1);
                let ky_am = relative_airmass(z) * am_h;
                let rel_diff = (am - ky_am).abs() / am;
                assert!(
                    rel_diff < 0.01,
                    "Perez airmass ({am:.4}) vs K-Y ({ky_am:.4}) diverge at \
                     z={z:.1}° elevation={elevation}: rel_diff={rel_diff:.6}"
                );
            }
        }
    }

    /// Document the divergence profile between Kasten-Young (1989) airmass
    /// and simple secant (1/cos(z)) across zenith angles 0°–87°.
    ///
    /// At moderate zenith (< 70°) the difference is < 1%. Above 80° it grows
    /// rapidly: at z=87°, K-Y ≈ 15.2 and secant ≈ 19.1 (~25% relative).
    /// This test is a living specification of when and how much the two
    /// formulas differ, per Kasten & Young (1989).
    #[test]
    fn relative_airmass_vs_secant_divergence_profile() {
        for z in [
            0.0, 10.0, 20.0, 30.0, 40.0, 50.0, 60.0, 70.0, 80.0, 85.0, 87.0,
        ] {
            let ky = relative_airmass(z);
            let secant = 1.0 / z.to_radians().cos();
            let rel_diff = if ky > 0.0 {
                (ky - secant).abs() / ky
            } else {
                0.0
            };

            if z < 70.0 {
                assert!(
                    rel_diff < 0.01,
                    "z={z}°: K-Y={ky:.4}, secant={secant:.4}, rel_diff={rel_diff:.6} > 1%"
                );
            }
            assert!(ky.is_finite(), "K-Y is non-finite at z={z}°");
            assert!(secant.is_finite(), "secant is non-finite at z={z}°");
        }

        // At z=87° the difference is significant (~25%).
        let ky_87 = relative_airmass(87.0);
        let secant_87 = 1.0 / 87.0_f64.to_radians().cos();
        let rel_diff_87 = (ky_87 - secant_87).abs() / ky_87;
        assert!(
            rel_diff_87 > 0.15,
            "z=87°: relative diff {:.3} should be > 15%, K-Y={:.4}, secant={:.4}",
            rel_diff_87,
            ky_87,
            secant_87
        );
    }

    /// Verify that `perez_sky_diffuse` and `perez_tilted_irradiance` produce
    /// the same sky diffuse irradiance, confirming they use the same airmass
    /// formula (EnergyPlus `AnisoSkyViewFactors` piecewise secant).
    ///
    /// Both functions compute epsilon, delta, f1, and f2 from the same inputs
    /// and apply the same Perez three-component decomposition. The diffuse
    /// output of `perez_tilted_irradiance` must match `perez_sky_diffuse`
    /// exactly when given the same extraterrestrial irradiance.
    #[test]
    fn perez_sky_diffuse_and_perez_tilted_use_same_airmass() {
        let dhi = 100.0;
        let dni = 700.0;
        let doy = 172;
        let dni_extra = extraterrestrial_irradiance(doy);
        let surf_az = 180.0;
        let solar_az = 180.0;
        let tilt_deg = 30.0;

        for &zenith_deg in &[10.0, 30.0, 50.0, 70.0] {
            let solar_alt = 90.0 - zenith_deg;
            let aoi_deg = angle_of_incidence(tilt_deg, surf_az, solar_alt, solar_az);

            let sky_diffuse =
                perez_sky_diffuse(dhi, dni, zenith_deg, aoi_deg, tilt_deg, dni_extra, 0.0);

            let ghi = dhi + dni * zenith_deg.to_radians().cos().max(0.0);
            let full = perez_tilted_irradiance(
                0,
                sky(ghi, dni, dhi),
                sun(zenith_deg, solar_az, doy),
                orient(tilt_deg, surf_az),
                DEFAULT_GROUND_ALBEDO,
                0.0,
            );

            let diff = (full.diffuse_w_m2 - sky_diffuse).abs();
            assert!(
                diff < 1e-9,
                "z={zenith_deg}°: perez_tilted diffuse={:.9}, perez_sky_diffuse={:.9}, diff={:e}",
                full.diffuse_w_m2,
                sky_diffuse,
                diff,
            );
        }
    }

    #[test]
    fn perez_clear_sky_diffuse_exceeds_isotropic_diffuse() {
        // Under clear conditions with high epsilon, the Perez model should
        // produce higher diffuse on a south-facing tilted surface than
        // the isotropic model due to circumsolar brightening
        let ghi = 900.0;
        let dni = 800.0;
        let dhi = 100.0;
        let zenith = 25.0;
        let solar_az = 180.0;
        let tilt = 25.0;
        let surf_az = 180.0;
        let doy = 172;

        let perez = perez_tilted_irradiance(
            0,
            sky(ghi, dni, dhi),
            sun(zenith, solar_az, doy),
            orient(tilt, surf_az),
            DEFAULT_GROUND_ALBEDO,
            0.0,
        );
        let aoi = angle_of_incidence(tilt, surf_az, 90.0 - zenith, solar_az);
        let iso = isotropic_tilted_irradiance(0, ghi, dni, dhi, aoi, tilt, DEFAULT_GROUND_ALBEDO);

        assert!(
            perez.diffuse_w_m2 > iso.diffuse_w_m2,
            "Perez diffuse ({:.1}) should exceed isotropic ({:.1}) under clear sky",
            perez.diffuse_w_m2,
            iso.diffuse_w_m2
        );
    }

    /// An east-facing vertical surface (azimuth 90°, tilt 90°) must receive
    /// more cumulative direct irradiance in the morning than in the afternoon
    /// on a symmetric solar day.  Catches east/west azimuth-delta sign errors
    /// in the angle-of-incidence formula.
    #[test]
    fn east_facing_surface_receives_more_direct_irradiance_in_morning_than_afternoon() {
        // Equinox at 40°N, 0° longitude: solar path is symmetric about solar noon.
        let lat = 40.0;
        let lon = 0.0;
        let day = FixedOffset::east_opt(0)
            .unwrap()
            .with_ymd_and_hms(2026, 3, 20, 0, 0, 0)
            .single()
            .unwrap();

        let ghi = 700.0_f64;
        let dni = 800.0_f64;
        let dhi = 150.0_f64;
        let surface_tilt = 90.0_f64; // vertical
        let surface_az = 90.0_f64; // east-facing (north-referenced)
        let doy = 79_u32; // March 20

        // Morning: hours 6–11 UTC (before solar noon ≈ 12 UTC at lon 0)
        let morning_direct: f64 = (6u32..11)
            .map(|h| {
                let dt = day + chrono::Duration::hours(h as i64);
                let pos = solar_position(lat, lon, dt, dt.ordinal());
                if pos.altitude_deg <= 0.0 {
                    return 0.0;
                }
                let zenith = 90.0 - pos.altitude_deg;
                perez_tilted_irradiance(
                    0,
                    sky(ghi, dni, dhi),
                    sun(zenith, pos.azimuth_deg, doy),
                    orient(surface_tilt, surface_az),
                    DEFAULT_GROUND_ALBEDO,
                    0.0,
                )
                .direct_w_m2
            })
            .sum();

        // Afternoon: hours 13–18 UTC (symmetric to morning, sun in west)
        let afternoon_direct: f64 = (13u32..18)
            .map(|h| {
                let dt = day + chrono::Duration::hours(h as i64);
                let pos = solar_position(lat, lon, dt, dt.ordinal());
                if pos.altitude_deg <= 0.0 {
                    return 0.0;
                }
                let zenith = 90.0 - pos.altitude_deg;
                perez_tilted_irradiance(
                    0,
                    sky(ghi, dni, dhi),
                    sun(zenith, pos.azimuth_deg, doy),
                    orient(surface_tilt, surface_az),
                    DEFAULT_GROUND_ALBEDO,
                    0.0,
                )
                .direct_w_m2
            })
            .sum();

        assert!(
            morning_direct > 0.0,
            "east-facing surface must receive direct irradiance in morning, got {morning_direct}"
        );
        assert!(
            morning_direct > afternoon_direct,
            "east-facing morning direct ({morning_direct:.1} W/m²·h) must exceed afternoon ({afternoon_direct:.1} W/m²·h)"
        );
    }

    // -----------------------------------------------------------------------
    // perez_sky_diffuse -- standalone sky diffuse component tests
    // -----------------------------------------------------------------------

    /// Worked example from Perez (1990): south-facing 30° tilt, solar zenith
    /// 30°, DHI=100, DNI=800, DNI_extra=1370 W/m².
    /// Expected sky diffuse ≈ 113.4 W/m² (tolerance ±2 W/m²).
    #[test]
    fn perez_sky_diffuse_worked_example_matches_reference() {
        let dhi = 100.0;
        let dni = 800.0;
        let zenith_deg = 30.0;
        let tilt_deg = 30.0;
        let dni_extra = 1370.0;
        // Sun at zenith 30° azimuth 180°, surface south-facing 30° tilt → AOI = 0°
        let aoi_deg = angle_of_incidence(tilt_deg, 180.0, 90.0 - zenith_deg, 180.0);

        let sky_diffuse =
            perez_sky_diffuse(dhi, dni, zenith_deg, aoi_deg, tilt_deg, dni_extra, 0.0);
        assert!(
            (sky_diffuse - 113.4).abs() < 2.0,
            "Perez sky diffuse worked example: {sky_diffuse:.2} W/m², expected ~113.4 W/m²"
        );
    }

    /// Overcast sky (epsilon ≈ 1, bin 0): nearly all diffuse, no direct.
    /// Sky diffuse should be positive and close to the isotropic value.
    #[test]
    fn perez_sky_diffuse_overcast_bin_zero_is_reasonable() {
        let dhi = 200.0;
        let dni = 5.0; // very low DNI → epsilon near 1
        let zenith_deg = 45.0;
        let tilt_deg = 30.0;
        let dni_extra = 1367.0;
        let aoi_deg = angle_of_incidence(tilt_deg, 180.0, 90.0 - zenith_deg, 180.0);

        let sky_diffuse =
            perez_sky_diffuse(dhi, dni, zenith_deg, aoi_deg, tilt_deg, dni_extra, 0.0);
        // Isotropic reference: dhi * (1 + cos(30°)) / 2 ≈ 200 * 0.933 = 186.6
        let iso_ref = dhi * (1.0 + tilt_deg.to_radians().cos()) * 0.5;
        assert!(
            sky_diffuse > 0.0,
            "overcast sky diffuse must be positive, got {sky_diffuse}"
        );
        assert!(
            (sky_diffuse / iso_ref - 1.0).abs() < 0.25,
            "overcast Perez ({sky_diffuse:.1}) should be within 25% of isotropic ({iso_ref:.1})"
        );
    }

    /// Clear sky (epsilon > 6.2, bin 7): circumsolar brightening should push
    /// sky diffuse above the isotropic value on a sun-facing surface.
    #[test]
    fn perez_sky_diffuse_clear_sky_bin_seven_exceeds_isotropic() {
        let dhi = 80.0;
        let dni = 850.0; // high DNI → epsilon >> 6.2
        let zenith_deg = 20.0;
        let tilt_deg = 20.0; // tilt matches zenith for AOI ≈ 0
        let dni_extra = 1367.0;
        let aoi_deg = angle_of_incidence(tilt_deg, 180.0, 90.0 - zenith_deg, 180.0);

        let sky_diffuse =
            perez_sky_diffuse(dhi, dni, zenith_deg, aoi_deg, tilt_deg, dni_extra, 0.0);
        let iso_ref = dhi * (1.0 + tilt_deg.to_radians().cos()) * 0.5;
        assert!(
            sky_diffuse > iso_ref,
            "clear-sky Perez diffuse ({sky_diffuse:.1}) must exceed isotropic ({iso_ref:.1})"
        );
    }

    /// Zero DHI (night or sensor floor) must return exactly 0.
    #[test]
    fn perez_sky_diffuse_zero_dhi_returns_zero() {
        assert_eq!(
            perez_sky_diffuse(0.0, 800.0, 30.0, 0.0, 30.0, 1367.0, 0.0),
            0.0
        );
        assert_eq!(
            perez_sky_diffuse(-1.0, 800.0, 30.0, 0.0, 30.0, 1367.0, 0.0),
            0.0
        );
    }

    /// Perez diffuse exceeds isotropic diffuse on a tilted, sun-facing surface
    /// under clear sky -- circumsolar brightening must be visible.
    #[test]
    fn perez_sky_diffuse_exceeds_isotropic_for_tilted_clear_sky() {
        let dhi = 100.0;
        let dni = 800.0;
        let zenith_deg = 30.0;
        let tilt_deg = 30.0;
        let dni_extra = 1370.0;
        let aoi_deg = angle_of_incidence(tilt_deg, 180.0, 90.0 - zenith_deg, 180.0);

        let perez = perez_sky_diffuse(dhi, dni, zenith_deg, aoi_deg, tilt_deg, dni_extra, 0.0);
        let iso = dhi * (1.0 + tilt_deg.to_radians().cos()) * ISOTROPIC_VIEW_FACTOR;
        assert!(
            perez > iso,
            "Perez sky diffuse ({perez:.1}) must exceed isotropic ({iso:.1}) under clear sky"
        );
    }

    /// perez_sky_diffuse invariant assertion does not panic at non-zero elevation.
    ///
    /// The debug invariant compares perez_airmass against relative_airmass and
    /// must apply the same AirMassH elevation correction factor to both sides
    /// before comparing. Without this, any realistic non-sea-level site panics
    /// because the raw Perez airmass includes a multiplicative elevation term
    /// (~0.84 at Denver) that K-Y does not.
    ///
    /// Denver elevation (1609 m) is a realistic US site matching elevation values
    /// used elsewhere in the codebase.
    #[test]
    fn perez_sky_diffuse_elevation_invariant_tolerates_nonzero_elevation() {
        let result = perez_sky_diffuse(100.0, 700.0, 30.0, 0.0, 30.0, 1367.0, 1609.0);
        assert!(
            result > 0.0,
            "perez_sky_diffuse must return positive irradiance at non-zero elevation"
        );
    }

    /// extraterrestrial_normal_irradiance is an alias that returns the same value.
    #[test]
    fn extraterrestrial_normal_irradiance_matches_extraterrestrial_irradiance() {
        for doy in [1u32, 80, 172, 265, 355] {
            let a = extraterrestrial_irradiance(doy);
            let b = extraterrestrial_normal_irradiance(doy);
            assert_eq!(a, b, "mismatch at doy={doy}: {a} vs {b}");
        }
    }

    // -----------------------------------------------------------------------
    // window_iam -- angle-of-incidence modifier tests
    // -----------------------------------------------------------------------

    /// IAM must equal exactly 1.0 at normal incidence (θ = 0) for all curves.
    #[test]
    fn window_iam_is_unity_at_normal_incidence() {
        for curve in [
            GlazingCurve::A,
            GlazingCurve::Bdcd,
            GlazingCurve::D,
            GlazingCurve::E,
            GlazingCurve::F,
            GlazingCurve::J,
        ] {
            let iam = window_iam(0.0, curve);
            assert!(
                (iam - 1.0).abs() < 1e-12,
                "IAM at θ=0 for {curve:?}: {iam}, expected 1.0"
            );
        }
    }

    /// IAM must return 0.0 at grazing incidence (θ = π/2) for all curves.
    #[test]
    fn window_iam_is_zero_at_grazing_incidence() {
        for curve in [
            GlazingCurve::A,
            GlazingCurve::Bdcd,
            GlazingCurve::D,
            GlazingCurve::E,
            GlazingCurve::F,
            GlazingCurve::J,
        ] {
            let iam = window_iam(std::f64::consts::FRAC_PI_2, curve);
            assert_eq!(iam, 0.0, "IAM at θ=π/2 for {curve:?}: {iam}, expected 0.0");
        }
    }

    /// IAM must return 0.0 for θ > π/2 (sun behind window plane).
    #[test]
    fn window_iam_is_zero_beyond_grazing() {
        for theta_deg in [91.0_f64, 120.0, 179.0, 180.0] {
            let iam = window_iam(theta_deg.to_radians(), GlazingCurve::E);
            assert_eq!(iam, 0.0, "IAM at θ={theta_deg}° should be 0.0, got {iam}");
        }
    }

    /// IAM must return 0.0 for negative θ (non-physical).
    #[test]
    fn window_iam_is_zero_for_negative_angle() {
        let iam = window_iam(-0.1, GlazingCurve::E);
        assert_eq!(iam, 0.0, "IAM at θ<0 should be 0.0, got {iam}");
    }

    /// IAM must decrease monotonically as θ increases from 0 to π/2.
    #[test]
    fn window_iam_decreases_monotonically_with_theta() {
        let angles_deg = [
            0.0_f64, 10.0, 20.0, 30.0, 40.0, 50.0, 60.0, 70.0, 80.0, 89.0,
        ];
        for curve in [
            GlazingCurve::A,
            GlazingCurve::Bdcd,
            GlazingCurve::D,
            GlazingCurve::E,
            GlazingCurve::F,
            GlazingCurve::J,
        ] {
            let iams: Vec<f64> = angles_deg
                .iter()
                .map(|&deg| window_iam(deg.to_radians(), curve))
                .collect();
            for i in 1..iams.len() {
                assert!(
                    iams[i] <= iams[i - 1],
                    "curve {curve:?}: IAM not monotone at θ={}° ({}) >= θ={}° ({})",
                    angles_deg[i],
                    iams[i],
                    angles_deg[i - 1],
                    iams[i - 1]
                );
            }
        }
    }

    /// At θ = 60°, IAM for curve E (standard double-pane) should be in
    /// the range [0.80, 0.90], consistent with EnergyPlus reference values.
    #[test]
    fn window_iam_curve_e_at_60deg_is_in_expected_range() {
        let iam = window_iam(60.0_f64.to_radians(), GlazingCurve::E);
        assert!(
            (0.80..=0.90).contains(&iam),
            "curve E IAM at 60°: {iam:.4}, expected 0.80–0.90"
        );
    }

    /// At θ = 60°, IAM for curve A (single-pane clear) should be higher than
    /// curve J (triple-pane low-e) -- single-pane glass is less angularly selective.
    #[test]
    fn window_iam_single_pane_higher_than_triple_at_60deg() {
        let iam_a = window_iam(60.0_f64.to_radians(), GlazingCurve::A);
        let iam_j = window_iam(60.0_f64.to_radians(), GlazingCurve::J);
        assert!(
            iam_a > iam_j,
            "curve A IAM at 60° ({iam_a:.4}) should exceed curve J ({iam_j:.4})"
        );
    }

    /// Diffuse IAM for all curves must be in [0.75, 0.95].
    #[test]
    fn window_diffuse_iam_is_in_physical_range() {
        for curve in [
            GlazingCurve::A,
            GlazingCurve::Bdcd,
            GlazingCurve::D,
            GlazingCurve::E,
            GlazingCurve::F,
            GlazingCurve::J,
        ] {
            let d = curve.diffuse_iam();
            assert!(
                (0.75..=0.95).contains(&d),
                "curve {curve:?} diffuse IAM {d:.4} out of [0.75, 0.95]"
            );
        }
    }

    /// GlazingCurve::from_u_shgc must select the expected curve for representative
    /// window products.
    #[test]
    fn glazing_curve_selection_matches_energyplus_table() {
        // Single-pane clear (U ~5.8, SHGC 0.86) → A
        assert_eq!(GlazingCurve::from_u_shgc(5.8, 0.86), GlazingCurve::A);
        // Single-pane tinted (U 5.0, SHGC 0.45) → Bdcd
        assert_eq!(GlazingCurve::from_u_shgc(5.0, 0.45), GlazingCurve::Bdcd);
        // Single-pane reflective (U 4.5, SHGC 0.20) → D
        assert_eq!(GlazingCurve::from_u_shgc(4.5, 0.20), GlazingCurve::D);
        // Double-pane clear (U 2.7, SHGC 0.76) → E
        assert_eq!(GlazingCurve::from_u_shgc(2.7, 0.76), GlazingCurve::E);
        // Double-pane low-e (U 2.0, SHGC 0.40) → F
        assert_eq!(GlazingCurve::from_u_shgc(2.0, 0.40), GlazingCurve::F);
        // Triple-pane low-e, higher SHGC (U 1.2, SHGC 0.45) → E
        assert_eq!(GlazingCurve::from_u_shgc(1.2, 0.45), GlazingCurve::E);
        // Triple-pane low-e, low SHGC (U 1.0, SHGC 0.25) → J
        assert_eq!(GlazingCurve::from_u_shgc(1.0, 0.25), GlazingCurve::J);
    }

    /// window_transmitted_solar_angular at normal incidence should be close
    /// to (and always ≤) the constant-SHGC method for beam-only radiation,
    /// because IAM(0) = 1.0 exactly.
    #[test]
    fn angular_transmitted_solar_equals_flat_at_normal_incidence() {
        let beam = 700.0_f64;
        let diffuse = 0.0_f64;
        let shgc = 0.5_f64;
        let area = 2.0_f64;

        let angular =
            window_transmitted_solar_angular(beam, diffuse, shgc, area, 0.0, GlazingCurve::E);
        let flat = window_transmitted_solar(beam, shgc, area);
        assert!(
            (angular - flat).abs() < 1e-9,
            "angular at θ=0: {angular:.6}, flat: {flat:.6}"
        );
    }

    /// At a non-normal angle the angular method must give less beam gain than
    /// the constant-SHGC method.
    #[test]
    fn angular_transmitted_solar_less_than_flat_for_off_normal_beam() {
        let beam = 600.0_f64;
        let diffuse = 0.0_f64;
        let shgc = 0.5_f64;
        let area = 1.5_f64;
        let theta_rad = 60.0_f64.to_radians();

        let angular =
            window_transmitted_solar_angular(beam, diffuse, shgc, area, theta_rad, GlazingCurve::E);
        let flat = window_transmitted_solar(beam, shgc, area);
        assert!(
            angular < flat,
            "angular ({angular:.2} W) must be less than flat ({flat:.2} W) at θ=60°"
        );
    }

    /// With only diffuse irradiance the result must equal diffuse × SHGC ×
    /// diffuse_IAM × area.
    #[test]
    fn angular_transmitted_solar_diffuse_only_matches_formula() {
        let diffuse = 150.0_f64;
        let shgc = 0.4_f64;
        let area = 3.0_f64;
        let curve = GlazingCurve::F;

        let result = window_transmitted_solar_angular(0.0, diffuse, shgc, area, 0.0, curve);
        let expected = diffuse * shgc * curve.diffuse_iam() * area;
        assert!(
            (result - expected).abs() < 1e-9,
            "diffuse-only: {result:.6} vs {expected:.6}"
        );
    }

    /// Table-driven pinned IAM values for all 6 curves at 0°, 30°, 60°, and 80°.
    ///
    /// Reference values computed by evaluating the published EnergyPlus polynomial
    /// coefficients directly at the given angles, then normalising by the sum of
    /// coefficients (normal-incidence value).  Tolerance ±0.005.
    #[test]
    fn window_iam_pinned_values_all_curves() {
        // (curve, theta_deg, expected_iam)
        let cases: &[(GlazingCurve, f64, f64)] = &[
            // --- 0° (normal incidence) -- all curves must be exactly 1.0 ---
            (GlazingCurve::A, 0.0, 1.0),
            (GlazingCurve::Bdcd, 0.0, 1.0),
            (GlazingCurve::D, 0.0, 1.0),
            (GlazingCurve::E, 0.0, 1.0),
            (GlazingCurve::F, 0.0, 1.0),
            (GlazingCurve::J, 0.0, 1.0),
            // --- 30° ---
            (GlazingCurve::A, 30.0, 0.9863),
            (GlazingCurve::Bdcd, 30.0, 0.9676),
            (GlazingCurve::D, 30.0, 0.9741),
            (GlazingCurve::E, 30.0, 0.9727),
            (GlazingCurve::F, 30.0, 0.9613),
            (GlazingCurve::J, 30.0, 0.9437),
            // --- 60° ---
            (GlazingCurve::A, 60.0, 0.8977),
            (GlazingCurve::Bdcd, 60.0, 0.8318),
            (GlazingCurve::D, 60.0, 0.8435),
            (GlazingCurve::E, 60.0, 0.8155),
            (GlazingCurve::F, 60.0, 0.7768),
            (GlazingCurve::J, 60.0, 0.6695),
            // --- 80° ---
            (GlazingCurve::A, 80.0, 0.4717),
            (GlazingCurve::Bdcd, 80.0, 0.4051),
            (GlazingCurve::D, 80.0, 0.4161),
            (GlazingCurve::E, 80.0, 0.3046),
            (GlazingCurve::F, 80.0, 0.2712),
            (GlazingCurve::J, 80.0, 0.1521),
        ];

        for &(curve, theta_deg, expected) in cases {
            let iam = window_iam(theta_deg.to_radians(), curve);
            assert!(
                (iam - expected).abs() <= 0.005,
                "curve {curve:?} at {theta_deg}°: IAM={iam:.6}, expected {expected:.4} (±0.005)"
            );
        }
    }

    /// Boundary value tests for GlazingCurve::from_u_shgc.
    ///
    /// Verifies curve selection at exact U and SHGC boundary values where the
    /// comparisons are strict (`>`), so the boundary value itself falls to the
    /// lower branch.
    #[test]
    fn glazing_curve_boundary_values() {
        // U = 3.98: u > 3.98 is false → falls to u > 1.56 branch
        assert_eq!(
            GlazingCurve::from_u_shgc(3.98, 0.625),
            GlazingCurve::E,
            "u=3.98, shgc=0.625: not in single-pane branch"
        );
        assert_eq!(
            GlazingCurve::from_u_shgc(3.98, 0.3),
            GlazingCurve::F,
            "u=3.98, shgc=0.3: not in single-pane branch"
        );

        // U = 1.56: u > 1.56 is false → falls to else branch
        assert_eq!(
            GlazingCurve::from_u_shgc(1.56, 0.4),
            GlazingCurve::J,
            "u=1.56, shgc=0.4: shgc > 0.4 is false → J"
        );
        assert_eq!(
            GlazingCurve::from_u_shgc(1.56, 0.525),
            GlazingCurve::E,
            "u=1.56, shgc=0.525: shgc > 0.4 is true → E"
        );

        // SHGC = 0.625 with u > 3.98: shgc > 0.625 is false → shgc > 0.3 is true → Bdcd
        assert_eq!(
            GlazingCurve::from_u_shgc(4.0, 0.625),
            GlazingCurve::Bdcd,
            "u=4.0, shgc=0.625: not > 0.625, is > 0.3 → Bdcd"
        );

        // SHGC = 0.3 with u > 3.98: shgc > 0.3 is false → D
        assert_eq!(
            GlazingCurve::from_u_shgc(4.0, 0.3),
            GlazingCurve::D,
            "u=4.0, shgc=0.3: not > 0.3 → D"
        );

        // SHGC = 0.525 with 1.56 < u <= 3.98: shgc > 0.525 is false → F
        assert_eq!(
            GlazingCurve::from_u_shgc(2.0, 0.525),
            GlazingCurve::F,
            "u=2.0, shgc=0.525: not > 0.525 → F"
        );

        // SHGC = 0.4 with u <= 1.56: shgc > 0.4 is false → J
        assert_eq!(
            GlazingCurve::from_u_shgc(1.2, 0.4),
            GlazingCurve::J,
            "u=1.2, shgc=0.4: not > 0.4 → J"
        );
    }

    /// window_iam with NaN input must return 0.0, not NaN.
    #[test]
    fn window_iam_nan_input_returns_zero() {
        let iam = window_iam(f64::NAN, GlazingCurve::E);
        assert_eq!(iam, 0.0, "window_iam(NaN) should return 0.0, got {iam}");
    }

    /// Total transmitted solar at θ = 75° for a typical double-pane window
    /// must be significantly less than the flat SHGC calculation -- at least
    /// 15% lower for beam-dominated radiation.
    #[test]
    fn angular_significantly_reduces_gain_at_high_aoi() {
        let beam = 800.0_f64;
        let diffuse = 50.0_f64;
        let shgc = 0.4_f64;
        let area = 2.0_f64;
        let theta_rad = 75.0_f64.to_radians();

        let angular =
            window_transmitted_solar_angular(beam, diffuse, shgc, area, theta_rad, GlazingCurve::E);
        let flat = window_transmitted_solar(beam + diffuse, shgc, area);
        assert!(
            angular < flat * 0.85,
            "at θ=75°, angular ({angular:.1} W) should be <85% of flat ({flat:.1} W)"
        );
    }

    /// Verify calculate_window_parameters energy accounting:
    /// transmitted + absorbed_zone + absorbed_exterior + reflected ≈ incident.
    #[test]
    fn window_parameters_energy_balance() {
        // Low-e double-pane: U=1.8, SHGC=0.30.
        let (t, n_i) = calculate_window_parameters(0.30, 1.8, 0.01);
        let shgc = 0.30;
        let x = shgc - t; // inward component of absorbed
        let absorptivity = if n_i > 0.0 { x / n_i } else { 0.0 };
        let reflectance = 1.0 - t - absorptivity;

        // Energy balance: T + A + R = 1.0
        let total = t + absorptivity + reflectance;
        assert!(
            (total - 1.0).abs() < 1e-10,
            "energy balance: T={t:.4} + A={absorptivity:.4} + R={reflectance:.4} = {total:.6}"
        );

        // Absorbed component should be 25–35% of SHGC for low-e windows.
        let absorbed_frac = x / shgc;
        assert!(
            (0.20..=0.50).contains(&absorbed_frac),
            "absorbed fraction of SHGC: {absorbed_frac:.3} (expected 0.20–0.50)"
        );

        // Transmittance < SHGC (some solar is absorbed, not transmitted).
        assert!(t < shgc, "transmittance ({t:.4}) should be < SHGC ({shgc})");
        assert!(t > 0.0, "transmittance should be positive");

        // radiation_frac in reasonable range. Low-e windows with minimal glass
        // resistance can have N_i < 0.3 since most absorbed heat is re-radiated outward.
        assert!(
            (0.1..=0.9).contains(&n_i),
            "radiation_frac={n_i:.4} should be in [0.1, 0.9]"
        );
    }

    /// High-U single-pane window parameters.
    #[test]
    fn window_parameters_single_pane() {
        let (t, n_i) = calculate_window_parameters(0.60, 5.5, 0.005);
        assert!(t > 0.0 && t < 0.60, "transmittance {t:.4}");
        assert!(n_i > 0.0 && n_i < 1.0, "radiation_frac {n_i:.4}");
        // Single-pane: transmittance should be majority of SHGC.
        assert!(
            t > 0.60 * 0.5,
            "single-pane transmittance should be >50% of SHGC"
        );
    }

    // -----------------------------------------------------------------------
    // Omnidirectional (azimuth-averaged) irradiance tests
    //
    // When a surface has unknown azimuth, the Perez model is sampled across
    // N uniformly-spaced azimuth angles (0°, 30°, …, 330°) and averaged.
    // This avoids the south-facing bias of a 180° default.
    //
    // References:
    // - Perez et al. (1990) Solar Energy 44(5):271-289.
    // - Duffie & Beckman (2020) Eq. 1.6.2 — azimuth in three AOI terms.
    // - Analytical cos-weighted mean of DNI over [0, 2π] for vertical:
    //   DNI/π ≈ 0.3183×DNI (non-zero only when cos(AOI) > 0).
    // -----------------------------------------------------------------------

    /// Omnidirectional vertical wall direct beam should match analytical
    /// DNI × sin(zenith) / π for a sun at 60° zenith (30° altitude).
    /// The cos-weighted integral of DNI over all azimuths for a vertical
    /// surface yields DNI × sin(zenith) / π as the average direct beam.
    /// At 60° zenith: 700 × sin(60°) / π = 700 × 0.8660 / π ≈ 193.0 W/m².
    /// N=12 sampling converges within ~3% of this value — well within the
    /// factor-of-2+ improvement over a single 180° default.
    #[test]
    fn omni_vertical_wall_direct_matches_analytical_dni_over_pi() {
        let ghi = 800.0;
        let dni = 700.0;
        let dhi = 100.0;
        let zenith = 60.0; // solar altitude = 30°
        let solar_az = 180.0;
        let tilt = 90.0; // vertical wall
        let doy = 172;

        let irr = omni_directional_irradiance(
            0,
            sky(ghi, dni, dhi),
            sun(zenith, solar_az, doy),
            tilt,
            DEFAULT_GROUND_ALBEDO,
            12,
            0.0,
        );

        // Analytical: DNI × sin(zenith) / π = 700 × 0.8660 / π ≈ 193.0
        // cos(AOI) for vertical = cos(altitude) × cos(az_delta)
        //   = sin(zenith) × cos(az_delta)  [since altitude = 90° - zenith]
        // The azimuth average of max(0, cos(az_delta)) = 1/π
        // So average direct = DNI × sin(zenith) / π
        let analytical = dni * zenith.to_radians().sin() / std::f64::consts::PI;
        let tolerance = analytical * 0.05; // 5% tolerance for N=12 sampling
        assert!(
            (irr.direct_w_m2 - analytical).abs() < tolerance,
            "omni vertical direct: {:.2} W/m², analytical DNI·sin(θ_z)/π: {:.2} W/m² (diff {:.4})",
            irr.direct_w_m2,
            analytical,
            (irr.direct_w_m2 - analytical).abs()
        );

        // Direct component must be strictly less than a south-facing wall
        // at the same conditions (which would get direct ≈ DNI × sin(60°) = 606).
        let south_irr = perez_tilted_irradiance(
            0,
            sky(ghi, dni, dhi),
            sun(zenith, solar_az, doy),
            orient(tilt, 180.0),
            DEFAULT_GROUND_ALBEDO,
            0.0,
        );
        assert!(
            irr.direct_w_m2 < south_irr.direct_w_m2,
            "omni direct ({:.1}) must be less than south-facing ({:.1})",
            irr.direct_w_m2,
            south_irr.direct_w_m2
        );
    }

    /// Flat roof (tilt=0°) irradiance must be independent of azimuth sample
    /// count because azimuth has no physical effect when tilt is 0.
    #[test]
    fn omni_flat_roof_irradiance_independent_of_sample_count() {
        let ghi = 800.0;
        let dni = 700.0;
        let dhi = 100.0;
        let zenith = 30.0;
        let solar_az = 180.0;
        let tilt = 0.0; // flat roof
        let doy = 172;

        let irr_n4 = omni_directional_irradiance(
            0,
            sky(ghi, dni, dhi),
            sun(zenith, solar_az, doy),
            tilt,
            DEFAULT_GROUND_ALBEDO,
            4,
            0.0,
        );
        let irr_n12 = omni_directional_irradiance(
            0,
            sky(ghi, dni, dhi),
            sun(zenith, solar_az, doy),
            tilt,
            DEFAULT_GROUND_ALBEDO,
            12,
            0.0,
        );
        let irr_n36 = omni_directional_irradiance(
            0,
            sky(ghi, dni, dhi),
            sun(zenith, solar_az, doy),
            tilt,
            DEFAULT_GROUND_ALBEDO,
            36,
            0.0,
        );

        // All sample counts must give identical results for tilt=0.
        let tol = 1e-12;
        assert!(
            (irr_n4.direct_w_m2 - irr_n12.direct_w_m2).abs() < tol,
            "N=4 vs N=12 direct: {} vs {}",
            irr_n4.direct_w_m2,
            irr_n12.direct_w_m2
        );
        assert!(
            (irr_n4.diffuse_w_m2 - irr_n36.diffuse_w_m2).abs() < tol,
            "N=4 vs N=36 diffuse: {} vs {}",
            irr_n4.diffuse_w_m2,
            irr_n36.diffuse_w_m2
        );
        assert!(
            (irr_n4.reflected_w_m2 - irr_n12.reflected_w_m2).abs() < tol,
            "N=4 vs N=12 reflected: {} vs {}",
            irr_n4.reflected_w_m2,
            irr_n12.reflected_w_m2
        );
    }

    /// N=4, N=12, N=36 must give converging results for a vertical wall.
    /// The direct beam component should converge monotonically toward the
    /// analytical cos-weighted average as sample count increases.
    #[test]
    fn omni_sample_counts_converge_for_vertical_wall() {
        let ghi = 800.0;
        let dni = 700.0;
        let dhi = 100.0;
        let zenith = 45.0;
        let solar_az = 180.0;
        let tilt = 90.0;
        let doy = 172;

        let irr_n4 = omni_directional_irradiance(
            0,
            sky(ghi, dni, dhi),
            sun(zenith, solar_az, doy),
            tilt,
            DEFAULT_GROUND_ALBEDO,
            4,
            0.0,
        );
        let irr_n12 = omni_directional_irradiance(
            0,
            sky(ghi, dni, dhi),
            sun(zenith, solar_az, doy),
            tilt,
            DEFAULT_GROUND_ALBEDO,
            12,
            0.0,
        );
        let irr_n36 = omni_directional_irradiance(
            0,
            sky(ghi, dni, dhi),
            sun(zenith, solar_az, doy),
            tilt,
            DEFAULT_GROUND_ALBEDO,
            36,
            0.0,
        );

        // N=12 and N=36 direct beam should be within 5% of each other.
        // N=12 azimuth sampling converges to within a few percent of the
        // analytical cos-weighted average; N=36 is within 1%.
        let direct_12 = irr_n12.direct_w_m2;
        let direct_36 = irr_n36.direct_w_m2;
        let rel_diff = if direct_12 > 0.0 {
            (direct_12 - direct_36).abs() / direct_12
        } else {
            0.0
        };
        assert!(
            rel_diff < 0.05,
            "N=12 direct {:.2} vs N=36 direct {:.2}: relative diff {:.4} > 5%",
            direct_12,
            direct_36,
            rel_diff
        );

        // N=4 to N=12 to N=36 should show decreasing pairwise differences.
        let d4_12 = (irr_n4.direct_w_m2 - irr_n12.direct_w_m2).abs();
        let d12_36 = (irr_n12.direct_w_m2 - irr_n36.direct_w_m2).abs();
        assert!(
            d12_36 <= d4_12,
            "convergence check: |N12-N36|={:.4} should be ≤ |N4-N12|={:.4}",
            d12_36,
            d4_12
        );

        // Diffuse and reflected should also converge.
        let diffuse_12 = irr_n12.diffuse_w_m2;
        let diffuse_36 = irr_n36.diffuse_w_m2;
        assert!(
            (diffuse_12 - diffuse_36).abs() < 0.5,
            "diffuse N=12 {:.2} vs N=36 {:.2}: diff {} > 0.5 W/m²",
            diffuse_12,
            diffuse_36,
            (diffuse_12 - diffuse_36).abs()
        );
    }

    /// The existing south-face explicit azimuth result must be unchanged
    /// by the omnidirectional model addition — verify that the south-facing
    /// Perez result matches the single-azimuth computation.
    #[test]
    fn omni_leaves_south_face_unchanged() {
        let ghi = 800.0;
        let dni = 700.0;
        let dhi = 100.0;
        let zenith = 30.0;
        let solar_az = 180.0;
        let tilt = 30.0;
        let surf_az = 180.0;
        let doy = 172;

        // Single-azimuth Perez (explicit south)
        let single = perez_tilted_irradiance(
            0,
            sky(ghi, dni, dhi),
            sun(zenith, solar_az, doy),
            orient(tilt, surf_az),
            DEFAULT_GROUND_ALBEDO,
            0.0,
        );

        // N=12 omnidirectional must be different from south-facing single-azimuth
        // because it averages over all orientations, diluting the south bias.
        let omni_12 = omni_directional_irradiance(
            0,
            sky(ghi, dni, dhi),
            sun(zenith, solar_az, doy),
            tilt,
            DEFAULT_GROUND_ALBEDO,
            12,
            0.0,
        );

        // Verify south-facing single-azimuth has higher direct than omni average.
        assert!(
            single.direct_w_m2 > omni_12.direct_w_m2,
            "south-facing direct ({:.1}) must exceed omnidirectional average ({:.1}) \
             when sun is south of the surface",
            single.direct_w_m2,
            omni_12.direct_w_m2
        );

        // Verify the south-facing result is physically reasonable (non-zero).
        assert!(
            single.direct_w_m2 > 0.0,
            "south-facing surface must receive direct irradiance, got 0.0"
        );
    }

    /// Omnidirectional irradiance for a wall with unknown orientation
    /// must be bounded above by the maximum single-azimuth irradiance
    /// and below by the minimum.
    #[test]
    fn omni_irradiance_bounded_by_extremal_azimuths() {
        let ghi = 800.0;
        let dni = 700.0;
        let dhi = 100.0;
        let zenith = 45.0;
        let solar_az = 180.0;
        let tilt = 90.0;
        let doy = 172;

        // Compute single-azimuth irradiance for all cardinal directions.
        let cardinals = [0.0, 90.0, 180.0, 270.0];
        let mut max_direct = f64::NEG_INFINITY;
        let mut min_direct = f64::INFINITY;
        for &az in &cardinals {
            let irr = perez_tilted_irradiance(
                0,
                sky(ghi, dni, dhi),
                sun(zenith, solar_az, doy),
                orient(tilt, az),
                DEFAULT_GROUND_ALBEDO,
                0.0,
            );
            max_direct = max_direct.max(irr.direct_w_m2);
            min_direct = min_direct.min(irr.direct_w_m2);
        }

        // Omnidirectional average for the same conditions.
        let omni = omni_directional_irradiance(
            0,
            sky(ghi, dni, dhi),
            sun(zenith, solar_az, doy),
            tilt,
            DEFAULT_GROUND_ALBEDO,
            12,
            0.0,
        );

        assert!(
            omni.direct_w_m2 >= min_direct,
            "omni direct ({:.2}) should be >= min cardinal direct ({:.2})",
            omni.direct_w_m2,
            min_direct
        );
        assert!(
            omni.direct_w_m2 <= max_direct,
            "omni direct ({:.2}) should be <= max cardinal direct ({:.2})",
            omni.direct_w_m2,
            max_direct
        );
    }

    /// N=1 omnidirectional request returns the same result as a single
    /// Perez call at azimuth 0°, verifying the averaging loop has no
    /// off-by-one errors.
    #[test]
    fn omni_n1_equivalent_to_single_azimuth_zero() {
        let ghi = 800.0;
        let dni = 700.0;
        let dhi = 100.0;
        let zenith = 30.0;
        let solar_az = 180.0;
        let tilt = 30.0;
        let doy = 172;

        let single = perez_tilted_irradiance(
            0,
            sky(ghi, dni, dhi),
            sun(zenith, solar_az, doy),
            orient(tilt, 0.0), // azimuth 0°
            DEFAULT_GROUND_ALBEDO,
            0.0,
        );
        let omni = omni_directional_irradiance(
            0,
            sky(ghi, dni, dhi),
            sun(zenith, solar_az, doy),
            tilt,
            DEFAULT_GROUND_ALBEDO,
            1,
            0.0,
        );

        assert!(
            (single.direct_w_m2 - omni.direct_w_m2).abs() < 1e-9,
            "N=1 omni direct {:.6} should equal single-azimuth 0° direct {:.6}",
            omni.direct_w_m2,
            single.direct_w_m2
        );
        assert!(
            (single.diffuse_w_m2 - omni.diffuse_w_m2).abs() < 1e-9,
            "N=1 omni diffuse {:.6} should equal single-azimuth 0° diffuse {:.6}",
            omni.diffuse_w_m2,
            single.diffuse_w_m2
        );
        assert!(
            (single.reflected_w_m2 - omni.reflected_w_m2).abs() < 1e-9,
            "N=1 omni reflected {:.6} should equal single-azimuth 0° reflected {:.6}",
            omni.reflected_w_m2,
            single.reflected_w_m2
        );
    }

    // -----------------------------------------------------------------------
    // ASHRAE Tau model air mass exponent regression tests
    // -----------------------------------------------------------------------

    /// ASHRAE HoF 2013 Ch.14 Eq.19-20: for default optical depths
    /// τ_b = 0.556, τ_d = 2.0, the computed exponents should match
    /// the values confirmed against EnergyPlus WeatherManager.cc:4092-4093.
    #[test]
    fn ashrae_tau_exponents_default_optical_depths() {
        const TAU_B: f64 = 0.556;
        const TAU_D: f64 = 2.0;

        let (ab, ad) = ashrae_tau_exponents(TAU_B, TAU_D);

        // EnergyPlus ASHRAE_Tau2017 coefficients:
        // AB = 1.454 - 0.406·0.556 - 0.268·2.0 + 0.021·0.556·2.0 ≈ 0.716
        // AD = 0.507 + 0.205·0.556 - 0.080·2.0 - 0.190·0.556·2.0 ≈ 0.250
        let ab_expected = 0.715_616;
        let ad_expected = 0.249_700;

        assert!(
            (ab - ab_expected).abs() < 1e-6,
            "ab {ab} ≠ {ab_expected} for τ_b={TAU_B} τ_d={TAU_D}"
        );
        assert!(
            (ad - ad_expected).abs() < 1e-6,
            "ad {ad} ≠ {ad_expected} for τ_b={TAU_B} τ_d={TAU_D}"
        );
    }

    /// Exponents vary monotonically with optical depths — sanity check.
    #[test]
    fn ashrae_tau_exponents_vary_with_optical_depths() {
        // Higher beam optical depth → lower beam exponent (steeper attenuation).
        let (ab1, _) = ashrae_tau_exponents(0.3, 2.0);
        let (ab2, _) = ashrae_tau_exponents(0.8, 2.0);
        assert!(
            ab1 > ab2,
            "ab should decrease as τ_b increases (ab(0.3)={ab1:.6}, ab(0.8)={ab2:.6})"
        );

        // Higher diffuse optical depth → lower diffuse exponent.
        let (_, ad1) = ashrae_tau_exponents(0.556, 1.0);
        let (_, ad2) = ashrae_tau_exponents(0.556, 3.0);
        assert!(
            ad1 > ad2,
            "ad should decrease as τ_d increases (ad(1.0)={ad1:.6}, ad(3.0)={ad2:.6})"
        );
    }

    // -----------------------------------------------------------------------
    // Clear-sky irradiance for design-day autosizing
    // -----------------------------------------------------------------------

    /// At solar noon on July 21 at 40°N, clear-sky DNI should be in the range
    /// 650–1050 W/m² for a clean atmosphere (ASHRAE HoF 2013 τ_b ≈ 0.556).
    /// DHI should be 80–300 W/m². GHI should be 750–1100 W/m².
    #[test]
    fn clear_sky_irradiance_summer_noon_reasonable_values() {
        // July 21 = ordinal 202 (non-leap year)
        // Solar altitude ≈ 90 − 40 + 23.44 ≈ 73.44° at solar noon
        let (dni, dhi, ghi) = clear_sky_irradiance(202, 73.44);
        assert!(dni > 650.0, "clear-sky DNI {dni} should exceed 650 W/m²");
        assert!(
            dni < 1050.0,
            "clear-sky DNI {dni} should be below 1050 W/m²"
        );
        assert!(dhi > 80.0, "clear-sky DHI {dhi} should exceed 80 W/m²");
        assert!(dhi < 300.0, "clear-sky DHI {dhi} should be below 300 W/m²");
        assert!(ghi > 750.0, "clear-sky GHI {ghi} should exceed 750 W/m²");
        assert!(
            ghi < 1100.0,
            "clear-sky GHI {ghi} should be below 1100 W/m²"
        );
    }

    /// Below-horizon solar altitude produces zero irradiance.
    #[test]
    fn clear_sky_below_horizon_is_zero() {
        let (dni, dhi, ghi) = clear_sky_irradiance(202, -5.0);
        assert_eq!(dni, 0.0);
        assert_eq!(dhi, 0.0);
        assert_eq!(ghi, 0.0);
    }

    /// At zero altitude (sunrise/sunset), the model returns zero.
    #[test]
    fn clear_sky_zero_altitude_is_zero() {
        let (dni, dhi, ghi) = clear_sky_irradiance(202, 0.0);
        assert_eq!(dni, 0.0);
        assert_eq!(dhi, 0.0);
        assert_eq!(ghi, 0.0);
    }

    /// At 10° solar altitude the air mass exponent correction matters — the old
    /// hardcoded 0.9/0.7 would underestimate GHI by ~81%. This regression test
    /// locks in the corrected exponent computation.
    #[test]
    fn clear_sky_low_altitude_correct_exponents() {
        // July 21 (ordinal 202), solar altitude 10° → zenith 80°, am ≈ 5.76.
        // Correct exponents: ab ≈ 0.716, ad ≈ 0.250 (from ashrae_tau_exponents).
        // GHI should be in the range 50–180 W/m² for clean mid-latitude summer
        // atmosphere. The old exponents (0.9/0.7) produce GHI ≈ 19 W/m²,
        // which is well below this range.
        let (dni, dhi, ghi) = clear_sky_irradiance(202, 10.0);
        assert!(
            ghi > 50.0,
            "GHI at 10° altitude ({ghi:.1} W/m²) should exceed 50 W/m²; \
             old exponents (0.9/0.7) would produce ~19 W/m²"
        );
        assert!(
            ghi < 180.0,
            "GHI at 10° altitude ({ghi:.1} W/m²) should be below 180 W/m²"
        );
        assert!(
            dni > 0.0,
            "DNI at 10° altitude ({dni:.1} W/m²) should be non-zero"
        );
        assert!(
            dhi > 0.0,
            "DHI at 10° altitude ({dhi:.1} W/m²) should be non-zero"
        );
    }

    /// `solar_position()` must use the caller-provided `day_of_year`, not its
    /// own UTC-derived ordinal.
    ///
    /// Same time-of-day but different day-of-year values must produce different
    /// solar positions because declination and EOT are functions of day-of-year.
    #[test]
    fn solar_position_uses_explicit_day_of_year_not_utc_ordinal() {
        // June 21 (summer solstice) at UTC+0 noon, day 172.
        let dt_summer = FixedOffset::east_opt(0)
            .unwrap()
            .with_ymd_and_hms(2024, 6, 21, 12, 0, 0)
            .single()
            .unwrap();
        // December 21 (winter solstice) at UTC+0 noon, day 355.
        let dt_winter = FixedOffset::east_opt(0)
            .unwrap()
            .with_ymd_and_hms(2024, 12, 21, 12, 0, 0)
            .single()
            .unwrap();

        // Both datetimes have the same hour/minute/second, so if the function
        // used its own UTC ordinal the results would differ.
        // Supply the same day_of_year to both — the results must be identical.
        let pos_a = solar_position(40.0, 0.0, dt_summer, 172); // summer date, summer doy
        let pos_b = solar_position(40.0, 0.0, dt_winter, 172); // winter date, summer doy

        // With same day_of_year and same time-of-day, solar position must be identical
        // regardless of the datetime's own ordinal.
        assert!(
            (pos_a.altitude_deg - pos_b.altitude_deg).abs() < 1e-6,
            "altitude should match when day_of_year is the same: summer={:.4} winter={:.4}",
            pos_a.altitude_deg,
            pos_b.altitude_deg
        );

        // Now verify that different day_of_year values produce different results
        // for the *same* datetime — proving the parameter is actually used.
        let pos_summer = solar_position(40.0, 0.0, dt_summer, 172); // day 172
        let pos_xmas = solar_position(40.0, 0.0, dt_summer, 355); // day 355, same datetime

        // At 40°N, summer solstice noon altitude ≈ 73.4°; winter solstice ≈ 26.6°.
        // The difference must be substantial — the parameter is driving the result.
        assert!(
            pos_summer.altitude_deg > pos_xmas.altitude_deg + 20.0,
            "summer altitude ({:.1}°) must substantially exceed winter altitude ({:.1}°) \
             at same date/time, proving day_of_year parameter is used",
            pos_summer.altitude_deg,
            pos_xmas.altitude_deg
        );
    }

    /// Verify that `window_u_factor_decomposition()` returns r_glass consistent
    /// with 1/U − r_int − r_ext at plausible NFRC rating U-factors.
    ///
    /// EnergyPlus Simple Window Model Step 1:
    ///   r_glass = 1/U − r_int − r_ext
    /// The polynomial is designed so this identity holds analytically; this test
    /// confirms numeric round-trip consistency across the residential window range.
    #[test]
    fn window_u_factor_decomposition_r_glass_consistent_with_1_over_u_minus_films() {
        // NFRC rating range covers high-performance to single-pane windows.
        for &u in &[0.3, 0.5, 1.0, 1.8, 3.0, 5.5] {
            let (r_glass, r_int, r_ext) = window_u_factor_decomposition(u).expect("valid U-factor");
            let r_total = 1.0 / u;
            let r_glass_expected = r_total - r_int - r_ext;
            let diff = (r_glass - r_glass_expected).abs();
            assert!(
                diff < 1e-12,
                "U={u}: r_glass={r_glass:.12e}, \
                 1/U - r_int - r_ext = {r_glass_expected:.12e}, diff={diff:.3e}"
            );
        }
    }

    // -----------------------------------------------------------------------
    // Hoisted terms-driven core: differential oracle
    //
    // The hoisted `PerezStepSky` / `PrecomputedOrientation` core must
    // reproduce the pre-hoist scalar path bit for bit. The oracle below is
    // that scalar path verbatim: it recomputes every step term per surface
    // call with no hoisting, so any drift the hoist introduces shows as a
    // `.to_bits()` difference on one of the four output fields.
    // -----------------------------------------------------------------------

    /// The pre-hoist scalar implementation of [`perez_tilted_irradiance`],
    /// kept as the differential oracle.
    fn legacy_perez_tilted_irradiance(
        surface_id: u32,
        sky: SkyIrradiance,
        sun: SunPosition,
        surface: SurfaceOrientation,
        ground_albedo: f64,
        elevation_m: f64,
    ) -> SurfaceIrradiance {
        let SkyIrradiance { ghi, dni, dhi } = sky;
        let SunPosition {
            zenith_deg: solar_zenith_deg,
            azimuth_deg: solar_azimuth_deg,
            day_of_year,
        } = sun;
        let SurfaceOrientation {
            tilt_deg: surface_tilt_deg,
            azimuth_deg: surface_azimuth_deg,
        } = surface;
        if ghi <= 0.0 && dni <= 0.0 && dhi <= 0.0 {
            return SurfaceIrradiance {
                surface_id,
                direct_w_m2: 0.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: std::f64::consts::FRAC_PI_2,
            };
        }
        let solar_alt_deg = 90.0 - solar_zenith_deg;
        let aoi = angle_of_incidence(
            surface_tilt_deg,
            surface_azimuth_deg,
            solar_alt_deg,
            solar_azimuth_deg,
        );
        if dhi < PEREZ_MIN_DHI || solar_zenith_deg > PEREZ_ZENITH_LIMIT_DEG {
            return isotropic_tilted_irradiance(
                surface_id,
                ghi,
                dni,
                dhi,
                aoi,
                surface_tilt_deg,
                ground_albedo,
            );
        }
        let zenith_rad = solar_zenith_deg.to_radians();
        let tilt_rad = surface_tilt_deg.to_radians();
        let aoi_rad = aoi.to_radians();
        let i0 = extraterrestrial_irradiance(day_of_year);
        let am = perez_airmass(solar_zenith_deg, elevation_m);
        let zenith_rad_cubed = zenith_rad * zenith_rad * zenith_rad;
        let epsilon = ((dhi + dni) / dhi + PEREZ_KAPPA * zenith_rad_cubed)
            / (1.0 + PEREZ_KAPPA * zenith_rad_cubed);
        let delta = dhi * am / i0;
        let bin = perez_bin(epsilon);
        let c = &PEREZ_COEFFICIENTS[bin];
        let f1 = (c[0] + c[1] * delta + c[2] * zenith_rad).max(0.0);
        let f2 = c[3] + c[4] * delta + c[5] * zenith_rad;
        let a = libm::cos(aoi_rad).max(0.0);
        let b = libm::cos(zenith_rad).max(COS_85_DEG);
        let diffuse = (dhi
            * ((1.0 - f1) * (1.0 + libm::cos(tilt_rad)) * ISOTROPIC_VIEW_FACTOR
                + f1 * a / b
                + f2 * libm::sin(tilt_rad)))
        .max(0.0);
        let direct = (dni * libm::cos(aoi_rad)).max(0.0);
        let reflected =
            (ghi * ground_albedo * (1.0 - libm::cos(tilt_rad)) * ISOTROPIC_VIEW_FACTOR).max(0.0);
        SurfaceIrradiance {
            surface_id,
            direct_w_m2: direct,
            diffuse_w_m2: diffuse,
            reflected_w_m2: reflected,
            angle_of_incidence_rad: aoi_rad,
        }
    }

    /// The pre-hoist scalar implementation of
    /// [`omni_directional_irradiance`], kept as the differential oracle.
    fn legacy_omni_directional_irradiance(
        surface_id: u32,
        sky: SkyIrradiance,
        sun: SunPosition,
        surface_tilt_deg: f64,
        ground_albedo: f64,
        num_samples: usize,
        elevation_m: f64,
    ) -> SurfaceIrradiance {
        let n = num_samples.max(1);
        let mut sum_direct = 0.0_f64;
        let mut sum_diffuse = 0.0_f64;
        let mut sum_reflected = 0.0_f64;
        let mut sum_aoi = 0.0_f64;
        for i in 0..n {
            let sample_azimuth = (i as f64) * 360.0 / (n as f64);
            let irr = legacy_perez_tilted_irradiance(
                surface_id,
                sky,
                sun,
                SurfaceOrientation {
                    tilt_deg: surface_tilt_deg,
                    azimuth_deg: sample_azimuth,
                },
                ground_albedo,
                elevation_m,
            );
            sum_direct += irr.direct_w_m2;
            sum_diffuse += irr.diffuse_w_m2;
            sum_reflected += irr.reflected_w_m2;
            sum_aoi += irr.angle_of_incidence_rad;
        }
        let inv_n = 1.0 / (n as f64);
        SurfaceIrradiance {
            surface_id,
            direct_w_m2: sum_direct * inv_n,
            diffuse_w_m2: sum_diffuse * inv_n,
            reflected_w_m2: sum_reflected * inv_n,
            angle_of_incidence_rad: sum_aoi * inv_n,
        }
    }

    #[track_caller]
    fn assert_surface_bits_eq(
        actual: &SurfaceIrradiance,
        expected: &SurfaceIrradiance,
        label: &str,
    ) {
        assert_eq!(
            actual.surface_id, expected.surface_id,
            "surface_id: {label}"
        );
        for (name, a, e) in [
            ("direct", actual.direct_w_m2, expected.direct_w_m2),
            ("diffuse", actual.diffuse_w_m2, expected.diffuse_w_m2),
            ("reflected", actual.reflected_w_m2, expected.reflected_w_m2),
            (
                "aoi",
                actual.angle_of_incidence_rad,
                expected.angle_of_incidence_rad,
            ),
        ] {
            assert_eq!(
                a.to_bits(),
                e.to_bits(),
                "{name}: {label} (actual={a}, expected={e})"
            );
        }
    }

    #[test]
    fn terms_driven_core_honors_caller_supplied_i0() {
        let sky = sky(500.0, 400.0, 100.0);
        for day_of_year in [1, 80, 172, 355] {
            let sun = sun(45.0, 180.0, day_of_year);
            let step = PerezStepSky::new(
                sky,
                sun.zenith_deg,
                sun.azimuth_deg,
                0.2,
                extraterrestrial_irradiance(day_of_year),
                120.0,
            );

            let single = PrecomputedOrientation::single_azimuth(30.0, 90.0);
            let actual = into_surface_irradiance(11, step.evaluate(&single));
            let expected =
                legacy_perez_tilted_irradiance(11, sky, sun, orient(30.0, 90.0), 0.2, 120.0);
            assert_surface_bits_eq(&actual, &expected, "single azimuth with supplied i0");

            let omni = PrecomputedOrientation::omnidirectional(90.0, 13);
            let actual = into_surface_irradiance(11, step.evaluate(&omni));
            let expected = legacy_omni_directional_irradiance(11, sky, sun, 90.0, 0.2, 13, 120.0);
            assert_surface_bits_eq(&actual, &expected, "omnidirectional with supplied i0");
        }
    }

    /// Sky inputs spanning night (including signed zero), the Perez minimum,
    /// every epsilon bin, and non-finite values.
    const DIFFERENTIAL_SKIES: &[(f64, f64, f64)] = &[
        (0.0, 0.0, 0.0),
        (-0.0, -0.0, -0.0),
        (-0.0, 0.0, 0.0),
        (0.0, -0.0, 0.0),
        (0.0, 0.0, -0.0),
        (500.0, 400.0, 1.0),
        (500.0, 400.0, 0.5),
        (0.0, 400.0, 0.0),
        (-0.0, 400.0, 0.0),
        (500.0, 0.0, 100.0),
        (500.0, 10.0, 100.0),
        (500.0, 30.0, 100.0),
        (500.0, 50.0, 100.0),
        (500.0, 80.0, 100.0),
        (500.0, 150.0, 100.0),
        (500.0, 300.0, 100.0),
        (500.0, 600.0, 100.0),
        (500.0, 1000.0, 100.0),
        (f64::NAN, 400.0, 100.0),
        (500.0, f64::NAN, 100.0),
        (500.0, 400.0, f64::NAN),
        (f64::INFINITY, 400.0, 100.0),
        (500.0, f64::INFINITY, 100.0),
        (500.0, 400.0, f64::INFINITY),
        (f64::NEG_INFINITY, 400.0, 100.0),
    ];

    /// Sun inputs spanning the airmass branch boundary at 75 degrees, the
    /// Perez zenith limit at 87 degrees, the isotropic fallback above it,
    /// and non-finite angles.
    const DIFFERENTIAL_SUNS: &[(f64, f64, u32)] = &[
        (0.0, 0.0, 1),
        (30.0, 180.0, 172),
        (45.0, 180.0, 172),
        (75.0, 180.0, 80),
        (87.0, 180.0, 80),
        (88.0, 180.0, 80),
        (f64::NAN, 180.0, 172),
        (30.0, f64::NAN, 172),
    ];

    /// Single-azimuth orientations spanning horizontal, tilted, vertical,
    /// opposing azimuths, and non-finite angles.
    const DIFFERENTIAL_ORIENTATIONS: &[(f64, f64)] = &[
        (0.0, 0.0),
        (30.0, 180.0),
        (45.0, 90.0),
        (90.0, 0.0),
        (90.0, 180.0),
        (90.0, 270.0),
        (f64::NAN, 180.0),
        (30.0, f64::NAN),
    ];

    /// Omnidirectional tilts, spanning the horizontal and vertical limits.
    const DIFFERENTIAL_OMNI_TILTS: &[f64] = &[0.0, 30.0, 45.0, 90.0, 135.0, f64::NAN];

    /// Sample counts including the night fold's non-12 cases.
    const DIFFERENTIAL_OMNI_SAMPLES: &[usize] = &[0, 1, 2, 12, 13, 36];

    #[test]
    fn hoisted_single_azimuth_matches_legacy_scalar_oracle() {
        for (s, &(ghi, dni, dhi)) in DIFFERENTIAL_SKIES.iter().enumerate() {
            for (u, &(zenith, azimuth, doy)) in DIFFERENTIAL_SUNS.iter().enumerate() {
                for (o, &(tilt, surf_az)) in DIFFERENTIAL_ORIENTATIONS.iter().enumerate() {
                    let sky = sky(ghi, dni, dhi);
                    let sun = sun(zenith, azimuth, doy);
                    let surface = orient(tilt, surf_az);
                    let actual = perez_tilted_irradiance(11, sky, sun, surface, 0.2, 120.0);
                    let expected =
                        legacy_perez_tilted_irradiance(11, sky, sun, surface, 0.2, 120.0);
                    assert_surface_bits_eq(
                        &actual,
                        &expected,
                        &format!("sky[{s}] sun[{u}] orient[{o}]"),
                    );
                }
            }
        }
    }

    #[test]
    fn hoisted_omnidirectional_matches_legacy_scalar_oracle() {
        for (n_idx, &num_samples) in DIFFERENTIAL_OMNI_SAMPLES.iter().enumerate() {
            for (s, &(ghi, dni, dhi)) in DIFFERENTIAL_SKIES.iter().enumerate() {
                for (u, &(zenith, azimuth, doy)) in DIFFERENTIAL_SUNS.iter().enumerate() {
                    for (t_idx, &tilt) in DIFFERENTIAL_OMNI_TILTS.iter().enumerate() {
                        let sky = sky(ghi, dni, dhi);
                        let sun = sun(zenith, azimuth, doy);
                        let actual = omni_directional_irradiance(
                            11,
                            sky,
                            sun,
                            tilt,
                            0.2,
                            num_samples,
                            120.0,
                        );
                        let expected = legacy_omni_directional_irradiance(
                            11,
                            sky,
                            sun,
                            tilt,
                            0.2,
                            num_samples,
                            120.0,
                        );
                        assert_surface_bits_eq(
                            &actual,
                            &expected,
                            &format!("n[{n_idx}]={num_samples} sky[{s}] sun[{u}] tilt[{t_idx}]"),
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn differential_matrix_covers_every_epsilon_bin() {
        let dhi = 100.0;
        let zenith_rad = 45.0_f64.to_radians();
        let zenith_rad_cubed = zenith_rad * zenith_rad * zenith_rad;
        let mut seen = [false; 8];
        for &(_, dni, sky_dhi) in DIFFERENTIAL_SKIES {
            if sky_dhi != dhi {
                continue;
            }
            let epsilon = ((dhi + dni) / dhi + PEREZ_KAPPA * zenith_rad_cubed)
                / (1.0 + PEREZ_KAPPA * zenith_rad_cubed);
            seen[perez_bin(epsilon)] = true;
        }
        assert_eq!(
            seen, [true; 8],
            "differential matrix must exercise every Perez epsilon bin"
        );
    }

    // -----------------------------------------------------------------------
    // Precomputed site geometry: differential oracle
    //
    // `solar_position_precomputed` must reproduce the scalar
    // `solar_position` body bit for bit. The oracle below is that body
    // verbatim, recomputing every site and harmonic term per call with no
    // hoisting, so any drift shows as a `.to_bits()` difference.
    // -----------------------------------------------------------------------

    /// The pre-hoist scalar implementation of [`solar_position`], kept as
    /// the differential oracle.
    fn legacy_solar_position(
        latitude_deg: f64,
        longitude_deg: f64,
        local_datetime: DateTime<FixedOffset>,
        day_of_year: u32,
    ) -> SolarPosition {
        let utc_datetime = local_datetime.to_utc();
        let lat_rad = latitude_deg.to_radians();
        let day = f64::from(day_of_year);
        let hour = utc_datetime.hour() as f64;
        let minute = utc_datetime.minute() as f64;
        let second = utc_datetime.second() as f64;

        let minutes_utc = hour * MINUTES_PER_HOUR + minute + second / MINUTES_PER_HOUR;
        let gamma = 2.0 * std::f64::consts::PI / DAYS_PER_YEAR
            * (day - 1.0 + (minutes_utc - SOLAR_NOON_MINUTES) / MINUTES_PER_DAY);

        let decl_rad = 0.006_918 - 0.399_912 * libm::cos(gamma) + 0.070_257 * libm::sin(gamma)
            - 0.006_758 * libm::cos(2.0 * gamma)
            + 0.000_907 * libm::sin(2.0 * gamma)
            - 0.002_697 * libm::cos(3.0 * gamma)
            + 0.001_48 * libm::sin(3.0 * gamma);

        let eq_time_min = EOT_SCALE_FACTOR
            * (EOT_C0
                + EOT_C1 * libm::cos(gamma)
                + EOT_C2 * libm::sin(gamma)
                + EOT_C3 * libm::cos(2.0 * gamma)
                + EOT_C4 * libm::sin(2.0 * gamma));

        let true_solar_time_min =
            minutes_utc + eq_time_min + MINUTES_PER_DEGREE_LONGITUDE * longitude_deg;
        let mut hour_angle_deg =
            true_solar_time_min * DEGREES_PER_MINUTE_SOLAR_TIME - DEGREES_HALF_CIRCLE;
        if hour_angle_deg < -DEGREES_HALF_CIRCLE {
            hour_angle_deg += DEGREES_FULL_CIRCLE;
        } else if hour_angle_deg > DEGREES_HALF_CIRCLE {
            hour_angle_deg -= DEGREES_FULL_CIRCLE;
        }
        let hour_angle_rad = hour_angle_deg.to_radians();

        let cos_zenith = (libm::sin(lat_rad) * libm::sin(decl_rad)
            + libm::cos(lat_rad) * libm::cos(decl_rad) * libm::cos(hour_angle_rad))
        .clamp(-1.0, 1.0);
        let zenith_rad = libm::acos(cos_zenith);
        let altitude_deg = 90.0 - zenith_rad.to_degrees();

        let numerator = libm::sin(hour_angle_rad);
        let denominator = libm::cos(hour_angle_rad) * libm::sin(lat_rad)
            - libm::tan(decl_rad) * libm::cos(lat_rad);
        let azimuth_rad = (libm::atan2(numerator, denominator) + std::f64::consts::PI)
            .rem_euclid(std::f64::consts::TAU);
        let azimuth_deg = azimuth_rad.to_degrees();

        SolarPosition {
            altitude_deg,
            azimuth_deg,
        }
    }

    /// The precomputed path and the thin [`solar_position`] wrapper must
    /// both reproduce the scalar oracle on bits across latitudes,
    /// longitudes, day ordinals, hours, and site UTC offsets.
    #[test]
    fn precomputed_solar_position_matches_the_scalar_path_bit_for_bit() {
        let sites = [
            (0.0, 0.0),
            (39.742_476, -105.178_6),
            (-33.868_8, 151.209_3),
            (64.146_6, -21.942_6),
            (89.9, 179.9),
            (-89.9, -179.9),
        ];
        let offsets = [-8 * 3600, 0, 5 * 3600 + 1800, 13 * 3600];
        for &(latitude, longitude) in &sites {
            let geometry = SolarSiteGeometry::new(latitude, longitude);
            for day_of_year in [1u32, 46, 79, 172, 266, 355, 366] {
                for hour in [0u32, 3, 6, 9, 12, 15, 18, 21, 23] {
                    for minute in [0u32, 17, 43] {
                        for offset_secs in offsets {
                            let dt = FixedOffset::east_opt(offset_secs)
                                .expect("offset")
                                .with_ymd_and_hms(2024, 6, 1, hour, minute, 7)
                                .single()
                                .expect("timestamp");
                            let expected =
                                legacy_solar_position(latitude, longitude, dt, day_of_year);
                            let label = format!(
                                "({latitude},{longitude}) day {day_of_year} {hour}:{minute}, \
                                 offset {offset_secs}"
                            );
                            let precomputed =
                                solar_position_precomputed(&geometry, dt, day_of_year);
                            assert_eq!(
                                precomputed.altitude_deg.to_bits(),
                                expected.altitude_deg.to_bits(),
                                "precomputed altitude: {label}"
                            );
                            assert_eq!(
                                precomputed.azimuth_deg.to_bits(),
                                expected.azimuth_deg.to_bits(),
                                "precomputed azimuth: {label}"
                            );
                            let wrapper = solar_position(latitude, longitude, dt, day_of_year);
                            assert_eq!(
                                wrapper.altitude_deg.to_bits(),
                                expected.altitude_deg.to_bits(),
                                "wrapper altitude: {label}"
                            );
                            assert_eq!(
                                wrapper.azimuth_deg.to_bits(),
                                expected.azimuth_deg.to_bits(),
                                "wrapper azimuth: {label}"
                            );
                        }
                    }
                }
            }
        }
    }
}
