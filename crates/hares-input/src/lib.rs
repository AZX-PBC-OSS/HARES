//! Input layer: HPXML parsing, weather data, schedules, defaults, and the
//! simulation configuration. The reading face of the split I/O layer; the
//! writing face lives in `hares-output`.

pub mod cache;
pub mod config;
pub mod defaults;
pub mod draw_profile;
pub mod dx_stage_table;
pub mod envelope_lut;
pub mod envelope_scales;
pub mod epw;
pub mod external_weather;
pub mod forcing;
pub mod hpxml;
pub mod hpxml_schedule;
pub mod hvac_rating;
pub mod input;
pub mod input_schema;
pub mod inputs;
pub(crate) mod memory;
pub mod natural_ventilation;
pub mod parse_counts;
pub mod psm3;
pub mod pv_sizing;
pub mod resstock;
pub mod resstock_csv;
pub mod sample_weight;
pub mod schedule;
pub mod schedule_diversity;
pub mod schedule_resolve;
pub mod setpoint_source;
pub mod site_location;
pub mod tmy3;
pub mod unavailable_periods;
pub mod weather;
pub mod wsf;
pub mod zone_manifest;

pub use config::{
    ConfigError, DEFAULT_LOADS_TOLERANCE, DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
    DEFAULT_MAX_WARMUP_DAYS, DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
    DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION, DEFAULT_MIN_WARMUP_DAYS, DEFAULT_OUTPUT_CHUNK_SIZE,
    DEFAULT_TEMPERATURE_TOLERANCE_C, DEFAULT_TIME_RES_SECS, DaylightSavingMode, Destination,
    Frequency, GridServiceConfig, HealthPolicy, KeyScope, MAX_VERBOSITY, PhysicsProfile,
    REMOVED_KEYS, RemovedKey, ReportSpec, ScheduleDiversity, Selection, SimulationConfig, Warmup,
    WarmupConfig, check_removed_toml_keys, removed_key, removed_key_message,
};
pub use defaults::{
    BiquadraticCoefficients, DefaultsCategory, DefaultsError, DefaultsStore, EquipmentDefaults,
    HvacCurveSet, HvacCurveVariant, PvPanelDefaults, ZipLoad, ZipOverride,
};
pub use draw_profile::{
    DistributionSystem, FixtureEfficiency, ansi_resnet_daily_hot_water_l,
    combined_daily_hot_water_l, distribution_daily_hot_water_l, fixture_daily_hot_water_l,
    normalize_draw_profile,
};
pub use dx_stage_table::{
    HvacStageTable, declares_autosize, multi_head_stage_table_from_effective_config,
    multi_head_stage_table_from_spec,
};
pub use envelope_lut::{
    EnvelopeLookup, EnvelopeLookupError, EnvelopeLookupFilters, EnvelopeLookupResult,
    EnvelopeLutError, EnvelopeLutProvenance, FilterOutcome, LutFilterColumn, LutFilterPolicy,
    LutRowRef, PrecomputedLayer, RowSelection, resolve_boundary_name,
};
pub use envelope_scales::{ENVELOPE_OVERRIDE_KEY, EnvelopeScales, SoilCapacityMode};
pub use epw::{
    DesignConditions, SkyTempModel, berdahl_martin_sky_emissivity, clark_allen_sky_emissivity,
    compute_sky_temp_c, monthly_day_counts, parse_epw, parse_epw_location_state,
    parse_epw_station_wmo, sky_temp_from_emissivity,
};
pub use external_weather::{
    AnnualClimateSummary, ExternalWeatherConfig, ResolvedWeatherTick, WeatherTick,
};
/// The residential electrical service domain types, re-exported for the
/// config's consumers so a service resolved from `GridServiceConfig` can be
/// named through this crate's own surface.
pub use hares_types::electrical_service::{
    AmpacityStandard, BusbarRule, ElectricalService, ElectricalStandard, ServicePhase,
};
pub use hvac_rating::{
    COMBUSTION_EXTRAPOLATED_EFF_MAX, COMBUSTION_EXTRAPOLATED_EFF_MIN, CanonicalRating,
    DX_EXTRAPOLATED_COP_MAX, DX_EXTRAPOLATED_COP_MIN, HVAC_MULTISPEED_EXACT_TOL,
    HvacMultispeedParameters, HvacRating, HvacRatingKind, MultispeedMatch, MultispeedQuery,
    MultispeedResolveError, RatingConversion, RatingMatch, ResolvedMultispeed, SpeedMatch,
    canonicalize_cspf_ductless_vsd, canonicalize_rating,
};
pub use natural_ventilation::{
    NATURAL_VENTILATION_OVERRIDE_KEY, NaturalVentilationControlConfig, NaturalVentilationMode,
    NaturalVentilationOverride,
};
// Re-export canonical physical constants from hares-physics (preserving public API names).
pub use forcing::{
    FORCING_COMPUTATIONS, FORCING_EAGER_LIMIT_BYTES, FORCING_TABLES_LIVE, ForcingBlockCache,
    ForcingGridSpec, ForcingKey, ForcingRow, ForcingTable, LazyForcingBlocks, build_forcing_table,
    estimated_forcing_table_bytes,
};
pub use hares_physics::constants::CELSIUS_TO_KELVIN as KELVIN_OFFSET_C;
pub use hares_physics::constants::STEFAN_BOLTZMANN;
pub use hpxml::building::check_foundation_zone_invariant;
pub use hpxml::resolve_hvac::resolve_dx_spec_with_defaults;
pub use hpxml::{
    Building, EquipmentSpec, HpxmlDataPatches, ValidationReport, parse_hpxml,
    parse_iecc_climate_zone, resolve_equipment,
};
pub use input::{InputRecord, InputRecordSource, InputRecords, defaults_files_digest};
pub use inputs::{
    DefaultsSource, InputSource, ParsedDefaults, ParsedHpxml, ParsedInputs, ParsedInputsCache,
    ParsedInputsCacheCursor, ParsedInputsDelta, ParsedSchedule, ParsedWeather, ScheduleGeneration,
    SiteMetaCache, WeatherInput, read_site_input, read_weather_meta_input,
};
pub use psm3::parse_psm3;
pub use resstock::{
    ColumnMapper, ResStockBuilding, ResStockError, ResStockVersion, WeatherStationError,
    parse_resstock_metadata, parse_weather_station_fips,
};
pub use resstock_csv::parse_resstock_csv;
pub use sample_weight::{SampleWeightClass, classify_sample_weight};
pub use schedule::resolve_occupancy_column;
pub use schedule::{
    ColumnAggregation, DetachedScheduleColumn, ScheduleColumn, ScheduleColumnLease,
    ScheduleColumnLeaseGuard, ScheduleColumnLifecycle, ScheduleTimeSeries, ScheduleTimestampOrigin,
    ScheduleTimestamps, parse_schedule_csv,
};
pub use schedule_resolve::check_hvac_setpoint_invariants;
pub use schedule_resolve::parse_default_profiles_str;
pub use schedule_resolve::{
    DefaultProfiles, DefaultScheduleProfile, load_default_profiles,
    reconcile_live_water_heater_schedule_infos, reconcile_live_water_heater_schedules,
    remap_schedule_column_indices, water_heater_schedule_info,
};
pub use schedule_resolve::{
    LiveScheduleInjectionContext, ScheduleInjectionContext, inject_schedule_into_live_spec,
    inject_schedule_into_specs, inject_schedule_into_specs_with_pre_period,
    is_water_heater_equipment, referenced_schedule_column_indices,
};
pub use setpoint_source::SetpointSource;
pub use site_location::{
    ELEVATION_MAX_M, ELEVATION_MIN_M, FieldSource, LATITUDE_MAX_DEG, LATITUDE_MIN_DEG,
    LONGITUDE_MAX_DEG, LONGITUDE_MIN_DEG, SiteDiagnostic, SiteLocation, SiteLocationOverride,
    UTC_OFFSET_MAX_H, UTC_OFFSET_MIN_H, emit_site_diagnostics, is_valid_elevation_m,
    is_valid_latitude_deg, is_valid_longitude_deg, is_valid_utc_offset_h, resolve_site_location,
    resolve_site_location_with_diagnostics,
};
pub use tmy3::parse_tmy3;
pub use unavailable_periods::{
    NaturalVentilation, UnavailableKind, UnavailablePeriod, apply_unavailable_periods,
    check_schedule_flag_columns, row_zeroed_by, rows_zeroed_by_kind, unavailable_period_flags,
};
pub use weather::{
    DataPeriod, FirstHour, LazyHourlyWeather, PressureSource, RecordLabel, RecordLayout,
    RecordStamp, ResampledWeather, StampConvention, WEATHER_EAGER_LIMIT_BYTES, WeatherAddressing,
    WeatherBlockCache, WeatherDstDates, WeatherField, WeatherMeta, WeatherRow, WeatherTimeSeries,
    WeatherTimezoneSource, WeatherYear, ceiling_fan_months_from_monthly_dry_bulb,
    mains_climate_from_dry_bulb,
};
pub use weather::{
    WeatherFormat, detect_weather_format, parse_weather, parse_weather_with_elevation,
    parse_weather_with_location, read_weather_meta,
};
pub use zone_manifest::{
    CONDITIONED_AREA_TOLERANCE,
    DEFAULT_DOORWAY_DISCHARGE_COEFF as MANIFEST_DOORWAY_DISCHARGE_COEFF, ManifestDoorway,
    ManifestHvacBinding, ManifestMaterialLayer, ManifestMiniSplitAxis, ManifestMiniSplitHead,
    ManifestMiniSplitOutdoor, ManifestMiniSplitSystem, ManifestOccupancy, ManifestPartition,
    ManifestZone, ManifestZoneLoad, ManifestZoneSetpoints, OCCUPANCY_SHARE_TOLERANCE,
    ZONE_MANIFEST_SCHEMA_VERSION, ZoneManifest, apply_manifest_mini_split_systems,
    apply_zone_manifest, parse_zone_manifest, parse_zone_manifest_str,
};
