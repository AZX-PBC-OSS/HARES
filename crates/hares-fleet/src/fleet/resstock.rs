//! ResStock discovery: metadata filters, weather-file resolution and the
//! IECC state-zone table.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, FixedOffset};
use hares_input::{PhysicsProfile, ResStockBuilding, ResStockVersion, SimulationConfig};

/// The ResStock home's sim config: the constructor's one-minute step and
/// duration, the start and weather-year rule the fleet resolved from
/// the home's weather file and site (`from_resstock`), never a hardcoded
/// year or offset, the fleet's master seed (the caller's, or the
/// documented default of 0), and the fleet's resolved physics profile.
pub(super) fn resstock_sim_config(
    duration: chrono::Duration,
    start_time: DateTime<FixedOffset>,
    weather_year: hares_input::WeatherYear,
    master_seed: u64,
    physics_profile: PhysicsProfile,
) -> SimulationConfig {
    SimulationConfig {
        metrics_min_hvac_runtime_fraction: hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
        metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        daylight_saving: hares_input::DaylightSavingMode::default(),
        grid: Default::default(),
        max_memory_rows: None,
        scenario_seed: None,
        schedule_diversity: Default::default(),
        start_time,
        duration,
        time_res: Duration::minutes(1),
        reports: Vec::new(),
        diagnostics: false,
        metrics: false,
        output_chunk_size: 10_000,
        setpoint_deadband_c: None,
        master_seed,
        civil_timezone: None,
        site_location: hares_input::SiteLocationOverride::default(),
        max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
        health_policy: hares_input::HealthPolicy::default(),
        first_hour_interpolation: hares_input::FirstHour::default(),
        weather_year,
        warmup: hares_input::Warmup::default(),
        strict_envelope_lut: false,
        physics_profile,
    }
}

/// The weather-year rule the release declares (B-1c's `WeatherYear`):
/// 2025.1 ships actual-meteorological-year (AMY 2018) CSV files and
/// declares `Actual`; 2024.x ships typical (TMY3) EPW files and declares
/// `Typical`.
pub(super) fn resstock_weather_year(version: ResStockVersion) -> hares_input::WeatherYear {
    match version {
        ResStockVersion::V2024_1 | ResStockVersion::V2024_2 => hares_input::WeatherYear::Typical,
        ResStockVersion::V2025_1 => hares_input::WeatherYear::Actual,
    }
}

pub(super) fn matches_filter(
    characteristics: &HashMap<String, String>,
    filter: Option<&HashMap<String, String>>,
) -> bool {
    filter.is_none_or(|criteria| {
        criteria.iter().all(|(key, expected)| {
            characteristics
                .get(key)
                .is_some_and(|actual| actual == expected)
        })
    })
}

/// Returns the weather filename for a building given its FIPS code and ResStock version.
///
/// Convention derived from the ResStock dataset and the Python `_fetch_weather` reference:
/// - 2024.x (TMY3): `{fips}.epw` — the Python `_VersionConfig` defaults to
///   `WeatherFormat.EPW` for TMY3 releases, producing EPW files via `get_epw_for_fips`.
/// - 2025.1 (AMY 2018): `{fips}_2018.csv` — the Python `_VersionConfig` explicitly sets
///   `weather_format=WeatherFormat.CSV` for this release.
pub(super) fn weather_filename_for_building(fips: &str, version: ResStockVersion) -> String {
    match version {
        ResStockVersion::V2024_1 | ResStockVersion::V2024_2 => format!("{fips}.epw"),
        ResStockVersion::V2025_1 => format!("{fips}_2018.csv"),
    }
}

/// Resolve the weather file path for a ResStock building using its FIPS code.
///
/// Constructs a path of the form `weather_dir/FILENAME` where FILENAME is
/// version-dependent (e.g. `G0800130.epw` for 2024.x, `G0800130_2018.csv`
/// for 2025.1).
///
/// Returns `None` if the building has no FIPS code.
pub(super) fn resolve_weather_path_for_building(
    building: &ResStockBuilding,
    weather_dir: &Path,
    version: ResStockVersion,
) -> Option<PathBuf> {
    let fips = building.weather_fips.as_ref()?;
    tracing::debug!(
        bldg_id = building.bldg_id,
        fips = fips.as_str(),
        "extracted FIPS code from weather station"
    );
    let filename = weather_filename_for_building(fips, version);
    Some(weather_dir.join(filename))
}

/// Check whether a path points to a readable weather file (not a ZIP).
pub(super) fn path_is_readable_weather_file(path: &Path) -> bool {
    let Some(ext) = path.extension() else {
        return false;
    };
    if ext.eq_ignore_ascii_case("zip") {
        return false;
    }
    path.exists() && !path.is_dir()
}

/// IECC climate zone number ranges valid for each US state.
///
/// Source: IECC 2021 climate zone map (ASHRAE 169-2021 Table B-1).
/// Used for coarse cross-zone validation between building HPXML and weather EPW.
pub(super) fn iecc_state_zones(state: &str) -> &[u8] {
    match state {
        "AL" => &[2, 3],
        "AK" => &[7, 8],
        "AZ" => &[2, 3, 4, 5],
        "AR" => &[3, 4],
        "CA" => &[2, 3, 4, 5, 6],
        "CO" => &[4, 5, 6, 7],
        "CT" => &[5],
        "DE" => &[4],
        "FL" => &[1, 2],
        "GA" => &[2, 3, 4],
        "HI" => &[1],
        "ID" => &[5, 6],
        "IL" => &[4, 5],
        "IN" => &[4, 5],
        "IA" => &[5, 6],
        "KS" => &[3, 4, 5],
        "KY" => &[4],
        "LA" => &[2, 3],
        "ME" => &[6, 7],
        "MD" => &[4],
        "MA" => &[5],
        "MI" => &[5, 6, 7],
        "MN" => &[6, 7],
        "MS" => &[2, 3],
        "MO" => &[4, 5],
        "MT" => &[6, 7],
        "NE" => &[5, 6],
        "NV" => &[3, 4, 5],
        "NH" => &[5, 6],
        "NJ" => &[4, 5],
        "NM" => &[3, 4, 5],
        "NY" => &[4, 5, 6],
        "NC" => &[3, 4, 5],
        "ND" => &[6, 7],
        "OH" => &[4, 5],
        "OK" => &[3, 4],
        "OR" => &[4, 5],
        "PA" => &[4, 5],
        "RI" => &[5],
        "SC" => &[2, 3],
        "SD" => &[5, 6],
        "TN" => &[3, 4],
        "TX" => &[1, 2, 3, 4],
        "UT" => &[5, 6, 7],
        "VT" => &[5, 6],
        "VA" => &[3, 4, 5],
        "WA" => &[4, 5, 6],
        "WV" => &[4, 5],
        "WI" => &[6, 7],
        "WY" => &[6, 7],
        "DC" => &[4],
        "PR" => &[1],
        _ => &[],
    }
}

/// Outcome of a climate-zone-to-weather-file validation check.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ZoneMatchStatus {
    /// Building zone matches weather file location.
    Match {
        building_zone: String,
        weather_state: String,
    },
    /// Building zone does not match weather file location.
    Mismatch {
        building_zone: String,
        weather_state: String,
    },
    /// Validation was skipped (missing zone, missing state, unknown state,
    /// or non-EPW weather file).
    Skipped,
}

/// Validate that a building's IECC climate zone is compatible with the weather file's location.
///
/// Extracts the building's IECC zone from HPXML and the weather file's state from
/// the EPW LOCATION header. Returns a ``ZoneMatchStatus`` indicating the outcome,
/// and logs an `ERROR` via `tracing` when the zone is not valid for the weather
/// file's state.
pub(super) fn validate_fleet_building_zone(
    hpxml_path: &Path,
    weather_path: &Path,
    bldg_id: i64,
) -> ZoneMatchStatus {
    // One IECC resolution path for the dwelling and the fleet: the HPXML's
    // declared zone, else the weather station's zone (the OS-HPXML default
    // the dwelling build derives in `apply_climate_zone_default`).
    let station_wmo = hares_input::parse_epw_station_wmo(weather_path);
    let declared_zone = hares_input::parse_iecc_climate_zone(hpxml_path);
    let building_zone = hares_input::hpxml::climate_zone::resolve_iecc_climate_zone(
        declared_zone.as_deref(),
        station_wmo.as_deref(),
    );
    let Some(building_zone) = building_zone else {
        return ZoneMatchStatus::Skipped;
    };

    let Some(epw_state) = hares_input::parse_epw_location_state(weather_path) else {
        return ZoneMatchStatus::Skipped;
    };

    let valid_zones = iecc_state_zones(&epw_state);
    if valid_zones.is_empty() {
        return ZoneMatchStatus::Skipped;
    }

    let Some(zone_number) = building_zone.chars().next().and_then(|c| c.to_digit(10)) else {
        return ZoneMatchStatus::Skipped;
    };
    let zone_number = zone_number as u8;

    tracing::debug!(
        bldg_id = bldg_id,
        building_zone = %building_zone,
        "extracted IECC climate zone from building HPXML"
    );

    if valid_zones.contains(&zone_number) {
        #[cfg(feature = "observe")]
        {
            tracing::debug!(
                target: "observe",
                building_id = bldg_id,
                expected_zone = %building_zone,
                actual_zone = %epw_state,
                match_status = "match",
                "climate zone validated"
            );
        }
        return ZoneMatchStatus::Match {
            building_zone,
            weather_state: epw_state,
        };
    }

    tracing::error!(
        bldg_id = bldg_id,
        building_zone = %building_zone,
        weather_state = %epw_state,
        valid_state_zones = ?valid_zones,
        "building IECC climate zone does not match weather file location; \
         cross-zone pairings produce physically invalid results"
    );

    #[cfg(feature = "observe")]
    {
        tracing::debug!(
            target: "observe",
            building_id = bldg_id,
            expected_zone = %building_zone,
            actual_zone = %epw_state,
            match_status = "mismatch",
            "climate zone mismatch detected"
        );
    }

    ZoneMatchStatus::Mismatch {
        building_zone,
        weather_state: epw_state,
    }
}
