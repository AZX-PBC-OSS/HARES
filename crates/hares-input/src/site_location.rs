//! Unified site-location resolution.
//!
//! A building simulation needs one authoritative answer to "where is this
//! building, and what is its civil-time offset from UTC?" Three sources can
//! supply that information, and they frequently disagree:
//!
//! 1. **HPXML** — the building model carries authoritative `Site/Latitude`,
//!    `Site/Longitude`, `Site/Elevation`, and an optional
//!    `Site/TimeZone/UTCOffset` (standard time).
//! 2. **Weather file**: EPW/PSM3/TMY3 headers embed their own lat/lon/tz for
//!    the recording *station*; ResStock CSV has no location header, though a
//!    direct location-aware ResStock parse can still supply non-zero
//!    caller-provided fields as a lowest-precedence fallback.
//! 3. **Caller override** — an explicit lat/lon/elevation/UTC-offset passed in
//!    by the API user (e.g. a Python `from_hpxml(..., latitude=...)` kwarg).
//!
//! [`resolve_site_location`] collapses these into a single [`SiteLocation`]
//! with per-field provenance, applying a fixed precedence:
//!
//! * **Latitude / longitude / elevation:** caller override → HPXML →
//!   weather file. The building's own coordinates win over the weather
//!   station's so that the *same* weather file at *different* building
//!   coordinates produces realistic solar-geometry variation rather than
//!   teleporting the building to the station.
//! * **UTC offset:** caller override → HPXML `UTCOffset` → weather-file
//!   timezone → IANA timezone looked up from the resolved coordinates (via
//!   the `tzf-rs` crate, evaluated at standard time) → derived from longitude
//!   (`round(longitude / 15)`) only if the coordinate lookup fails.
//!
//! Whenever two *present* sources disagree beyond a tolerance the resolver
//! emits a loud [`tracing::warn!`] — a mismatch may be deliberate (a nearby
//! station, an intentional override), so it warns rather than errors. The
//! final resolved value and its source are always announced at
//! [`tracing::info!`] so the chosen geometry can never silently default to
//! the prime meridian / UTC again.
//!
//! [`resolve_site_location_with_diagnostics`] performs the same resolution
//! but returns those warnings and the announce line as typed
//! [`SiteDiagnostic`] values instead of writing them, for a caller that must
//! collect them on worker threads and emit them in a deterministic order.
//!
//! The resolved [`SiteLocation`] is the single source of truth: callers write
//! it back into both the building's `Site` and the weather file's
//! [`WeatherMeta`] so every downstream consumer (solar position, start-time
//! reconciliation, pressure, mains temperature) reads consistent values.

use std::sync::OnceLock;

use chrono::{NaiveDate, Offset, TimeZone};

use crate::hpxml::Site;
use crate::{PressureSource, WeatherDstDates, WeatherMeta, WeatherTimezoneSource};

/// Process-wide [`tzf_rs::EmbeddedFinder`]. The embedded finder queries the
/// bundled dataset in place instead of decoding polygons onto the heap, so
/// first use costs a small skip-table build rather than a full geometry
/// expansion. It is built once and shared; the finder is read-only and
/// thread-safe.
fn tz_finder() -> &'static tzf_rs::EmbeddedFinder {
    static FINDER: OnceLock<tzf_rs::EmbeddedFinder> = OnceLock::new();
    FINDER.get_or_init(tzf_rs::EmbeddedFinder::new)
}

/// Derive a site's **standard-time** UTC offset (hours) from coordinates.
///
/// Looks up the IANA timezone for `(lat, lon)` via [`tzf-rs`] (the
/// timezone-boundary-builder/OpenStreetMap polygons bundled by `tzf-dist`),
/// then evaluates that zone's offset on a mid-winter date
/// (January 1) so the result is the standard-time offset with no daylight
/// saving applied — matching the HPXML `UTCOffset` convention and the local
/// standard time that weather files are stamped in.
///
/// Returns `None` when the lookup yields no zone (the dataset covers every
/// finite in-range coordinate, ocean included, with `Etc/GMT` meridian zones,
/// so this is a non-finite or out-of-range coordinate) or a zone the pinned
/// `chrono-tz` cannot parse, so the caller falls back to a longitude estimate.
fn standard_offset_from_coords(latitude_deg: f64, longitude_deg: f64) -> Option<(f64, String)> {
    // tzf-rs takes (lng, lat) order.
    let tz_name = tz_finder().get_tz_name(longitude_deg, latitude_deg);
    if tz_name.is_empty() {
        return None;
    }
    let tz: chrono_tz::Tz = tz_name.parse().ok()?;
    // January 1 noon UTC of an arbitrary recent non-leap year: a mid-winter
    // instant guarantees standard time in the Northern Hemisphere. For Southern
    // Hemisphere zones January is summer (DST), so use July there instead.
    let winter_month = if latitude_deg < 0.0 { 7 } else { 1 };
    let probe = NaiveDate::from_ymd_opt(2023, winter_month, 1)?.and_hms_opt(12, 0, 0)?;
    let dt = tz.from_utc_datetime(&probe);
    let offset_secs = dt.offset().fix().local_minus_utc();
    Some((f64::from(offset_secs) / 3600.0, tz_name.to_string()))
}

/// Degrees of latitude/longitude beyond which two *present* coordinate sources
/// are considered to disagree and a warning is emitted.
///
/// Mirrors the 1.0° threshold EnergyPlus's `WeatherManager.cc` uses when the
/// IDF `Site:Location` differs from the EPW header.
const COORD_MISMATCH_THRESHOLD_DEG: f64 = 1.0;

/// Hours of UTC offset beyond which two *present* timezone sources are
/// considered to disagree and a warning is emitted. Half an hour catches
/// whole-hour and 30-minute-zone mismatches while tolerating float noise.
const UTC_OFFSET_MISMATCH_THRESHOLD_H: f64 = 0.5;

/// Degrees of longitude per hour of solar time (`360° / 24h`). Used to derive
/// a fallback UTC offset when no source supplies one.
const DEGREES_PER_HOUR: f64 = 15.0;

/// Where a single resolved field's value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum FieldSource {
    /// An explicit caller-supplied override.
    CallerOverride,
    /// The HPXML building model's `Site` element.
    Hpxml,
    /// The weather file's embedded header metadata.
    WeatherFile,
    /// Looked up from the resolved coordinates via the `tzf-rs` IANA timezone
    /// polygons, evaluated at standard time. Only applies to the UTC offset.
    TimezoneLookup,
    /// Derived from the resolved longitude (`round(longitude / 15)`) as a last
    /// resort when the coordinate-based lookup yields no usable zone (e.g. a
    /// non-finite or out-of-range coordinate). Only applies to the UTC offset.
    DerivedFromLongitude,
}

impl FieldSource {
    /// Human-readable label for logging.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            FieldSource::CallerOverride => "caller override",
            FieldSource::Hpxml => "HPXML",
            FieldSource::WeatherFile => "weather file",
            FieldSource::TimezoneLookup => "timezone lookup (tzf-rs)",
            FieldSource::DerivedFromLongitude => "derived from longitude",
        }
    }
}

/// Minimum physical site latitude in degrees (South Pole).
pub const LATITUDE_MIN_DEG: f64 = -90.0;

/// Maximum physical site latitude in degrees (North Pole).
pub const LATITUDE_MAX_DEG: f64 = 90.0;

/// Returns `true` when `latitude_deg` is finite and within the physical
/// latitude range `[-90.0, 90.0]` degrees.
#[must_use]
pub fn is_valid_latitude_deg(latitude_deg: f64) -> bool {
    latitude_deg.is_finite() && (LATITUDE_MIN_DEG..=LATITUDE_MAX_DEG).contains(&latitude_deg)
}

/// Minimum physical site longitude in degrees.
pub const LONGITUDE_MIN_DEG: f64 = -180.0;

/// Maximum physical site longitude in degrees.
pub const LONGITUDE_MAX_DEG: f64 = 180.0;

/// Returns `true` when `longitude_deg` is finite and within the physical
/// longitude range `[-180.0, 180.0]` degrees.
#[must_use]
pub fn is_valid_longitude_deg(longitude_deg: f64) -> bool {
    longitude_deg.is_finite() && (LONGITUDE_MIN_DEG..=LONGITUDE_MAX_DEG).contains(&longitude_deg)
}

/// Minimum physical standard-time UTC offset in hours (`UTC-14`).
pub const UTC_OFFSET_MIN_H: f64 = -14.0;

/// Maximum physical standard-time UTC offset in hours (`UTC+14`).
pub const UTC_OFFSET_MAX_H: f64 = 14.0;

/// Returns `true` when `offset_h` is finite and within the physical
/// standard-time UTC offset range `[-14.0, 14.0]` hours.
#[must_use]
pub fn is_valid_utc_offset_h(offset_h: f64) -> bool {
    offset_h.is_finite() && (UTC_OFFSET_MIN_H..=UTC_OFFSET_MAX_H).contains(&offset_h)
}

/// Minimum physical site elevation in metres (the Dead Sea shore is about
/// -430 m; the bound leaves margin below it).
///
/// The ISA troposphere model `standard_pressure_pa` stays finite and positive
/// over this range, so every input parser and the site-location
/// resolution can reject a declared elevation outside it fail-closed.
pub const ELEVATION_MIN_M: f64 = -500.0;

/// Maximum physical site elevation in metres (above the highest permanent
/// settlement; the ISA troposphere model is valid to 11 000 m).
pub const ELEVATION_MAX_M: f64 = 9000.0;

/// Returns `true` when `elevation_m` is finite and within the physical
/// elevation range `[-500.0, 9000.0]` metres.
#[must_use]
pub fn is_valid_elevation_m(elevation_m: f64) -> bool {
    elevation_m.is_finite() && (ELEVATION_MIN_M..=ELEVATION_MAX_M).contains(&elevation_m)
}

/// An explicit caller-supplied site location. Every field is optional; a
/// `Some` value overrides both HPXML and the weather file for that field.
/// External weather (`WeatherInput::External`) owns its explicit site location
/// instead and rejects a non-empty override.
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct SiteLocationOverride {
    pub latitude_deg: Option<f64>,
    pub longitude_deg: Option<f64>,
    pub elevation_m: Option<f64>,
    /// Standard-time offset from UTC in hours (e.g. `-5.0` for US Eastern).
    pub utc_offset_h: Option<f64>,
}

/// The override's fields as the input schema publishes them.
impl hares_types::DescribeFields for SiteLocationOverride {
    fn fields() -> Vec<hares_types::FieldSchema> {
        use hares_types::{FieldMeta, describe};
        describe(
            &Self::sample(),
            &[
                (
                    "latitude_deg",
                    FieldMeta {
                        bounds: Some(crate::input_schema::Bounds {
                            min: Some(LATITUDE_MIN_DEG),
                            max: Some(LATITUDE_MAX_DEG),
                            ..Default::default()
                        }),
                        description: Some("the site's latitude, degrees"),
                        ..Default::default()
                    },
                ),
                (
                    "longitude_deg",
                    FieldMeta {
                        bounds: Some(crate::input_schema::Bounds {
                            min: Some(LONGITUDE_MIN_DEG),
                            max: Some(LONGITUDE_MAX_DEG),
                            ..Default::default()
                        }),
                        description: Some("the site's longitude, degrees"),
                        ..Default::default()
                    },
                ),
                (
                    "elevation_m",
                    FieldMeta {
                        bounds: Some(crate::input_schema::Bounds {
                            min: Some(ELEVATION_MIN_M),
                            max: Some(ELEVATION_MAX_M),
                            ..Default::default()
                        }),
                        description: Some("the site's elevation above sea level, metres"),
                        ..Default::default()
                    },
                ),
                (
                    "utc_offset_h",
                    FieldMeta {
                        bounds: Some(crate::input_schema::Bounds {
                            min: Some(UTC_OFFSET_MIN_H),
                            max: Some(UTC_OFFSET_MAX_H),
                            ..Default::default()
                        }),
                        description: Some("the site's standard-time UTC offset, hours"),
                        ..Default::default()
                    },
                ),
            ],
        )
    }
}

impl SiteLocationOverride {
    /// A sample instance every field set: the `DescribeFields` derive's
    /// serialisation input (an `Option`'s key never skips).
    #[must_use]
    pub fn sample() -> Self {
        Self {
            latitude_deg: Some(39.74),
            longitude_deg: Some(-104.99),
            elevation_m: Some(1609.0),
            utc_offset_h: Some(-7.0),
        }
    }

    /// `true` when no override field is set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.latitude_deg.is_none()
            && self.longitude_deg.is_none()
            && self.elevation_m.is_none()
            && self.utc_offset_h.is_none()
    }

    /// The one site-location check every surface runs: `validate()` on the
    /// simulation config, and the Python `SiteLocationOverride`
    /// constructor's `ValueError`. Only set fields are checked.
    ///
    /// # Errors
    ///
    /// A set field that is not finite, or outside its physical range:
    /// latitude [-90, 90] degrees, longitude [-180, 180] degrees,
    /// elevation [-500, 9000] m, UTC offset [-14, 14] hours.
    pub fn validate(&self) -> Result<(), crate::config::ConfigError> {
        for (value, is_valid, (low, high), name, unit) in [
            (
                self.latitude_deg,
                is_valid_latitude_deg as fn(f64) -> bool,
                (LATITUDE_MIN_DEG, LATITUDE_MAX_DEG),
                "latitude",
                "degrees",
            ),
            (
                self.longitude_deg,
                is_valid_longitude_deg as fn(f64) -> bool,
                (LONGITUDE_MIN_DEG, LONGITUDE_MAX_DEG),
                "longitude",
                "degrees",
            ),
            (
                self.elevation_m,
                is_valid_elevation_m as fn(f64) -> bool,
                (ELEVATION_MIN_M, ELEVATION_MAX_M),
                "elevation_m",
                "m",
            ),
            (
                self.utc_offset_h,
                is_valid_utc_offset_h as fn(f64) -> bool,
                (UTC_OFFSET_MIN_H, UTC_OFFSET_MAX_H),
                "utc_offset_h",
                "hours",
            ),
        ] {
            if let Some(v) = value
                && !is_valid(v)
            {
                return Err(crate::config::ConfigError::Validation(format!(
                    "{name} must be finite and within [{low}, {high}] {unit}, got {v}"
                )));
            }
        }
        Ok(())
    }
}

/// A fully resolved site location with per-field provenance.
///
/// Latitude, longitude, and UTC offset are always populated (the resolver
/// guarantees a value via the longitude fallback). Elevation defaults to sea
/// level when no source provides it.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SiteLocation {
    pub latitude_deg: f64,
    pub longitude_deg: f64,
    pub elevation_m: f64,
    /// Standard-time offset from UTC in hours.
    pub utc_offset_h: f64,
    pub latitude_source: FieldSource,
    pub longitude_source: FieldSource,
    pub elevation_source: FieldSource,
    pub utc_offset_source: FieldSource,
}

impl SiteLocation {
    /// The site the building's own `Site` resolves to against no weather
    /// location and no override: a direct resolver's form (the standalone
    /// equipment resolves'), whose values are the building's own fields
    /// with the resolution's fallbacks. The shared parse's building is
    /// immutable, so a resolver that reads the resolved site takes it as
    /// a parameter; this builds the same value from the building alone.
    #[must_use]
    pub fn from_site(site: &crate::hpxml::building::Site) -> SiteLocation {
        let weather = crate::WeatherMeta {
            location: String::new(),
            latitude: 0.0,
            longitude: 0.0,
            timezone_offset_h: 0.0,
            elevation_m: 0.0,
            wf_allows_leap_years: true,
            source_step_secs: 3600,
            record_label: crate::weather::RecordLabel::IntervalEnd,
            stamp_convention: crate::weather::StampConvention::Standard,
            data_period: crate::weather::DataPeriod::complete_year(),
            has_embedded_location: false,
            station_wmo: None,
            dst_dates: WeatherDstDates::Absent,
            pressure_source: PressureSource::Explicit,
            timezone_source: crate::WeatherTimezoneSource::Placeholder,
        };
        resolve_site_location(site, &weather, &SiteLocationOverride::default())
    }
}

/// One site-location resolution event, as a typed value the caller emits.
///
/// The resolver produces these instead of writing tracing events inline, so a
/// parallel pre-pass can collect them from worker threads and emit them
/// serially in a deterministic order through [`emit_site_diagnostics`].
#[derive(Debug, Clone, PartialEq)]
pub enum SiteDiagnostic {
    /// Two present sources disagree beyond the field's threshold.
    Disagreement {
        field: &'static str,
        unit: &'static str,
        source_a: FieldSource,
        value_a: f64,
        source_b: FieldSource,
        value_b: f64,
        threshold: f64,
    },
    /// The UTC offset was looked up from the resolved coordinates.
    UtcOffsetFromTimezoneLookup {
        latitude_deg: f64,
        longitude_deg: f64,
        iana_timezone: String,
        utc_offset_h: f64,
    },
    /// The UTC offset was derived from longitude after the lookup failed.
    UtcOffsetDerivedFromLongitude {
        longitude_deg: f64,
        derived_utc_offset_h: f64,
    },
    /// The resolved location, announced once per resolution.
    Resolved(SiteLocation),
}

/// The three explicit value sources for a field, highest precedence first.
/// Shared by coordinate and UTC-offset resolution so the disagreement-warning
/// and precedence-selection logic lives in exactly one place.
type Candidates = [(FieldSource, Option<f64>); 3];

/// Build the candidate list (override → HPXML → weather) for a field.
fn candidates(over: Option<f64>, hpxml: Option<f64>, weather: Option<f64>) -> Candidates {
    [
        (FieldSource::CallerOverride, over),
        (FieldSource::Hpxml, hpxml),
        (FieldSource::WeatherFile, weather),
    ]
}

/// Record every pairwise disagreement between *present* candidate sources
/// that exceeds `threshold`, so a deliberate override or a nearby-station
/// mismatch is always surfaced before the highest-precedence value is chosen.
fn record_disagreements(
    field: &'static str,
    unit: &'static str,
    candidates: &Candidates,
    threshold: f64,
    diagnostics: &mut Vec<SiteDiagnostic>,
) {
    for i in 0..candidates.len() {
        for j in (i + 1)..candidates.len() {
            if let (Some(value_a), Some(value_b)) = (candidates[i].1, candidates[j].1)
                && (value_a - value_b).abs() > threshold
            {
                diagnostics.push(SiteDiagnostic::Disagreement {
                    field,
                    unit,
                    source_a: candidates[i].0,
                    value_a,
                    source_b: candidates[j].0,
                    value_b,
                    threshold,
                });
            }
        }
    }
}

/// Select the first present candidate by precedence, if any.
fn select_by_precedence(candidates: &Candidates) -> Option<(f64, FieldSource)> {
    candidates
        .iter()
        .find_map(|&(source, value)| value.map(|v| (v, source)))
}

/// A coordinate field's resolution parameters: the label and unit its
/// disagreement event carries, the threshold beyond which two present
/// sources disagree, and the value used when no source supplies one.
struct CoordSpec {
    name: &'static str,
    unit: &'static str,
    threshold: f64,
    default: f64,
}

const LATITUDE_SPEC: CoordSpec = CoordSpec {
    name: "latitude",
    unit: "°",
    threshold: COORD_MISMATCH_THRESHOLD_DEG,
    default: 0.0,
};
const LONGITUDE_SPEC: CoordSpec = CoordSpec {
    name: "longitude",
    unit: "°",
    threshold: COORD_MISMATCH_THRESHOLD_DEG,
    default: 0.0,
};
const ELEVATION_SPEC: CoordSpec = CoordSpec {
    name: "elevation",
    unit: "m",
    // Elevation rarely matters enough to warn; use a large threshold so
    // only gross disagreements (>500 m) surface.
    threshold: 500.0,
    default: 0.0,
};

/// Resolve a single coordinate (lat/lon/elevation) by precedence
/// override → HPXML → weather, recording a disagreement when two present
/// sources disagree.
///
/// `spec` carries the field's label and unit for the event, the threshold
/// beyond which two present sources disagree, and the value used only when
/// no source supplies one (reported with [`FieldSource::WeatherFile`], the
/// lowest-precedence real source).
fn resolve_coord(
    spec: &CoordSpec,
    over: Option<f64>,
    hpxml: Option<f64>,
    weather: Option<f64>,
    diagnostics: &mut Vec<SiteDiagnostic>,
) -> (f64, FieldSource) {
    let cands = candidates(over, hpxml, weather);
    record_disagreements(spec.name, spec.unit, &cands, spec.threshold, diagnostics);
    select_by_precedence(&cands).unwrap_or((spec.default, FieldSource::WeatherFile))
}

/// Resolve the building's site location from all available sources.
///
/// See the [module docs](self) for the precedence rules. The returned
/// [`SiteLocation`] always has finite lat/lon/UTC-offset. Emits `warn!` on
/// cross-source disagreement and an `info!` announcing the final values and
/// their provenance, through [`emit_site_diagnostics`].
///
/// Whether the weather file's latitude, longitude, and elevation are real or
/// `0.0` placeholders is read from [`WeatherMeta::has_embedded_location`]:
/// EPW/PSM3/TMY3 set it `true` (their headers carry location), ResStock CSV
/// sets it `false` (its site-independent parse uses `0.0` placeholders). When
/// `false` the zero placeholders are treated as absent so a genuine
/// equator/prime-meridian/UTC site is never confused with a missing value. A
/// direct ResStock parse's non-zero location fields remain lowest-precedence
/// sources because the caller supplied them explicitly. The timezone also
/// requires [`WeatherTimezoneSource::Explicit`], so generated weather's
/// coordinate-derived solar-clock offset and header-only placeholder values do
/// not masquerade as weather-file declarations.
#[must_use]
pub fn resolve_site_location(
    site: &Site,
    weather: &WeatherMeta,
    over: &SiteLocationOverride,
) -> SiteLocation {
    let (resolved, diagnostics) = resolve_site_location_with_diagnostics(site, weather, over);
    emit_site_diagnostics(&diagnostics);
    resolved
}

/// Resolve the building's site location and return the events it would emit
/// instead of writing them.
///
/// The same resolution as [`resolve_site_location`], with every warning and
/// the announce line as a typed [`SiteDiagnostic`] in emission order. A
/// parallel pre-pass resolves its homes on worker threads and emits the
/// collected diagnostics serially, so no worker writes a tracing event.
#[must_use]
pub fn resolve_site_location_with_diagnostics(
    site: &Site,
    weather: &WeatherMeta,
    over: &SiteLocationOverride,
) -> (SiteLocation, Vec<SiteDiagnostic>) {
    let has_location = weather.has_embedded_location;
    // A direct ResStock parse can carry a caller-supplied location even though
    // the format has no location header. Zero placeholders mean unknown, but
    // non-zero values are real lowest-precedence sources.
    let weather_lat = (has_location || weather.latitude != 0.0).then_some(weather.latitude);
    let weather_lon = (has_location || weather.longitude != 0.0).then_some(weather.longitude);
    let weather_elev = (has_location || weather.elevation_m != 0.0).then_some(weather.elevation_m);
    let weather_tz = match weather.timezone_source {
        WeatherTimezoneSource::Explicit => {
            (has_location || weather.timezone_offset_h != 0.0).then_some(weather.timezone_offset_h)
        }
        // A coordinate-derived offset only drives generated weather's own
        // solar clock, and a placeholder is not a declared value; site
        // resolution must derive provenance from its own coordinates instead
        // of labelling either as the weather file's.
        WeatherTimezoneSource::CoordinateDerived | WeatherTimezoneSource::Placeholder => None,
    };

    let mut diagnostics = Vec::new();
    let (latitude_deg, latitude_source) = resolve_coord(
        &LATITUDE_SPEC,
        over.latitude_deg,
        site.latitude_deg,
        weather_lat,
        &mut diagnostics,
    );
    let (longitude_deg, longitude_source) = resolve_coord(
        &LONGITUDE_SPEC,
        over.longitude_deg,
        site.longitude_deg,
        weather_lon,
        &mut diagnostics,
    );
    let (elevation_m, elevation_source) = resolve_coord(
        &ELEVATION_SPEC,
        over.elevation_m,
        site.elevation_m,
        weather_elev,
        &mut diagnostics,
    );

    let (utc_offset_h, utc_offset_source) = resolve_utc_offset(
        over.utc_offset_h,
        site.utc_offset_h,
        weather_tz,
        latitude_deg,
        longitude_deg,
        &mut diagnostics,
    );

    let resolved = SiteLocation {
        latitude_deg,
        longitude_deg,
        elevation_m,
        utc_offset_h,
        latitude_source,
        longitude_source,
        elevation_source,
        utc_offset_source,
    };
    diagnostics.push(SiteDiagnostic::Resolved(resolved));
    (resolved, diagnostics)
}

/// Resolve the UTC offset by precedence
/// override → HPXML → weather → coordinate timezone lookup → longitude.
fn resolve_utc_offset(
    over: Option<f64>,
    hpxml: Option<f64>,
    weather: Option<f64>,
    resolved_latitude_deg: f64,
    resolved_longitude_deg: f64,
    diagnostics: &mut Vec<SiteDiagnostic>,
) -> (f64, FieldSource) {
    let cands = candidates(over, hpxml, weather);
    record_disagreements(
        "UTC offset",
        "h",
        &cands,
        UTC_OFFSET_MISMATCH_THRESHOLD_H,
        diagnostics,
    );
    if let Some(selected) = select_by_precedence(&cands) {
        return selected;
    }

    // No explicit source. Look up the IANA timezone from coordinates and take
    // its standard-time offset — accurate civil time honouring political
    // boundaries. Fall back to a longitude estimate only if the lookup fails.
    if let Some((offset_h, tz_name)) =
        standard_offset_from_coords(resolved_latitude_deg, resolved_longitude_deg)
    {
        diagnostics.push(SiteDiagnostic::UtcOffsetFromTimezoneLookup {
            latitude_deg: resolved_latitude_deg,
            longitude_deg: resolved_longitude_deg,
            iana_timezone: tz_name,
            utc_offset_h: offset_h,
        });
        return (offset_h, FieldSource::TimezoneLookup);
    }

    let derived = (resolved_longitude_deg / DEGREES_PER_HOUR).round();
    diagnostics.push(SiteDiagnostic::UtcOffsetDerivedFromLongitude {
        longitude_deg: resolved_longitude_deg,
        derived_utc_offset_h: derived,
    });
    (derived, FieldSource::DerivedFromLongitude)
}

/// Emit the tracing events a resolution's diagnostics describe, in order.
///
/// [`resolve_site_location`] emits through this, and a parallel pre-pass
/// collects its workers' diagnostics and calls this serially on one thread,
/// so the emitted events and their order are identical to a serial
/// resolution's.
pub fn emit_site_diagnostics(diagnostics: &[SiteDiagnostic]) {
    for diagnostic in diagnostics {
        match diagnostic {
            SiteDiagnostic::Disagreement {
                field,
                unit,
                source_a,
                value_a,
                source_b,
                value_b,
                threshold,
            } => {
                let field = *field;
                let unit = *unit;
                tracing::warn!(
                    field,
                    %unit,
                    source_a = source_a.label(),
                    value_a = value_a,
                    source_b = source_b.label(),
                    value_b = value_b,
                    threshold,
                    "site {field}: {} ({value_a} {unit}) and {} ({value_b} {unit}) disagree by more \
                     than {threshold} {unit}; using highest-precedence source",
                    source_a.label(),
                    source_b.label(),
                );
            }
            SiteDiagnostic::UtcOffsetFromTimezoneLookup {
                latitude_deg,
                longitude_deg,
                iana_timezone,
                utc_offset_h,
            } => {
                tracing::info!(
                    latitude_deg = latitude_deg,
                    longitude_deg = longitude_deg,
                    iana_timezone = %iana_timezone,
                    utc_offset_h = utc_offset_h,
                    "site UTC offset: no source provided an offset; looked up {utc_offset_h:+}h \
                     (standard time, {iana_timezone}) from coordinates. Daylight saving is \
                     applied separately by the run's resolved DST rule.",
                );
            }
            SiteDiagnostic::UtcOffsetDerivedFromLongitude {
                longitude_deg,
                derived_utc_offset_h,
            } => {
                tracing::warn!(
                    longitude_deg = longitude_deg,
                    derived_utc_offset_h = derived_utc_offset_h,
                    "site UTC offset: no source provided an offset and coordinate-based timezone \
                     lookup yielded no usable zone (the coordinates may be non-finite or out of \
                     range, or the zone may be missing from the pinned chrono-tz); derived \
                     {derived_utc_offset_h:+}h from longitude {longitude_deg}° (round(lon/15)). \
                     This ignores political and DST boundaries; pass an explicit UTC offset or an \
                     HPXML Site/TimeZone/UTCOffset for civil-time accuracy.",
                );
            }
            SiteDiagnostic::Resolved(loc) => {
                tracing::info!(
                    latitude_deg = loc.latitude_deg,
                    latitude_source = loc.latitude_source.label(),
                    longitude_deg = loc.longitude_deg,
                    longitude_source = loc.longitude_source.label(),
                    elevation_m = loc.elevation_m,
                    elevation_source = loc.elevation_source.label(),
                    utc_offset_h = loc.utc_offset_h,
                    utc_offset_source = loc.utc_offset_source.label(),
                    "resolved site location: lat={:.4}° ({}), lon={:.4}° ({}), elev={:.0}m ({}), \
                     UTC{:+}h ({})",
                    loc.latitude_deg,
                    loc.latitude_source.label(),
                    loc.longitude_deg,
                    loc.longitude_source.label(),
                    loc.elevation_m,
                    loc.elevation_source.label(),
                    loc.utc_offset_h,
                    loc.utc_offset_source.label(),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site(lat: Option<f64>, lon: Option<f64>, elev: Option<f64>, tz: Option<f64>) -> Site {
        Site {
            elevation_m: elev,
            site_type: None,
            shielding_of_home: None,
            latitude_deg: lat,
            longitude_deg: lon,
            utc_offset_h: tz,
            dst_observed: None,
            dst_window: None,
        }
    }

    /// Weather metadata with embedded location (EPW/PSM3/TMY3-style).
    fn weather_embedded(lat: f64, lon: f64, elev: f64, tz: f64) -> WeatherMeta {
        WeatherMeta {
            location: "test".to_string(),
            latitude: lat,
            longitude: lon,
            timezone_offset_h: tz,
            elevation_m: elev,
            wf_allows_leap_years: true,
            source_step_secs: 3600,
            record_label: crate::weather::RecordLabel::IntervalStart,
            stamp_convention: crate::weather::StampConvention::Standard,
            data_period: crate::weather::DataPeriod::complete_year(),
            has_embedded_location: true,
            station_wmo: None,
            dst_dates: WeatherDstDates::Absent,
            pressure_source: PressureSource::Explicit,
            timezone_source: crate::WeatherTimezoneSource::Explicit,
        }
    }

    /// Weather metadata without embedded location (ResStock-CSV-style): the
    /// `0.0` placeholders must be treated as absent by the resolver.
    fn weather_no_location() -> WeatherMeta {
        WeatherMeta {
            has_embedded_location: false,
            timezone_source: WeatherTimezoneSource::Placeholder,
            ..weather_embedded(0.0, 0.0, 0.0, 0.0)
        }
    }

    /// HPXML coordinates win over the weather file's embedded station coords.
    #[test]
    fn hpxml_coords_win_over_weather() {
        let s = site(Some(33.5), Some(-86.5), Some(100.0), None);
        let w = weather_embedded(39.7, -105.0, 1609.0, -7.0);
        let loc = resolve_site_location(&s, &w, &SiteLocationOverride::default());
        assert_eq!(loc.latitude_deg, 33.5);
        assert_eq!(loc.longitude_deg, -86.5);
        assert_eq!(loc.latitude_source, FieldSource::Hpxml);
        assert_eq!(loc.longitude_source, FieldSource::Hpxml);
    }

    /// When HPXML lacks coordinates, the weather file fills them in.
    #[test]
    fn weather_fills_missing_hpxml_coords() {
        let s = site(None, None, None, None);
        let w = weather_embedded(39.7, -105.0, 1609.0, -7.0);
        let loc = resolve_site_location(&s, &w, &SiteLocationOverride::default());
        assert_eq!(loc.latitude_deg, 39.7);
        assert_eq!(loc.longitude_deg, -105.0);
        assert_eq!(loc.latitude_source, FieldSource::WeatherFile);
        assert_eq!(loc.utc_offset_h, -7.0);
        assert_eq!(loc.utc_offset_source, FieldSource::WeatherFile);
    }

    /// HPXML UTCOffset wins over a weather-file timezone.
    #[test]
    fn hpxml_utc_offset_wins() {
        let s = site(Some(33.5), Some(-86.5), None, Some(-6.0));
        let w = weather_embedded(33.5, -86.5, 0.0, -5.0);
        let loc = resolve_site_location(&s, &w, &SiteLocationOverride::default());
        assert_eq!(loc.utc_offset_h, -6.0);
        assert_eq!(loc.utc_offset_source, FieldSource::Hpxml);
    }

    /// ResStock CSV: no embedded weather coords, no HPXML timezone — lat/lon
    /// from HPXML, UTC offset resolved by coordinate timezone lookup. This is
    /// the exact scenario behind the PV underproduction bug (Alabama → CST,
    /// -6h), which previously silently defaulted to UTC.
    #[test]
    fn resstock_csv_resolves_offset_from_coordinates() {
        let s = site(Some(33.5), Some(-86.5), Some(100.0), None);
        // ResStock weather is parsed with 0.0 placeholders.
        let w = weather_no_location();
        let loc = resolve_site_location(&s, &w, &SiteLocationOverride::default());
        assert_eq!(loc.latitude_deg, 33.5);
        assert_eq!(loc.longitude_deg, -86.5);
        assert_eq!(loc.latitude_source, FieldSource::Hpxml);
        // Alabama (33.5, -86.5) → America/Chicago → CST = UTC-6 (standard time).
        assert_eq!(loc.utc_offset_h, -6.0);
        assert_eq!(loc.utc_offset_source, FieldSource::TimezoneLookup);
    }

    /// A direct ResStock parse with a caller-supplied non-zero timezone keeps
    /// it as an explicit lowest-precedence source even though the format has
    /// no embedded location header.
    #[test]
    fn explicit_nonzero_weather_timezone_without_embedded_location_is_honoured() {
        let s = site(None, None, None, None);
        let mut w = weather_no_location();
        w.latitude = 39.7;
        w.longitude = -105.0;
        w.elevation_m = 1600.0;
        w.timezone_offset_h = -7.0;
        w.timezone_source = WeatherTimezoneSource::Explicit;
        let loc = resolve_site_location(&s, &w, &SiteLocationOverride::default());
        assert_eq!(loc.utc_offset_h, -7.0);
        assert_eq!(loc.utc_offset_source, FieldSource::WeatherFile);
    }

    /// A coordinate-derived weather timezone only drives generated weather's
    /// own solar clock; the resolver ignores it and derives the offset (with
    /// its own provenance) from the site coordinates instead of producing a
    /// spurious weather-file disagreement.
    #[test]
    fn coordinate_derived_weather_timezone_falls_through_to_lookup() {
        let s = site(Some(33.5), Some(-86.5), Some(100.0), None);
        let mut w = weather_embedded(33.5, -86.5, 100.0, -6.0);
        w.timezone_source = WeatherTimezoneSource::CoordinateDerived;
        let (loc, diagnostics) =
            resolve_site_location_with_diagnostics(&s, &w, &SiteLocationOverride::default());
        assert_eq!(loc.utc_offset_h, -6.0);
        assert_eq!(loc.utc_offset_source, FieldSource::TimezoneLookup);
        assert!(
            !diagnostics
                .iter()
                .any(|event| matches!(event, SiteDiagnostic::Disagreement { .. })),
            "a coordinate-derived synthetic timezone must not disagree with the site: {diagnostics:?}"
        );
    }

    /// A caller override wins over both HPXML and the weather file.
    #[test]
    fn caller_override_wins() {
        let s = site(Some(33.5), Some(-86.5), Some(100.0), Some(-6.0));
        let w = weather_embedded(33.5, -86.5, 100.0, -6.0);
        let over = SiteLocationOverride {
            latitude_deg: Some(40.0),
            longitude_deg: Some(-74.0),
            elevation_m: Some(10.0),
            utc_offset_h: Some(-5.0),
        };
        let loc = resolve_site_location(&s, &w, &over);
        assert_eq!(loc.latitude_deg, 40.0);
        assert_eq!(loc.longitude_deg, -74.0);
        assert_eq!(loc.elevation_m, 10.0);
        assert_eq!(loc.utc_offset_h, -5.0);
        assert_eq!(loc.latitude_source, FieldSource::CallerOverride);
        assert_eq!(loc.utc_offset_source, FieldSource::CallerOverride);
    }

    /// A partial override only replaces the fields it specifies.
    #[test]
    fn partial_override_leaves_other_fields() {
        let s = site(Some(33.5), Some(-86.5), Some(100.0), Some(-6.0));
        let w = weather_embedded(33.5, -86.5, 100.0, -6.0);
        let over = SiteLocationOverride {
            utc_offset_h: Some(-5.0),
            ..SiteLocationOverride::default()
        };
        let loc = resolve_site_location(&s, &w, &over);
        assert_eq!(loc.latitude_deg, 33.5);
        assert_eq!(loc.latitude_source, FieldSource::Hpxml);
        assert_eq!(loc.utc_offset_h, -5.0);
        assert_eq!(loc.utc_offset_source, FieldSource::CallerOverride);
    }

    /// Genuine equator/prime-meridian site: weather file declares 0/0 and the
    /// caller marks it as having real coords, so 0.0 is honoured.
    #[test]
    fn genuine_zero_coords_honoured() {
        let s = site(None, None, None, Some(0.0));
        let w = weather_embedded(0.0, 0.0, 0.0, 0.0);
        let loc = resolve_site_location(&s, &w, &SiteLocationOverride::default());
        assert_eq!(loc.longitude_deg, 0.0);
        assert_eq!(loc.utc_offset_h, 0.0);
        assert_eq!(loc.utc_offset_source, FieldSource::Hpxml);
    }

    /// Coordinate-based timezone lookup yields the correct civil standard-time
    /// offset (New York → America/New_York → EST = UTC-5).
    #[test]
    fn coordinate_lookup_resolves_civil_offset() {
        let s = site(Some(40.71), Some(-74.0), None, None);
        let w = weather_no_location();
        let loc = resolve_site_location(&s, &w, &SiteLocationOverride::default());
        assert_eq!(loc.utc_offset_h, -5.0);
        assert_eq!(loc.utc_offset_source, FieldSource::TimezoneLookup);
    }

    /// Southern-hemisphere lookup uses July (winter) for standard time:
    /// Sydney → Australia/Sydney → AEST = UTC+10 (not AEDT +11).
    #[test]
    fn southern_hemisphere_uses_winter_standard_time() {
        let s = site(Some(-33.87), Some(151.21), None, None);
        let w = weather_no_location();
        let loc = resolve_site_location(&s, &w, &SiteLocationOverride::default());
        assert_eq!(loc.utc_offset_h, 10.0);
        assert_eq!(loc.utc_offset_source, FieldSource::TimezoneLookup);
    }

    /// Open-ocean coordinates still resolve the sensible offset. The dataset
    /// covers the ocean with `Etc/GMT` meridian zones, so the lookup supplies
    /// the offset here; the longitude fallback would derive the same -10h.
    #[test]
    fn open_ocean_resolves_the_sensible_offset() {
        // Mid-Pacific, far from any landmass.
        let s = site(Some(0.0), Some(-150.0), None, None);
        let w = weather_no_location();
        let loc = resolve_site_location(&s, &w, &SiteLocationOverride::default());
        // Either source is acceptable; the offset must be the sensible -10h
        // for longitude -150°, which both the `Etc/GMT+10` meridian zone and
        // the longitude estimate produce.
        assert_eq!(loc.utc_offset_h, -10.0);
        assert!(matches!(
            loc.utc_offset_source,
            FieldSource::TimezoneLookup | FieldSource::DerivedFromLongitude
        ));
    }

    /// The public input schema advertises the same inclusive physical
    /// elevation bounds that the override validator enforces.
    #[test]
    fn site_location_schema_publishes_elevation_bounds() {
        let fields = <SiteLocationOverride as hares_types::DescribeFields>::fields();
        let elevation = fields
            .iter()
            .find(|field| field.name == "elevation_m")
            .expect("the schema describes elevation_m");
        let bounds = elevation.bounds.expect("elevation_m publishes bounds");
        assert_eq!(bounds.min, Some(-500.0));
        assert_eq!(bounds.max, Some(9000.0));
        assert!(!bounds.min_exclusive);
        assert!(!bounds.max_exclusive);
    }

    #[test]
    fn override_is_empty_detects_no_fields() {
        assert!(SiteLocationOverride::default().is_empty());
        assert!(
            !SiteLocationOverride {
                latitude_deg: Some(1.0),
                ..SiteLocationOverride::default()
            }
            .is_empty()
        );
    }

    /// The typed resolver returns the same location and the diagnostics a
    /// serial resolution emits, and writes no tracing event itself: a
    /// parallel pre-pass resolves on worker threads through this, so no
    /// worker writes a tracing event.
    #[test]
    fn typed_resolution_writes_no_tracing_and_orders_its_diagnostics() {
        let s = site(Some(33.5), Some(-86.5), Some(100.0), Some(-6.0));
        let w = weather_embedded(40.0, -105.0, 1609.0, -7.0);
        let mut resolved = None;
        let mut diagnostics = Vec::new();
        let logs = crate::hpxml::test_support::captured_debug(|| {
            let (location, events) =
                resolve_site_location_with_diagnostics(&s, &w, &SiteLocationOverride::default());
            resolved = Some(location);
            diagnostics = events;
        });
        assert!(
            logs.is_empty(),
            "the typed resolver writes no tracing event, got: {logs}"
        );
        let location = resolved.expect("the resolution returns a location");
        assert_eq!(location.latitude_deg, 33.5);
        assert_eq!(location.utc_offset_h, -6.0);
        assert_eq!(
            diagnostics,
            vec![
                SiteDiagnostic::Disagreement {
                    field: "latitude",
                    unit: "°",
                    source_a: FieldSource::Hpxml,
                    value_a: 33.5,
                    source_b: FieldSource::WeatherFile,
                    value_b: 40.0,
                    threshold: COORD_MISMATCH_THRESHOLD_DEG,
                },
                SiteDiagnostic::Disagreement {
                    field: "longitude",
                    unit: "°",
                    source_a: FieldSource::Hpxml,
                    value_a: -86.5,
                    source_b: FieldSource::WeatherFile,
                    value_b: -105.0,
                    threshold: COORD_MISMATCH_THRESHOLD_DEG,
                },
                SiteDiagnostic::Disagreement {
                    field: "elevation",
                    unit: "m",
                    source_a: FieldSource::Hpxml,
                    value_a: 100.0,
                    source_b: FieldSource::WeatherFile,
                    value_b: 1609.0,
                    threshold: 500.0,
                },
                SiteDiagnostic::Disagreement {
                    field: "UTC offset",
                    unit: "h",
                    source_a: FieldSource::Hpxml,
                    value_a: -6.0,
                    source_b: FieldSource::WeatherFile,
                    value_b: -7.0,
                    threshold: UTC_OFFSET_MISMATCH_THRESHOLD_H,
                },
                SiteDiagnostic::Resolved(location),
            ]
        );
    }

    /// The public resolver still emits its diagnostics through the same typed
    /// events: the disagreement warning and the announce line reach the
    /// subscriber.
    #[test]
    fn public_resolver_emits_the_typed_diagnostics() {
        let s = site(Some(33.5), Some(-86.5), Some(100.0), Some(-6.0));
        let w = weather_embedded(40.0, -105.0, 1609.0, -7.0);
        let logs = crate::hpxml::test_support::captured_debug(|| {
            let _ = resolve_site_location(&s, &w, &SiteLocationOverride::default());
        });
        assert!(
            logs.contains("disagree by more than"),
            "the disagreement warning reaches the subscriber, got: {logs}"
        );
        assert!(
            logs.contains("resolved site location"),
            "the announce line reaches the subscriber, got: {logs}"
        );
    }
}
