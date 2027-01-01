//! Synthetic (BESTEST-style) dwelling construction from TOML config.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use hares_envelope::ScheduledVentilationCombination;
use hares_input::{
    Building, ColumnAggregation, PressureSource, ScheduleColumn, ScheduleTimeSeries,
    ScheduleTimestampOrigin, SimulationConfig, SiteLocation, SiteLocationOverride, WeatherDstDates,
    WeatherMeta, WeatherTimeSeries, WeatherTimezoneSource,
};
use hares_physics::check_specific_heat_plausible;
use hares_physics::film_coefficients::SurfaceRoughness;
use hares_physics::solar::{SolarSiteGeometry, solar_position_precomputed};
use hares_types::HaresError;
use serde::Deserialize;
use serde_json::Value;

use super::Result;
use super::conversions::duration_to_u32_secs;

/// Legacy Denver fallback for generated synthetic weather when no
/// `[simulation.site_location]` coordinate is declared.
const SYNTHETIC_SITE_LATITUDE_DEG: f64 = 39.76;
const SYNTHETIC_SITE_LONGITUDE_DEG: f64 = -104.86;
const SYNTHETIC_SITE_ELEVATION_M: f64 = 1609.0;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SyntheticTomlConfig {
    #[serde(default)]
    pub(crate) building_id: Option<i64>,
    /// The one `SimulationConfig` type: the `[simulation]` table
    /// deserialises as it (its `time_res` and `duration` in seconds), the
    /// same table the plain TOML path and the Python constructor build.
    /// The warm-up is the table's `warmup` field.
    pub(crate) simulation: SimulationConfig,
    pub(crate) geometry: SyntheticGeometryConfig,
    pub(crate) materials: SyntheticMaterialsConfig,
    pub(crate) hvac: SyntheticHvacConfig,
    #[serde(default)]
    pub(crate) weather: SyntheticWeatherConfig,
    #[serde(default)]
    pub(crate) schedule: SyntheticScheduleConfig,
    #[serde(default)]
    pub(crate) overrides: Option<Value>,
    #[serde(default)]
    pub(crate) boundaries: Option<Vec<SyntheticBoundaryConfig>>,
    #[serde(default)]
    pub(crate) windows: Option<Vec<SyntheticWindowConfig>>,
    #[serde(default)]
    pub(crate) setpoints: Option<SyntheticSetpointConfig>,
    #[serde(default)]
    pub(crate) infiltration: Option<SyntheticInfiltrationConfig>,
    /// Scheduled mechanical ventilation: the fixture's `[ventilation]`
    /// table. The fan's hour-resolved flow schedule, the surface BESTEST's
    /// night-ventilation cases (650/950) express their 1800-0700 purge fan
    /// through. Absent: no mechanical ventilation beyond the equipment
    /// spec's constants (the HPXML path's ventilation surface).
    #[serde(default)]
    pub(crate) ventilation: Option<SyntheticVentilationConfig>,
    /// Operable-window natural ventilation: the fixture's `[natural_ventilation]`
    /// table. Serialised into the override map under the canonical
    /// `natural_ventilation` key so the synthetic path shares the HPXML
    /// assembly, provenance and resolved read-back exactly.
    #[serde(default)]
    pub(crate) natural_ventilation: Option<SyntheticNaturalVentilationConfig>,
    /// Terrain class of the building's surroundings, deserialised straight
    /// into the HPXML [`hares_input::hpxml::SiteType`]. Absent keeps the
    /// solver's suburban default (OpenStudio-HPXML's missing-field
    /// default); ASHRAE 140's BESTEST fixtures declare `rural` for the
    /// standard's flat-open Denver airport site.
    #[serde(default)]
    pub(crate) site_type: Option<hares_input::hpxml::SiteType>,
    #[serde(default)]
    pub(crate) internal_gains_w: Option<f64>,
    #[serde(default)]
    pub(crate) internal_gains_constant: Option<bool>,
    #[serde(default)]
    pub(crate) internal_gains_sensible_fraction: Option<f64>,
    #[serde(default)]
    pub(crate) internal_gains_radiant_fraction: Option<f64>,
    /// Optional stochastic event-based load (CookingRange) for reproducibility
    /// testing. When enabled, a single CookingRange equipment is injected into
    /// the building. The event probability is controlled by
    /// `event_probability_constant` — set to a value in (0, 1) to trigger
    /// stochastic event starts via the dwelling's hierarchical RNG.
    ///
    /// When `event_window_schedule` is configured, the event window source
    /// switches from constant to a per-timestep schedule column, enabling
    /// time-of-day-dependent event windows without requiring a full HPXML
    /// fixture with CSV schedule columns.
    #[serde(default)]
    pub(crate) event_load: Option<SyntheticEventLoadConfig>,
    /// Canonical multi-zone manifest schema version (`1` when any multi-zone
    /// table is declared; absent on legacy single-zone inputs).
    #[serde(default)]
    pub(crate) schema_version: Option<u32>,
    /// Opt-in floor-area expansion helper for occupancy shares.
    #[serde(default)]
    pub(crate) apportion_by_floor_area: bool,
    /// Multi-zone declarations sharing the canonical `ZoneManifest` schema.
    #[serde(default)]
    pub(crate) zones: Vec<hares_input::ManifestZone>,
    #[serde(default)]
    pub(crate) partitions: Vec<hares_input::ManifestPartition>,
    #[serde(default)]
    pub(crate) doorways: Vec<hares_input::ManifestDoorway>,
    #[serde(default)]
    pub(crate) hvac_bindings: Vec<hares_input::ManifestHvacBinding>,
    #[serde(default)]
    pub(crate) mini_split_systems: Vec<hares_input::ManifestMiniSplitSystem>,
    #[serde(default)]
    pub(crate) occupancy: Vec<hares_input::ManifestOccupancy>,
    #[serde(default)]
    pub(crate) zone_loads: Vec<hares_input::ManifestZoneLoad>,
}

/// Build the canonical manifest from the synthetic multi-zone tables, or
/// `None` for the legacy single-zone fixture.
pub(crate) fn synthetic_zone_manifest(
    config: &SyntheticTomlConfig,
) -> Result<Option<hares_input::ZoneManifest>> {
    if config.apportion_by_floor_area {
        return Err(HaresError::Dwelling(
            "apportion_by_floor_area is supported only in the HPXML ZoneManifest sidecar, not SyntheticTomlConfig"
                .to_string(),
        ));
    }
    let has_tables = !config.zones.is_empty()
        || !config.partitions.is_empty()
        || !config.doorways.is_empty()
        || !config.hvac_bindings.is_empty()
        || !config.mini_split_systems.is_empty()
        || !config.occupancy.is_empty()
        || !config.zone_loads.is_empty()
        || config.apportion_by_floor_area;
    if !has_tables {
        if let Some(version) = config.schema_version
            && version != hares_input::ZONE_MANIFEST_SCHEMA_VERSION
        {
            return Err(HaresError::Dwelling(format!(
                "synthetic schema_version {version} is unsupported; only schema_version = {} is accepted",
                hares_input::ZONE_MANIFEST_SCHEMA_VERSION
            )));
        }
        return Ok(None);
    }
    let schema_version = config
        .schema_version
        .unwrap_or(hares_input::ZONE_MANIFEST_SCHEMA_VERSION);
    if schema_version != hares_input::ZONE_MANIFEST_SCHEMA_VERSION {
        return Err(HaresError::Dwelling(format!(
            "synthetic schema_version {schema_version} is unsupported; only schema_version = {} is accepted",
            hares_input::ZONE_MANIFEST_SCHEMA_VERSION
        )));
    }
    let manifest = hares_input::ZoneManifest {
        schema_version,
        apportion_by_floor_area: config.apportion_by_floor_area,
        zones: config.zones.clone(),
        partitions: config.partitions.clone(),
        doorways: config.doorways.clone(),
        hvac_bindings: config.hvac_bindings.clone(),
        mini_split_systems: config.mini_split_systems.clone(),
        occupancy: config.occupancy.clone(),
        zone_loads: config.zone_loads.clone(),
    };
    manifest.validate()?;
    Ok(Some(manifest))
}

/// Configuration for a stochastic event-based load (CookingRange) injected
/// into a synthetic dwelling for reproducibility and smoke testing.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SyntheticEventLoadConfig {
    /// Active power draw during an event [W] (SI).
    #[serde(default = "default_event_active_power_w")]
    pub(crate) active_power_w: f64,
    /// Duration of each active event [s].
    #[serde(default = "default_event_active_duration_s")]
    pub(crate) active_duration_s: f64,
    /// Cooldown period between events [s].
    #[serde(default = "default_event_cooldown_duration_s")]
    pub(crate) cooldown_duration_s: f64,
    /// Probability of starting an event when the window is open, in (0, 1].
    /// Values in (0, 1) produce stochastic behaviour via the dwelling RNG;
    /// 1.0 always starts an event (deterministic but still consumes RNG).
    #[serde(default = "default_event_probability")]
    pub(crate) event_probability: f64,
    /// Sensible gain fraction (0–1).  Default matches the HPXML resolver's
    /// built-in value for an electric CookingRange.
    #[serde(default = "default_event_sensible_fraction")]
    pub(crate) sensible_gain_fraction: f64,
    /// Latent gain fraction (0–1).  Default matches the HPXML resolver's
    /// built-in value for an electric CookingRange.
    #[serde(default = "default_event_latent_fraction")]
    pub(crate) latent_gain_fraction: f64,
    /// Optional 24-element hourly schedule for event window openness [0–1].
    /// When present, the schedule is expanded to per-step values and the
    /// column index is emitted in the HPXML extension instead of
    /// `event_window_source = "constant"`. Each element is a binary window
    /// (0 = closed, 1 = open); fractional values interpolate.
    #[serde(default)]
    pub(crate) event_window_schedule: Option<Vec<f64>>,
    /// Optional 24-element hourly schedule for event start probability [0–1].
    /// When present alongside `event_window_schedule`, uses a separate column.
    /// When absent but `event_window_schedule` is present, defaults to the
    /// same column index as the window schedule.
    #[serde(default)]
    pub(crate) event_probability_schedule: Option<Vec<f64>>,
}

fn default_event_active_power_w() -> f64 {
    1500.0
}
fn default_event_active_duration_s() -> f64 {
    300.0
}
fn default_event_cooldown_duration_s() -> f64 {
    120.0
}
fn default_event_probability() -> f64 {
    0.5
}
fn default_event_sensible_fraction() -> f64 {
    0.72
}
fn default_event_latent_fraction() -> f64 {
    0.08
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SyntheticGeometryConfig {
    pub(crate) floor_area_m2: f64,
    pub(crate) zone_volume_m3: f64,
    /// The bedroom count the dwelling states. Required: the dwelling build
    /// reads it unconditionally (the water heater's tank volume and the
    /// first-hour rating, the appliance energies; OCHRE reads the HPXML
    /// field with a direct index and fails on absence, hpxml.py:263), so
    /// the synthetic input states it like any other.
    pub(crate) number_of_bedrooms: f64,
    #[serde(default)]
    pub(crate) mass_multiplier: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SyntheticMaterialsConfig {
    pub(crate) wall_r_value_m2_k_w: f64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SyntheticHvacConfig {
    pub(crate) equipment_name: String,
    #[serde(default)]
    pub(crate) fuel: Option<String>,
    #[serde(default)]
    pub(crate) heating_capacity_kbtu_h: Option<f64>,
    #[serde(default)]
    pub(crate) deadband_c: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SyntheticWeatherConfig {
    #[serde(default = "default_outdoor_temp_c")]
    pub(crate) outdoor_temp_c: f64,
    #[serde(default = "default_dew_point_c")]
    pub(crate) dew_point_c: f64,
    #[serde(default = "default_rel_humidity_pct")]
    pub(crate) rel_humidity_pct: f64,
    #[serde(default = "default_pressure_kpa")]
    pub(crate) pressure_kpa: f64,
    #[serde(default)]
    pub(crate) epw_path: Option<String>,
    /// Constant deep-ground temperature override [°C].
    ///
    /// When `Some(t)`, overrides the generated weather's temporal-mean ground
    /// temperature (which otherwise is the mean of the dry-bulb series; for a
    /// constant synthetic profile, `outdoor_temp_c`) and replaces every
    /// EPW-derived ground temperature row with the constant `t`. Non-finite
    /// values are rejected on both paths.
    ///
    /// This approximates an undisturbed deep-ground temperature with zero
    /// seasonal amplitude per the Kusuda-Achenbach (1965) model:
    /// T(z,t) → T̄_s as ΔT̄_s → 0.
    /// Cite: Kusuda, T. and Achenbach, P.R. (1965), ASHRAE Trans. 71(1):61-74.
    #[serde(default)]
    pub(crate) ground_temp_c: Option<f64>,
    /// Whether to compute clear-sky solar irradiance (default: true).
    /// When disabled, GHI/DNI/DHI are all zero (the pre-T-0188 behaviour).
    #[serde(default = "default_clear_sky_solar")]
    pub(crate) clear_sky_solar: bool,
    /// ASHRAE 2013 beam optical depth override. `None` uses the default
    /// mid-latitude summer value (τ_b = 0.556 per HoF 2013 Ch.33 Table 9.8).
    #[serde(default)]
    pub(crate) beam_optical_depth: Option<f64>,
    /// ASHRAE 2013 diffuse optical depth override. `None` uses the default
    /// mid-latitude summer value (τ_d = 2.0 per HoF 2013 Ch.33 Table 9.8).
    #[serde(default)]
    pub(crate) diffuse_optical_depth: Option<f64>,
    /// Diurnal temperature amplitude [°C].
    ///
    /// When zero (default), the dry-bulb temperature is constant across all
    /// hours — backward-compatible with pre-T-0189 BESTEST configurations.
    /// When > 0, a sinusoidal diurnal profile with peak in the afternoon is
    /// applied (see `build_synthetic_weather` for the model formula).
    ///
    /// Typical values: 5–10 °C for mid-latitude continental climates
    /// (ASHRAE HoF 2021 Ch.14 Fig.14.7).
    #[serde(default)]
    pub(crate) diurnal_amplitude_c: f64,
    /// Thermal lag from solar noon to peak air temperature [hours].
    ///
    /// Reflects the observed 2–3 hour lag between peak solar irradiance and
    /// peak air temperature due to surface-to-air convective heat transfer
    /// delay. Used as the phase offset in the diurnal sinusoid model.
    ///
    /// ASHRAE HoF 2021 Ch.14 §4 Table 14.6: typical range 2–3 hours for
    /// mid-latitude sites.
    #[serde(default = "default_thermal_lag_h")]
    pub(crate) thermal_lag_h: f64,
    /// Seasonal modulation factor for diurnal amplitude (dimensionless).
    ///
    /// Controls how much larger the diurnal amplitude is in summer versus
    /// winter. The effective amplitude for each day is:
    /// A_effective = A_base × [1 + B × cos(2π × (doy − 172) / 365)]
    /// where `B` is this value and day 172 is the summer solstice (June 21).
    /// First-order astronomical model: annual cosine envelope peaking at the
    /// summer solstice. ASHRAE HoF 2021 Ch.14 §4: design-day and seasonal
    /// temperature variation utilise sinusoidal models anchored to the solstices.
    ///
    /// Zero = no seasonal modulation (constant amplitude year-round).
    /// Typical: 0.3–0.5 for continental climates with strong seasonal variation.
    #[serde(default)]
    pub(crate) seasonal_modulation: f64,
}

fn default_clear_sky_solar() -> bool {
    true
}

fn default_thermal_lag_h() -> f64 {
    2.5
}

impl Default for SyntheticWeatherConfig {
    fn default() -> Self {
        Self {
            outdoor_temp_c: default_outdoor_temp_c(),
            dew_point_c: default_dew_point_c(),
            rel_humidity_pct: default_rel_humidity_pct(),
            pressure_kpa: default_pressure_kpa(),
            epw_path: None,
            ground_temp_c: None,
            clear_sky_solar: true,
            beam_optical_depth: None,
            diffuse_optical_depth: None,
            diurnal_amplitude_c: 0.0,
            thermal_lag_h: default_thermal_lag_h(),
            seasonal_modulation: 0.0,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SyntheticScheduleConfig {
    #[serde(default = "default_schedule_value")]
    pub(crate) occupancy: f64,
    /// Set to `false` when the dwelling legitimately has no occupants (e.g. BESTEST
    /// base cases). When `false` the schedule is built without an occupancy column,
    /// and `occupancy_column_idx` is `None`, causing `apply_occupancy_gains` to
    /// return early with no side effects and no diagnostic.
    #[serde(default = "default_occupants_present")]
    pub(crate) occupants_present: bool,
}

fn default_occupants_present() -> bool {
    true
}

impl Default for SyntheticScheduleConfig {
    fn default() -> Self {
        Self {
            occupancy: default_schedule_value(),
            occupants_present: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SyntheticBoundaryConfig {
    pub(crate) id: String,
    pub(crate) boundary_type: String,
    pub(crate) area_m2: f64,
    #[serde(default)]
    pub(crate) azimuth_deg: Option<f64>,
    #[serde(default)]
    pub(crate) tilt_deg: Option<f64>,
    #[serde(default)]
    pub(crate) solar_absorptance: Option<f64>,
    #[serde(default)]
    pub(crate) emittance: Option<f64>,
    #[serde(default = "default_interior_zone")]
    pub(crate) interior_zone: String,
    #[serde(default = "default_exterior_zone")]
    pub(crate) exterior_zone: String,
    #[serde(default)]
    pub(crate) material_layers: Vec<SyntheticMaterialLayer>,
    #[serde(default)]
    pub(crate) r_value_m2_k_w: Option<f64>,
    /// The outside material, as the HPXML value of the boundary's material
    /// element (a wall's `Siding`, a roof's `RoofType`), which sets its
    /// outside convective roughness. Omitted, it takes OS-HPXML's default
    /// material with a warning.
    #[serde(default)]
    pub(crate) outside_material: Option<String>,
    /// Exterior-face solar absorptance [-], separate from the boundary's
    /// shared (interior) `solar_absorptance`. None keeps the shared value.
    #[serde(default)]
    pub(crate) exterior_solar_absorptance: Option<f64>,
    /// Exterior-face longwave emittance [-], separate from the boundary's
    /// shared (interior) `emittance`. None keeps the shared value.
    #[serde(default)]
    pub(crate) exterior_emittance: Option<f64>,
    /// `Outdoor` exterior-face convective roughness class (`VeryRough`,
    /// `Rough`, `MediumRough`, `MediumSmooth`, `Smooth`, `VerySmooth`),
    /// overriding the outside material mapping. None keeps the material-derived
    /// class.
    #[serde(default)]
    pub(crate) exterior_roughness: Option<String>,
    /// Local wind-factor override for the `Outdoor` exterior face [-]. Zero
    /// models a wind-sheltered face such as a raised-floor underside. None
    /// keeps the terrain- and height-corrected factor.
    #[serde(default)]
    pub(crate) exterior_wind_factor: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SyntheticMaterialLayer {
    pub(crate) thickness_m: f64,
    pub(crate) conductivity_w_m_k: f64,
    /// Material density [kg/m³].
    ///
    /// Defaults to `0.0` when omitted — a zero-density layer has **zero
    /// thermal capacitance** and behaves as a pure resistance. This is a
    /// valid steady-state modelling choice, but transient thermal storage
    /// (the "C" nodes in a 3R2C wall model) will be absent. Prefer
    /// setting this explicitly (e.g. 2240 kg/m³ for concrete, 800 kg/m³
    /// for wood, per EnergyPlus `Material` defaults) unless you
    /// intentionally want a massless layer.
    #[serde(default)]
    pub(crate) density_kg_m3: f64,
    /// Material specific heat [J/(kg·K)].
    ///
    /// Defaults to `0.0` when omitted. Together with [`density_kg_m3`]
    /// this controls the layer's volumetric heat capacity
    /// `ρ·c_p·thickness`.  Zero specific heat eliminates transient
    /// thermal storage in the wall assembly.  Typical values:
    /// 900 J/(kg·K) for concrete/masonry, 840 for glass, 1_200 for wood.
    #[serde(default)]
    pub(crate) specific_heat_j_kg_k: f64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SyntheticWindowConfig {
    pub(crate) id: String,
    pub(crate) area_m2: f64,
    #[serde(default)]
    pub(crate) azimuth_deg: Option<f64>,
    pub(crate) u_factor_w_m2_k: f64,
    pub(crate) shgc: f64,
    #[serde(default)]
    pub(crate) attached_to_wall_id: Option<String>,
    /// The ANSI/RESNET/ICC 301 operable fraction of the window's area that
    /// can open. Defaults to `0.0`, keeping every existing synthetic fixture
    /// a fixed window with no natural-ventilation aperture.
    #[serde(default)]
    pub(crate) fraction_operable: f64,
    /// The aperture height [m]. Defaults to `None`, which the solver resolves
    /// to the OpenStudio-HPXML 4 ft default. Must not exceed the ceiling
    /// height.
    #[serde(default)]
    pub(crate) height_m: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SyntheticSetpointConfig {
    #[serde(default)]
    pub(crate) heating_c: Option<f64>,
    pub(crate) cooling_c: f64,
    /// Optional 24-element hourly heating setpoint profile (°C).
    /// When present, overrides `heating_c` with an hourly schedule.
    #[serde(default)]
    pub(crate) heating_schedule_c: Option<Vec<f64>>,
    /// Hours of day whose heating setpoint ramps linearly from the previous
    /// hour's endpoint to this hour's endpoint instead of stepping at the
    /// hour boundary, the form ASHRAE 140 Section 7.2.2.1.4's Case 640
    /// morning setback recovery (07:00-08:00, 10 °C to 20 °C) takes. Each
    /// step inside a declared hour targets the ramp's value at the step's
    /// end, so the ramp resolves at any `time_res` up to one hour; coarser
    /// steps are rejected. Requires `heating_schedule_c`, which owns the
    /// endpoints.
    #[serde(default)]
    pub(crate) heating_ramp_hours: Vec<u8>,
    /// Optional 24-element hourly cooling setpoint profile (°C).
    /// When present, overrides `cooling_c` with an hourly schedule. An
    /// hour whose value is the engine's cooling-disabled setpoint
    /// (`hares_physics::constants::COOLING_DISABLED_SETPOINT_C`) declares
    /// the cooling side off for that hour, the form Case 650/950's
    /// "Cool = OFF 1800-0700" takes.
    #[serde(default)]
    pub(crate) cooling_schedule_c: Option<Vec<f64>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SyntheticInfiltrationConfig {
    /// Continuous ACH (not ACH50).
    pub(crate) ach: f64,
    /// Optional constant internal gains when provided under `[infiltration]`
    /// in synthetic BESTEST-style fixtures.
    #[serde(default)]
    pub(crate) internal_gains_w: Option<f64>,
    #[serde(default)]
    pub(crate) internal_gains_constant: Option<bool>,
    #[serde(default)]
    pub(crate) internal_gains_sensible_fraction: Option<f64>,
    #[serde(default)]
    pub(crate) internal_gains_radiant_fraction: Option<f64>,
}

/// The synthetic `[ventilation]` table: the mechanical ventilation fan's
/// hour-resolved flow schedule.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SyntheticVentilationConfig {
    /// The fan's flow schedule [m³/s], 24 elements: index h is the hour
    /// `[h:00, h+1:00)` (the step-start convention the 640 fixture's
    /// `heating_schedule_c` uses). Expanded to per-step values at the
    /// schedule build, the fan's flow for every step the value of the hour
    /// the step's start time falls in: the schedule samples at the step's
    /// time, a zero-order hold across the hour's steps. The thermal
    /// solver's configuration reads the column's value every step; the
    /// equipment-spec constants are the default when the table is absent.
    pub(crate) flow_schedule_m3_s: Vec<f64>,
    /// How the fan's flow combines with infiltration and natural ventilation:
    /// `quadrature` (the default when omitted) keeps OCHRE's Pythagorean
    /// combination; `additive` adds the fan to the infiltration and natural
    /// ventilation flow (ASHRAE 140 Section 7.2.2.1.5).
    #[serde(default)]
    pub(crate) combination: Option<ScheduledVentilationCombination>,
}

/// The synthetic `[natural_ventilation]` table: the operable-window control
/// policy. The fields mirror the canonical `natural_ventilation` override;
/// `open_fraction_schedule` is a synthetic convenience that expands a 24-hour
/// table into a schedule column, and is mutually exclusive with the canonical
/// `schedule`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SyntheticNaturalVentilationConfig {
    /// The control mode; defaults to `automatic_comfort`.
    #[serde(default)]
    pub(crate) mode: Option<hares_input::NaturalVentilationMode>,
    /// Runtime fraction of each aperture's openable area that is open.
    #[serde(default)]
    pub(crate) open_fraction: Option<f64>,
    /// A 24-hour opening-fraction schedule, where index h is civil hour
    /// `[h:00, h+1:00)`, expanded to a schedule column and wired as a
    /// `ColumnRef`.
    #[serde(default)]
    pub(crate) open_fraction_schedule: Option<Vec<f64>>,
    /// The canonical stateless schedule representation.
    #[serde(default)]
    pub(crate) schedule: Option<hares_types::ScheduleSourceConfig>,
    /// Whether an active indoor space-conditioning unit closes the windows.
    #[serde(default)]
    pub(crate) close_on_hvac: Option<bool>,
    /// Comfort base temperature [°C], `automatic_comfort` only.
    #[serde(default)]
    pub(crate) t_base_c: Option<f64>,
    /// Outdoor temperature below which flow is suppressed.
    #[serde(default)]
    pub(crate) min_outdoor_temp_c: Option<f64>,
    /// Outdoor temperature above which flow is suppressed.
    #[serde(default)]
    pub(crate) max_outdoor_temp_c: Option<f64>,
    /// Maximum outdoor specific humidity [kg/kg] at or above which flow is
    /// suppressed.
    #[serde(default)]
    pub(crate) max_outdoor_humidity_ratio: Option<f64>,
    /// Air-change cap [1/h] applied outside the pressure solve.
    #[serde(default)]
    pub(crate) max_ach: Option<f64>,
}

fn default_interior_zone() -> String {
    "Conditioned".to_string()
}

fn default_exterior_zone() -> String {
    "Outdoor".to_string()
}

fn default_outdoor_temp_c() -> f64 {
    10.0
}

fn default_dew_point_c() -> f64 {
    5.0
}

fn default_rel_humidity_pct() -> f64 {
    50.0
}

fn default_pressure_kpa() -> f64 {
    101.325
}

fn default_schedule_value() -> f64 {
    1.0
}

fn parse_zone_ref(s: &str) -> hares_types::ZoneRef {
    match s {
        "Conditioned" => hares_types::ZoneRef::modelled("conditioned"),
        "Attic" => hares_types::ZoneRef::modelled("attic"),
        "Garage" => hares_types::ZoneRef::modelled("garage"),
        "Foundation" => hares_types::ZoneRef::modelled("foundation"),
        "Outdoor" => hares_types::ZoneRef::Outdoor,
        "Ground" => hares_types::ZoneRef::Ground,
        "Adjacent" => hares_types::ZoneRef::Adiabatic,
        other => hares_types::ZoneRef::Other(other.to_string()),
    }
}

fn parse_boundary_type(s: &str) -> hares_input::hpxml::BoundaryType {
    use hares_input::hpxml::BoundaryType;
    match s {
        "Wall" => BoundaryType::Wall,
        "Roof" => BoundaryType::Roof,
        "Floor" => BoundaryType::Floor,
        "Door" => BoundaryType::Door,
        "FoundationWall" => BoundaryType::FoundationWall,
        "RimJoist" => BoundaryType::RimJoist,
        "Slab" => BoundaryType::Slab,
        other => BoundaryType::Other(other.to_string()),
    }
}

fn parse_surface_roughness(raw: &str, boundary_id: &str) -> Result<SurfaceRoughness> {
    match raw {
        "VeryRough" => Ok(SurfaceRoughness::VeryRough),
        "Rough" => Ok(SurfaceRoughness::Rough),
        "MediumRough" => Ok(SurfaceRoughness::MediumRough),
        "MediumSmooth" => Ok(SurfaceRoughness::MediumSmooth),
        "Smooth" => Ok(SurfaceRoughness::Smooth),
        "VerySmooth" => Ok(SurfaceRoughness::VerySmooth),
        other => Err(HaresError::Dwelling(format!(
            "boundary '{boundary_id}': exterior_roughness '{other}' is not one of \
             VeryRough, Rough, MediumRough, MediumSmooth, Smooth, VerySmooth"
        ))),
    }
}

/// The synthetic `[setpoints]` linear ramp declaration: the hourly heating
/// schedule that owns its endpoints and the hours that ramp. `None` when no
/// ramp hour is declared. Fail-closed on every shape the ramp expansion
/// cannot evaluate: a ramp without the hourly schedule, an hour outside
/// `0..24`, a duplicated hour, or an endpoint that is the heating-disabled
/// sentinel (an off-state has no value to interpolate from or to).
fn synthetic_heating_ramp(config: &SyntheticTomlConfig) -> Result<Option<(&[f64], &[u8])>> {
    let Some(sp) = config.setpoints.as_ref() else {
        return Ok(None);
    };
    if sp.heating_ramp_hours.is_empty() {
        return Ok(None);
    }
    let Some(hourly) = sp.heating_schedule_c.as_deref() else {
        return Err(HaresError::Dwelling(
            "setpoints.heating_ramp_hours requires setpoints.heating_schedule_c: a linear \
             ramp interpolates between the hourly schedule's endpoints"
                .to_string(),
        ));
    };
    let mut seen = [false; 24];
    for &hour in &sp.heating_ramp_hours {
        let index = usize::from(hour);
        if index >= 24 {
            return Err(HaresError::Dwelling(format!(
                "setpoints.heating_ramp_hours carries hour {hour}, outside the 0..24 \
                 hours of day"
            )));
        }
        if std::mem::replace(&mut seen[index], true) {
            return Err(HaresError::Dwelling(format!(
                "setpoints.heating_ramp_hours lists hour {hour} more than once"
            )));
        }
        let from = hourly[(index + 23) % 24];
        let to = hourly[index];
        if from == hares_physics::constants::HEATING_DISABLED_SETPOINT_C
            || to == hares_physics::constants::HEATING_DISABLED_SETPOINT_C
        {
            return Err(HaresError::Dwelling(format!(
                "setpoints.heating_ramp_hours hour {hour} ramps between {from} and {to}: a \
                 ramp endpoint cannot be the heating-disabled setpoint {}",
                hares_physics::constants::HEATING_DISABLED_SETPOINT_C
            )));
        }
    }
    Ok(Some((hourly, &sp.heating_ramp_hours)))
}

/// The synthetic fixture's validated hour-of-day tables: the two setpoint
/// profiles, the mechanical-ventilation flow schedule and the operable-window
/// opening-fraction schedule. Each carries exactly 24 elements (one per hour
/// of day), every element finite, and a fan rate non-negative.
/// Validated before any consumer reads an hour index, so a malformed table
/// fails the construction naming the TOML field instead of panicking past its
/// end in the schedule expansion or the 24-element setpoint copy. The
/// setpoint values' plausibility (the disabled off-states included) is the
/// thermostat's band check at init, not this shape check.
fn validate_hourly_schedules(config: &SyntheticTomlConfig) -> Result<()> {
    for (field, schedule) in [
        (
            "setpoints.heating_schedule_c",
            config
                .setpoints
                .as_ref()
                .and_then(|sp| sp.heating_schedule_c.as_ref()),
        ),
        (
            "setpoints.cooling_schedule_c",
            config
                .setpoints
                .as_ref()
                .and_then(|sp| sp.cooling_schedule_c.as_ref()),
        ),
        (
            "ventilation.flow_schedule_m3_s",
            config
                .ventilation
                .as_ref()
                .map(|vent| &vent.flow_schedule_m3_s),
        ),
        (
            "natural_ventilation.open_fraction_schedule",
            config
                .natural_ventilation
                .as_ref()
                .and_then(|nv| nv.open_fraction_schedule.as_ref()),
        ),
    ] {
        let Some(schedule) = schedule else {
            continue;
        };
        if schedule.len() != 24 {
            return Err(HaresError::Dwelling(format!(
                "{field} must have exactly 24 elements (one per hour of day), got {}",
                schedule.len()
            )));
        }
        if let Some(&value) = schedule.iter().find(|&v| !v.is_finite()) {
            return Err(HaresError::Dwelling(format!(
                "{field} must carry finite values, got {value}"
            )));
        }
        // The flow schedule is a fan rate: a negative flow is not a state
        // the fan has. (The setpoint schedules' values carry their own
        // band's admission, which the thermostat's plausibility check
        // governs at init.)
        if field == "ventilation.flow_schedule_m3_s"
            && let Some(&rate) = schedule.iter().find(|&v| *v < 0.0)
        {
            return Err(HaresError::Dwelling(format!(
                "ventilation.flow_schedule_m3_s must carry non-negative flow rates, got {rate}"
            )));
        }
        // The operable-window schedule is a fraction: every value must lie in
        // [0, 1].
        if field == "natural_ventilation.open_fraction_schedule"
            && let Some(&value) = schedule.iter().find(|&v| !(0.0..=1.0).contains(v))
        {
            return Err(HaresError::Dwelling(format!(
                "natural_ventilation.open_fraction_schedule must carry fractions in [0, 1], \
                 got {value}"
            )));
        }
    }
    // The ramp declaration reads the hourly heating schedule's endpoints, so
    // it validates after the 24-element, finite shape check above.
    synthetic_heating_ramp(config)?;
    Ok(())
}

/// Resolve the synthetic `[natural_ventilation]` table into the canonical
/// control config, expanding a 24-hour `open_fraction_schedule` into a
/// schedule column reference.
///
/// # Errors
///
/// [`HaresError::Dwelling`] when both schedule declarations are supplied, the
/// expanded column is missing, or the resolved policy is invalid.
pub(crate) fn synthetic_natural_ventilation_control(
    config: &SyntheticTomlConfig,
    schedule_col: Option<usize>,
) -> Result<Option<hares_input::NaturalVentilationControlConfig>> {
    use hares_types::{BoundaryPolicy, ScheduleSourceConfig};
    let Some(nv) = config.natural_ventilation.as_ref() else {
        return Ok(None);
    };
    if nv.open_fraction_schedule.is_some() && nv.schedule.is_some() {
        return Err(HaresError::Dwelling(
            "natural_ventilation.open_fraction_schedule and natural_ventilation.schedule \
             are mutually exclusive; declare one"
                .to_string(),
        ));
    }
    let schedule = match (&nv.open_fraction_schedule, &nv.schedule) {
        (Some(_), _) => Some(ScheduleSourceConfig::ColumnRef {
            col_idx: schedule_col.ok_or_else(|| {
                HaresError::Dwelling(
                    "natural_ventilation.open_fraction_schedule has no expanded schedule \
                     column"
                        .to_string(),
                )
            })?,
            boundary: BoundaryPolicy::Wrap,
        }),
        (None, Some(source)) => Some(source.clone()),
        (None, None) => None,
    };
    let raw = hares_input::NaturalVentilationOverride {
        mode: nv.mode.unwrap_or_default(),
        open_fraction: nv.open_fraction,
        schedule,
        close_on_hvac: nv.close_on_hvac,
        t_base_c: nv.t_base_c,
        min_outdoor_temp_c: nv.min_outdoor_temp_c,
        max_outdoor_temp_c: nv.max_outdoor_temp_c,
        // TOML cannot express an explicit null, so an absent humidity cutoff
        // takes the mode default and a present one is a value.
        max_outdoor_humidity_ratio: nv.max_outdoor_humidity_ratio.map(Some),
        max_ach: nv.max_ach,
    };
    raw.resolve().map(Some)
}

pub(crate) fn build_synthetic_building(
    config: &SyntheticTomlConfig,
    event_window_schedule_col: Option<usize>,
    event_probability_schedule_col: Option<usize>,
    ventilation_flow_schedule_col: Option<usize>,
    manifest: Option<&hares_input::ZoneManifest>,
) -> Result<Building> {
    use hares_input::hpxml::{
        Boundary, BoundaryType, MaterialLayer, Site, Window, WindowHeight, Zone,
    };
    use hares_physics::units as conv;

    // ── Range validation ────────────────────────────────────────────────
    // Validate material properties before constructing anything so users
    // get clear error messages referencing their TOML fields rather than
    // cryptic downstream errors (e.g. NonPositiveResistance in RC network).

    // The geometry sizes the zone: a floor area and a volume, each finite and
    // positive, give its ceiling height; there is no assumed one.
    for (field, value) in [
        ("geometry.floor_area_m2", config.geometry.floor_area_m2),
        ("geometry.zone_volume_m3", config.geometry.zone_volume_m3),
    ] {
        if !(value.is_finite() && value > 0.0) {
            return Err(HaresError::Dwelling(format!(
                "{field} must be finite and positive, got {value}"
            )));
        }
    }

    // wall_r_value_m2_k_w > 0.0 — reject 0, negative, NaN
    {
        let r_value = config.materials.wall_r_value_m2_k_w;
        if r_value.is_nan() || r_value <= 0.0 {
            #[cfg(feature = "observe")]
            tracing::debug!(
                synthetic.validation.wall_r_value_failure = true,
                value = r_value,
                "wall_r_value_m2_k_w validation failed"
            );
            return Err(HaresError::Dwelling(format!(
                "wall_r_value_m2_k_w must be positive, got {r_value}"
            )));
        }
    }

    validate_hourly_schedules(config)?;

    // The fan schedule's distinct non-zero rates, sorted: the discretized
    // flow variants' set. The schedule's per-step reads take exactly these
    // values (the expansion copies the hour's value verbatim), so a variant
    // exists for every non-zero read.
    let ventilation_flow_schedule_values: Vec<f64> = config
        .ventilation
        .as_ref()
        .map(|vent| {
            let mut rates: Vec<f64> = vent
                .flow_schedule_m3_s
                .iter()
                .copied()
                .filter(|rate| *rate != 0.0)
                .collect();
            rates.sort_by(f64::total_cmp);
            rates.dedup_by(|a, b| a.to_bits() == b.to_bits());
            rates
        })
        .unwrap_or_default();
    let ventilation_flow_schedule_combination = config
        .ventilation
        .as_ref()
        .and_then(|vent| vent.combination)
        .unwrap_or_default();

    // Window validation: u_factor > 0.0, 0.0 <= SHGC <= 1.0
    if let Some(windows) = &config.windows {
        for wc in windows {
            if wc.u_factor_w_m2_k.is_nan() || wc.u_factor_w_m2_k <= 0.0 {
                #[cfg(feature = "observe")]
                tracing::debug!(
                    synthetic.validation.u_factor_failure = true,
                    window_id = %wc.id,
                    value = wc.u_factor_w_m2_k,
                    "u_factor_w_m2_k validation failed"
                );
                return Err(HaresError::Dwelling(format!(
                    "u_factor_w_m2_k must be positive for window '{}', got {}",
                    wc.id, wc.u_factor_w_m2_k
                )));
            }
            if !(0.0 <= wc.shgc && wc.shgc <= 1.0) {
                #[cfg(feature = "observe")]
                tracing::debug!(
                    synthetic.validation.shgc_failure = true,
                    window_id = %wc.id,
                    value = wc.shgc,
                    "SHGC validation failed"
                );
                return Err(HaresError::Dwelling(format!(
                    "SHGC must be in [0.0, 1.0] for window '{}', got {}",
                    wc.id, wc.shgc
                )));
            }
        }
    }

    // Boundary material layer validation
    if let Some(boundary_configs) = &config.boundaries {
        for bc in boundary_configs {
            for ml in &bc.material_layers {
                // conductivity_w_m_k > 0.0 for layers with positive thickness
                if ml.thickness_m > 0.0
                    && (ml.conductivity_w_m_k.is_nan() || ml.conductivity_w_m_k <= 0.0)
                {
                    #[cfg(feature = "observe")]
                    tracing::debug!(
                        synthetic.validation.conductivity_failure = true,
                        boundary_id = %bc.id,
                        thickness_m = ml.thickness_m,
                        value = ml.conductivity_w_m_k,
                        "conductivity_w_m_k validation failed"
                    );
                    return Err(HaresError::Dwelling(format!(
                        "conductivity_w_m_k must be positive for boundary '{}' with thickness {:.6} m, got {}",
                        bc.id, ml.thickness_m, ml.conductivity_w_m_k
                    )));
                }
                // density_kg_m3 >= 0.0 — reject negative
                if ml.density_kg_m3.is_nan() || ml.density_kg_m3 < 0.0 {
                    #[cfg(feature = "observe")]
                    tracing::debug!(
                        synthetic.validation.density_failure = true,
                        boundary_id = %bc.id,
                        value = ml.density_kg_m3,
                        "density_kg_m3 validation failed"
                    );
                    return Err(HaresError::Dwelling(format!(
                        "density_kg_m3 must be non-negative for boundary '{}', got {}",
                        bc.id, ml.density_kg_m3
                    )));
                }
                // specific_heat_j_kg_k >= 0.0 — reject negative
                if ml.specific_heat_j_kg_k.is_nan() || ml.specific_heat_j_kg_k < 0.0 {
                    #[cfg(feature = "observe")]
                    tracing::debug!(
                        synthetic.validation.specific_heat_failure = true,
                        boundary_id = %bc.id,
                        value = ml.specific_heat_j_kg_k,
                        "specific_heat_j_kg_k validation failed"
                    );
                    return Err(HaresError::Dwelling(format!(
                        "specific_heat_j_kg_k must be non-negative for boundary '{}', got {}",
                        bc.id, ml.specific_heat_j_kg_k
                    )));
                }
                // Plausibility check for non-zero specific heat values.
                // Catches unit mismatches (kJ vs J) that pass the non-negative gate
                // but produce physically impossible values for building materials.
                if ml.specific_heat_j_kg_k > 0.0 {
                    check_specific_heat_plausible(ml.specific_heat_j_kg_k, &bc.id)?;
                }
                // Warn on zero density or specific_heat for layers with positive thickness
                if ml.thickness_m > 0.0 && ml.density_kg_m3 == 0.0 {
                    tracing::warn!(
                        boundary_id = %bc.id,
                        thickness_m = ml.thickness_m,
                        "density_kg_m3 is zero for layer with positive thickness — zero thermal capacitance"
                    );
                }
                if ml.thickness_m > 0.0 && ml.specific_heat_j_kg_k == 0.0 {
                    tracing::warn!(
                        boundary_id = %bc.id,
                        thickness_m = ml.thickness_m,
                        "specific_heat_j_kg_k is zero for layer with positive thickness — zero thermal capacitance"
                    );
                }
            }
            for (field, value) in [
                ("exterior_solar_absorptance", bc.exterior_solar_absorptance),
                ("exterior_emittance", bc.exterior_emittance),
            ] {
                if let Some(value) = value
                    && !(value.is_finite() && (0.0..=1.0).contains(&value))
                {
                    return Err(HaresError::Dwelling(format!(
                        "boundary '{}': {field} must be in [0, 1], got {value}",
                        bc.id
                    )));
                }
            }
            if let Some(value) = bc.exterior_wind_factor
                && !(value.is_finite() && value >= 0.0)
            {
                return Err(HaresError::Dwelling(format!(
                    "boundary '{}': exterior_wind_factor must be finite and non-negative, \
                     got {value}",
                    bc.id
                )));
            }
            if let Some(raw) = &bc.exterior_roughness {
                parse_surface_roughness(raw, &bc.id)?;
            }
        }
    }

    // ── End range validation ────────────────────────────────────────────

    // Heating capacity: when explicitly set via TOML, emit as explicit
    // HPXML <HeatingCapacity>; when absent (None), let the dwelling builder's
    // autosizing path compute capacity from building UA and design temperatures
    // per ACCA Manual S-2017 §4.
    let heating_capacity_btu_h = config
        .hvac
        .heating_capacity_kbtu_h
        .map(|kbtu| kbtu * 1000.0);
    let floor_area = config.geometry.floor_area_m2;
    let fuel = config
        .hvac
        .fuel
        .clone()
        .unwrap_or_else(|| "natural gas".to_string());
    let equipment_name_norm = config.hvac.equipment_name.to_ascii_lowercase();
    let is_ideal_hvac = matches!(equipment_name_norm.as_str(), "idealhvac" | "ideal hvac");
    let has_heating = !config.hvac.equipment_name.eq_ignore_ascii_case("none");
    let has_cooling = has_heating && config.setpoints.is_some() && !is_ideal_hvac;
    let internal_gains_w = config.internal_gains_w.or_else(|| {
        config
            .infiltration
            .as_ref()
            .and_then(|i| i.internal_gains_w)
    });

    let mut hvac_children = Vec::new();
    if has_heating {
        let mut heating_children = vec![
            hares_input::hpxml::building::XmlNode {
                name: "HeatingSystemType".to_string(),
                attrs: HashMap::new(),
                text: config.hvac.equipment_name.clone(),
                children: Vec::new(),
            },
            hares_input::hpxml::building::XmlNode {
                name: "HeatingSystemFuel".to_string(),
                attrs: HashMap::new(),
                text: fuel.clone(),
                children: Vec::new(),
            },
        ];
        // Only emit explicit HeatingCapacity when the user provided one.
        // When absent, the HPXML resolver sets autosize_heating = true,
        // triggering ACCA Manual S-based autosizing from building UA and
        // design temperatures (autosize.rs).
        if let Some(btu_h) = heating_capacity_btu_h {
            heating_children.push(hares_input::hpxml::building::XmlNode {
                name: "HeatingCapacity".to_string(),
                attrs: HashMap::new(),
                text: btu_h.to_string(),
                children: Vec::new(),
            });
        }

        // Combustion-fuel furnaces/boilers need AFUE for the HPXML resolver.
        // 0.80 is the ANSI/RESNET 301 floor for existing equipment.
        let fuel_norm = fuel.to_ascii_lowercase();
        let is_combustion = matches!(
            fuel_norm.as_str(),
            "natural gas" | "propane" | "fuel oil" | "wood" | "wood pellets" | "coal"
        );
        if is_combustion {
            heating_children.push(hares_input::hpxml::building::XmlNode {
                name: "AnnualHeatingEfficiency".to_string(),
                attrs: HashMap::new(),
                text: String::new(),
                children: vec![
                    hares_input::hpxml::building::XmlNode {
                        name: "Units".to_string(),
                        attrs: HashMap::new(),
                        text: "AFUE".to_string(),
                        children: Vec::new(),
                    },
                    hares_input::hpxml::building::XmlNode {
                        name: "Value".to_string(),
                        attrs: HashMap::new(),
                        text: "0.80".to_string(),
                        children: Vec::new(),
                    },
                ],
            });
        } else {
            // Electric resistance heating is by definition 100% efficient
            // at the appliance per ASHRAE HVAC Systems & Equipment 2020 Ch. 33.
            // The HPXML resolver now requires explicit efficiency — a silent
            // default is no longer permitted.
            heating_children.push(hares_input::hpxml::building::XmlNode {
                name: "AnnualHeatingEfficiency".to_string(),
                attrs: HashMap::new(),
                text: String::new(),
                children: vec![
                    hares_input::hpxml::building::XmlNode {
                        name: "Units".to_string(),
                        attrs: HashMap::new(),
                        text: "Percent".to_string(),
                        children: Vec::new(),
                    },
                    hares_input::hpxml::building::XmlNode {
                        name: "Value".to_string(),
                        attrs: HashMap::new(),
                        text: "1.0".to_string(),
                        children: Vec::new(),
                    },
                ],
            });
        }

        hvac_children.push(hares_input::hpxml::building::XmlNode {
            name: "HeatingSystem".to_string(),
            attrs: HashMap::new(),
            text: String::new(),
            children: heating_children,
        });
    }
    if has_cooling {
        let mut cooling_children = vec![
            hares_input::hpxml::building::XmlNode {
                name: "CoolingSystemType".to_string(),
                attrs: HashMap::new(),
                text: "central air conditioner".to_string(),
                children: Vec::new(),
            },
            hares_input::hpxml::building::XmlNode {
                name: "CoolingSystemFuel".to_string(),
                attrs: HashMap::new(),
                text: "electricity".to_string(),
                children: Vec::new(),
            },
        ];
        // Only emit explicit CoolingCapacity when the user provided one.
        // When absent, the HPXML resolver sets autosize_cooling = true,
        // allowing cooling to be sized independently from heating.
        if let Some(btu_h) = heating_capacity_btu_h {
            cooling_children.push(hares_input::hpxml::building::XmlNode {
                name: "CoolingCapacity".to_string(),
                attrs: HashMap::new(),
                text: btu_h.to_string(),
                children: Vec::new(),
            });
        }
        hvac_children.push(hares_input::hpxml::building::XmlNode {
            name: "CoolingSystem".to_string(),
            attrs: HashMap::new(),
            text: String::new(),
            children: cooling_children,
        });
    }

    let mut details_children = vec![hares_input::hpxml::building::XmlNode {
        name: "Systems".to_string(),
        attrs: HashMap::new(),
        text: String::new(),
        children: vec![hares_input::hpxml::building::XmlNode {
            name: "HVAC".to_string(),
            attrs: HashMap::new(),
            text: String::new(),
            children: hvac_children,
        }],
    }];

    if let Some(internal_gains_w) = internal_gains_w
        && internal_gains_w.is_finite()
        && internal_gains_w > 0.0
    {
        let annual_kwh = internal_gains_w * 8760.0 / 1000.0;
        let mut plug_children = vec![
            hares_input::hpxml::building::XmlNode {
                name: "PlugLoadType".to_string(),
                attrs: HashMap::new(),
                text: "other".to_string(),
                children: Vec::new(),
            },
            hares_input::hpxml::building::XmlNode {
                name: "Load".to_string(),
                attrs: HashMap::new(),
                text: String::new(),
                children: vec![
                    hares_input::hpxml::building::XmlNode {
                        name: "Units".to_string(),
                        attrs: HashMap::new(),
                        text: "kWh/year".to_string(),
                        children: Vec::new(),
                    },
                    hares_input::hpxml::building::XmlNode {
                        name: "Value".to_string(),
                        attrs: HashMap::new(),
                        text: annual_kwh.to_string(),
                        children: Vec::new(),
                    },
                ],
            },
        ];

        let is_constant = config
            .internal_gains_constant
            .or_else(|| {
                config
                    .infiltration
                    .as_ref()
                    .and_then(|i| i.internal_gains_constant)
            })
            .unwrap_or(false);
        let sensible_frac = config.internal_gains_sensible_fraction.or_else(|| {
            config
                .infiltration
                .as_ref()
                .and_then(|i| i.internal_gains_sensible_fraction)
        });
        let radiant_frac_toplevel_or_infilt =
            config.internal_gains_radiant_fraction.or_else(|| {
                config
                    .infiltration
                    .as_ref()
                    .and_then(|i| i.internal_gains_radiant_fraction)
            });
        // Internal gains deliver all energy to the zone — no FractionLost.
        // EnergyPlus convention (InternalHeatGains.cc:1958):
        //   FractionConvected = 1 - (FractionLatent + FractionRadiant + FractionLost)
        // With FractionLost = 0 for internal gains, the full accounting is:
        //   radiant + convective + latent = 1.0
        // where convective = sensible - radiant and latent = 1 - sensible.
        // Fixture-config input: a fraction split that does not account to 1.0
        // or a radiant fraction outside [0, sensible] produces silently wrong
        // heat splits; an unconditional typed error at build.
        if let Some(sf) = sensible_frac {
            let rf = radiant_frac_toplevel_or_infilt.unwrap_or(0.0);
            let cf = sf - rf;
            let lf = (1.0 - sf).max(0.0);
            if (rf + cf + lf - 1.0).abs() > 1e-6 {
                return Err(HaresError::Dwelling(format!(
                    "internal gains fraction accounting: radiant ({rf}) + convective ({cf}) + latent ({lf}) = {} (expected 1.0 ± 1e-6)",
                    rf + cf + lf,
                )));
            }
            if !(rf >= 0.0 && rf <= sf) {
                return Err(HaresError::Dwelling(format!(
                    "internal gains radiant_fraction ({rf}) must be in [0, sensible_fraction ({sf})]"
                )));
            }
        }
        if is_constant || sensible_frac.is_some() || radiant_frac_toplevel_or_infilt.is_some() {
            let mut ext_children = Vec::new();
            if is_constant {
                let flat_24 = std::iter::repeat_n("0.04167", 24)
                    .collect::<Vec<_>>()
                    .join(", ");
                ext_children.push(hares_input::hpxml::building::XmlNode {
                    name: "WeekdayScheduleFractions".to_string(),
                    attrs: HashMap::new(),
                    text: flat_24.clone(),
                    children: Vec::new(),
                });
                ext_children.push(hares_input::hpxml::building::XmlNode {
                    name: "WeekendScheduleFractions".to_string(),
                    attrs: HashMap::new(),
                    text: flat_24,
                    children: Vec::new(),
                });
                ext_children.push(hares_input::hpxml::building::XmlNode {
                    name: "MonthlyScheduleMultipliers".to_string(),
                    attrs: HashMap::new(),
                    text: std::iter::repeat_n("1.0", 12)
                        .collect::<Vec<_>>()
                        .join(", "),
                    children: Vec::new(),
                });
            }
            if let Some(sf) = sensible_frac {
                ext_children.push(hares_input::hpxml::building::XmlNode {
                    name: "FracSensible".to_string(),
                    attrs: HashMap::new(),
                    text: sf.to_string(),
                    children: Vec::new(),
                });
                ext_children.push(hares_input::hpxml::building::XmlNode {
                    name: "FracLatent".to_string(),
                    attrs: HashMap::new(),
                    text: (1.0 - sf).max(0.0).to_string(),
                    children: Vec::new(),
                });
            }
            if let Some(rf) = radiant_frac_toplevel_or_infilt {
                ext_children.push(hares_input::hpxml::building::XmlNode {
                    name: "FracRadiant".to_string(),
                    attrs: HashMap::new(),
                    text: rf.to_string(),
                    children: Vec::new(),
                });
            }
            plug_children.push(hares_input::hpxml::building::XmlNode {
                name: "extension".to_string(),
                attrs: HashMap::new(),
                text: String::new(),
                children: ext_children,
            });
        }

        details_children.push(hares_input::hpxml::building::XmlNode {
            name: "MiscLoads".to_string(),
            attrs: HashMap::new(),
            text: String::new(),
            children: vec![hares_input::hpxml::building::XmlNode {
                name: "PlugLoad".to_string(),
                attrs: HashMap::new(),
                text: String::new(),
                children: plug_children,
            }],
        });
    }

    // Inject a stochastic CookingRange event-based load when configured.
    // The HPXML resolver processes the `<Appliances><CookingRange>` node and
    // creates an EventBasedLoad equipment with the parameters below.
    // `event_probability_constant` controls stochastic behaviour via the
    // dwelling's hierarchical RNG stream: values in (0, 1) produce
    // seed-dependent event starts for reproducibility testing.
    if let Some(el) = &config.event_load {
        // The extension children name the resolver's passthrough spellings
        // exactly (the extension reader pushes each into the equipment's
        // raw config): the SI `active_power_w`, not the removed
        // `active_power_kw`: an in-memory tree never crosses the document
        // scan that rejects the removed element, so a stale name here would
        // drop the declared power onto the equipment's default silently.
        let mut extension_children: Vec<hares_input::hpxml::building::XmlNode> = vec![
            hares_input::hpxml::building::XmlNode {
                name: "active_power_w".to_string(),
                attrs: HashMap::new(),
                text: el.active_power_w.to_string(),
                children: Vec::new(),
            },
            hares_input::hpxml::building::XmlNode {
                name: "active_duration_s".to_string(),
                attrs: HashMap::new(),
                text: el.active_duration_s.to_string(),
                children: Vec::new(),
            },
            hares_input::hpxml::building::XmlNode {
                name: "cooldown_duration_s".to_string(),
                attrs: HashMap::new(),
                text: el.cooldown_duration_s.to_string(),
                children: Vec::new(),
            },
        ];

        // Emit column-based schedule sources when schedule columns were
        // appended to the ScheduleTimeSeries by build_synthetic_schedule.
        // The column index must match the position in the schedule's columns
        // vector exactly — parse_event_schedule_sources reads it as a usize.
        if let Some(col_idx) = event_window_schedule_col {
            extension_children.push(hares_input::hpxml::building::XmlNode {
                name: "event_window_schedule_col".to_string(),
                attrs: HashMap::new(),
                text: col_idx.to_string(),
                children: Vec::new(),
            });
        } else {
            extension_children.push(hares_input::hpxml::building::XmlNode {
                name: "event_window_source".to_string(),
                attrs: HashMap::new(),
                text: "constant".to_string(),
                children: Vec::new(),
            });
        }

        if let Some(col_idx) = event_probability_schedule_col {
            extension_children.push(hares_input::hpxml::building::XmlNode {
                name: "event_probability_source".to_string(),
                attrs: HashMap::new(),
                text: "column".to_string(),
                children: Vec::new(),
            });
            extension_children.push(hares_input::hpxml::building::XmlNode {
                name: "event_probability_schedule_col".to_string(),
                attrs: HashMap::new(),
                text: col_idx.to_string(),
                children: Vec::new(),
            });
        } else {
            extension_children.push(hares_input::hpxml::building::XmlNode {
                name: "event_probability_source".to_string(),
                attrs: HashMap::new(),
                text: "constant".to_string(),
                children: Vec::new(),
            });
            extension_children.push(hares_input::hpxml::building::XmlNode {
                name: "event_probability_constant".to_string(),
                attrs: HashMap::new(),
                text: el.event_probability.to_string(),
                children: Vec::new(),
            });
        }

        extension_children.extend([
            hares_input::hpxml::building::XmlNode {
                name: "sensible_gain_fraction".to_string(),
                attrs: HashMap::new(),
                text: el.sensible_gain_fraction.to_string(),
                children: Vec::new(),
            },
            hares_input::hpxml::building::XmlNode {
                name: "latent_gain_fraction".to_string(),
                attrs: HashMap::new(),
                text: el.latent_gain_fraction.to_string(),
                children: Vec::new(),
            },
        ]);
        // Add default schedule fractions so the HPXML resolver doesn't
        // compute annual energy from the bedroom-count formula (which
        // would override the explicitly-set per-cycle power/duration).
        // A constant 24-element schedule fraction vector gives uniform
        // distribution across the day.
        let flat_24 = std::iter::repeat_n("0.04167", 24)
            .collect::<Vec<_>>()
            .join(", ");
        extension_children.push(hares_input::hpxml::building::XmlNode {
            name: "WeekdayScheduleFractions".to_string(),
            attrs: HashMap::new(),
            text: flat_24.clone(),
            children: Vec::new(),
        });
        extension_children.push(hares_input::hpxml::building::XmlNode {
            name: "WeekendScheduleFractions".to_string(),
            attrs: HashMap::new(),
            text: flat_24,
            children: Vec::new(),
        });

        details_children.push(hares_input::hpxml::building::XmlNode {
            name: "Appliances".to_string(),
            attrs: HashMap::new(),
            text: String::new(),
            children: vec![hares_input::hpxml::building::XmlNode {
                name: "CookingRange".to_string(),
                attrs: HashMap::new(),
                text: String::new(),
                children: vec![
                    hares_input::hpxml::building::XmlNode {
                        name: "FuelType".to_string(),
                        attrs: HashMap::new(),
                        text: "electricity".to_string(),
                        children: Vec::new(),
                    },
                    hares_input::hpxml::building::XmlNode {
                        name: "RatedAnnualkWh".to_string(),
                        attrs: HashMap::new(),
                        text: "0".to_string(),
                        children: Vec::new(),
                    },
                    hares_input::hpxml::building::XmlNode {
                        name: "extension".to_string(),
                        attrs: HashMap::new(),
                        text: String::new(),
                        children: extension_children,
                    },
                ],
            }],
        });
    }

    let details_xml = hares_input::hpxml::building::XmlNode {
        name: "BuildingDetails".to_string(),
        attrs: HashMap::new(),
        text: String::new(),
        children: {
            // The bedroom count the TOML states: the build reads it
            // unconditionally (it sizes the water heater's tank and the
            // appliance energies; OCHRE's hpxml.py:263 reads the HPXML
            // field with a direct index), so the synthetic input carries
            // it like any other required field.
            details_children.push(hares_input::hpxml::building::XmlNode {
                name: "BuildingSummary".to_string(),
                attrs: HashMap::new(),
                text: String::new(),
                children: vec![hares_input::hpxml::building::XmlNode {
                    name: "BuildingConstruction".to_string(),
                    attrs: HashMap::new(),
                    text: String::new(),
                    children: vec![hares_input::hpxml::building::XmlNode {
                        name: "NumberofBedrooms".to_string(),
                        attrs: HashMap::new(),
                        text: config.geometry.number_of_bedrooms.to_string(),
                        children: Vec::new(),
                    }],
                }],
            });
            details_children
        },
    };

    let declared_zone_keys: Vec<hares_types::ZoneKey> = manifest
        .map(|manifest| manifest.zones.iter().map(|zone| zone.key.clone()).collect())
        .unwrap_or_default();
    let parse_zone_ref_for = |s: &str| -> hares_types::ZoneRef {
        if let Some(key) = declared_zone_keys.iter().find(|key| key.0 == s) {
            hares_types::ZoneRef::Modelled(key.clone())
        } else {
            parse_zone_ref(s)
        }
    };
    let mut boundaries: Vec<Boundary> = if let Some(boundary_configs) = &config.boundaries {
        boundary_configs
            .iter()
            .map(|bc| -> Result<Boundary> {
                let layers: Vec<MaterialLayer> = bc
                    .material_layers
                    .iter()
                    .map(|ml| MaterialLayer {
                        thickness_m: ml.thickness_m,
                        conductivity_w_m_k: ml.conductivity_w_m_k,
                        density_kg_m3: ml.density_kg_m3,
                        specific_heat_j_kg_k: ml.specific_heat_j_kg_k,
                    })
                    .collect();

                let r_value = bc.r_value_m2_k_w.or_else(|| {
                    if layers.is_empty() {
                        None
                    } else {
                        let total_r: f64 = layers
                            .iter()
                            .map(|l| l.thickness_m / l.conductivity_w_m_k)
                            .sum();
                        Some(total_r)
                    }
                });

                let exterior_override = if bc.exterior_solar_absorptance.is_none()
                    && bc.exterior_emittance.is_none()
                    && bc.exterior_roughness.is_none()
                    && bc.exterior_wind_factor.is_none()
                {
                    None
                } else {
                    Some(hares_input::hpxml::BoundaryExteriorOverride {
                        solar_absorptance: bc.exterior_solar_absorptance,
                        emittance: bc.exterior_emittance,
                        roughness: match &bc.exterior_roughness {
                            Some(raw) => Some(parse_surface_roughness(raw, &bc.id)?),
                            None => None,
                        },
                        wind_factor: bc.exterior_wind_factor,
                    })
                };

                Ok(Boundary {
                    exterior_override,
                    id: bc.id.clone(),
                    boundary_type: parse_boundary_type(&bc.boundary_type),
                    area_m2: bc.area_m2,
                    azimuth_deg: bc.azimuth_deg,
                    assembly_r_value_m2_k_w: r_value,
                    r_value_layers_m2_k_w: r_value.map(|r| vec![r]).unwrap_or_default(),
                    interior: parse_zone_ref_for(&bc.interior_zone),
                    exterior: parse_zone_ref_for(&bc.exterior_zone),
                    material_layers: layers,
                    construction_type: None,
                    finish_type: bc.outside_material.clone(),
                    insulation_details: None,
                    has_radiant_barrier: false,
                    solar_absorptance: bc.solar_absorptance,
                    emittance: bc.emittance,
                    tilt_deg: bc.tilt_deg,
                    framing_factor: None,
                    lut_boundary_name: None,
                    partition_finish: None,
                    conductive_door_link: None,
                    floor_or_ceiling: None,
                    perimeter_m: None,
                    perimeter_insulation_r_m2_k_w: None,
                    foundation_depth_m: None,
                    slab_spec: None,
                    foundation_wall_spec: None,
                    subsurface_area_m2: 0.0,
                })
            })
            .collect::<Result<Vec<_>>>()?
    } else {
        // Auto-generate a closed six-face thermal envelope from geometry
        // when no [[boundaries]] are specified.  Each face uses the
        // configured wall R-value and connects the conditioned zone to
        // outdoor (walls + roof) or ground (floor).
        //
        // Footprint is square (aspect ratio 1.0).  Ceiling height is
        // inferred from zone volume / floor area, both validated positive
        // above.
        let ceiling_height_m = config.geometry.zone_volume_m3 / config.geometry.floor_area_m2;
        let side_length_m = config.geometry.floor_area_m2.sqrt();
        let wall_area_m2 = side_length_m * ceiling_height_m;
        let r_value = config.materials.wall_r_value_m2_k_w;

        // Concrete-like default material layer for boundaries without
        // explicit [[boundaries.material_layers]] entries.  Provides
        // physically plausible thermal capacitance so the RC network has
        // higher-order dynamics rather than first-order RC decay.
        //
        // Use a fixed reference thickness d = 0.15 m and set effective
        // conductivity k = d / R so the single layer produces the target
        // R-value (d/k = R).  Density and specific_heat match concrete
        // (ASHRAE HoF 2021 Ch. 33, Table 1) giving thermal capacitance
        // C = ρ·c_p·d·A ≈ 317 kJ/(K·m²)·A.
        //
        // A fixed thickness keeps the diurnal-criterion sub-layer count
        // bounded: the split rule resolves every layer at three sub-layers
        // per diurnal penetration depth, so this layer splits to 15 nodes
        // per boundary at R = 2.0 (α = k/(ρ·c_p) with the derived k = 0.075
        // and the concrete constants ρ = 2400 kg/m³, c_p = 880 J/(kg·K)
        // gives δ_p ≈ 0.031 m), and the assembly's band-limited reduction
        // condenses the 15-node chain to the 5-node ladder fitted to the
        // layer's own diurnal response. This face is deeper than the reach
        // study's 3.05 penetration depths, so its fit's residual sits past
        // the 2 percent bound and the assembly counts it. The real-concrete
        // thickness d = R·k (k = 1.4, α ≈ 6.6e-7 m²/s) would split to 63.
        // The per-layer capacitance is identical regardless of k because
        // only d, ρ, and c_p control C; the six faces' 5 ladder nodes each
        // plus the zone air make 31 states.
        const DEFAULT_LAYER_THICKNESS_M: f64 = 0.15;
        let safe_r_value = r_value.max(1e-6);
        let effective_concrete_k = DEFAULT_LAYER_THICKNESS_M / safe_r_value;
        let make_concrete_layer = || MaterialLayer {
            thickness_m: DEFAULT_LAYER_THICKNESS_M,
            conductivity_w_m_k: effective_concrete_k,
            density_kg_m3: hares_physics::constants::CONCRETE_DENSITY_KG_M3,
            specific_heat_j_kg_k: hares_physics::constants::CONCRETE_CP_J_KG_K,
        };

        let make_wall = |id: &str, azimuth: f64| Boundary {
            exterior_override: None,
            id: id.to_string(),
            boundary_type: BoundaryType::Wall,
            area_m2: wall_area_m2,
            azimuth_deg: Some(azimuth),
            assembly_r_value_m2_k_w: Some(r_value),
            r_value_layers_m2_k_w: vec![r_value],
            interior: hares_types::ZoneRef::modelled("conditioned"),
            exterior: hares_types::ZoneRef::Outdoor,
            material_layers: vec![make_concrete_layer()],
            construction_type: None,
            finish_type: None,
            insulation_details: None,
            has_radiant_barrier: false,
            solar_absorptance: None,
            emittance: None,
            tilt_deg: Some(90.0),
            framing_factor: None,
            lut_boundary_name: None,
            partition_finish: None,
            conductive_door_link: None,
            floor_or_ceiling: None,
            perimeter_m: None,
            perimeter_insulation_r_m2_k_w: None,
            foundation_depth_m: None,
            slab_spec: None,
            foundation_wall_spec: None,
            subsurface_area_m2: 0.0,
        };

        let make_horizontal =
            |id: &str, btype: BoundaryType, ext_zone: hares_types::ZoneRef, tilt: f64| Boundary {
                exterior_override: None,
                id: id.to_string(),
                boundary_type: btype,
                area_m2: config.geometry.floor_area_m2,
                azimuth_deg: None,
                assembly_r_value_m2_k_w: Some(r_value),
                r_value_layers_m2_k_w: vec![r_value],
                interior: hares_types::ZoneRef::modelled("conditioned"),
                exterior: ext_zone,
                material_layers: vec![make_concrete_layer()],
                construction_type: None,
                finish_type: None,
                insulation_details: None,
                has_radiant_barrier: false,
                solar_absorptance: None,
                emittance: None,
                tilt_deg: Some(tilt),
                framing_factor: None,
                lut_boundary_name: None,
                partition_finish: None,
                conductive_door_link: None,
                floor_or_ceiling: None,
                perimeter_m: None,
                perimeter_insulation_r_m2_k_w: None,
                foundation_depth_m: None,
                slab_spec: None,
                foundation_wall_spec: None,
                subsurface_area_m2: 0.0,
            };

        vec![
            make_wall("wall-north", 0.0),
            make_wall("wall-east", 90.0),
            make_wall("wall-south", 180.0),
            make_wall("wall-west", 270.0),
            make_horizontal(
                "roof",
                BoundaryType::Roof,
                hares_types::ZoneRef::Outdoor,
                0.0,
            ),
            make_horizontal(
                "floor",
                BoundaryType::Floor,
                hares_types::ZoneRef::Ground,
                180.0,
            ),
        ]
    };

    // Validate the operable-window geometry before building the windows: a
    // declared operable fraction must be a fraction and a declared aperture
    // height must fit inside the storey.
    {
        let ceiling_height_m = config.geometry.zone_volume_m3 / config.geometry.floor_area_m2;
        for wc in config.windows.as_deref().unwrap_or(&[]) {
            if !wc.fraction_operable.is_finite() || !(0.0..=1.0).contains(&wc.fraction_operable) {
                return Err(HaresError::Dwelling(format!(
                    "window '{}': fraction_operable must be finite and in [0, 1], got {}",
                    wc.id, wc.fraction_operable
                )));
            }
            if let Some(height_m) = wc.height_m
                && (!height_m.is_finite() || height_m <= 0.0 || height_m > ceiling_height_m)
            {
                return Err(HaresError::Dwelling(format!(
                    "window '{}': height_m must be finite, positive and no greater than the \
                     ceiling height {ceiling_height_m}, got {height_m}",
                    wc.id
                )));
            }
        }
    }

    let windows: Vec<Window> = config
        .windows
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|wc| Window {
            id: wc.id.clone(),
            area_m2: wc.area_m2,
            azimuth_deg: wc.azimuth_deg,
            u_factor_w_m2_k: Some(wc.u_factor_w_m2_k),
            shgc: Some(wc.shgc),
            interior_shading_fraction: 1.0,
            winter_shading_fraction: 1.0,
            fraction_operable: wc.fraction_operable,
            exterior_shading_summer: 1.0,
            exterior_shading_winter: 1.0,
            attached_to_wall_id: wc.attached_to_wall_id.clone(),
            // The fixture's declared aperture height, else the solver's
            // OpenStudio-HPXML 4 ft default; synthetic windows declare no
            // geometric overhang.
            height: wc.height_m.map(WindowHeight::Configured),
            overhang: None,
        })
        .collect();

    // Mirror parsed-HPXML behavior by materializing each window as a boundary.
    // Without this, synthetic cases carry window metadata but never wire window
    // solar gains into the thermal solver.
    for win in &windows {
        boundaries.push(Boundary {
            exterior_override: None,
            id: win.id.clone(),
            boundary_type: BoundaryType::Window,
            area_m2: win.area_m2,
            azimuth_deg: win.azimuth_deg,
            assembly_r_value_m2_k_w: None,
            r_value_layers_m2_k_w: Vec::new(),
            interior: hares_types::ZoneRef::modelled("conditioned"),
            exterior: hares_types::ZoneRef::Outdoor,
            material_layers: Vec::new(),
            construction_type: None,
            finish_type: None,
            insulation_details: None,
            has_radiant_barrier: false,
            solar_absorptance: None,
            emittance: None,
            tilt_deg: Some(90.0),
            framing_factor: None,
            lut_boundary_name: None,
            partition_finish: None,
            conductive_door_link: None,
            floor_or_ceiling: None,
            perimeter_m: None,
            perimeter_insulation_r_m2_k_w: None,
            foundation_depth_m: None,
            slab_spec: None,
            foundation_wall_spec: None,
            subsurface_area_m2: 0.0,
        });
    }

    // Deduct window areas from host wall areas so the wall's opaque
    // conduction path uses only the actual opaque area.  Without this,
    // the wall and window areas are double-counted in the envelope,
    // inflating overall UA and producing biased heating/cooling loads.
    let mut wall_original_area: std::collections::HashMap<String, f64> =
        std::collections::HashMap::new();
    for win in &windows {
        if let Some(ref wall_id) = win.attached_to_wall_id
            && let Some(wall) = boundaries.iter_mut().find(|b| b.id == *wall_id)
        {
            wall_original_area
                .entry(wall_id.clone())
                .or_insert(wall.area_m2);
            wall.area_m2 -= win.area_m2;
            if wall.area_m2 < 0.0 {
                tracing::warn!(
                    window_id = %win.id,
                    host_wall_id = %wall_id,
                    window_area_m2 = win.area_m2,
                    host_wall_original_area_m2 = *wall_original_area.get(wall_id).unwrap_or(&0.0),
                    "Window area exceeds host wall area; clamping wall opaque area to 0.0"
                );
                wall.area_m2 = 0.0;
            }
        }
    }

    // The deduction's gross-area record on each host wall: the subsurface
    // area the windows took, capped at the wall's declared area the same
    // way the HPXML path caps it (a clamped net of 0.0 keeps the recovered
    // gross `area_m2 + subsurface_area_m2` at the wall's declared area).
    for (wall_id, original_area_m2) in &wall_original_area {
        if let Some(wall) = boundaries.iter_mut().find(|b| b.id == *wall_id) {
            wall.subsurface_area_m2 = original_area_m2 - wall.area_m2;
        }
    }

    // Boundary area >= 0 is physics (a negative area is invalid input):
    // a typed error. The wall + window reconstruction is an assembler
    // identity: a debug-build check.
    for boundary in &boundaries {
        if boundary.area_m2 < 0.0 {
            return Err(HaresError::Dwelling(format!(
                "boundary {} has negative area_m2 = {}",
                boundary.id, boundary.area_m2
            )));
        }
    }
    #[cfg(debug_assertions)]
    for boundary in &boundaries {
        if matches!(
            boundary.boundary_type,
            BoundaryType::Window | BoundaryType::Skylight
        ) {
            continue;
        }
        let attached_window_area: f64 = windows
            .iter()
            .filter(|w| w.attached_to_wall_id.as_deref() == Some(boundary.id.as_str()))
            .map(|w| w.area_m2)
            .sum();
        if attached_window_area > 0.0 {
            let reconstructed_original = boundary.area_m2 + attached_window_area;
            if let Some(&stored_original) = wall_original_area.get(&boundary.id) {
                if boundary.area_m2 > 0.0 {
                    // Normal case: opaque area remaining, so reconstructed
                    // should equal stored original.
                    assert!(
                        (reconstructed_original - stored_original).abs() < 1e-9,
                        "boundary {}: reconstructed original {reconstructed_original} != stored original {stored_original}",
                        boundary.id
                    );
                } else {
                    // Clamped case: reconstructed will be >= stored original
                    // because window area exceeded wall area.
                    assert!(
                        reconstructed_original >= stored_original - 1e-9,
                        "boundary {}: reconstructed original {reconstructed_original} < stored original {stored_original}",
                        boundary.id
                    );
                }
            }
        }
    }

    // Verify the synthetic building has a closed thermal envelope, in every
    // build profile. A single-boundary envelope (the old one-boundary
    // default) is an open, non-physical geometry: a zone with positive
    // volume must carry at least two of the three structural face categories
    // (Wall, Roof, Floor). This is the production constructor for every
    // synthetic-TOML dwelling, so an open envelope is a Dwelling error, not
    // a diagnostic.
    if config.geometry.zone_volume_m3 > 0.0 {
        // Only the zone's own faces with area close it. A foundation wall
        // or rim joist is a wall and a slab is a floor; a door or window is
        // an opening in a face, not a face.
        let closes_with = |categories: &[BoundaryType]| {
            boundaries.iter().any(|b| {
                b.interior.is_modelled("conditioned")
                    && b.area_m2 > 0.0
                    && categories.contains(&b.boundary_type)
            })
        };
        let has_wall = closes_with(&[
            BoundaryType::Wall,
            BoundaryType::FoundationWall,
            BoundaryType::RimJoist,
        ]);
        let has_roof = closes_with(&[BoundaryType::Roof]);
        let has_floor = closes_with(&[BoundaryType::Floor, BoundaryType::Slab]);
        let face_categories =
            usize::from(has_wall) + usize::from(has_roof) + usize::from(has_floor);
        if face_categories < 2 {
            return Err(HaresError::Dwelling(format!(
                "synthetic zone 'Conditioned' (zone_volume_m3 = {}) has an open thermal \
                 envelope: at least two of the three face categories must be present \
                 (Wall: {}, Roof: {}, Floor: {}); add the missing boundaries",
                config.geometry.zone_volume_m3, has_wall, has_roof, has_floor
            )));
        }
    }

    #[cfg(feature = "observe")]
    {
        for boundary in &boundaries {
            if matches!(
                boundary.boundary_type,
                BoundaryType::Window | BoundaryType::Skylight
            ) {
                continue;
            }
            let window_area: f64 = windows
                .iter()
                .filter(|w| w.attached_to_wall_id.as_deref() == Some(boundary.id.as_str()))
                .map(|w| w.area_m2)
                .sum();
            let original_area = boundary.area_m2 + window_area;
            if original_area > 0.0 {
                let wwr = window_area / original_area;
                tracing::debug!(
                    boundary_id = %boundary.id,
                    window_to_wall_ratio = wwr,
                    opaque_area_m2 = boundary.area_m2,
                    window_area_m2 = window_area,
                    "Per-boundary WWR diagnostic"
                );
            }
        }
    }

    {
        // Verify that explicit HVAC capacity is positive and finite relative
        // to floor area. The ratio is not clamped to a tight residential band
        // because synthetic test fixtures use deliberately extreme values
        // (e.g. 500 kBTU/h for stress testing). Autosized capacity
        // (hvac_capacity_w = None) is validated by the autosizer's internal
        // invariants instead. Fixture-config input: a typed error.
        if let Some(capacity_w) = heating_capacity_btu_h.map(conv::power_btu_h_to_w)
            && capacity_w > 0.0
        {
            if !capacity_w.is_finite() {
                return Err(HaresError::Dwelling(
                    "synthetic building explicit hvac_capacity_w is NaN or infinite".to_string(),
                ));
            }
            let w_per_m2 = capacity_w / floor_area;
            if !(w_per_m2 > 0.0 && w_per_m2.is_finite()) {
                return Err(HaresError::Dwelling(format!(
                    "synthetic building with floor_area_m2 = {floor_area} has explicit \
                     hvac_capacity_w = {capacity_w:.0} W → {w_per_m2:.1} W/m², which is \
                     non-positive or non-finite"
                )));
            }
        }
    }

    // Build 24-hour setpoint vectors when setpoints are configured. An
    // hourly schedule overrides its side's constant; the constant stands
    // when the schedule is absent. A schedule hour may carry its side's
    // disabled setpoint (hares-physics::constants::{HEATING,
    // COOLING}_DISABLED_SETPOINT_C): the off-state the thermostat's own
    // schedule-override path installs, so the hour declares the side off.
    let (heating_weekday, cooling_weekday) = if let Some(sp) = &config.setpoints {
        let heating = if let Some(ref schedule) = sp.heating_schedule_c {
            Some(schedule.clone())
        } else {
            sp.heating_c.map(|t| vec![t; 24])
        };
        let cooling = if let Some(ref schedule) = sp.cooling_schedule_c {
            Some(schedule.clone())
        } else {
            Some(vec![sp.cooling_c; 24])
        };
        (heating, cooling)
    } else {
        (None, None)
    };

    // BESTEST/ASHRAE 140 specifies constant ACH -- no weather-dependent model.
    let infiltration_constant_ach = config.infiltration.as_ref().map(|inf| inf.ach);

    let wall_ids: Vec<String> = boundaries
        .iter()
        .filter(|b| {
            !matches!(
                b.boundary_type,
                BoundaryType::Window | BoundaryType::Skylight
            )
        })
        .map(|b| b.id.clone())
        .collect();

    let site_location = &config.simulation.site_location;
    // Generated weather keeps the legacy Denver defaults; an EPW-backed
    // fixture leaves undeclared site fields unset so the resolver reports
    // the weather file's own header as their source.
    let keep_legacy_site = config.weather.epw_path.is_none();
    let mut building = Building {
        site: Site {
            elevation_m: site_location
                .elevation_m
                .or(keep_legacy_site.then_some(SYNTHETIC_SITE_ELEVATION_M)),
            site_type: config.site_type,
            shielding_of_home: None,
            latitude_deg: site_location
                .latitude_deg
                .or(keep_legacy_site.then_some(SYNTHETIC_SITE_LATITUDE_DEG)),
            longitude_deg: site_location
                .longitude_deg
                .or(keep_legacy_site.then_some(SYNTHETIC_SITE_LONGITUDE_DEG)),
            utc_offset_h: site_location.utc_offset_h,
            dst_observed: None,
            dst_window: None,
        },
        zones: vec![Zone {
            key: hares_types::ZoneKey::from("conditioned"),
            kind: hares_types::SpaceKind::Indoor,
            conditioning: hares_types::Conditioning::Conditioned,
            display_name: None,
            residual_partition_mass_area_m2: None,
            floor_area_m2: Some(floor_area),
            volume_m3: Some(config.geometry.zone_volume_m3),
            attached_wall_ids: wall_ids,
            duct_systems: Vec::new(),
            vented: false,
            ventilation_ach: None,
            ventilation_sla: None,
            height_m: None,
            hpxml_location: None,
            infiltration_weight: None,
            ventilation_flow_m3_s: None,
            ventilation_schedule_column: None,
            heating_setpoint_c: None,
            cooling_setpoint_c: None,
        }],
        boundaries,
        windows,
        skylights: Vec::new(),
        infiltration_ach50: None,
        infiltration_cfm50: None,
        infiltration_ach_natural: None,
        infiltration_cfm_natural: None,
        infiltration_ela_cm2: None,
        infiltration_constant_ach,
        hvac_capacity_w: heating_capacity_btu_h.map(conv::power_btu_h_to_w),
        seer2: None,
        hspf2: None,
        water_heater_setpoint_c: None,
        heating_weekday_setpoints_c: heating_weekday.clone(),
        heating_weekend_setpoints_c: heating_weekday,
        cooling_weekday_setpoints_c: cooling_weekday.clone(),
        cooling_weekend_setpoints_c: cooling_weekday,
        battery_round_trip_efficiency: None,
        pv_tilt_deg: None,
        electric_panels: Vec::new(),
        conditioned_volume_m3: config.geometry.zone_volume_m3,
        // The synthetic house is one conditioned zone on one storey.
        ceiling_height_m: config.geometry.zone_volume_m3 / config.geometry.floor_area_m2,
        // The fan's flow-schedule column: the schedule build expanded the
        // fixture's `[ventilation] flow_schedule_m3_s` to per-step values
        // and this index is the column's position, the one the thermal
        // solver's configuration reads the per-step fan rate through.
        ventilation_flow_schedule_col,
        // The schedule's distinct non-zero rates, sorted: the thermal
        // solver's discretized flow variants are built from exactly this set,
        // so a per-step schedule read always names a variant.
        ventilation_flow_schedule_values,
        // The fan flow's combination mode: Quadrature unless the fixture's
        // `[ventilation]` table declares `combination = "additive"`.
        ventilation_flow_schedule_combination,
        infiltration_height_m: None,
        floors_above_grade: 1.0,
        has_flue_or_chimney: None,
        foundation_name: None,
        conditioned_foundation_merged: false,
        conditioned_garage_merged: false,
        residential_facility_type: None,
        temperature_capacitance_multiplier: config
            .geometry
            .mass_multiplier
            .unwrap_or(hares_envelope::boundary_rc::TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT),
        defrost_model_type: None,
        hvac_deadband_c: config.hvac.deadband_c,
        climate_zone_iecc: None,
        soil_conductivity_w_m_k: hares_physics::ground::DEFAULT_SOIL_CONDUCTIVITY_W_M_K,
        soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
        soil_volumetric_heat_capacity_j_m3_k: None,
        unavailable_periods: Vec::new(),
        details_xml,
        parse_warnings: Vec::new(),
        eri_calculation_version: None,
        doorways: Vec::new(),
        space_manual_j_inputs: Vec::new(),
        building_manual_j_inputs: hares_input::hpxml::building::ManualJDesignInputs::default(),
        occupancy_bindings: Vec::new(),
        has_zone_manifest: false,
    };
    if let Some(manifest) = manifest {
        hares_input::apply_zone_manifest(&mut building, manifest)?;
    }

    // Post-construction debug assertions: verify ranges hold in the built object
    // to catch internal construction bugs.  These are redundant with the
    // pre-construction validation above but guard against regressions where
    // downstream code mangles the validated values.
    #[cfg(debug_assertions)]
    {
        for boundary in &building.boundaries {
            if matches!(
                boundary.boundary_type,
                BoundaryType::Window | BoundaryType::Skylight
            ) {
                continue;
            }
            if let Some(r_value) = boundary.assembly_r_value_m2_k_w {
                assert!(
                    r_value > 0.0,
                    "boundary {} assembly_r_value_m2_k_w must be positive after construction, got {r_value}",
                    boundary.id
                );
            }
            for layer in &boundary.material_layers {
                if layer.thickness_m > 0.0 {
                    assert!(
                        layer.conductivity_w_m_k > 0.0,
                        "boundary {} material layer conductivity_w_m_k must be positive, got {}",
                        boundary.id,
                        layer.conductivity_w_m_k
                    );
                }
                assert!(
                    layer.density_kg_m3 >= 0.0,
                    "boundary {} material layer density_kg_m3 must be non-negative, got {}",
                    boundary.id,
                    layer.density_kg_m3
                );
                assert!(
                    layer.specific_heat_j_kg_k >= 0.0,
                    "boundary {} material layer specific_heat_j_kg_k must be non-negative, got {}",
                    boundary.id,
                    layer.specific_heat_j_kg_k
                );
            }
        }
        for window in &building.windows {
            assert!(
                0.0 <= window.shgc.unwrap_or(0.0) && window.shgc.unwrap_or(0.0) <= 1.0,
                "window {} SHGC = {:?} out of [0, 1] range after construction",
                window.id,
                window.shgc
            );
            if let Some(u) = window.u_factor_w_m2_k {
                assert!(
                    u > 0.0,
                    "window {} U-factor must be positive after construction, got {u}",
                    window.id
                );
            }
        }
    }

    Ok(building)
}

/// Resolve the generated weather's site location and timezone provenance: the
/// declared `[simulation.site_location]` fields over the legacy Denver
/// fallback, resolved through the same site-location resolver the dwelling
/// uses.
///
/// The blueprint later resolves the same site at assembly; both calls feed the
/// shared resolver the override over the same fallback, and the synthetic site
/// test pins their agreement.
fn resolve_generated_site_location(
    site_location: &SiteLocationOverride,
) -> (SiteLocation, WeatherTimezoneSource) {
    // Fold the override over the fallback before resolution so only one
    // coordinate source is present and no spurious disagreement is recorded.
    let merged = SiteLocationOverride {
        latitude_deg: Some(
            site_location
                .latitude_deg
                .unwrap_or(SYNTHETIC_SITE_LATITUDE_DEG),
        ),
        longitude_deg: Some(
            site_location
                .longitude_deg
                .unwrap_or(SYNTHETIC_SITE_LONGITUDE_DEG),
        ),
        elevation_m: Some(
            site_location
                .elevation_m
                .unwrap_or(SYNTHETIC_SITE_ELEVATION_M),
        ),
        utc_offset_h: site_location.utc_offset_h,
    };
    let site = hares_input::hpxml::Site {
        elevation_m: None,
        site_type: None,
        shielding_of_home: None,
        latitude_deg: None,
        longitude_deg: None,
        utc_offset_h: None,
        dst_observed: None,
        dst_window: None,
    };
    let weather = WeatherMeta {
        location: "Synthetic".to_string(),
        latitude: 0.0,
        longitude: 0.0,
        timezone_offset_h: 0.0,
        elevation_m: 0.0,
        wf_allows_leap_years: true,
        source_step_secs: 3600,
        record_label: hares_input::RecordLabel::IntervalEnd,
        stamp_convention: hares_input::StampConvention::Standard,
        data_period: hares_input::DataPeriod::complete_year(),
        has_embedded_location: false,
        station_wmo: None,
        dst_dates: WeatherDstDates::Absent,
        pressure_source: PressureSource::Explicit,
        timezone_source: WeatherTimezoneSource::CoordinateDerived,
    };
    let resolved = hares_input::resolve_site_location(&site, &weather, &merged);
    // The merged override is the only declared source, so any other resolved
    // offset came from the coordinate lookup or longitude fallback.
    let timezone_source = if resolved.utc_offset_source == hares_input::FieldSource::CallerOverride
    {
        WeatherTimezoneSource::Explicit
    } else {
        WeatherTimezoneSource::CoordinateDerived
    };
    (resolved, timezone_source)
}

/// Local standard-time timestamp for generated-weather hour index `hour`
/// on the non-leap reference year the generator's day-of-year indexing uses.
fn synthetic_hour_datetime(
    utc_offset: chrono::FixedOffset,
    hour: u32,
) -> chrono::DateTime<chrono::FixedOffset> {
    use chrono::{NaiveDate, TimeZone};
    let day_of_year = hour / 24 + 1;
    let date = NaiveDate::from_yo_opt(2023, day_of_year)
        .expect("generated-weather hour index maps to a day of the reference year");
    let naive = date
        .and_hms_opt(hour % 24, 0, 0)
        .expect("hour-of-day is in 0..24");
    utc_offset
        .from_local_datetime(&naive)
        .single()
        .expect("a fixed UTC offset maps one local instant")
}

/// Spencer (1971) solar altitude for one generated-weather hour, evaluated at
/// the row's local standard wall time through the shared solar model.
fn solar_altitude_precomputed(
    geometry: &SolarSiteGeometry,
    utc_offset: chrono::FixedOffset,
    hour: u32,
) -> f64 {
    let day_of_year = hour / 24 + 1;
    let local_datetime = synthetic_hour_datetime(utc_offset, hour);
    solar_position_precomputed(geometry, local_datetime, day_of_year).altitude_deg
}

/// Spencer (1971) solar altitude [degrees] for one generated-weather hour at
/// the given coordinates and standard-time UTC offset.
///
/// # Errors
///
/// [`HaresError::Dwelling`] when `utc_offset_h` is outside the valid range.
#[cfg(test)]
fn solar_altitude_spencer(
    latitude_deg: f64,
    longitude_deg: f64,
    utc_offset_h: f64,
    hour: u32,
) -> Result<f64> {
    let utc_offset = super::blueprint::checked_offset(utc_offset_h)?;
    let geometry = SolarSiteGeometry::new(latitude_deg, longitude_deg);
    Ok(solar_altitude_precomputed(&geometry, utc_offset, hour))
}

pub(crate) fn build_synthetic_weather(
    config: &SyntheticTomlConfig,
    toml_path: &Path,
) -> super::Result<WeatherTimeSeries> {
    if let Some(ground_temp_c) = config.weather.ground_temp_c
        && !ground_temp_c.is_finite()
    {
        return Err(HaresError::Dwelling(format!(
            "weather.ground_temp_c must be finite, got {ground_temp_c}"
        )));
    }
    if let Some(epw_rel) = &config.weather.epw_path {
        let base_dir = toml_path.parent().unwrap_or(Path::new("."));
        let epw_path = base_dir.join(epw_rel);
        let mut weather = hares_input::parse_epw(&epw_path)
            .map_err(|err| hares_types::HaresError::Io(format!("EPW load failed: {err}")))?;
        if let Some(ground_temp_c) = config.weather.ground_temp_c {
            weather.ground_temp_c = vec![ground_temp_c; weather.ground_temp_c.len()];
        }
        return Ok(weather);
    }

    let n = 8760usize;
    let site_location = &config.simulation.site_location;
    let (resolved_site, timezone_source) = resolve_generated_site_location(site_location);
    let meta = WeatherMeta {
        location: "Synthetic".to_string(),
        latitude: resolved_site.latitude_deg,
        longitude: resolved_site.longitude_deg,
        timezone_offset_h: resolved_site.utc_offset_h,
        elevation_m: resolved_site.elevation_m,
        wf_allows_leap_years: true,
        source_step_secs: 3600,
        record_label: hares_input::RecordLabel::IntervalEnd,
        stamp_convention: hares_input::StampConvention::Standard,
        data_period: hares_input::DataPeriod::complete_year(),
        has_embedded_location: true,
        station_wmo: None,
        dst_dates: WeatherDstDates::Absent,
        pressure_source: PressureSource::Explicit,
        timezone_source,
    };
    let solar_utc_offset = super::blueprint::checked_offset(meta.timezone_offset_h)?;
    let solar_geometry = SolarSiteGeometry::new(meta.latitude, meta.longitude);

    let outdoor_temp_c = config.weather.outdoor_temp_c;
    let dew_point_c = config.weather.dew_point_c;

    // Compute clear-sky horizontal IR from Berdahl-Martin emissivity.
    //
    // ε_clear = 0.758 + 0.521·(T_dp/100) + 0.625·(T_dp/100)²
    // IR_horizontal = ε_clear · σ · T_air_K⁴
    //
    // With sky_cover = 0 (clear sky) this is the correct downwelling LWR.
    // The previous value of 300 W/m² was inconsistent with clear sky at
    // typical BESTEST winter conditions (Denver, ~0 °C) where IR ≈ 180–200 W/m².
    //
    // Quadratic functional form: Martin & Berdahl (1984), Solar Energy
    // 33(3/4):321-336. Coefficient values 0.758 / 0.521 / 0.625 are the
    // recalibrated set from Li, Jiang & Coimbra (2017), Solar Energy 144:40-48,
    // as used by EnergyPlus (Engineering Reference, Sky Radiation Modeling).
    let eps_clear = hares_input::berdahl_martin_sky_emissivity(dew_point_c);
    let t_air_k = outdoor_temp_c + hares_input::KELVIN_OFFSET_C;
    let t_air_k2 = t_air_k * t_air_k;
    let horizontal_ir_w_m2 = eps_clear * hares_input::STEFAN_BOLTZMANN * (t_air_k2 * t_air_k2);

    // Compute sky temperature from the IR we just computed, using the same
    // Stefan-Boltzmann inversion as the EPW/TMY3 pipeline.
    //
    // T_sky = (IR / σ)^0.25 − 273.15
    //
    // This ensures sky_temp_c and horizontal_infrared_w_m2 are physically
    // consistent with each other and with opaque_sky_cover = 0.0.
    // The previous code set sky_temp_c = outdoor_temp_c, which eliminated ALL
    // longwave radiative cooling to the sky — the clear sky is typically
    // 10–30 °C colder than ambient air.
    //
    // Cite: Clark, G. and Allen, C. (1978), "The Estimation of Atmospheric
    // Radiation for Clear and Cloudy Skies", Proc. 2nd National Passive Solar
    // Conference, pp. 675-678.
    // Cite: EnergyPlus WeatherManager.cc:3113 (sky temp recomputation).
    let sky_temp_c = hares_input::compute_sky_temp_c(
        horizontal_ir_w_m2,
        outdoor_temp_c,
        dew_point_c,
        50.0, // rel_humidity_pct — not used (IR path always active for synthetic)
        0.0,  // opaque_sky_cover = 0 (clear sky)
        hares_input::SkyTempModel::default(),
    );

    // Clear-sky solar irradiance via the ASHRAE 2013 model.
    //
    // When clear_sky_solar is enabled (default) and no EPW path is provided,
    // compute GHI, DNI, and DHI for all 8760 hours using the Spencer (1971)
    // solar geometry and the ASHRAE HoF 2013 clear-sky model.
    // Cite: Spencer, J.W. (1971), Search 2(5):172.
    // Cite: ASHRAE HoF 2013 Ch.33 Table 9.8.
    let (ghi_w_m2, dni_w_m2, dhi_w_m2) = if config.weather.clear_sky_solar {
        let beam_tau = config.weather.beam_optical_depth.unwrap_or(0.556); // ASHRAE HoF 2013 Ch.33 Table 9.8
        let diffuse_tau = config.weather.diffuse_optical_depth.unwrap_or(2.0); // ASHRAE HoF 2013 Ch.33 Table 9.8

        let mut ghi = Vec::with_capacity(n);
        let mut dni = Vec::with_capacity(n);
        let mut dhi = Vec::with_capacity(n);

        for hour in 0..n {
            let day_of_year = (hour / 24) as u32 + 1;
            let altitude_deg =
                solar_altitude_precomputed(&solar_geometry, solar_utc_offset, hour as u32);
            let (dni_val, dhi_val, ghi_val) = hares_physics::solar::clear_sky_irradiance_params(
                day_of_year,
                altitude_deg,
                beam_tau,
                diffuse_tau,
            );
            ghi.push(ghi_val);
            dni.push(dni_val);
            dhi.push(dhi_val);
        }

        (ghi, dni, dhi)
    } else {
        (vec![0.0; n], vec![0.0; n], vec![0.0; n])
    };

    // Debug-build checks of the closed-form generator's identities: the
    // GHI decomposition (GHI = DNI·cos(zenith) + DHI) and the all-zero-GHI
    // clear-sky guard are properties of the generator, not of any input.
    #[cfg(debug_assertions)]
    {
        // Invariant: if GHI[t] > 0, then DNI[t] ≥ 0, DHI[t] ≥ 0, and
        // GHI ≈ DNI × cos(zenith) + DHI within tolerance.
        for hour in 0..n {
            if ghi_w_m2[hour] > 0.0 {
                let altitude_deg =
                    solar_altitude_precomputed(&solar_geometry, solar_utc_offset, hour as u32);
                let zenith_deg = 90.0 - altitude_deg;
                let ghi_check =
                    dni_w_m2[hour] * libm::cos(zenith_deg.to_radians()) + dhi_w_m2[hour];
                assert!(
                    dni_w_m2[hour] >= 0.0,
                    "step {hour}: DNI ({}) is negative while GHI > 0",
                    dni_w_m2[hour]
                );
                assert!(
                    dhi_w_m2[hour] >= 0.0,
                    "step {hour}: DHI ({}) is negative while GHI > 0",
                    dhi_w_m2[hour]
                );
                assert!(
                    (ghi_w_m2[hour] - ghi_check).abs() < 1e-6,
                    "step {hour}: GHI ({}) ≠ DNI·cos(zenith) + DHI ({})",
                    ghi_w_m2[hour],
                    ghi_check,
                );
            }
        }
        // Warn if all 8760 GHI values are zero: the clear-sky model was not integrated.
        let all_zero = ghi_w_m2.iter().all(|&v| v < f64::EPSILON);
        assert!(
            !all_zero || !config.weather.clear_sky_solar,
            "all 8760 GHI values are zero — clear-sky solar model not integrated"
        );
    }

    #[cfg(feature = "observe")]
    {
        let mut daily_ghi_sum = 0.0_f64;
        let mut daily_count = 0_u32;
        let mut peak_dni = 0.0_f64;
        let mut ghi_daily_means: Vec<f64> = Vec::with_capacity(365);
        for hour in 0..n {
            daily_ghi_sum += ghi_w_m2[hour];
            daily_count += 1;
            peak_dni = peak_dni.max(dni_w_m2[hour]);
            if daily_count == 24 {
                ghi_daily_means.push(daily_ghi_sum / 24.0);
                daily_ghi_sum = 0.0;
                daily_count = 0;
            }
        }
        let ghi_mean_daily = ghi_daily_means.iter().sum::<f64>() / ghi_daily_means.len() as f64;
        tracing::info!(
            weather.solar.ghi_mean_daily = ghi_mean_daily,
            weather.solar.peak_dni = peak_dni,
            n_hours = n,
            "synthetic clear-sky solar telemetry"
        );
    }

    // Diurnal temperature model.
    //
    // T(hour) = T_mean + A_effective × sin(2π × (hour_of_day − 6 − t_lag) / 24)
    //
    // The sin wave peaks at hour_of_day = 12 + t_lag (solar noon + thermal lag),
    // which for the default t_lag = 2.5 h gives a peak at 14:30 local time.
    // This matches the observed 2–3 h lag between peak solar irradiance and
    // peak air temperature (ASHRAE HoF 2021 Ch.14 §4 Table 14.6).
    //
    // Seasonal amplitude envelope:
    //   A_effective = A_base × [1 + B × cos(2π × (doy − 172) / 365)]
    // where doy 172 = June 21 (summer solstice) and B controls seasonal modulation.
    // With B > 0, summer diurnal amplitude exceeds winter amplitude.
    // The cos peaks at the solstice (1 + B) and troughs at the winter
    // solstice (1 − B). ASHRAE HoF 2021 Ch.14 §4.
    //
    // Ticket T-0189 specified sin(2π × (hour − t_lag − 12) / 24) which would
    // place the peak at hour 18 + t_lag (~20:30), inconsistent with the
    // invariant that the peak should fall in hours 13–17. The constant 12 was
    // corrected to 6 so the peak occurs at solar noon + lag.
    let diurnal_amp = config.weather.diurnal_amplitude_c;
    let thermal_lag_h = config.weather.thermal_lag_h;
    let seasonal_mod = config.weather.seasonal_modulation;
    let dry_bulb_c: Vec<f64> = if diurnal_amp > 0.0 {
        (0..n)
            .map(|hour| {
                let day_of_year = (hour / 24) as u32 + 1; // 1-based day-of-year
                let hour_of_day = (hour % 24) as f64;
                // Seasonal amplitude envelope: peak at summer solstice (doy 172).
                // cos(TAU * (doy − 172) / 365) = 1 at doy 172, −1 at doy 355.
                let season_factor = 1.0
                    + seasonal_mod
                        * libm::cos(std::f64::consts::TAU * (day_of_year as f64 - 172.0) / 365.0);
                let a_effective = diurnal_amp * season_factor;
                outdoor_temp_c
                    + a_effective
                        * libm::sin(
                            std::f64::consts::TAU * (hour_of_day - 6.0 - thermal_lag_h) / 24.0,
                        )
            })
            .collect()
    } else {
        vec![outdoor_temp_c; n]
    };

    // Invariant: if diurnal amplitude > 0, the output must have non-zero
    // variance (the diurnal model produced actual variation) and the daily
    // peak must fall in the afternoon. Properties of the closed-form
    // generator: unit tests (`synthetic_weather_*`), not a per-build check.
    #[cfg(feature = "observe")]
    {
        let mut daily_ranges: Vec<f64> = Vec::with_capacity(365);
        let mut daily_peak_hours: Vec<u32> = Vec::with_capacity(365);
        for day in 0..365 {
            let day_start = day * 24;
            let day_end = (day_start + 24).min(n);
            if day_end <= day_start {
                continue;
            }
            let day_slice = &dry_bulb_c[day_start..day_end];
            let min = day_slice.iter().copied().fold(f64::INFINITY, f64::min);
            let max = day_slice.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            daily_ranges.push(max - min);
            let peak_idx = day_slice
                .iter()
                .enumerate()
                .fold(0, |idx, (i, &v)| if v > day_slice[idx] { i } else { idx });
            daily_peak_hours.push(peak_idx as u32);
        }
        let mean_daily_range = daily_ranges.iter().sum::<f64>() / daily_ranges.len() as f64;
        let mode_peak_hour = {
            let mut counts: [u32; 24] = [0; 24];
            for &h in &daily_peak_hours {
                if (h as usize) < 24 {
                    counts[h as usize] += 1;
                }
            }
            counts
                .iter()
                .enumerate()
                .fold(0, |best, (i, &c)| if c > counts[best] { i } else { best })
        };
        tracing::info!(
            weather.dry_bulb.daily_range = mean_daily_range,
            weather.dry_bulb.hour_of_peak = mode_peak_hour,
            diurnal_amplitude_c = diurnal_amp,
            thermal_lag_h = thermal_lag_h,
            seasonal_modulation = seasonal_mod,
            "synthetic dry-bulb diurnal telemetry"
        );
    }

    // Ground temperature: temporal mean of the dry-bulb series.
    //
    // Recomputes ground_temp_c from the actual time-varying dry_bulb series
    // so the deep-ground approximation tracks the true annual mean when a
    // diurnal profile is active. The Kusuda-Achenbach zero-amplitude limit
    // T(z,t) → T̄_s applies to the actual series, not the config constant.
    // Cite: Kusuda, T. and Achenbach, P.R. (1965), ASHRAE Trans. 71(1):61-74.
    let temporal_mean_c = dry_bulb_c.iter().sum::<f64>() / dry_bulb_c.len() as f64;
    let ground_temp_c = config.weather.ground_temp_c.unwrap_or(temporal_mean_c);

    Ok(WeatherTimeSeries {
        meta,
        design_conditions: None,
        stamps: Vec::new(),
        dry_bulb_c,
        dew_point_c: vec![dew_point_c; n],
        rel_humidity_pct: vec![config.weather.rel_humidity_pct; n],
        pressure_kpa: vec![config.weather.pressure_kpa; n],
        ghi_w_m2,
        dni_w_m2,
        dhi_w_m2,
        wind_speed_m_s: vec![0.0; n],
        wind_dir_deg: vec![0.0; n],
        opaque_sky_cover: vec![0.0; n],
        horizontal_infrared_w_m2: vec![horizontal_ir_w_m2; n],
        sky_temp_c: vec![sky_temp_c; n],
        ground_temp_c: vec![ground_temp_c; n],
        liquid_precip_m: vec![0.0; n],
        surface_albedo: None,
    })
}

/// Result of building a synthetic schedule, including optional column indices
/// for event-load schedule data that must be communicated to
/// `build_synthetic_building` so the HPXML extension XML emits matching
/// `ColumnRef` indices.
pub(crate) struct SyntheticScheduleResult {
    pub(crate) schedule: ScheduleTimeSeries,
    /// Column index for the event window schedule in the per-step columns, if
    /// `event_load.event_window_schedule` was provided.
    pub(crate) event_window_schedule_col: Option<usize>,
    /// Column index for the event probability schedule in the per-step columns,
    /// if `event_load.event_probability_schedule` was provided.
    pub(crate) event_probability_schedule_col: Option<usize>,
    /// Column index for the mechanical ventilation fan's flow schedule in
    /// the per-step columns, if the `[ventilation]` table was provided.
    pub(crate) ventilation_flow_schedule_col: Option<usize>,
    /// Column index for the operable-window opening-fraction schedule in the
    /// per-step columns, if `[natural_ventilation] open_fraction_schedule`
    /// was provided.
    pub(crate) natural_ventilation_schedule_col: Option<usize>,
    /// Column index for the per-step heating setpoint in the schedule
    /// columns, if `setpoints.heating_ramp_hours` was provided.
    pub(crate) heating_setpoint_schedule_col: Option<usize>,
}

/// The number of timestep rows after which both the civil-day calendar and
/// the timestep grid repeat. This is `86400 / gcd(86400, step_secs)`.
fn civil_hour_cycle_rows(step_secs: u64) -> usize {
    let mut a = 86_400_u64;
    let mut b = step_secs;
    while b != 0 {
        let remainder = a % b;
        a = b;
        b = remainder;
    }
    (86_400 / a) as usize
}

/// Map every materialised row to its civil second of day for
/// `SyntheticAnnual` addressing. Whole cycles bound the table's span;
/// assigning every materialised step handles the configured start phase and
/// calendar ordinals. Hour-of-day columns read `second / 3600`, the ramped
/// heating column also reads the subhourly phase `second % 3600`.
fn civil_second_of_day(
    start: chrono::DateTime<chrono::FixedOffset>,
    step_secs: u32,
    total_steps: usize,
) -> Result<Vec<u32>> {
    use chrono::Timelike as _;

    let step = u64::from(step_secs);
    let table_span = step * total_steps as u64;
    let mut seconds: Vec<u32> = (0..total_steps)
        .map(|row| ((row as u64 * step) % 86_400) as u32)
        .collect();
    for index in 0..total_steps {
        let time = start
            .checked_add_signed(chrono::TimeDelta::seconds((index as u64 * step) as i64))
            .ok_or_else(|| {
                HaresError::Dwelling(
                    "the synthetic hourly schedule exceeds the supported calendar range"
                        .to_string(),
                )
            })?;
        let calendar_secs = (u64::from(hares_types::schedule_day_ordinal(&time)) - 1) * 86_400
            + u64::from(time.hour()) * 3600
            + u64::from(time.minute()) * 60
            + u64::from(time.second());
        let row = ((calendar_secs % table_span) / step) as usize;
        seconds[row] = time.hour() * 3600 + time.minute() * 60 + time.second();
    }
    Ok(seconds)
}

/// Expand the hourly heating schedule to per-step values, ramping linearly
/// across any declared ramp hour at that step's resolution. The target is
/// evaluated at the step's actual end: the end time selects the hour the step
/// ends in (a step ending exactly on an hour boundary belongs to the hour it
/// completes), a ramp hour `h` reads the line from the previous hour's
/// endpoint at `h:00` to `h`'s endpoint at `h+1:00`, and a non-ramp end hour
/// holds its endpoint. Steps wholly outside ramp hours still hold their start
/// hour's value.
fn expand_heating_setpoint(
    hourly: &[f64],
    ramp_hours: &[u8],
    seconds_of_day: &[u32],
    step_secs: u32,
) -> Vec<f64> {
    let mut is_ramp_hour = [false; 24];
    for &hour in ramp_hours {
        is_ramp_hour[usize::from(hour)] = true;
    }
    let step = u64::from(step_secs);
    seconds_of_day
        .iter()
        .map(|&second| {
            let start_hour = (second / 3600) as usize;
            let end = u64::from(second) + step;
            let end_hour = (((end - 1) / 3600) % 24) as usize;
            if is_ramp_hour[end_hour] {
                let from = hourly[(end_hour + 23) % 24];
                let to = hourly[end_hour];
                let fraction = ((end - 1) % 3600 + 1) as f64 / 3600.0;
                return from + (to - from) * fraction;
            }
            if is_ramp_hour[start_hour] {
                return hourly[end_hour];
            }
            hourly[start_hour]
        })
        .collect()
}

/// Set the building profile's start-hour value to the ramp's instantaneous
/// setpoint at the resolved civil start. Environment initialization reads this
/// profile at the same civil hour; without the correction, a run beginning
/// during recovery starts at the hour's target endpoint instead of the ramp's
/// current value. The expanded schedule column still owns every runtime step,
/// and the other 23 hourly endpoints remain unchanged for design-day sizing.
pub(crate) fn apply_synthetic_heating_ramp_start_setpoint(
    config: &SyntheticTomlConfig,
    start: chrono::DateTime<chrono::FixedOffset>,
    building: &mut hares_input::Building,
) -> Result<()> {
    use chrono::Timelike as _;

    let Some((hourly, ramp_hours)) = synthetic_heating_ramp(config)? else {
        return Ok(());
    };
    let hour = start.hour() as usize;
    if !ramp_hours.contains(&(hour as u8)) {
        return Ok(());
    }
    let from = hourly[(hour + 23) % 24];
    let to = hourly[hour];
    let fraction = f64::from(start.num_seconds_from_midnight() % 3600) / 3600.0;
    let setpoint = from + (to - from) * fraction;
    for values in [
        &mut building.heating_weekday_setpoints_c,
        &mut building.heating_weekend_setpoints_c,
    ]
    .into_iter()
    .flatten()
    {
        values[hour] = setpoint;
    }
    Ok(())
}

pub(crate) fn build_synthetic_schedule(
    config: &SyntheticTomlConfig,
) -> Result<SyntheticScheduleResult> {
    use chrono::TimeDelta;

    // The schedule build is the hourly tables' first consumer (the building's
    // column indices come from this result), so they are validated here,
    // before any expansion indexes them.
    validate_hourly_schedules(config)?;

    let step_secs = duration_to_u32_secs(config.simulation.time_res)?;
    let mut total_steps = (config.simulation.duration.num_seconds()
        / config.simulation.time_res.num_seconds())
    .max(1) as usize;
    let heating_ramp = synthetic_heating_ramp(config)?;
    if heating_ramp.is_some() && step_secs > 3600 {
        return Err(HaresError::Dwelling(format!(
            "setpoints.heating_ramp_hours requires simulation.time_res <= 3600 s so a step \
             cannot skip the declared one-hour ramp, got {step_secs} s"
        )));
    }
    let has_hourly_column = config.ventilation.is_some()
        || config.event_load.as_ref().is_some_and(|event| {
            event.event_window_schedule.is_some() || event.event_probability_schedule.is_some()
        })
        || config
            .natural_ventilation
            .as_ref()
            .and_then(|nv| nv.open_fraction_schedule.as_ref())
            .is_some()
        || heating_ramp.is_some();
    let start = config.simulation.start_time;
    let civil_seconds = if has_hourly_column {
        // SyntheticAnnual rows are addressed by civil date and time. Whole
        // cycles prevent short or partial-day tables from wrapping onto a
        // different civil hour, including when a timestep does not divide a
        // day or the run starts between absolute timestep rows.
        let cycle_rows = civil_hour_cycle_rows(u64::from(step_secs));
        total_steps = total_steps.div_ceil(cycle_rows).max(1) * cycle_rows;
        civil_second_of_day(start, step_secs, total_steps)?
    } else {
        Vec::new()
    };
    let civil_hour = |row: usize| (civil_seconds[row] / 3600) as usize;

    let mut timestamps = Vec::with_capacity(total_steps);
    for i in 0..total_steps {
        timestamps.push(start + TimeDelta::seconds((i as i64) * i64::from(step_secs)));
    }

    let mut column_names: Vec<String>;
    let mut columns: Vec<Vec<f64>>;
    let mut column_index: HashMap<String, usize>;
    let mut column_aggregations: Vec<ColumnAggregation>;

    if config.schedule.occupants_present {
        column_names = vec!["occupancy".to_string()];
        columns = vec![vec![config.schedule.occupancy; total_steps]];
        column_index = HashMap::from([("occupancy".to_string(), 0usize)]);
        column_aggregations = vec![ColumnAggregation::Mean];
    } else {
        column_names = vec![];
        columns = vec![];
        column_index = HashMap::new();
        column_aggregations = vec![];
    }

    let event_window_schedule_col: Option<usize>;
    let event_probability_schedule_col: Option<usize>;
    let ventilation_flow_schedule_col: Option<usize>;
    let natural_ventilation_schedule_col: Option<usize>;

    if let Some(el) = &config.event_load {
        // Expand the 24-hour event window schedule to per-step values when
        // provided.  Each step's hour-of-day index selects the corresponding
        // schedule fraction.
        if let Some(ref window_sched) = el.event_window_schedule {
            let expanded: Vec<f64> = (0..total_steps)
                .map(|row| window_sched[civil_hour(row)])
                .collect();
            let col_idx = columns.len();
            column_names.push("event_load_window".to_string());
            column_index.insert("event_load_window".to_string(), col_idx);
            columns.push(expanded);
            column_aggregations.push(ColumnAggregation::Mean);
            event_window_schedule_col = Some(col_idx);
        } else {
            event_window_schedule_col = None;
        }

        if let Some(ref prob_sched) = el.event_probability_schedule {
            let expanded: Vec<f64> = (0..total_steps)
                .map(|row| prob_sched[civil_hour(row)])
                .collect();
            let col_idx = columns.len();
            column_names.push("event_load_probability".to_string());
            column_index.insert("event_load_probability".to_string(), col_idx);
            columns.push(expanded);
            column_aggregations.push(ColumnAggregation::Mean);
            event_probability_schedule_col = Some(col_idx);
        } else {
            event_probability_schedule_col = None;
        }
    } else {
        event_window_schedule_col = None;
        event_probability_schedule_col = None;
    }

    // The ventilation fan's flow schedule expands by the same rule the
    // event columns expand: the step's hour-of-day index selects the
    // schedule's value for the hour the step's start time falls in, so the
    // fan's rate is the hour's value held across the hour's steps at any
    // timestep.
    if let Some(vent) = &config.ventilation {
        let expanded: Vec<f64> = (0..total_steps)
            .map(|row| vent.flow_schedule_m3_s[civil_hour(row)])
            .collect();
        let col_idx = columns.len();
        column_names.push("ventilation_flow_m3_s".to_string());
        column_index.insert("ventilation_flow_m3_s".to_string(), col_idx);
        columns.push(expanded);
        column_aggregations.push(ColumnAggregation::Mean);
        ventilation_flow_schedule_col = Some(col_idx);
    } else {
        ventilation_flow_schedule_col = None;
    }

    // The operable-window opening-fraction schedule expands by the same
    // hour-of-day rule.
    if let Some(schedule) = config
        .natural_ventilation
        .as_ref()
        .and_then(|nv| nv.open_fraction_schedule.as_ref())
    {
        let expanded: Vec<f64> = (0..total_steps)
            .map(|row| schedule[civil_hour(row)])
            .collect();
        let col_idx = columns.len();
        column_names.push("natural_ventilation_open_fraction".to_string());
        column_index.insert("natural_ventilation_open_fraction".to_string(), col_idx);
        columns.push(expanded);
        column_aggregations.push(ColumnAggregation::Mean);
        natural_ventilation_schedule_col = Some(col_idx);
    } else {
        natural_ventilation_schedule_col = None;
    }

    // The morning-recovery ramp's per-step heating setpoint travels as the
    // canonical `heating_setpoint` schedule column, so the equipment reads it
    // through the same `ScheduleSource::ColumnRef` chain a CSV column uses.
    let heating_setpoint_schedule_col = if let Some((hourly, ramp_hours)) = heating_ramp {
        let expanded = expand_heating_setpoint(hourly, ramp_hours, &civil_seconds, step_secs);
        let col_idx = columns.len();
        column_names.push("heating_setpoint".to_string());
        column_index.insert("heating_setpoint".to_string(), col_idx);
        columns.push(expanded);
        column_aggregations.push(ColumnAggregation::Mean);
        Some(col_idx)
    } else {
        None
    };

    Ok(SyntheticScheduleResult {
        schedule: ScheduleTimeSeries {
            timestamps: Arc::new(timestamps),
            column_names,
            columns: columns
                .into_iter()
                .map(ScheduleColumn::from_values)
                .collect(),
            column_index,
            source_step_secs: step_secs,
            column_aggregations,
            timestamp_origin: ScheduleTimestampOrigin::SyntheticAnnual,
            column_lifecycle: Default::default(),
        },
        event_window_schedule_col,
        event_probability_schedule_col,
        ventilation_flow_schedule_col,
        natural_ventilation_schedule_col,
        heating_setpoint_schedule_col,
    })
}

/// Reads the process's peak resident set size in KiB (`VmHWM` from
/// `/proc/self/status`). `None` off Linux. On Linux, a read or parse failure
/// is logged with `tracing::warn!` naming the error and yields `None`,
/// never a zero, which would read as a measurement.
#[cfg(feature = "profiling")]
pub(crate) fn current_process_hwm_kb() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        match process_vm_hwm_kb() {
            Ok(kb) => Some(kb),
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "could not read the process memory high-water mark; profiling reports no measurement",
                );
                None
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Parses `VmHWM` out of `/proc/self/status`.
#[cfg(all(feature = "profiling", target_os = "linux"))]
fn process_vm_hwm_kb() -> std::result::Result<u64, String> {
    let status = std::fs::read_to_string("/proc/self/status")
        .map_err(|error| format!("could not read /proc/self/status: {error}"))?;
    let line = status
        .lines()
        .find(|line| line.starts_with("VmHWM:"))
        .ok_or("VmHWM line missing from /proc/self/status")?;
    let value = line
        .split_whitespace()
        .nth(1)
        .ok_or("VmHWM line carries no value")?;
    value
        .parse::<u64>()
        .map_err(|error| format!("could not parse the VmHWM value `{value}` as KiB: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hares_input::hpxml::BoundaryType;
    use hares_input::hpxml::building::XmlNode;
    use std::collections::HashSet;

    fn find_xml_child<'a>(children: &'a [XmlNode], name: &'a str) -> Option<&'a XmlNode> {
        children.iter().find(|n| n.name == name)
    }

    // -------------------------------------------------------------------------
    // Diurnal dry-bulb generator properties (replaced the gated per-build
    // checks: the generator is closed-form, so the properties are unit tests)
    // -------------------------------------------------------------------------

    fn diurnal_config() -> SyntheticTomlConfig {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 86400
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"

[weather]
outdoor_temp_c = 10.0
diurnal_amplitude_c = 10.0
"#;
        toml::from_str(toml).expect("parse")
    }

    /// With diurnal amplitude > 0 the dry-bulb series must have non-zero
    /// variance, and the June 29 daily peak must fall in the afternoon
    /// (hours 13 to 17 local).
    #[test]
    fn synthetic_diurnal_has_variance_and_afternoon_peak() {
        let config = diurnal_config();
        let weather = build_synthetic_weather(&config, Path::new(".")).expect("weather");

        let min = weather
            .dry_bulb_c
            .iter()
            .copied()
            .fold(f64::INFINITY, f64::min);
        let max = weather
            .dry_bulb_c
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        assert!(
            max - min > 0.01,
            "diurnal amplitude configured but the dry-bulb range ({:.6}) is degenerate",
            max - min
        );

        // Day 180 = June 29: day index 179 (0-based).
        let day_start = 179 * 24;
        let day_end = day_start + 24;
        assert!(day_end <= weather.dry_bulb_c.len(), "fixture too short");
        let mut peak_hour = 0;
        let mut peak_val = f64::NEG_INFINITY;
        for (h, &val) in weather
            .dry_bulb_c
            .iter()
            .enumerate()
            .take(day_end)
            .skip(day_start)
        {
            if val > peak_val {
                peak_val = val;
                peak_hour = h % 24;
            }
        }
        assert!(
            (13..=17).contains(&peak_hour),
            "day 180 (June 29) peak dry-bulb hour ({peak_hour}) should be in 13-17"
        );
    }

    /// Programmatic synthetic weather carries caller-configured pressure, so
    /// its provenance is explicit rather than elevation-derived.
    #[test]
    fn synthetic_weather_marks_configured_pressure_explicit() {
        let mut config = diurnal_config();
        config.weather.pressure_kpa = 83.4;
        let weather = build_synthetic_weather(&config, Path::new(".")).expect("weather");
        assert_eq!(
            weather.meta.pressure_source,
            hares_input::PressureSource::Explicit
        );
        assert!(
            weather
                .pressure_kpa
                .iter()
                .all(|&pressure| pressure == 83.4)
        );
    }

    // -------------------------------------------------------------------------
    // T-0188: Clear-sky solar irradiance in synthetic weather
    // -------------------------------------------------------------------------

    /// Verify that build_synthetic_weather with default config produces GHI > 0
    /// during daylight hours at a mid-latitude location (Denver 39.76° N) in July.
    #[test]
    fn synthetic_weather_produces_non_zero_ghi() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 86400
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let weather = build_synthetic_weather(&config, Path::new(".")).expect("weather");
        // July 21 is day_of_year 202 (31+28+31+30+31+30+21).
        // Hours (202-1)*24 = 4824 through 4824+23 represent July 21.
        // Denver at -104.86° longitude in standard time (UTC-7): solar noon is
        // near 12:00 local wall clock, i.e. hour 4824 + 12.
        let july_21_start = (202 - 1) * 24;
        let mut peak_ghi = 0.0_f64;
        let mut peak_hour = 0;
        for hour in july_21_start..july_21_start + 24 {
            if weather.ghi_w_m2[hour] > peak_ghi {
                peak_ghi = weather.ghi_w_m2[hour];
                peak_hour = hour;
            }
        }
        let hour_of_day = peak_hour % 24;
        assert!(
            peak_ghi > 500.0,
            "peak GHI {peak_ghi} at hour_of_day {hour_of_day} (Denver lat 39.76° N on Jul 21) should exceed 500 W/m²"
        );
        // Solar noon at Denver longitude (-104.86°) in standard time should be
        // near local hour 12.
        assert!(
            (11..=13).contains(&hour_of_day),
            "peak hour_of_day {hour_of_day} should be near 12 local standard time for Denver"
        );
    }

    /// Verify that GHI values from build_synthetic_weather match calling
    /// clear_sky_irradiance directly with the same inputs.
    #[test]
    fn synthetic_clear_sky_ghi_matches_solar_model() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 86400
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let weather = build_synthetic_weather(&config, Path::new(".")).expect("weather");
        let latitude = weather.meta.latitude;
        let longitude = weather.meta.longitude;

        // Check four hours spread across the year: noon of day 1, day 2, day 180,
        // and day 364 (all within the 8760-hour series).
        for hour in [12, 24 + 12, 179 * 24 + 12, 363 * 24 + 12] {
            let day_of_year = (hour / 24) as u32 + 1;
            let altitude_deg = solar_altitude_spencer(
                latitude,
                longitude,
                weather.meta.timezone_offset_h,
                hour as u32,
            )
            .expect("site offset is valid");
            let (dni_expected, dhi_expected, ghi_expected) =
                hares_physics::solar::clear_sky_irradiance(day_of_year, altitude_deg);
            let ghi_actual = weather.ghi_w_m2[hour];
            let dni_actual = weather.dni_w_m2[hour];
            let dhi_actual = weather.dhi_w_m2[hour];
            assert!(
                (ghi_actual - ghi_expected).abs() < 1e-9,
                "hour {hour} (doy {day_of_year}, alt {altitude_deg:.2}°): \
                 ghi={ghi_actual} expected {ghi_expected}"
            );
            assert!(
                (dni_actual - dni_expected).abs() < 1e-9,
                "hour {hour}: dni={dni_actual} expected {dni_expected}"
            );
            assert!(
                (dhi_actual - dhi_expected).abs() < 1e-9,
                "hour {hour}: dhi={dhi_actual} expected {dhi_expected}"
            );
        }
    }

    /// Verify GHI = 0 during nighttime hours (hours where solar altitude ≤ 0).
    #[test]
    fn synthetic_solar_is_zero_at_night() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 86400
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let weather = build_synthetic_weather(&config, Path::new(".")).expect("weather");
        let latitude = weather.meta.latitude;
        let longitude = weather.meta.longitude;

        for hour in 0..8760 {
            let altitude_deg = solar_altitude_spencer(
                latitude,
                longitude,
                weather.meta.timezone_offset_h,
                hour as u32,
            )
            .expect("site offset is valid");
            if altitude_deg <= 0.0 {
                assert!(
                    weather.ghi_w_m2[hour] < 0.01,
                    "hour {hour}: GHI={} should be zero when solar altitude={altitude_deg:.2}° ≤ 0",
                    weather.ghi_w_m2[hour]
                );
                assert!(
                    weather.dni_w_m2[hour] < 0.01,
                    "hour {hour}: DNI={} should be zero at night",
                    weather.dni_w_m2[hour]
                );
                assert!(
                    weather.dhi_w_m2[hour] < 0.01,
                    "hour {hour}: DHI={} should be zero at night",
                    weather.dhi_w_m2[hour]
                );
            }
        }
    }

    /// Verify morning/afternoon symmetry of clear-sky irradiance about solar noon.
    #[test]
    fn synthetic_solar_symmetric_about_solar_noon() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-06-21T00:00:00Z"
time_res = 3600
duration = 86400
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let weather = build_synthetic_weather(&config, Path::new(".")).expect("weather");
        let latitude = weather.meta.latitude;
        let longitude = weather.meta.longitude;

        // Find the hour nearest to solar noon (when solar altitude peaks).
        let mut max_alt = -1.0_f64;
        let mut max_alt_hour = 0;
        for hour in 0..24 {
            let alt = solar_altitude_spencer(
                latitude,
                longitude,
                weather.meta.timezone_offset_h,
                hour as u32,
            )
            .expect("site offset is valid");
            if alt > max_alt {
                max_alt = alt;
                max_alt_hour = hour;
            }
        }
        // Check symmetry around solar noon for as many offset pairs as
        // fall within the 24-hour window. The EOT varies over the day,
        // so solar altitude is not perfectly symmetric about the UTC hour
        // with peak altitude — a 15 W/m² tolerance on GHI accommodates this.
        for offset in 1..=6 {
            let before = max_alt_hour - offset;
            let after = max_alt_hour + offset;
            if before < 0 || after > 23 {
                continue;
            }
            let before_idx = before as usize;
            let after_idx = after as usize;
            let ghi_diff = (weather.ghi_w_m2[before_idx] - weather.ghi_w_m2[after_idx]).abs();
            assert!(
                ghi_diff < 15.0,
                "asymmetry at offset {offset} (before hour {before_idx}, after hour {after_idx}): \
                 GHI difference {ghi_diff:.2} W/m² exceeds 15.0 W/m² tolerance",
            );
        }
    }

    /// Verify that disabling clear_sky_solar produces all-zero irradiance
    /// (backward-compatibility with pre-T-0188 behaviour).
    #[test]
    fn synthetic_clear_sky_solar_disabled_produces_zero_irradiance() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-07-21T00:00:00Z"
time_res = 3600
duration = 86400
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"

[weather]
clear_sky_solar = false
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let weather = build_synthetic_weather(&config, Path::new(".")).expect("weather");
        for hour in 0..8760 {
            assert!(
                weather.ghi_w_m2[hour] < 0.01,
                "hour {hour}: GHI={} should be zero when clear_sky_solar disabled",
                weather.ghi_w_m2[hour]
            );
            assert!(
                weather.dni_w_m2[hour] < 0.01,
                "hour {hour}: DNI={} should be zero when clear_sky_solar disabled",
                weather.dni_w_m2[hour]
            );
            assert!(
                weather.dhi_w_m2[hour] < 0.01,
                "hour {hour}: DHI={} should be zero when clear_sky_solar disabled",
                weather.dhi_w_m2[hour]
            );
        }
    }

    /// Integration: BESTEST 600-like config without EPW path — verify thermal
    /// balance includes non-zero solar gains through surfaces and windows.
    #[test]
    fn bestest600_no_epw_produces_solar_gains() {
        use crate::dwelling::Dwelling;
        use std::fs;

        let dir = tempfile::tempdir().expect("temp dir");
        let toml_path = dir.path().join("solar.toml");
        // Minimum BESTEST-600-like config with no EPW path (synthetic weather),
        // start time at solar noon local standard time in Denver (UTC-7).
        let content = r#"building_id = 600
[simulation]
start_time = "2024-07-21T12:00:00-07:00"
time_res = 3600
duration = 3600
output_chunk_size = 1000
master_seed = 0
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6
mass_multiplier = 1.0
[materials]
wall_r_value_m2_k_w = 2.0
[hvac]
equipment_name = "None"
[setpoints]
heating_c = 20.0
cooling_c = 27.0
[infiltration]
ach = 0.0
[schedule]
occupancy = 0.0
occupants_present = false"#;

        fs::write(&toml_path, content).expect("write temp TOML");

        let mut dwelling = Dwelling::from_toml_config_with_reports(&toml_path, None)
            .expect("build dwelling from synthetic BESTEST-600 config");

        dwelling
            .run_timestep(false)
            .expect("run timestep at solar noon");
        let env = dwelling.latest_env();

        let ghi = env.weather.ghi_w_m2;
        let dni = env.weather.dni_w_m2;
        let dhi = env.weather.dhi_w_m2;

        // At Denver lat 39.76° N on July 21, 12:00 local standard time ≈ solar noon → GHI >> 0.
        assert!(
            ghi > 500.0,
            "GHI {ghi:.1} W/m² at Denver solar noon on Jul 21 should exceed 500 W/m²"
        );
        assert!(
            dni > 100.0,
            "DNI {dni:.1} W/m² at Denver solar noon should be substantial"
        );
        assert!(
            dhi > 50.0,
            "DHI {dhi:.1} W/m² should be non-zero for clear-sky mid-latitude summer"
        );

        // Solar altitude should be positive (sun is above horizon).
        assert!(
            env.weather.solar_altitude_deg > 0.0,
            "solar altitude {}° should be above horizon at noon",
            env.weather.solar_altitude_deg
        );

        // Surface irradiance should be allocated to opaque and glazed surfaces.
        let total_irradiance: f64 = env
            .weather
            .solar_irradiance
            .iter()
            .map(|s| s.direct_w_m2 + s.diffuse_w_m2 + s.reflected_w_m2)
            .sum();
        assert!(
            total_irradiance > 0.0,
            "total surface irradiance should be non-zero with non-zero GHI"
        );
    }

    #[test]
    fn toplevel_initialization_duration_s_names_the_sim_config() {
        let toml = r#"
building_id = 1

initialization_duration_s = 86400
[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 60
duration = 3600
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"
"#;
        // The top-level warm-up seconds are a removed key: the warm-up
        // lives in the [simulation] table's warmup field.
        let dir = tempfile::tempdir().expect("temp dir");
        let toml_path = dir.path().join("top_init.toml");
        std::fs::write(&toml_path, toml).expect("write temp TOML");
        let err = {
            use crate::dwelling::Dwelling;
            Dwelling::from_toml_config(&toml_path)
                .map(|_| ())
                .expect_err("a top-level initialization_duration_s is an error")
        };
        assert!(
            err.to_string().contains("initialization_duration_s")
                && err.to_string().contains("warmup"),
            "the error names the key and SimulationConfig.warmup: {err}"
        );
    }

    #[test]
    fn synthetic_warmup_defaults_to_the_converging_warmup() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 60
duration = 3600
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        assert_eq!(
            config.simulation.warmup,
            hares_input::Warmup::Converge(hares_input::WarmupConfig::default()),
            "an omitted warmup key means the default converging warm-up"
        );
    }

    #[test]
    fn synthetic_warmup_disabled_form() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 60
duration = 3600
warmup = "disabled"
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        assert_eq!(
            config.simulation.warmup,
            hares_input::Warmup::Disabled,
            "the disabled form parses to Warmup::Disabled"
        );
    }

    #[test]
    fn toplevel_negative_initialization_duration_s_names_the_removed_key() {
        let toml = r#"
building_id = 1

initialization_duration_s = -1
[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 60
duration = 3600
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"
"#;
        // The removed-key check runs before deserialising, so even a value
        // that never parsed cleanly is named as the removed key first.
        let dir = tempfile::tempdir().expect("temp dir");
        let toml_path = dir.path().join("top_init_negative.toml");
        std::fs::write(&toml_path, toml).expect("write temp TOML");
        let err = {
            use crate::dwelling::Dwelling;
            Dwelling::from_toml_config(&toml_path)
                .map(|_| ())
                .expect_err(
                    "a top-level initialization_duration_s is a removed key whatever its value",
                )
        };
        assert!(
            err.to_string().contains("initialization_duration_s"),
            "the error names the removed key: {err}"
        );
    }

    /// The BESTEST fixtures state their warm-up in the [simulation] table's
    /// warmup field and the dwelling builds.
    #[test]
    fn bestest_fixture_warmup_builds() {
        use crate::dwelling::Dwelling;
        use std::path::PathBuf;

        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let fixture = root.join("tests/fixtures/bestest/600.toml");
        let dwelling = Dwelling::from_toml_config(&fixture).expect("the fixture builds");
        assert_eq!(
            dwelling.sim_config.warmup,
            hares_input::Warmup::Converge(hares_input::WarmupConfig::default()),
            "the fixture's positive warm-up seconds became the default converging warm-up"
        );
    }

    // Row 34: the [simulation] table deserialises as the one
    // SimulationConfig, so an unknown key in it is a typed error naming the
    // key, an [output] table is a removed key naming where its fields went,
    // and the warmup seconds are a top-level dwelling key, never a
    // [simulation] key.
    /// One representative per `validate()` check class, run through
    /// the synthetic TOML path: a synthetic file whose [simulation] table
    /// fails only that check fails `Dwelling::from_toml_config` with the
    /// same message `SimulationConfig::from_toml` gives for the same table.
    #[test]
    fn synthetic_toml_validate_fires_like_from_toml_per_check_class() {
        use crate::dwelling::Dwelling;
        use hares_input::SimulationConfig;
        use std::fs;

        // Each case: (name, the [simulation] table's text as the synthetic
        // file carries it, the same config's keys as `from_toml` reads
        // them). The site case spells its sub-table nested, as TOML
        // requires under a table header.
        let start = "start_time = \"2024-01-01T00:00:00Z\"";
        let cases: &[(&str, String, String)] = &[
            (
                "zero duration",
                format!("{start}\ntime_res = 60\nduration = 0\n"),
                format!("{start}\ntime_res = 60\nduration = 0\n"),
            ),
            (
                "zero time_res",
                format!("{start}\ntime_res = 0\nduration = 3600\n"),
                format!("{start}\ntime_res = 0\nduration = 3600\n"),
            ),
            (
                "verbosity above 8",
                format!(
                    "{start}\ntime_res = 60\nduration = 3600\n\n[[simulation.reports]]\nname = \"frame\"\nselection = {{ verbosity = 9 }}\ndestination = \"memory\"\n"
                ),
                format!(
                    "{start}\ntime_res = 60\nduration = 3600\n\n[[reports]]\nname = \"frame\"\nselection = {{ verbosity = 9 }}\ndestination = \"memory\"\n"
                ),
            ),
            (
                "misaligned duration",
                format!("{start}\ntime_res = 900\nduration = 3601\n"),
                format!("{start}\ntime_res = 900\nduration = 3601\n"),
            ),
            (
                "negative deadband",
                format!("{start}\ntime_res = 60\nduration = 3600\nsetpoint_deadband_c = -1.0\n"),
                format!("{start}\ntime_res = 60\nduration = 3600\nsetpoint_deadband_c = -1.0\n"),
            ),
            (
                "time_res above u32 seconds",
                format!("{start}\ntime_res = 4294967296\nduration = 8589934592\n"),
                format!("{start}\ntime_res = 4294967296\nduration = 8589934592\n"),
            ),
            (
                "out-of-range latitude",
                format!(
                    "{start}\ntime_res = 60\nduration = 3600\n\n[simulation.site_location]\nlatitude_deg = 95.0\n"
                ),
                format!(
                    "{start}\ntime_res = 60\nduration = 3600\n\n[site_location]\nlatitude_deg = 95.0\n"
                ),
            ),
        ];
        for (case, file_sim_table, from_toml_text) in cases {
            let toml = format!(
                "building_id = 1\n\n[simulation]\n{file_sim_table}\n\n[geometry]\nnumber_of_bedrooms = 3.0\nfloor_area_m2 = 48.0\nzone_volume_m3 = 129.6\n\n[materials]\nwall_r_value_m2_k_w = 2.0\n\n[hvac]\nequipment_name = \"None\"\n"
            );
            let dir = tempfile::tempdir().expect("temp dir");
            let path = dir.path().join("case.toml");
            fs::write(&path, &toml).expect("write temp TOML");
            let Err(err) = Dwelling::from_toml_config(&path) else {
                panic!("{case}: the synthetic path must refuse an invalid config");
            };
            let toml_err = SimulationConfig::from_toml(from_toml_text)
                .expect_err(&format!("{case}: from_toml refuses the same values"));
            assert!(
                err.to_string().contains(&toml_err.to_string()),
                "{case}: one validation, one message; from_toml gives {toml_err}, \
                 the synthetic path gives {err}"
            );
        }
    }

    #[test]
    fn synthetic_toml_rejects_unknown_key() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 60
duration = 3600
time_res_secs = 60

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"
"#;
        let err = toml::from_str::<SyntheticTomlConfig>(toml)
            .expect_err("an unknown [simulation] key is a typed error, not a silently ignored one");
        let message = err.to_string();
        assert!(
            message.contains("time_res_secs"),
            "the error must name the unknown key, got: {message}"
        );
    }

    /// The `[ventilation]` table's unknown keys are typed errors: the
    /// fan-schedule surface must not repeat the silent-drop class.
    #[test]
    fn synthetic_toml_rejects_unknown_ventilation_key() {
        let toml = r#"
[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 60
duration = 3600

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"

[ventilation]
flow_rate = 0.5
"#;
        let err = toml::from_str::<SyntheticTomlConfig>(toml)
            .expect_err("an unknown [ventilation] key is a typed error");
        assert!(
            err.to_string().contains("flow_rate"),
            "the error must name the unknown key, got: {err}"
        );
    }

    /// The top level's unknown keys are typed errors: a misspelled table
    /// (`[ventiliation]` for `[ventilation]`) or a stale flat key
    /// (`eventload` for `event_load`) fails the parse naming itself, the
    /// same message shape the sub-tables' `deny_unknown_fields` gives
    /// their keys. A key the struct never read is a silent drop one level
    /// up: the fixture builds without it and the run answers a question
    /// the fixture never asked.
    #[test]
    fn synthetic_toml_rejects_unknown_toplevel_key() {
        // A flat unknown key sits at the top only BEFORE the first table
        // header: past `[hvac]` the same line becomes that table's key and
        // answers to its struct, not this one.
        for (unknown_key, unknown_toml, misspelled_table) in [
            ("ventiliation", "", "[ventiliation]\nflow_rate = 0.5\n"),
            ("eventload", "eventload = true\n", ""),
        ] {
            let toml = format!(
                r#"
building_id = 1
{unknown_toml}
[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 60
duration = 3600

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"

{misspelled_table}"#
            );
            let err = toml::from_str::<SyntheticTomlConfig>(&toml).expect_err(
                "an unknown top-level key is a typed error, not a silently ignored one",
            );
            let message = err.to_string();
            assert!(
                message.contains(unknown_key),
                "the error must name the unknown key `{unknown_key}`, got: {message}"
            );
        }
    }

    /// Every synthetic sub-table rejects unknown keys: a misspelled key
    /// inside any of the eight tables (`[materials]`, `[hvac]`, `[weather]`,
    /// `[schedule]`, `[infiltration]`, a `[[boundaries]]` entry, a
    /// `[[boundaries.material_layers]]` layer, a `[[windows]]` entry) fails
    /// the parse naming the key and that table's declared fields, the same
    /// message shape the top level's rejection gives. A key one of these
    /// structs never read was a silent drop: the fixture built without it
    /// and the run answered a question the fixture never asked.
    #[test]
    fn synthetic_toml_rejects_unknown_subtable_key() {
        // (the table's name for the failure message, the appended TOML, the
        // unknown key, a declared field the error's expected-list must
        // name). Every case's document carries its table's required fields
        // and one misspelled key, so the only possible complaint is that
        // key: without the table's rejection the document parses and the
        // key drops.
        let base = r#"
[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 60
duration = 3600

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6
"#;
        let materials = "[materials]\nwall_r_value_m2_k_w = 2.0\n\n";
        let hvac = "[hvac]\nequipment_name = \"None\"\n\n";
        let with_required = |target: &str| format!("{materials}{hvac}{target}");
        let cases: [(&str, String, &str, &str); 8] = [
            (
                "[materials]",
                format!("{hvac}[materials]\nwall_r_value_m2_k_w = 2.0\nwall_r_val_m2_k_w = 2.0\n"),
                "wall_r_val_m2_k_w",
                "wall_r_value_m2_k_w",
            ),
            (
                "[hvac]",
                format!(
                    "{materials}[hvac]\nequipment_name = \"None\"\nequpment_name = \"Furnace\"\n"
                ),
                "equpment_name",
                "deadband_c",
            ),
            (
                "[weather]",
                with_required("[weather]\ndewpoint_c = 5.0\n"),
                "dewpoint_c",
                "thermal_lag_h",
            ),
            (
                "[schedule]",
                with_required("[schedule]\noccupency = 1.0\n"),
                "occupency",
                "occupants_present",
            ),
            (
                "[infiltration]",
                with_required("[infiltration]\nach = 0.5\nach50 = 0.5\n"),
                "ach50",
                "internal_gains_w",
            ),
            (
                "[[boundaries]]",
                with_required(
                    "[[boundaries]]\nid = \"wall-1\"\nboundary_type = \"Wall\"\narea_m2 = 12.0\nsolar_absorbtance = 0.7\n",
                ),
                "solar_absorbtance",
                "boundary_type",
            ),
            (
                "[[boundaries.material_layers]]",
                with_required(
                    "[[boundaries]]\nid = \"wall-1\"\nboundary_type = \"Wall\"\narea_m2 = 12.0\n\n[[boundaries.material_layers]]\nthickness_m = 0.1\nconductivity_w_m_k = 0.5\nconductivity_w_mk = 0.5\n",
                ),
                "conductivity_w_mk",
                "specific_heat_j_kg_k",
            ),
            (
                "[[windows]]",
                with_required(
                    "[[windows]]\nid = \"win-1\"\narea_m2 = 6.0\nu_factor_w_m2_k = 3.0\nshgc = 0.7\nu_factor = 3.0\n",
                ),
                "u_factor",
                "shgc",
            ),
        ];
        let mut silent: Vec<&str> = Vec::new();
        for (table, suffix, unknown_key, declared) in cases {
            let toml = format!("{base}\n{suffix}");
            match toml::from_str::<SyntheticTomlConfig>(&toml) {
                Ok(_) => silent.push(table),
                Err(err) => {
                    let message = err.to_string();
                    assert!(
                        message.contains(unknown_key),
                        "the error must name the unknown key `{unknown_key}`, got: {message}"
                    );
                    assert!(
                        message.contains(declared),
                        "the error must name the declared field `{declared}`, got: {message}"
                    );
                }
            }
        }
        assert!(
            silent.is_empty(),
            "the parse silently accepted an unknown key in: {}",
            silent.join(", ")
        );
    }

    /// The corpus's keys are the contract: every fixture TOML the synthetic
    /// path parses (the BESTEST family, the only fixture files
    /// `Dwelling::from_toml_config` reads) deserialises with unknown-key
    /// rejection on at every level, the top level's struct and each
    /// sub-table's own rejection alike, so a fixture key no struct reads at
    /// any depth fails here naming the file instead of dropping silently. A
    /// fixture the schema legitimately grew a key for declares it in the
    /// same change; a fixture carrying a key nothing reads is a defect to
    /// honour or remove, never to ignore. The golden fixtures are not this
    /// struct's corpus: they are `GoldenManifest`s (the frame_golden tool's
    /// surface, itself unknown-key strict, which declares their `defaults`
    /// and `defaults_files` tables) and never parse as a synthetic dwelling.
    #[test]
    fn synthetic_corpus_fixtures_parse_with_every_key_declared() {
        use std::path::PathBuf;

        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let dir = root.join("tests/fixtures/bestest");
        let mut fixtures: Vec<_> = std::fs::read_dir(&dir)
            .unwrap_or_else(|err| panic!("bestest: the corpus directory reads: {err}"))
            .map(|entry| entry.expect("the corpus entry reads").path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "toml"))
            .collect();
        fixtures.sort();
        assert!(!fixtures.is_empty(), "bestest: the corpus is present");
        for fixture in fixtures {
            let toml = std::fs::read_to_string(&fixture)
                .unwrap_or_else(|err| panic!("{}: reads: {err}", fixture.display()));
            if let Err(err) = toml::from_str::<SyntheticTomlConfig>(&toml) {
                panic!(
                    "{}: parses with every key declared: {err}",
                    fixture.display()
                );
            }
        }
    }

    /// The fan schedule's validation: exactly 24 hourly values, finite and
    /// non-negative.
    #[test]
    fn synthetic_ventilation_flow_schedule_validates() {
        let array = |count: usize, value: &str| {
            format!(
                "[{}]",
                std::iter::repeat_n(value, count)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        let base = |schedule: &str| {
            format!(
                r#"
[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 60
duration = 3600

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"

[ventilation]
flow_schedule_m3_s = {schedule}
"#
            )
        };
        let config: SyntheticTomlConfig =
            toml::from_str(&base(&array(24, "0.4731"))).expect("a 24-element schedule builds");
        build_synthetic_building(&config, None, None, None, None)
            .expect("a well-formed fan schedule builds");

        for (bad, name) in [
            (array(23, "0.0"), "23 elements"),
            (array(25, "0.0"), "25 elements"),
            (array(24, "-0.1"), "a negative flow"),
        ] {
            let config: SyntheticTomlConfig = toml::from_str(&base(&bad)).unwrap_or_else(|err| {
                panic!("{name}: the TOML itself must parse before the build: {err}")
            });
            let err = build_synthetic_building(&config, None, None, None, None)
                .expect_err(&format!("{name} must fail the build"));
            assert!(
                err.to_string().contains("flow_schedule_m3_s"),
                "the error must name the field, got: {err}"
            );
        }
    }

    /// The synthetic `[ventilation] combination` field selects how the fan
    /// flow combines with infiltration: omitted and `quadrature` resolve to
    /// the default Pythagorean combination, `additive` reaches the building,
    /// and an unknown combination string fails at parse time.
    #[test]
    fn synthetic_ventilation_combination_defaults_to_quadrature_and_parses_modes() {
        let toml_for = |combination: Option<&str>| {
            let combination_line = combination
                .map(|value| format!("combination = \"{value}\"\n"))
                .unwrap_or_default();
            let schedule = format!(
                "[{}]",
                std::iter::repeat_n("0.4731", 24)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            format!(
                r#"
[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 60
duration = 3600

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"

[ventilation]
flow_schedule_m3_s = {schedule}
{combination_line}"#
            )
        };

        for (declared, expected) in [
            (None, ScheduledVentilationCombination::Quadrature),
            (
                Some("quadrature"),
                ScheduledVentilationCombination::Quadrature,
            ),
            (Some("additive"), ScheduledVentilationCombination::Additive),
        ] {
            let config: SyntheticTomlConfig =
                toml::from_str(&toml_for(declared)).expect("the ventilation table parses");
            let building = build_synthetic_building(&config, None, None, None, None)
                .expect("the building builds");
            assert_eq!(
                building.ventilation_flow_schedule_combination, expected,
                "declared {declared:?} must reach the building as {expected:?}"
            );
        }

        let err = toml::from_str::<SyntheticTomlConfig>(&toml_for(Some("mixed")))
            .expect_err("an invalid combination string is a parse error");
        let message = err.to_string();
        assert!(
            message.contains("mixed") && message.contains("unknown variant"),
            "the parse error must name the invalid combination, got: {message}"
        );
    }

    #[test]
    fn synthetic_schedule_marks_code_built_rows_as_synthetic_annual() {
        let result = build_synthetic_schedule(&diurnal_config()).expect("the schedule builds");
        assert_eq!(
            result.schedule.timestamp_origin,
            ScheduleTimestampOrigin::SyntheticAnnual
        );
    }

    /// The fan schedule expands to per-step values by the step's start
    /// hour: at a 3600 s step each hour's value is that hour's schedule
    /// entry; the column is the one the building's schedule column index
    /// names.
    #[test]
    fn synthetic_ventilation_flow_schedule_expands_by_the_step_start_hour() {
        let schedule = "[0.5, 0.5, 0.5, 0.5, 0.5, 0.5, 0.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.4, 0.4, 0.4, 0.4, 0.4, 0.4]";
        let toml = format!(
            r#"
[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 86400

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"

[ventilation]
flow_schedule_m3_s = {schedule}
"#
        );
        let config: SyntheticTomlConfig = toml::from_str(&toml).expect("the config parses");
        let result = build_synthetic_schedule(&config).expect("the schedule builds");
        let col = result
            .ventilation_flow_schedule_col
            .expect("the fan schedule's column exists");
        let columns = &result.schedule.columns;
        let expanded = &columns[col];
        assert_eq!(expanded.len(), 24);
        for (hour, value) in expanded.iter().enumerate() {
            let expected = if (7..=17).contains(&hour) {
                0.0
            } else if hour < 7 {
                0.5
            } else {
                0.4
            };
            assert_eq!(
                value, expected,
                "hour {hour} must read its own schedule entry"
            );
        }
    }

    /// A short run after midnight still has the full civil-day table its
    /// SyntheticAnnual row addressing reads.
    #[test]
    fn synthetic_hourly_columns_cover_whole_civil_cycles() {
        let schedule = format!(
            "[{}]",
            (0..24)
                .map(|hour| hour.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
        let toml = format!(
            r#"
[simulation]
start_time = "2024-01-01T05:00:00Z"
time_res = 3600
duration = 3600

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"

[ventilation]
flow_schedule_m3_s = {schedule}
"#
        );
        let config: SyntheticTomlConfig = toml::from_str(&toml).expect("the config parses");
        let result = build_synthetic_schedule(&config).expect("the schedule builds");
        let col = result
            .ventilation_flow_schedule_col
            .expect("the fan schedule's column exists");
        let expanded = &result.schedule.columns[col];
        assert_eq!(expanded.len(), 24, "the table covers every civil hour");
        assert_eq!(expanded.get(5), 5.0, "05:00 reads its own entry");

        // A 30-hour table also needs whole-day cycles: at 11:00 on day two,
        // SyntheticAnnual addresses row 35, which must carry hour 11 rather
        // than wrapping a 30-row table onto hour 5.
        let long_config: SyntheticTomlConfig =
            toml::from_str(&toml.replace("duration = 3600", "duration = 108000"))
                .expect("the 30-hour config parses");
        let long_result = build_synthetic_schedule(&long_config).expect("the schedule builds");
        let long_expanded = &long_result.schedule.columns[col];
        assert_eq!(long_expanded.len(), 48, "the table covers whole days");
        assert_eq!(long_expanded.get(35), 11.0, "day two keeps its civil hour");
    }

    /// A one-day synthetic config at `time_res` with Case 640's heating
    /// schedule and a declared set of linear ramp hours.
    fn ramped_setpoint_config(
        time_res: u32,
        start_time: &str,
        ramp_hours: &str,
    ) -> SyntheticTomlConfig {
        let toml = format!(
            r#"
[simulation]
start_time = "{start_time}"
time_res = {time_res}
duration = 86400

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"

[setpoints]
cooling_c = 27.0
heating_schedule_c = [10.0, 10.0, 10.0, 10.0, 10.0, 10.0, 10.0, 20.0, 20.0, 20.0, 20.0, 20.0, 20.0, 20.0, 20.0, 20.0, 20.0, 20.0, 20.0, 20.0, 20.0, 20.0, 20.0, 10.0]
heating_ramp_hours = {ramp_hours}
"#
        );
        toml::from_str(&toml).expect("the ramped setpoint config parses")
    }

    fn ramped_heating_column(config: &SyntheticTomlConfig) -> Vec<f64> {
        let result = build_synthetic_schedule(config).expect("the ramped schedule builds");
        let col = result
            .heating_setpoint_schedule_col
            .expect("the ramp emits a heating_setpoint column");
        assert_eq!(result.schedule.column_names[col], "heating_setpoint");
        result.schedule.columns[col].iter().collect()
    }

    /// The declared ramp hour expands to the step-end linear ramp at the run's
    /// subhourly resolution: 900 s and 600 s both track 10 C at 07:00 to 20 C
    /// at 08:00, while a 3600 s step evaluates at the hour's endpoint (the
    /// step the schedule took before the ramp existed).
    #[test]
    fn ramp_hour_expands_to_the_step_end_linear_ramp_at_any_timestep() {
        let column_900 =
            ramped_heating_column(&ramped_setpoint_config(900, "2024-01-01T00:00:00Z", "[7]"));
        assert_eq!(column_900.len(), 96);
        assert_eq!(column_900[27], 10.0, "06:45 still holds the setback");
        for (offset, expected) in [12.5, 15.0, 17.5, 20.0].iter().enumerate() {
            assert_eq!(
                column_900[28 + offset],
                *expected,
                "900 s ramp step {offset} at 07:{:02}",
                offset * 15
            );
        }
        assert_eq!(column_900[32], 20.0, "08:00 holds the recovered setpoint");
        assert_eq!(column_900[23], 10.0, "23:00 drops back to the setback");

        let column_600 =
            ramped_heating_column(&ramped_setpoint_config(600, "2024-01-01T00:00:00Z", "[7]"));
        assert_eq!(column_600.len(), 144);
        for step in 1..=6 {
            let expected = 10.0 + 10.0 * step as f64 / 6.0;
            assert!(
                (column_600[42 + step - 1] - expected).abs() < 1e-12,
                "600 s ramp step {step} must read {expected}, got {}",
                column_600[42 + step - 1]
            );
        }

        let column_3600 =
            ramped_heating_column(&ramped_setpoint_config(3600, "2024-01-01T00:00:00Z", "[7]"));
        assert_eq!(column_3600.len(), 24);
        assert_eq!(column_3600[6], 10.0);
        assert_eq!(
            column_3600[7], 20.0,
            "an hourly step evaluates the ramp at the hour's endpoint"
        );
        assert_eq!(column_3600[23], 10.0);
    }

    /// A step that starts before a ramp but ends inside it still targets the
    /// ramp at its end. Arbitrary civil start times need not align the step
    /// grid with the ramp's hour boundary.
    #[test]
    fn ramp_applies_when_a_step_ends_inside_the_ramp_hour() {
        let column =
            ramped_heating_column(&ramped_setpoint_config(900, "2024-01-01T06:50:00Z", "[7]"));
        let expected = 10.0 + 10.0 * 300.0 / 3600.0;
        assert!(
            (column[27] - expected).abs() < 1e-12,
            "the 06:50-07:05 step must end at {expected} C, got {} C",
            column[27]
        );
        assert!(
            (column[28] - (10.0 + 10.0 * 1200.0 / 3600.0)).abs() < 1e-12,
            "the following 07:05-07:20 step keeps its step-end target"
        );
    }

    /// A step that starts inside a ramp hour and ends in the next ramp hour
    /// targets the linear ramp at its actual end, including the end hour,
    /// instead of clamping to the old hour's endpoint.
    #[test]
    fn ramp_step_leaving_a_ramp_hour_targets_the_end_hour_value() {
        let mut config = ramped_setpoint_config(1800, "2024-01-01T07:45:00Z", "[7, 8]");
        config
            .setpoints
            .as_mut()
            .expect("setpoints exist")
            .heating_schedule_c = Some(vec![
            10.0, 10.0, 10.0, 10.0, 10.0, 10.0, 10.0, 15.0, 20.0, 20.0, 20.0, 20.0, 20.0, 20.0,
            20.0, 20.0, 20.0, 20.0, 20.0, 20.0, 20.0, 20.0, 20.0, 10.0,
        ]);
        let column = ramped_heating_column(&config);
        assert_eq!(column.len(), 48);
        // The civil 07:45 row is row 15 on the 1800 s grid.
        assert!(
            (column[15] - 16.25).abs() < 1e-12,
            "the 07:45-08:15 step must target the 08:15 ramp value 16.25 C, got {} C",
            column[15]
        );
        assert!(
            (column[16] - 18.75).abs() < 1e-12,
            "the following 08:15-08:45 step must continue hour 8's ramp to 18.75 C, got {} C",
            column[16]
        );
    }

    /// A mid-ramp civil start patches both building heating profiles at the
    /// start hour to the ramp's fractional value while leaving every other
    /// hourly endpoint unchanged.
    #[test]
    fn ramp_start_setpoint_interpolates_fractionally_and_leaves_other_hours() {
        let config = ramped_setpoint_config(900, "2024-01-01T07:30:00Z", "[7]");
        let mut building = build_synthetic_building(&config, None, None, None, None)
            .expect("the synthetic building builds");
        let start = chrono::DateTime::parse_from_rfc3339("2024-01-01T07:30:00Z")
            .expect("the start time parses");

        let weekday_before = building
            .heating_weekday_setpoints_c
            .clone()
            .expect("the weekday profile exists");
        let mut weekend_before = building
            .heating_weekend_setpoints_c
            .clone()
            .expect("the weekend profile exists");
        // Make the weekend profile differ at the ramp hour so updating only
        // one profile cannot pass.
        weekend_before[7] = 12.0;
        building.heating_weekend_setpoints_c = Some(weekend_before.clone());

        apply_synthetic_heating_ramp_start_setpoint(&config, start, &mut building)
            .expect("the ramp start patch applies");

        let weekday = building
            .heating_weekday_setpoints_c
            .as_ref()
            .expect("the weekday profile stays");
        let weekend = building
            .heating_weekend_setpoints_c
            .as_ref()
            .expect("the weekend profile stays");
        for (label, profile, before) in [
            ("weekday", weekday, &weekday_before),
            ("weekend", weekend, &weekend_before),
        ] {
            for (hour, (&actual, &previous)) in profile.iter().zip(before.iter()).enumerate() {
                let expected = if hour == 7 { 15.0 } else { previous };
                assert_eq!(
                    actual, expected,
                    "{label} profile hour {hour} must be {expected} C"
                );
            }
        }
    }

    /// A timestep coarser than the declared one-hour ramp cannot resolve its
    /// step-end targets and must fail rather than silently skipping recovery.
    #[test]
    fn ramp_rejects_steps_coarser_than_the_ramp_hour() {
        let err =
            build_synthetic_schedule(&ramped_setpoint_config(7200, "2024-01-01T00:00:00Z", "[7]"))
                .err()
                .expect("a two-hour step cannot resolve the one-hour recovery ramp");
        assert!(
            err.to_string().contains("time_res") && err.to_string().contains("3600"),
            "the error names the supported timestep bound: {err}"
        );
    }

    /// A run starting between midnight and the next hour still covers whole
    /// civil day cycles and addresses the ramp by the civil clock: rows
    /// anchor at midnight, so 07:00 is the 28th 15-minute row whatever hour
    /// the run starts.
    #[test]
    fn ramp_column_aligns_to_civil_time_when_the_run_starts_mid_day() {
        let column =
            ramped_heating_column(&ramped_setpoint_config(900, "2024-01-01T05:00:00Z", "[7]"));
        assert_eq!(column.len(), 96, "the table covers full civil-day cycles");
        assert_eq!(column[0], 10.0, "midnight is the setback hour");
        assert_eq!(column[28], 12.5, "07:00 is the first ramp step");
        assert_eq!(column[31], 20.0, "07:45 is the last ramp step");
        assert_eq!(column[32], 20.0, "08:00 holds the recovered setpoint");
        assert_eq!(column[92], 10.0, "23:00 drops back to the setback");
    }

    /// The ramp declaration fails closed on every shape a linear expansion
    /// cannot evaluate: no hourly schedule, an hour outside 0..24, a
    /// duplicated hour, or an endpoint that is the heating-disabled sentinel.
    #[test]
    fn ramp_declaration_fails_closed_on_malformed_shapes() {
        let no_schedule: SyntheticTomlConfig = toml::from_str(
            r#"
[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 900
duration = 86400

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"

[setpoints]
cooling_c = 27.0
heating_ramp_hours = [7]
"#,
        )
        .expect("the config parses");
        let err = build_synthetic_schedule(&no_schedule)
            .err()
            .expect("a ramp without heating_schedule_c must fail");
        assert!(
            err.to_string().contains("heating_ramp_hours")
                && err.to_string().contains("heating_schedule_c"),
            "the error names both fields: {err}"
        );

        let err =
            build_synthetic_schedule(&ramped_setpoint_config(900, "2024-01-01T00:00:00Z", "[24]"))
                .err()
                .expect("hour 24 is outside the day");
        assert!(
            err.to_string().contains("heating_ramp_hours") && err.to_string().contains("24"),
            "the error names the out-of-range hour: {err}"
        );

        let err = build_synthetic_schedule(&ramped_setpoint_config(
            900,
            "2024-01-01T00:00:00Z",
            "[7, 7]",
        ))
        .err()
        .expect("a duplicated hour must fail");
        assert!(
            err.to_string().contains("more than once"),
            "the error names the duplicate: {err}"
        );

        let disabled = hares_physics::constants::HEATING_DISABLED_SETPOINT_C;
        for (index, label) in [(7, "target"), (6, "previous")] {
            let mut config = ramped_setpoint_config(900, "2024-01-01T00:00:00Z", "[7]");
            config
                .setpoints
                .as_mut()
                .expect("setpoints exist")
                .heating_schedule_c
                .as_mut()
                .expect("the schedule exists")[index] = disabled;
            let err = build_synthetic_schedule(&config)
                .err()
                .unwrap_or_else(|| panic!("a {label} endpoint at the disabled setpoint must fail"));
            assert!(
                err.to_string().contains("heating_ramp_hours"),
                "the error names the ramp declaration: {err}"
            );
        }
    }

    /// The production ordering builds the schedule before the building (the
    /// building's column index comes from the schedule), so the schedule
    /// build is the fan table's first consumer: a table that is not 24
    /// elements must fail there with a typed error naming the field, not
    /// index past its end in the expansion loop.
    #[test]
    fn synthetic_schedule_rejects_a_malformed_fan_schedule_before_indexing() {
        let schedule = format!(
            "[{}]",
            std::iter::repeat_n("0.5", 23)
                .collect::<Vec<_>>()
                .join(", ")
        );
        let toml = format!(
            r#"
[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 86400

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"

[ventilation]
flow_schedule_m3_s = {schedule}
"#
        );
        let config: SyntheticTomlConfig = toml::from_str(&toml).expect("the config parses");
        let err = match build_synthetic_schedule(&config) {
            Ok(_) => panic!("a 23-element fan schedule must fail the schedule build"),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("flow_schedule_m3_s"),
            "the error must name the field, got: {err}"
        );
    }

    #[test]
    fn synthetic_output_table_names_reports() {
        use crate::dwelling::Dwelling;
        use std::fs;

        let toml = r#"building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 60
duration = 3600

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"

[output]
output_verbosity = 3
"#;
        let dir = tempfile::tempdir().expect("temp dir");
        let toml_path = dir.path().join("output_table.toml");
        fs::write(&toml_path, toml).expect("write temp TOML");
        let Err(err) = Dwelling::from_toml_config(&toml_path) else {
            panic!("an [output] table is a removed key of the dwelling table");
        };
        let message = err.to_string();
        assert!(
            message.contains("output") && message.contains("reports"),
            "the error names the removed [output] table and the reports list, got: {message}"
        );
    }

    #[test]
    fn synthetic_simulation_initialization_duration_names_warmup() {
        use crate::dwelling::Dwelling;
        use std::fs;

        let toml = r#"building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 60
duration = 3600
initialization_duration_s = 86400

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"
"#;
        let dir = tempfile::tempdir().expect("temp dir");
        let toml_path = dir.path().join("sim_init.toml");
        fs::write(&toml_path, toml).expect("write temp TOML");
        let Err(err) = Dwelling::from_toml_config(&toml_path) else {
            panic!(
                "initialization_duration_s under [simulation] is a removed key naming SimulationConfig.warmup"
            );
        };
        let message = err.to_string();
        assert!(
            message.contains("initialization_duration_s") && message.contains("warmup"),
            "the error names the removed key and SimulationConfig.warmup, got: {message}"
        );
    }

    /// B3 fix: synthetic weather sky_temp_c must be computed from physics,
    /// NOT set equal to outdoor_temp_c (which eliminates all LWR cooling).
    #[test]
    fn synthetic_sky_temp_is_below_outdoor_temp() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 60
duration = 3600
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"

[weather]
outdoor_temp_c = 10.0
dew_point_c = 5.0
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let weather = build_synthetic_weather(&config, Path::new(".")).expect("weather");
        // Clear sky at 10 °C / 5 °C dew point should produce sky_temp well
        // below outdoor_temp. The clear sky is typically 10–30 °C colder.
        assert!(
            weather.sky_temp_c[0] < config.weather.outdoor_temp_c - 5.0,
            "sky_temp_c ({}) must be at least 5 °C below outdoor_temp_c ({}) for clear sky",
            weather.sky_temp_c[0],
            config.weather.outdoor_temp_c,
        );
    }

    /// B3 fix: horizontal_infrared_w_m2 must be physically consistent with
    /// clear sky (sky_cover = 0), NOT hardcoded to 300 W/m².
    #[test]
    fn synthetic_horizontal_ir_matches_clear_sky_emissivity() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 60
duration = 3600
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"

[weather]
outdoor_temp_c = 0.0
dew_point_c = -5.0
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let weather = build_synthetic_weather(&config, Path::new(".")).expect("weather");
        let ir = weather.horizontal_infrared_w_m2[0];
        let t_air_k = config.weather.outdoor_temp_c + hares_input::KELVIN_OFFSET_C;
        let expected_ir = hares_input::berdahl_martin_sky_emissivity(config.weather.dew_point_c)
            * hares_input::STEFAN_BOLTZMANN
            * t_air_k.powi(4);
        assert_eq!(
            ir.to_bits(),
            expected_ir.to_bits(),
            "the clear-sky radiation must preserve the legacy fourth-power bits"
        );
        // At 0 °C / -5 °C dew point (cold clear sky, Denver winter):
        // Berdahl-Martin ε ≈ 0.732, IR ≈ 0.732 × σ × 273.15⁴ ≈ 183 W/m².
        // Must be well below the old hardcoded 300 W/m².
        assert!(
            (150.0..=250.0).contains(&ir),
            "horizontal IR {ir} out of expected range [150, 250] W/m² for clear sky at 0 °C",
        );
        assert_ne!(
            ir, 300.0,
            "horizontal IR must not equal the old hardcoded 300 W/m²"
        );
    }

    /// B3 fix: sky_temp_c and horizontal_infrared_w_m2 must be consistent
    /// with each other via the Stefan-Boltzmann relation.
    #[test]
    fn synthetic_sky_temp_and_ir_are_physically_consistent() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 60
duration = 3600
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"

[weather]
outdoor_temp_c = 10.0
dew_point_c = 5.0
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let weather = build_synthetic_weather(&config, Path::new(".")).expect("weather");
        let ir = weather.horizontal_infrared_w_m2[0];
        let sky_temp_c = weather.sky_temp_c[0];
        // Stefan-Boltzmann inversion: T_sky_K = (IR / σ)^0.25
        let sky_temp_k = (ir / hares_input::STEFAN_BOLTZMANN).powf(0.25);
        let sky_temp_c_check = sky_temp_k - hares_input::KELVIN_OFFSET_C;
        assert!(
            (sky_temp_c - sky_temp_c_check).abs() < 0.01,
            "sky_temp_c ({sky_temp_c}) inconsistent with IR ({ir}): \
             expected {sky_temp_c_check} from Stefan-Boltzmann inversion",
        );
    }

    // -------------------------------------------------------------------------
    // Ground temperature in synthetic weather
    // -------------------------------------------------------------------------

    /// For a constant synthetic dry-bulb series the temporal mean equals the
    /// per-record value, so ground_temp_c should equal outdoor_temp_c. This
    /// confirms no regression for existing callers that rely on the default
    /// temporal-mean approximation.
    #[test]
    fn synthetic_ground_temp_equals_outdoor_temp_for_constant_profile() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 86400
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"

[weather]
outdoor_temp_c = -20.0
dew_point_c = -25.0
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let weather = build_synthetic_weather(&config, Path::new(".")).expect("weather");
        // For a constant dry-bulb series, temporal mean == outdoor_temp_c.
        // ground_temp_c must equal that mean (= -20.0), not diverge from it.
        for (i, &gt) in weather.ground_temp_c.iter().enumerate() {
            assert!(
                (gt - (-20.0_f64)).abs() < 0.01,
                "step {i}: ground_temp_c ({gt}) should equal temporal mean (-20.0) \
                 for a constant-temperature profile",
            );
        }
    }

    /// When `weather.ground_temp_c = Some(8.0)` is set in config alongside
    /// `outdoor_temp_c = -20.0`, the explicit override takes precedence:
    /// deserialization yields `Some(8.0)`, and every weather record carries
    /// 8.0 regardless of the outdoor temperature.
    #[test]
    fn synthetic_ground_temp_override_takes_precedence_over_outdoor_temp() {
        let toml = r#"
building_id = 1
[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 86400
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0
[materials]
wall_r_value_m2_k_w = 2.0
[hvac]
equipment_name = "None"
[weather]
outdoor_temp_c = -20.0
dew_point_c = -25.0
ground_temp_c = 8.0
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        assert_eq!(config.weather.ground_temp_c, Some(8.0));
        let weather = build_synthetic_weather(&config, Path::new(".")).expect("weather");
        for (i, &gt) in weather.ground_temp_c.iter().enumerate() {
            assert!(
                (gt - 8.0_f64).abs() < 0.01,
                "step {i}: ground_temp_c ({gt}) should be 8.0"
            );
        }
    }

    /// `weather.ground_temp_c` with an EPW weather path takes effect: the
    /// parsed EPW ground series is replaced by the declared constant rather
    /// than silently ignored.
    #[test]
    fn synthetic_ground_temp_override_applies_with_epw_path() {
        let epw =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/examples/USA_CO_Denver.epw");
        let toml = format!(
            r#"
building_id = 1
[simulation]
start_time = "2023-01-01T00:00:00-07:00"
time_res = 3600
duration = 3600
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0
[materials]
wall_r_value_m2_k_w = 2.0
[hvac]
equipment_name = "None"
[weather]
epw_path = "{}"
ground_temp_c = 8.0
"#,
            epw.display()
        );
        let config: SyntheticTomlConfig = toml::from_str(&toml).expect("parse");
        assert_eq!(config.weather.ground_temp_c, Some(8.0));
        let weather = build_synthetic_weather(&config, Path::new(".")).expect("weather");
        assert!(!weather.ground_temp_c.is_empty());
        assert!(
            weather
                .ground_temp_c
                .iter()
                .all(|&temperature| temperature == 8.0),
            "every EPW record must carry the declared ground temperature override"
        );
    }

    // -------------------------------------------------------------------------
    // T-0189: Diurnal temperature profile in synthetic weather
    // -------------------------------------------------------------------------

    /// With `diurnal_amplitude_c = 10.0`, the dry-bulb series must not be
    /// constant: daily temperature should swing between a minimum and maximum.
    #[test]
    fn synthetic_diurnal_produces_variation() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 86400
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"

[weather]
outdoor_temp_c = 10.0
dew_point_c = 5.0
diurnal_amplitude_c = 10.0
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let weather = build_synthetic_weather(&config, Path::new(".")).expect("weather");
        let min = weather
            .dry_bulb_c
            .iter()
            .copied()
            .fold(f64::INFINITY, f64::min);
        let max = weather
            .dry_bulb_c
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        let range = max - min;
        assert!(
            range > 5.0,
            "dry_bulb_c range ({range:.2}) °C with amplitude 10 °C should exceed 5 °C"
        );
        assert_ne!(
            min, max,
            "dry_bulb_c min ({min}) must differ from max ({max})"
        );
    }

    /// The daily peak dry-bulb temperature must occur during afternoon hours
    /// (13–17 local time), not at midnight or dawn.
    #[test]
    fn synthetic_diurnal_peak_in_afternoon() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 86400
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"

[weather]
outdoor_temp_c = 10.0
dew_point_c = 5.0
diurnal_amplitude_c = 10.0
thermal_lag_h = 2.5
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let weather = build_synthetic_weather(&config, Path::new(".")).expect("weather");
        // Check first full day (hours 0..23).
        let mut peak_hour = 0;
        let mut peak_val = f64::NEG_INFINITY;
        for h in 0..24 {
            if weather.dry_bulb_c[h] > peak_val {
                peak_val = weather.dry_bulb_c[h];
                peak_hour = h;
            }
        }
        assert!(
            peak_hour > 12,
            "peak hour ({peak_hour}) must be after solar noon (12)"
        );
        assert!(
            peak_hour < 18,
            "peak hour ({peak_hour}) must be before sunset (~18)"
        );
        // Also verify the minimum occurs at dawn (~hour 2–5 local time).
        let mut trough_hour = 0;
        let mut trough_val = f64::INFINITY;
        for h in 0..24 {
            if weather.dry_bulb_c[h] < trough_val {
                trough_val = weather.dry_bulb_c[h];
                trough_hour = h;
            }
        }
        assert!(
            trough_hour < 12,
            "trough hour ({trough_hour}) should be before noon"
        );
    }

    /// With `diurnal_amplitude_c = 0.0`, the output must be constant
    /// (backward-compatible with pre-T-0189 behavior).
    #[test]
    fn synthetic_diurnal_zero_amplitude_is_constant() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 86400
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"

[weather]
outdoor_temp_c = 10.0
dew_point_c = 5.0
diurnal_amplitude_c = 0.0
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let weather = build_synthetic_weather(&config, Path::new(".")).expect("weather");
        let first = weather.dry_bulb_c[0];
        for (i, &t) in weather.dry_bulb_c.iter().enumerate() {
            assert!(
                (t - first).abs() < 1e-9,
                "step {i}: dry_bulb_c ({t}) differs from first ({first}) with zero amplitude"
            );
        }
    }

    /// When seasonal modulation is enabled (`seasonal_modulation = 0.4`), the
    /// diurnal temperature range in summer (July) must exceed the range in
    /// winter (January).
    #[test]
    fn synthetic_diurnal_seasonal_envelope() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 86400
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"

[weather]
outdoor_temp_c = 10.0
dew_point_c = 5.0
diurnal_amplitude_c = 10.0
thermal_lag_h = 2.5
seasonal_modulation = 0.4
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let weather = build_synthetic_weather(&config, Path::new(".")).expect("weather");

        fn daily_range_at_doy(weather: &WeatherTimeSeries, doy: u32) -> f64 {
            let start = (doy as usize - 1) * 24;
            let end = start + 24;
            let max = weather.dry_bulb_c[start..end]
                .iter()
                .copied()
                .fold(f64::NEG_INFINITY, f64::max);
            let min = weather.dry_bulb_c[start..end]
                .iter()
                .copied()
                .fold(f64::INFINITY, f64::min);
            max - min
        }

        let solstice_range = daily_range_at_doy(&weather, 172); // June 21
        let winter_range = daily_range_at_doy(&weather, 355); // Dec 21
        assert!(
            solstice_range > winter_range,
            "Summer solstice range ({solstice_range:.2}) must exceed winter solstice range ({winter_range:.2}) \
             with seasonal_modulation = 0.4"
        );

        // The seasonal envelope cos peaks at solstice: A_eff = A_base × (1 + B) = 14.0 °C,
        // so the full diurnal swing = 2 × 14.0 = 28.0 °C. Allow ±0.5 °C for floating-point
        // with the diurnal phase offset.
        assert!(
            (solstice_range - 28.0).abs() < 0.5,
            "Summer solstice range ({solstice_range:.2}) should be ~28.0 °C"
        );
        assert!(
            (winter_range - 12.0).abs() < 0.5,
            "Winter solstice range ({winter_range:.2}) should be ~12.0 °C (A_eff = 6.0 °C)"
        );

        // Cross-check: July (doy 202) still exceeds January (doy 15).
        let july_range = daily_range_at_doy(&weather, 202);
        let jan_range = daily_range_at_doy(&weather, 15);
        assert!(
            july_range > jan_range,
            "July daily range ({july_range:.2}) must exceed January daily range ({jan_range:.2}) \
             with seasonal_modulation = 0.4"
        );
    }

    // -------------------------------------------------------------------------
    // T-0225: Window area deducted from host wall in synthetic builder
    // -------------------------------------------------------------------------

    /// Window with `attached_to_wall_id` must have its area subtracted from the
    /// host wall's `area_m2` so the wall's opaque conduction path uses only the
    /// actual opaque area.
    #[test]
    fn window_area_deducted_from_host_wall() {
        let toml = r#"
building_id = 1
[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 3600
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0
[materials]
wall_r_value_m2_k_w = 2.0
[hvac]
equipment_name = "None"
[[boundaries]]
id = "wall-1"
boundary_type = "Wall"
area_m2 = 10.0
interior_zone = "Conditioned"
exterior_zone = "Outdoor"
[[boundaries.material_layers]]
thickness_m = 0.01
conductivity_w_m_k = 0.1
density_kg_m3 = 500.0
specific_heat_j_kg_k = 900.0

[[boundaries]]
id = "floor-1"
boundary_type = "Floor"
area_m2 = 10.0
interior_zone = "Conditioned"
exterior_zone = "Ground"
[[boundaries.material_layers]]
thickness_m = 0.01
conductivity_w_m_k = 0.1
density_kg_m3 = 500.0
specific_heat_j_kg_k = 900.0

[[windows]]
id = "win-1"
area_m2 = 2.0
u_factor_w_m2_k = 3.0
shgc = 0.7
attached_to_wall_id = "wall-1"
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let building = build_synthetic_building(&config, None, None, None, None)
            .expect("build synthetic building");

        let wall = building
            .boundaries
            .iter()
            .find(|b| b.id == "wall-1")
            .expect("host wall exists");
        assert!(
            (wall.area_m2 - 8.0).abs() < 1e-9,
            "Wall area after window deduction should be 8.0 m², got {}",
            wall.area_m2
        );

        // The window boundary should still exist with its own area.
        let win_boundary = building
            .boundaries
            .iter()
            .find(|b| b.id == "win-1")
            .expect("window boundary exists");
        assert!(
            (win_boundary.area_m2 - 2.0).abs() < 1e-9,
            "Window boundary area should be 2.0 m², got {}",
            win_boundary.area_m2
        );

        // Total boundary area: 8.0 (wall) + 2.0 (window) + 10.0 (floor) = 20.0.
        let total: f64 = building.boundaries.iter().map(|b| b.area_m2).sum();
        assert!(
            (total - 20.0).abs() < 1e-9,
            "Total area should be 20.0 m², got {}",
            total
        );
    }

    /// The deduction records the subsurface area on the host wall, so the
    /// gross exterior wall area recovers as `area_m2 +
    /// subsurface_area_m2` (the same identity the HPXML path keeps).
    #[test]
    fn window_deduction_records_host_wall_subsurface_area() {
        let toml_for = |wall_area: f64| {
            format!(
                r#"
building_id = 1
[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 3600
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0
[materials]
wall_r_value_m2_k_w = 2.0
[hvac]
equipment_name = "None"
[[boundaries]]
id = "wall-1"
boundary_type = "Wall"
area_m2 = {wall_area}
interior_zone = "Conditioned"
exterior_zone = "Outdoor"
[[boundaries.material_layers]]
thickness_m = 0.01
conductivity_w_m_k = 0.1
density_kg_m3 = 500.0
specific_heat_j_kg_k = 900.0
[[boundaries]]
id = "floor-1"
boundary_type = "Floor"
area_m2 = 10.0
interior_zone = "Conditioned"
exterior_zone = "Ground"
[[boundaries.material_layers]]
thickness_m = 0.01
conductivity_w_m_k = 0.1
density_kg_m3 = 500.0
specific_heat_j_kg_k = 900.0
[[windows]]
id = "win-1"
area_m2 = 2.0
u_factor_w_m2_k = 3.0
shgc = 0.7
attached_to_wall_id = "wall-1"
"#
            )
        };

        // The normal case: the subsurface record is the window's area and
        // the identity recovers the 10.0 m² gross.
        let config: SyntheticTomlConfig = toml::from_str(&toml_for(10.0)).expect("parse");
        let building = build_synthetic_building(&config, None, None, None, None)
            .expect("build synthetic building");
        let wall = building
            .boundaries
            .iter()
            .find(|b| b.id == "wall-1")
            .expect("host wall exists");
        assert!((wall.subsurface_area_m2 - 2.0).abs() < 1e-9);
        assert!((wall.area_m2 + wall.subsurface_area_m2 - 10.0).abs() < 1e-9);
    }

    /// BESTEST 600 south wall (9.6 m²) has two 6.0 m² windows (12 m² total).
    /// The south wall opaque area must be clamped to 0.0 when window area
    /// exceeds wall area, rather than going negative.
    #[test]
    fn bestest600_south_wall_area_clamped_to_zero() {
        let toml = r#"
building_id = 600
[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 3600
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6
[materials]
wall_r_value_m2_k_w = 2.0
[hvac]
equipment_name = "None"

[[boundaries]]
id = "south-wall"
boundary_type = "Wall"
area_m2 = 9.6
azimuth_deg = 180.0
tilt_deg = 90.0
interior_zone = "Conditioned"
exterior_zone = "Outdoor"
[[boundaries.material_layers]]
thickness_m = 0.01
conductivity_w_m_k = 0.1
density_kg_m3 = 500.0
specific_heat_j_kg_k = 900.0

[[boundaries]]
id = "north-wall"
boundary_type = "Wall"
area_m2 = 21.6
azimuth_deg = 0.0
tilt_deg = 90.0
interior_zone = "Conditioned"
exterior_zone = "Outdoor"
[[boundaries.material_layers]]
thickness_m = 0.01
conductivity_w_m_k = 0.1
density_kg_m3 = 500.0
specific_heat_j_kg_k = 900.0

[[boundaries]]
id = "east-wall"
boundary_type = "Wall"
area_m2 = 16.2
azimuth_deg = 90.0
tilt_deg = 90.0
interior_zone = "Conditioned"
exterior_zone = "Outdoor"
[[boundaries.material_layers]]
thickness_m = 0.01
conductivity_w_m_k = 0.1
density_kg_m3 = 500.0
specific_heat_j_kg_k = 900.0

[[boundaries]]
id = "west-wall"
boundary_type = "Wall"
area_m2 = 16.2
azimuth_deg = 270.0
tilt_deg = 90.0
interior_zone = "Conditioned"
exterior_zone = "Outdoor"
[[boundaries.material_layers]]
thickness_m = 0.01
conductivity_w_m_k = 0.1
density_kg_m3 = 500.0
specific_heat_j_kg_k = 900.0

[[boundaries]]
id = "roof"
boundary_type = "Roof"
area_m2 = 48.0
tilt_deg = 0.0
interior_zone = "Conditioned"
exterior_zone = "Outdoor"
[[boundaries.material_layers]]
thickness_m = 0.01
conductivity_w_m_k = 0.1
density_kg_m3 = 500.0
specific_heat_j_kg_k = 900.0

[[boundaries]]
id = "floor"
boundary_type = "Floor"
area_m2 = 48.0
tilt_deg = 180.0
interior_zone = "Conditioned"
exterior_zone = "Ground"
[[boundaries.material_layers]]
thickness_m = 0.01
conductivity_w_m_k = 0.1
density_kg_m3 = 500.0
specific_heat_j_kg_k = 900.0

[[windows]]
id = "south-window-1"
area_m2 = 6.0
azimuth_deg = 180.0
u_factor_w_m2_k = 3.0
shgc = 0.769
attached_to_wall_id = "south-wall"

[[windows]]
id = "south-window-2"
area_m2 = 6.0
azimuth_deg = 180.0
u_factor_w_m2_k = 3.0
shgc = 0.769
attached_to_wall_id = "south-wall"
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let building = build_synthetic_building(&config, None, None, None, None)
            .expect("build synthetic building");

        let south_wall = building
            .boundaries
            .iter()
            .find(|b| b.id == "south-wall")
            .expect("south wall exists");
        assert!(
            south_wall.area_m2 == 0.0,
            "South wall area with two 6.0 m² windows should be clamped to 0.0, got {}",
            south_wall.area_m2
        );
        assert!(
            (south_wall.subsurface_area_m2 - 9.6).abs() < 1e-9,
            "the clamped wall must cap its subsurface record at the declared gross area, got {}",
            south_wall.subsurface_area_m2
        );
        assert!(
            (south_wall.area_m2 + south_wall.subsurface_area_m2 - 9.6).abs() < 1e-9,
            "net plus subsurface area must recover the declared 9.6 m² gross wall area"
        );

        // Verify that total envelope area is no longer overestimated.
        // Walls/roof/floor after deduction:
        //   south: 9.6 - 12.0 = -2.4 → 0.0
        //   north: 21.6
        //   east:  16.2
        //   west:  16.2
        //   roof:  48.0
        //   floor: 48.0
        // Windows as boundaries:
        //   south-window-1: 6.0
        //   south-window-2: 6.0
        // Total = 0.0+21.6+16.2+16.2+48.0+48.0+6.0+6.0 = 162.0
        let total: f64 = building.boundaries.iter().map(|b| b.area_m2).sum();
        let expected_total = 162.0;
        assert!(
            (total - expected_total).abs() < 1e-9,
            "Total boundary area should be {expected_total} m² (no double-counting), got {total}"
        );
    }

    /// A synthetic zone with positive volume and only one structural face
    /// category (a single Wall, no Roof, no Floor) is an open, non-physical
    /// envelope: a typed Dwelling error naming the zone's face categories,
    /// in every build profile.
    #[test]
    fn synthetic_building_requires_a_floor_area_and_volume() {
        for (floor_area, volume, field) in [
            ("0.0", "120.0", "geometry.floor_area_m2"),
            ("48.0", "-1.0", "geometry.zone_volume_m3"),
        ] {
            let toml = format!(
                "building_id = 1\n[simulation]\nstart_time = \"2024-01-01T00:00:00Z\"\n\
                 time_res = 3600\nduration = 3600\n[geometry]\nnumber_of_bedrooms = 3.0\n\
                 floor_area_m2 = {floor_area}\n\
                 zone_volume_m3 = {volume}\n[materials]\nwall_r_value_m2_k_w = 2.0\n[hvac]\n\
                 equipment_name = \"None\"\n"
            );
            let config: SyntheticTomlConfig = toml::from_str(&toml).expect("parse");
            let err = build_synthetic_building(&config, None, None, None, None)
                .expect_err("a zone with no floor area or volume has no ceiling height");
            assert!(err.to_string().contains(field), "{err}");
        }
    }

    #[test]
    fn synthetic_building_rejects_open_envelope() {
        let toml = r#"
building_id = 1
[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 3600
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0
[materials]
wall_r_value_m2_k_w = 2.0
[hvac]
equipment_name = "None"

[[boundaries]]
id = "wall-1"
boundary_type = "Wall"
area_m2 = 10.0
interior_zone = "Conditioned"
exterior_zone = "Outdoor"
[[boundaries.material_layers]]
thickness_m = 0.01
conductivity_w_m_k = 0.1
density_kg_m3 = 500.0
specific_heat_j_kg_k = 900.0
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let result = build_synthetic_building(&config, None, None, None, None);
        let err = result.expect_err("a one-wall zone with positive volume must be rejected");
        let message = err.to_string();
        assert!(
            message.contains("Conditioned"),
            "the error must name the zone, got: {message}"
        );
        assert!(
            message.contains("Wall") && message.contains("Roof") && message.contains("Floor"),
            "the error must name the three face categories, got: {message}"
        );
    }

    /// Two of the three structural face categories (Wall + Floor, no Roof)
    /// close the envelope: the check is "at least 2 of 3", not "all 3".
    #[test]
    fn synthetic_building_accepts_two_of_three_face_categories() {
        let toml = r#"
building_id = 1
[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 3600
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0
[materials]
wall_r_value_m2_k_w = 2.0
[hvac]
equipment_name = "None"

[[boundaries]]
id = "wall-1"
boundary_type = "Wall"
area_m2 = 10.0
interior_zone = "Conditioned"
exterior_zone = "Outdoor"
[[boundaries.material_layers]]
thickness_m = 0.01
conductivity_w_m_k = 0.1
density_kg_m3 = 500.0
specific_heat_j_kg_k = 900.0

[[boundaries]]
id = "floor-1"
boundary_type = "Floor"
area_m2 = 10.0
interior_zone = "Conditioned"
exterior_zone = "Ground"
[[boundaries.material_layers]]
thickness_m = 0.01
conductivity_w_m_k = 0.1
density_kg_m3 = 500.0
specific_heat_j_kg_k = 900.0
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let building = build_synthetic_building(&config, None, None, None, None)
            .expect("build synthetic building");
        assert!(
            building
                .boundaries
                .iter()
                .any(|b| b.boundary_type == BoundaryType::Floor),
            "the Wall+Floor envelope must build with its floor present"
        );
    }

    /// A synthetic TOML whose `[[boundaries]]` are the given
    /// `(boundary_type, area_m2, interior_zone, exterior_zone)` faces.
    fn closure_test_config(faces: &[(&str, f64, &str, &str)]) -> SyntheticTomlConfig {
        let mut toml = String::from(
            r#"
building_id = 1
[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 3600
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0
[materials]
wall_r_value_m2_k_w = 2.0
[hvac]
equipment_name = "None"
"#,
        );
        for (idx, (boundary_type, area_m2, interior, exterior)) in faces.iter().enumerate() {
            toml.push_str(&format!(
                r#"
[[boundaries]]
id = "face-{idx}"
boundary_type = "{boundary_type}"
area_m2 = {area_m2:.1}
interior_zone = "{interior}"
exterior_zone = "{exterior}"
[[boundaries.material_layers]]
thickness_m = 0.01
conductivity_w_m_k = 0.1
density_kg_m3 = 500.0
specific_heat_j_kg_k = 900.0
"#
            ));
        }
        toml::from_str(&toml).expect("parse")
    }

    /// A slab is the zone's floor and a foundation wall is a wall: a
    /// slab-on-grade box and a walled foundation under a roof are closed.
    #[test]
    fn synthetic_closure_counts_slab_as_floor_and_foundation_wall_as_wall() {
        for faces in [
            vec![
                ("Wall", 10.0, "Conditioned", "Outdoor"),
                ("Slab", 10.0, "Conditioned", "Ground"),
            ],
            vec![
                ("FoundationWall", 10.0, "Conditioned", "Ground"),
                ("Slab", 10.0, "Conditioned", "Ground"),
                ("Roof", 10.0, "Conditioned", "Outdoor"),
            ],
        ] {
            build_synthetic_building(&closure_test_config(&faces), None, None, None, None)
                .unwrap_or_else(|err| panic!("{faces:?} is a closed envelope: {err}"));
        }
    }

    /// A face with no area closes nothing.
    #[test]
    fn synthetic_closure_rejects_a_zero_area_face() {
        let faces = [
            ("Wall", 10.0, "Conditioned", "Outdoor"),
            ("Roof", 0.0, "Conditioned", "Outdoor"),
        ];
        build_synthetic_building(&closure_test_config(&faces), None, None, None, None)
            .expect_err("a zero-area roof must not close the envelope");
    }

    /// Only the conditioned zone's own boundaries close it: an attic's roof
    /// is not the conditioned zone's roof.
    #[test]
    fn synthetic_closure_counts_only_the_zones_own_boundaries() {
        let faces = [
            ("Wall", 10.0, "Conditioned", "Outdoor"),
            ("Roof", 10.0, "Attic", "Outdoor"),
        ];
        build_synthetic_building(&closure_test_config(&faces), None, None, None, None)
            .expect_err("another zone's roof must not close the conditioned zone");
    }

    // -------------------------------------------------------------------------
    // T-0226: Auto-generated six-face envelope
    // -------------------------------------------------------------------------

    /// When no `[[boundaries]]` are configured, the builder auto-generates a
    /// closed six-face envelope: four vertical walls, a horizontal roof, and a
    /// horizontal floor.  Wall area is derived from floor area and ceiling
    /// height with a square footprint (aspect ratio 1.0).
    #[test]
    fn default_no_boundaries_auto_generates_six_face_envelope() {
        let toml = r#"
building_id = 1
[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 86400
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0
[materials]
wall_r_value_m2_k_w = 2.5
[hvac]
equipment_name = "None"
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let building = build_synthetic_building(&config, None, None, None, None)
            .expect("build synthetic building");

        // Exclude windows from the face count (none configured here).
        let non_window: Vec<_> = building
            .boundaries
            .iter()
            .filter(|b| {
                !matches!(
                    b.boundary_type,
                    BoundaryType::Window | BoundaryType::Skylight
                )
            })
            .collect();

        // Must have exactly 6 faces: 4 walls + roof + floor.
        assert_eq!(
            non_window.len(),
            6,
            "Expected 6 envelope faces, got {}: {:?}",
            non_window.len(),
            non_window.iter().map(|b| &b.id).collect::<Vec<_>>()
        );

        let walls: Vec<_> = non_window
            .iter()
            .filter(|b| b.boundary_type == BoundaryType::Wall)
            .collect();
        assert_eq!(walls.len(), 4, "Expected 4 walls, got {}", walls.len());

        let roof = non_window
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Roof)
            .expect("roof must exist");
        let floor = non_window
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Floor)
            .expect("floor must exist");

        // Ceiling height = 120 / 48 = 2.5 m.
        // Side length = sqrt(48) ≈ 6.9282 m.
        // Each wall area = 6.9282 * 2.5 ≈ 17.3205 m².
        let expected_wall_area = (48.0_f64).sqrt() * (120.0 / 48.0);
        for wall in &walls {
            assert!(
                (wall.area_m2 - expected_wall_area).abs() < 1e-9,
                "Wall {} area {:.6} != expected {:.6}",
                wall.id,
                wall.area_m2,
                expected_wall_area
            );
        }

        // Roof and floor area = floor_area_m2 = 48.0 m².
        assert!(
            (roof.area_m2 - 48.0).abs() < 1e-9,
            "Roof area {:.6} != 48.0",
            roof.area_m2
        );
        assert!(
            (floor.area_m2 - 48.0).abs() < 1e-9,
            "Floor area {:.6} != 48.0",
            floor.area_m2
        );

        // All faces share the configured R-value.
        for face in &non_window {
            assert_eq!(
                face.assembly_r_value_m2_k_w,
                Some(config.materials.wall_r_value_m2_k_w),
                "Face {} has wrong R-value",
                face.id
            );
        }

        // Wall azimuths must be 0°, 90°, 180°, 270°.
        let mut azimuths: Vec<f64> = walls.iter().map(|w| w.azimuth_deg.unwrap()).collect();
        azimuths.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert_eq!(
            azimuths,
            vec![0.0, 90.0, 180.0, 270.0],
            "Wall azimuths should be N/E/S/W"
        );

        // All walls are vertical, roof is horizontal facing up, floor is
        // horizontal facing down.
        for wall in &walls {
            assert_eq!(
                wall.tilt_deg,
                Some(90.0),
                "Wall {} tilt should be 90°",
                wall.id
            );
        }
        assert_eq!(roof.tilt_deg, Some(0.0), "Roof tilt should be 0°");
        assert_eq!(floor.tilt_deg, Some(180.0), "Floor tilt should be 180°");

        // Wall exterior = Outdoor, floor exterior = Ground, roof exterior = Outdoor.
        assert_eq!(roof.exterior, hares_types::ZoneRef::Outdoor);
        assert_eq!(floor.exterior, hares_types::ZoneRef::Ground);
        for wall in &walls {
            assert_eq!(wall.exterior, hares_types::ZoneRef::Outdoor);
        }
    }

    /// When explicit `[[boundaries]]` are configured, the auto-generation
    /// path is skipped and the explicit boundaries are used unchanged.
    #[test]
    fn explicit_boundaries_not_affected_by_auto_generation() {
        let toml = r#"
building_id = 1
[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 86400
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 100.0
zone_volume_m3 = 300.0
[materials]
wall_r_value_m2_k_w = 3.0
[hvac]
equipment_name = "None"

[[boundaries]]
id = "custom-wall"
boundary_type = "Wall"
area_m2 = 25.0
interior_zone = "Conditioned"
exterior_zone = "Outdoor"
[[boundaries.material_layers]]
thickness_m = 0.01
conductivity_w_m_k = 0.1
density_kg_m3 = 500.0
specific_heat_j_kg_k = 900.0

[[boundaries]]
id = "custom-roof"
boundary_type = "Roof"
area_m2 = 100.0
interior_zone = "Conditioned"
exterior_zone = "Outdoor"
[[boundaries.material_layers]]
thickness_m = 0.01
conductivity_w_m_k = 0.1
density_kg_m3 = 500.0
specific_heat_j_kg_k = 900.0
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let building = build_synthetic_building(&config, None, None, None, None)
            .expect("build synthetic building");

        // The builder must use the explicit boundaries, not auto-generate.
        assert_eq!(
            building.boundaries.len(),
            2,
            "Should have exactly 2 explicit boundaries"
        );
        assert!(building.boundaries.iter().any(|b| b.id == "custom-wall"));
        assert!(building.boundaries.iter().any(|b| b.id == "custom-roof"));

        let wall = building
            .boundaries
            .iter()
            .find(|b| b.id == "custom-wall")
            .expect("custom-wall must exist");
        assert!(
            (wall.area_m2 - 25.0).abs() < 1e-9,
            "Custom wall area should be 25.0 m², got {}",
            wall.area_m2
        );
    }

    /// Benchmark-style TOML (matching `benches/common.rs::synthetic_toml_case`)
    /// produces a six-face envelope with total wall area consistent with
    /// floor area and volume-derived ceiling height.  The pre-T-0226 single-wall
    /// path produced a non-physical envelope; this test guards against
    /// regression of that behavior.
    #[test]
    fn benchmark_style_default_produces_physically_closed_envelope() {
        // Mirror the TOML from benches/common.rs::synthetic_toml_case exactly.
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 60
duration = 86400
output_chunk_size = 1000
master_seed = 0
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "Furnace"
fuel = "electricity"
heating_capacity_kbtu_h = 25.0

[weather]
outdoor_temp_c = 8.0
dew_point_c = 4.0
rel_humidity_pct = 55.0
pressure_kpa = 101.325

[schedule]
occupancy = 1.0
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let building = build_synthetic_building(&config, None, None, None, None)
            .expect("build synthetic building");

        let non_window: Vec<_> = building
            .boundaries
            .iter()
            .filter(|b| {
                !matches!(
                    b.boundary_type,
                    BoundaryType::Window | BoundaryType::Skylight
                )
            })
            .collect();

        // Six-face envelope expected.
        assert_eq!(
            non_window.len(),
            6,
            "Benchmark-style default should produce 6 envelope faces"
        );

        // Total wall area should be 4 * sqrt(48) * (120/48) ≈ 69.28 m²,
        // not the 145 m² `wall_area_m2` from the old single-wall path.
        let ceiling_height_m = 120.0 / 48.0;
        let side_m = 48.0_f64.sqrt();
        let expected_wall_area_total = 4.0 * side_m * ceiling_height_m;
        let actual_wall_area_total: f64 = non_window
            .iter()
            .filter(|b| b.boundary_type == BoundaryType::Wall)
            .map(|b| b.area_m2)
            .sum();
        assert!(
            (actual_wall_area_total - expected_wall_area_total).abs() < 1e-9,
            "Total wall area {actual_wall_area_total} != expected {expected_wall_area_total}"
        );

        // The old single-wall area (145 m²) must NOT match — this proves
        // the envelope is no longer a single inflated wall.
        assert!(
            (actual_wall_area_total - 145.0).abs() > 1.0,
            "Total wall area {actual_wall_area_total} should not match the old 145 m² default"
        );

        // Roof + floor = 2 * floor_area = 96 m².
        let roof_area = non_window
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Roof)
            .map(|b| b.area_m2)
            .unwrap();
        let floor_area_envelope = non_window
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Floor)
            .map(|b| b.area_m2)
            .unwrap();
        assert!(
            (roof_area - 48.0).abs() < 1e-9,
            "Roof area {roof_area} != 48.0"
        );
        assert!(
            (floor_area_envelope - 48.0).abs() < 1e-9,
            "Floor area {floor_area_envelope} != 48.0"
        );
    }

    // ── Default boundary thermal mass invariants ───────────────────

    /// Default synthetic building (no `[[boundaries]]` in TOML) produces
    /// boundaries whose assembled RC network has capacitance-bearing nodes
    /// from the default concrete material layer.
    #[test]
    fn default_synthetic_boundaries_have_capacitance_nodes() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 60
duration = 86400
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let building = build_synthetic_building(&config, None, None, None, None)
            .expect("build synthetic building");

        // Verify each non-window boundary carries exactly one concrete
        // material layer with non-zero density and specific_heat.
        let non_window: Vec<_> = building
            .boundaries
            .iter()
            .filter(|b| {
                !matches!(
                    b.boundary_type,
                    BoundaryType::Window | BoundaryType::Skylight
                )
            })
            .collect();

        assert!(
            !non_window.is_empty(),
            "Default synthetic building must have non-window boundaries"
        );

        for b in &non_window {
            assert_eq!(
                b.material_layers.len(),
                1,
                "boundary '{}' should have exactly one default material layer",
                b.id
            );
            let layer = &b.material_layers[0];
            assert!(
                layer.density_kg_m3 > 0.0,
                "boundary '{}' material layer has zero density",
                b.id
            );
            assert!(
                layer.specific_heat_j_kg_k > 0.0,
                "boundary '{}' material layer has zero specific_heat",
                b.id
            );
            assert!(
                layer.conductivity_w_m_k > 0.0,
                "boundary '{}' material layer has zero conductivity",
                b.id
            );
            assert!(
                layer.thickness_m > 0.0,
                "boundary '{}' material layer has zero thickness",
                b.id
            );
            // The boundary area must be non-zero for the layer's capacitance.
            assert!(b.area_m2 > 0.0, "boundary '{}' has zero area", b.id);
        }

        // Assemble the RC network and verify capacitance nodes exist
        // in the diagnostics.
        let store = hares_input::DefaultsStore::empty();
        let boundary_inputs = crate::dwelling::conversions::building_to_boundary_inputs(
            &building, 1, &store, 2.0, 10.0, 10.0,
        )
        .expect("building_to_boundary_inputs");

        let zone_inputs = vec![hares_envelope::ZoneInput {
            floor_area_m2: Some(48.0),
            volume_m3: Some(120.0),
            temperature_capacitance_multiplier:
                hares_envelope::boundary_rc::TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let zone_caps = hares_envelope::derive_zone_capacitances(
            &zone_inputs,
            hares_physics::constants::SEA_LEVEL_PRESSURE_PA,
        )
        .expect("derive_zone_capacitances");

        let (_rc, diag) = hares_envelope::assemble_building_rc(
            &boundary_inputs,
            1,
            &zone_caps,
            hares_envelope::InteriorLwrMethod::StarMesh,
        )
        .expect("assemble_building_rc");

        // Every non-window boundary must have at least one RC node in
        // the assembled network. Windows are excluded because their
        // glass-layer path legitimately produces n_rc_nodes = 0; film
        // resistance alone does not create a dedicated capacitance node.
        let non_window_indices: HashSet<usize> = building
            .boundaries
            .iter()
            .enumerate()
            .filter(|(_, b)| {
                !matches!(
                    b.boundary_type,
                    BoundaryType::Window | BoundaryType::Skylight
                )
            })
            .map(|(i, _)| i)
            .collect();

        for bd in &diag.boundaries {
            if !non_window_indices.contains(&bd.boundary_idx) {
                continue;
            }
            assert!(
                bd.n_rc_nodes > 0 || bd.capacitance_j_k > 0.0,
                "boundary idx {} has no capacitance-bearing RC nodes",
                bd.boundary_idx
            );
        }
    }

    /// Regression: the default building's state-space model has more states
    /// than the number of thermal zones, confirming higher-order thermal
    /// dynamics from the default concrete material layers.  A pure first-order
    /// RC system would have exactly `n_zones` states.
    #[test]
    fn default_synthetic_building_has_higher_order_eigenvalue_spectrum() {
        use nalgebra::DMatrix;

        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 60
duration = 86400
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let building = build_synthetic_building(&config, None, None, None, None)
            .expect("build synthetic building");

        let n_non_window = building
            .boundaries
            .iter()
            .filter(|b| {
                !matches!(
                    b.boundary_type,
                    BoundaryType::Window | BoundaryType::Skylight
                )
            })
            .count();

        let store = hares_input::DefaultsStore::empty();
        let boundary_inputs = crate::dwelling::conversions::building_to_boundary_inputs(
            &building, 1, &store, 2.0, 10.0, 10.0,
        )
        .expect("building_to_boundary_inputs");

        let zone_inputs = vec![hares_envelope::ZoneInput {
            floor_area_m2: Some(48.0),
            volume_m3: Some(120.0),
            temperature_capacitance_multiplier:
                hares_envelope::boundary_rc::TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let zone_caps = hares_envelope::derive_zone_capacitances(
            &zone_inputs,
            hares_physics::constants::SEA_LEVEL_PRESSURE_PA,
        )
        .expect("derive_zone_capacitances");

        let (rc, diag) = hares_envelope::assemble_building_rc(
            &boundary_inputs,
            1,
            &zone_caps,
            hares_envelope::InteriorLwrMethod::StarMesh,
        )
        .expect("assemble_building_rc");

        let n_zones = 1;
        let n_states = rc.a_c.nrows();

        // Six material-layered faces: the split rule resolves each face's
        // layer at 15 sub-layer nodes (δ_p ≈ 0.031 m at R = 2.0, k = 0.075,
        // ρ = 2400, c_p = 880) and the assembly's band-limited reduction
        // condenses each to its 5-node ladder, plus the zone air node:
        // 31 states.
        assert_eq!(
            n_states, 31,
            "the default synthetic building's six faces' reduced 5-node \
             ladders plus the zone air make 31 states; got {n_states}"
        );

        // The default face resolves 4.8 diurnal penetration depths, past
        // the five-node ladder's 3.05-depth reach: each face's fit's
        // diurnal transmittance residual measures 24 percent, past the 2
        // percent bound, and the assembly counts it per face. The accuracy
        // cost is recorded, never silent.
        assert_eq!(
            diag.reduction_fit_exceedance_count, n_non_window,
            "each of the {n_non_window} default faces' past-bound fits is counted"
        );

        assert!(
            n_states > n_zones,
            "Default synthetic building with {} non-window boundaries has {} states \
             (expected > {} zone nodes).  A first-order RC system would have \
             exactly {} state(s); {} states confirm higher-order dynamics.",
            n_non_window,
            n_states,
            n_zones,
            n_zones,
            n_states
        );

        // Also check that the continuous system is stable (all eigenvalues
        // have negative real parts — energy must decay).
        use hares_envelope::state_space::discretize_zoh;
        let b_c = DMatrix::<f64>::zeros(n_states, rc.n_ext.max(1));
        let (a_d, _b_d) = discretize_zoh(&rc.a_c, &b_c, 60.0).expect("ZOH");
        let discrete_eigs = a_d.complex_eigenvalues();
        let stable = discrete_eigs.iter().all(|eig| eig.norm() < 1.0);
        assert!(
            stable,
            "Discrete eigenvalue magnitudes must all be < 1.0 (stable)."
        );
    }

    /// Regression: the benchmark-style synthetic building produces a
    /// numerically stable state-space model with all discrete eigenvalue
    /// magnitudes well within the unit circle.  Uses the actual eigenvalue
    /// decomposition rather than the conservative Gershgorin bound.
    #[test]
    fn benchmark_synthetic_building_is_numerically_stable() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 60
duration = 86400
output_chunk_size = 1000
master_seed = 0
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "Furnace"
fuel = "electricity"
heating_capacity_kbtu_h = 25.0

[weather]
outdoor_temp_c = 8.0
dew_point_c = 4.0
rel_humidity_pct = 55.0
pressure_kpa = 101.325

[schedule]
occupancy = 1.0
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let building = build_synthetic_building(&config, None, None, None, None)
            .expect("build synthetic building");

        let store = hares_input::DefaultsStore::empty();
        let boundary_inputs = crate::dwelling::conversions::building_to_boundary_inputs(
            &building, 1, &store, 2.0, 10.0, 10.0,
        )
        .expect("building_to_boundary_inputs");

        let zone_inputs = vec![hares_envelope::ZoneInput {
            floor_area_m2: Some(48.0),
            volume_m3: Some(120.0),
            temperature_capacitance_multiplier:
                hares_envelope::boundary_rc::TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let zone_caps = hares_envelope::derive_zone_capacitances(
            &zone_inputs,
            hares_physics::constants::SEA_LEVEL_PRESSURE_PA,
        )
        .expect("derive_zone_capacitances");

        let (rc, _diag) = hares_envelope::assemble_building_rc(
            &boundary_inputs,
            1,
            &zone_caps,
            hares_envelope::InteriorLwrMethod::StarMesh,
        )
        .expect("assemble_building_rc");

        let a_c = &rc.a_c;
        let n_states = a_c.nrows();
        // Empty B_c (no external driving inputs affect eigenvalue stability).
        let b_c = nalgebra::DMatrix::<f64>::zeros(n_states, rc.n_ext.max(1));

        // Discretize: A_d = expm(A_c · dt).
        use hares_envelope::state_space::discretize_zoh;
        let (a_d, _b_d) = discretize_zoh(a_c, &b_c, 60.0).expect("ZOH discretization");

        let discrete_eigs = a_d.complex_eigenvalues();
        let max_mag = discrete_eigs
            .iter()
            .fold(0.0f64, |m, eig| m.max(eig.norm()));

        assert!(
            max_mag < 1.0 - 1e-9,
            "Benchmark synthetic building has marginally unstable discrete eigenvalue: \
             max magnitude = {:.6} (expected < 1.0).",
            max_mag
        );
    }

    // ── T-0228: HVAC capacity autosizing for synthetic buildings ───────────

    /// When `heating_capacity_kbtu_h` is NOT set in the TOML config,
    /// `hvac_capacity_w` must be `None`, signalling to the dwelling builder
    /// that capacity should be autosized from building UA and design
    /// temperatures per ACCA Manual S-2017 §4.
    #[test]
    fn no_explicit_capacity_produces_none_hvac_capacity_w() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 60
duration = 86400
output_chunk_size = 1000
master_seed = 0
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "Furnace"
fuel = "electricity"

[setpoints]
cooling_c = 25.0

[weather]
outdoor_temp_c = 10.0
dew_point_c = 5.0

[schedule]
occupancy = 1.0
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let building = build_synthetic_building(&config, None, None, None, None)
            .expect("build synthetic building");

        assert!(
            building.hvac_capacity_w.is_none(),
            "hvac_capacity_w must be None when heating_capacity_kbtu_h is not set, \
             got {:?}",
            building.hvac_capacity_w
        );
    }

    /// When `heating_capacity_kbtu_h` IS set in the TOML config,
    /// `hvac_capacity_w` must carry the explicit value in watts.
    #[test]
    fn explicit_capacity_preserves_hvac_capacity_w() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 60
duration = 86400
output_chunk_size = 1000
master_seed = 0
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "Furnace"
fuel = "electricity"
heating_capacity_kbtu_h = 25.0

[weather]
outdoor_temp_c = 10.0
dew_point_c = 5.0

[schedule]
occupancy = 1.0
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let building = build_synthetic_building(&config, None, None, None, None)
            .expect("build synthetic building");

        let expected_w = hares_physics::units::power_btu_h_to_w(25.0 * 1000.0);
        let actual_w = building
            .hvac_capacity_w
            .expect("hvac_capacity_w must be Some when capacity is set");
        assert!(
            (actual_w - expected_w).abs() < 0.01,
            "hvac_capacity_w = {actual_w} W, expected ~{expected_w:.1} W for 25 kBTU/h"
        );
    }

    /// When `heating_capacity_kbtu_h` is not set, the HPXML
    /// `<HeatingCapacity>` element must be absent so the resolver flags
    /// `autosize_heating = true`.
    #[test]
    fn no_explicit_capacity_omits_heating_capacity_from_xml() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 60
duration = 86400
output_chunk_size = 1000
master_seed = 0
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "Furnace"
fuel = "electricity"

[setpoints]
cooling_c = 25.0

[weather]
outdoor_temp_c = 10.0
dew_point_c = 5.0

[schedule]
occupancy = 1.0
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let building = build_synthetic_building(&config, None, None, None, None)
            .expect("build synthetic building");

        let hvac = find_xml_child(&building.details_xml.children, "Systems")
            .and_then(|s| find_xml_child(&s.children, "HVAC"))
            .expect("HVAC section must exist");
        let heating_system = find_xml_child(&hvac.children, "HeatingSystem")
            .expect("HeatingSystem must exist when equipment_name is 'Furnace'");
        let heating_capacity = find_xml_child(&heating_system.children, "HeatingCapacity");
        assert!(
            heating_capacity.is_none(),
            "HeatingCapacity must NOT be present when heating_capacity_kbtu_h is not set"
        );
    }

    /// When `heating_capacity_kbtu_h` IS set, the HPXML
    /// `<HeatingCapacity>` element must be present with the correct value.
    #[test]
    fn explicit_capacity_includes_heating_capacity_in_xml() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 60
duration = 86400
output_chunk_size = 1000
master_seed = 0
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "Furnace"
fuel = "electricity"
heating_capacity_kbtu_h = 25.0

[setpoints]
cooling_c = 25.0

[weather]
outdoor_temp_c = 10.0
dew_point_c = 5.0

[schedule]
occupancy = 1.0
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let building = build_synthetic_building(&config, None, None, None, None)
            .expect("build synthetic building");

        let hvac = find_xml_child(&building.details_xml.children, "Systems")
            .and_then(|s| find_xml_child(&s.children, "HVAC"))
            .expect("HVAC section must exist");
        let heating_system = find_xml_child(&hvac.children, "HeatingSystem")
            .expect("HeatingSystem must exist when equipment_name is 'Furnace'");
        let heating_capacity = find_xml_child(&heating_system.children, "HeatingCapacity")
            .expect("HeatingCapacity must be present when heating_capacity_kbtu_h is set");
        let text: f64 = heating_capacity.text.parse().expect("must parse as f64");
        let expected_btu_h = 25_000.0;
        assert!(
            (text - expected_btu_h).abs() < 1.0,
            "HeatingCapacity = {text} BTU/h, expected {expected_btu_h}"
        );
    }

    /// Cooling capacity must be independently autosized, not set to the
    /// heating capacity value. When `heating_capacity_kbtu_h` is not set,
    /// `<CoolingCapacity>` must be absent so the resolver flags
    /// `autosize_cooling = true`.
    #[test]
    fn no_explicit_capacity_omits_cooling_capacity_from_xml() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 60
duration = 86400
output_chunk_size = 1000
master_seed = 0
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "Furnace"
fuel = "electricity"

[setpoints]
cooling_c = 25.0

[weather]
outdoor_temp_c = 10.0
dew_point_c = 5.0

[schedule]
occupancy = 1.0
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let building = build_synthetic_building(&config, None, None, None, None)
            .expect("build synthetic building");

        let hvac = find_xml_child(&building.details_xml.children, "Systems")
            .and_then(|s| find_xml_child(&s.children, "HVAC"))
            .expect("HVAC section must exist");
        // CoolingSystem is present because setpoints are configured
        // (has_cooling = true), but CoolingCapacity must be absent.
        let cooling_system = find_xml_child(&hvac.children, "CoolingSystem");
        assert!(
            cooling_system.is_some(),
            "CoolingSystem must exist when setpoints are configured"
        );
        let cooling_capacity =
            cooling_system.and_then(|cs| find_xml_child(&cs.children, "CoolingCapacity"));
        assert!(
            cooling_capacity.is_none(),
            "CoolingCapacity must NOT be present when heating_capacity_kbtu_h is not set"
        );
    }

    // ── T-0229: Material property range validation ──────────────────────

    /// Synthetic builder with `wall_r_value_m2_k_w = 0.0` returns a clear error
    /// referencing the TOML field.
    #[test]
    fn wall_r_value_zero_returned_as_error() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 3600
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 0.0

[hvac]
equipment_name = "None"
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let result = build_synthetic_building(&config, None, None, None, None);
        assert!(result.is_err(), "should fail with zero wall_r_value");
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("wall_r_value_m2_k_w"),
            "error message must reference the TOML field, got: {err}"
        );
        assert!(
            err.contains("positive"),
            "error message must explain the constraint, got: {err}"
        );
    }

    /// Synthetic builder with `wall_r_value_m2_k_w = -1.0` (negative) is
    /// also rejected.
    #[test]
    fn wall_r_value_negative_returned_as_error() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 3600
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = -1.0

[hvac]
equipment_name = "None"
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let result = build_synthetic_building(&config, None, None, None, None);
        assert!(result.is_err(), "should fail with negative wall_r_value");
    }

    /// Synthetic builder with `shgc = 1.5` returns an error.
    #[test]
    fn shgc_above_one_returned_as_error() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 3600
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"

[[windows]]
id = "win-1"
area_m2 = 2.0
u_factor_w_m2_k = 3.0
shgc = 1.5
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let result = build_synthetic_building(&config, None, None, None, None);
        assert!(result.is_err(), "should fail with shgc = 1.5");
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("SHGC"),
            "error message must reference SHGC, got: {err}"
        );
    }

    /// Synthetic builder with `shgc = 1.0` succeeds (boundary value).
    #[test]
    fn shgc_at_one_succeeds() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 3600
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"

[[windows]]
id = "win-1"
area_m2 = 2.0
u_factor_w_m2_k = 3.0
shgc = 1.0
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let result = build_synthetic_building(&config, None, None, None, None);
        assert!(
            result.is_ok(),
            "shgc = 1.0 should be accepted as a boundary value"
        );
    }

    /// Synthetic builder with `shgc = 0.0` succeeds (boundary value).
    #[test]
    fn shgc_at_zero_succeeds() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 3600
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"

[[windows]]
id = "win-1"
area_m2 = 2.0
u_factor_w_m2_k = 3.0
shgc = 0.0
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let result = build_synthetic_building(&config, None, None, None, None);
        assert!(
            result.is_ok(),
            "shgc = 0.0 should be accepted as a boundary value"
        );
    }

    /// Synthetic builder with `conductivity_w_m_k = 0.0` and
    /// `thickness_m = 0.1` returns an error.
    #[test]
    fn zero_conductivity_with_positive_thickness_returned_as_error() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 3600
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"

[[boundaries]]
id = "wall-1"
boundary_type = "Wall"
area_m2 = 10.0
interior_zone = "Conditioned"
exterior_zone = "Outdoor"
[[boundaries.material_layers]]
thickness_m = 0.1
conductivity_w_m_k = 0.0
density_kg_m3 = 500.0
specific_heat_j_kg_k = 900.0

[[boundaries]]
id = "floor-1"
boundary_type = "Floor"
area_m2 = 10.0
interior_zone = "Conditioned"
exterior_zone = "Ground"
[[boundaries.material_layers]]
thickness_m = 0.01
conductivity_w_m_k = 0.1
density_kg_m3 = 500.0
specific_heat_j_kg_k = 900.0
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let result = build_synthetic_building(&config, None, None, None, None);
        assert!(
            result.is_err(),
            "should fail with conductivity = 0.0 and thickness = 0.1 m"
        );
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("conductivity_w_m_k"),
            "error message must reference conductivity field, got: {err}"
        );
        assert!(
            err.contains("positive"),
            "error message must explain the constraint, got: {err}"
        );
    }

    /// Zero-density layer with positive thickness succeeds (zero-capacitance
    /// is a valid steady-state choice) — but emits a warning.
    #[test]
    fn zero_density_with_positive_thickness_succeeds() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 3600
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"

[[boundaries]]
id = "wall-1"
boundary_type = "Wall"
area_m2 = 10.0
interior_zone = "Conditioned"
exterior_zone = "Outdoor"
[[boundaries.material_layers]]
thickness_m = 0.1
conductivity_w_m_k = 1.0
density_kg_m3 = 0.0
specific_heat_j_kg_k = 900.0

[[boundaries]]
id = "floor-1"
boundary_type = "Floor"
area_m2 = 10.0
interior_zone = "Conditioned"
exterior_zone = "Ground"
[[boundaries.material_layers]]
thickness_m = 0.01
conductivity_w_m_k = 0.1
density_kg_m3 = 500.0
specific_heat_j_kg_k = 900.0
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let result = build_synthetic_building(&config, None, None, None, None);
        assert!(
            result.is_ok(),
            "zero density with positive thickness should succeed (warning emitted)"
        );
    }

    /// Zero-specific-heat layer with positive thickness succeeds.
    #[test]
    fn zero_specific_heat_with_positive_thickness_succeeds() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 3600
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"

[[boundaries]]
id = "wall-1"
boundary_type = "Wall"
area_m2 = 10.0
interior_zone = "Conditioned"
exterior_zone = "Outdoor"
[[boundaries.material_layers]]
thickness_m = 0.1
conductivity_w_m_k = 1.0
density_kg_m3 = 500.0
specific_heat_j_kg_k = 0.0

[[boundaries]]
id = "floor-1"
boundary_type = "Floor"
area_m2 = 10.0
interior_zone = "Conditioned"
exterior_zone = "Ground"
[[boundaries.material_layers]]
thickness_m = 0.01
conductivity_w_m_k = 0.1
density_kg_m3 = 500.0
specific_heat_j_kg_k = 900.0
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let result = build_synthetic_building(&config, None, None, None, None);
        assert!(
            result.is_ok(),
            "zero specific_heat with positive thickness should succeed (warning emitted)"
        );
    }

    /// Negative density is rejected outright (physically impossible).
    #[test]
    fn negative_density_returned_as_error() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 3600
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"

[[boundaries]]
id = "wall-1"
boundary_type = "Wall"
area_m2 = 10.0
interior_zone = "Conditioned"
exterior_zone = "Outdoor"
[[boundaries.material_layers]]
thickness_m = 0.1
conductivity_w_m_k = 1.0
density_kg_m3 = -500.0
specific_heat_j_kg_k = 900.0

[[boundaries]]
id = "floor-1"
boundary_type = "Floor"
area_m2 = 10.0
interior_zone = "Conditioned"
exterior_zone = "Ground"
[[boundaries.material_layers]]
thickness_m = 0.01
conductivity_w_m_k = 0.1
density_kg_m3 = 500.0
specific_heat_j_kg_k = 900.0
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let result = build_synthetic_building(&config, None, None, None, None);
        assert!(result.is_err(), "negative density should be rejected");
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("density_kg_m3"),
            "error message must reference density field, got: {err}"
        );
    }

    /// A negative exterior wind factor is rejected at the synthetic input
    /// boundary with the owning boundary and field named.
    #[test]
    fn negative_exterior_wind_factor_returned_as_error() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let fixture = std::fs::read_to_string(root.join("tests/fixtures/bestest/600.toml"))
            .expect("Case 600 fixture reads");
        let mut config: SyntheticTomlConfig = toml::from_str(&fixture).expect("fixture parses");
        config.boundaries.as_mut().expect("boundaries")[0].exterior_wind_factor = Some(-0.1);

        let err = build_synthetic_building(&config, None, None, None, None)
            .expect_err("negative exterior wind factor must be rejected")
            .to_string();
        assert!(err.contains("south-wall"), "names the boundary: {err}");
        assert!(
            err.contains("exterior_wind_factor"),
            "names the invalid field: {err}"
        );
    }

    /// Out-of-range or non-finite exterior optics and unrecognized exterior
    /// roughness tokens are rejected at the synthetic input boundary with the
    /// owning boundary and field named.
    #[test]
    fn invalid_exterior_optics_and_roughness_returned_as_error() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let fixture = std::fs::read_to_string(root.join("tests/fixtures/bestest/600.toml"))
            .expect("Case 600 fixture reads");
        for (field, value) in [
            ("exterior_solar_absorptance", -0.1),
            ("exterior_solar_absorptance", 1.1),
            ("exterior_solar_absorptance", f64::NAN),
            ("exterior_solar_absorptance", f64::INFINITY),
            ("exterior_emittance", -0.1),
            ("exterior_emittance", 1.1),
            ("exterior_emittance", f64::NAN),
            ("exterior_emittance", f64::INFINITY),
        ] {
            let mut config: SyntheticTomlConfig = toml::from_str(&fixture).expect("fixture parses");
            let boundary = &mut config.boundaries.as_mut().expect("boundaries")[0];
            match field {
                "exterior_solar_absorptance" => boundary.exterior_solar_absorptance = Some(value),
                "exterior_emittance" => boundary.exterior_emittance = Some(value),
                _ => unreachable!("field table is exhaustive"),
            }
            let err = build_synthetic_building(&config, None, None, None, None)
                .expect_err("invalid exterior optics must be rejected")
                .to_string();
            assert!(err.contains("south-wall"), "names the boundary: {err}");
            assert!(
                err.contains(field),
                "names the invalid field {field}: {err}"
            );
        }

        let mut config: SyntheticTomlConfig = toml::from_str(&fixture).expect("fixture parses");
        config.boundaries.as_mut().expect("boundaries")[0].exterior_roughness =
            Some("Glossy".to_string());
        let err = build_synthetic_building(&config, None, None, None, None)
            .expect_err("unknown exterior roughness token must be rejected")
            .to_string();
        assert!(err.contains("south-wall"), "names the boundary: {err}");
        assert!(
            err.contains("Glossy"),
            "names the invalid roughness token: {err}"
        );
    }

    /// Negative U-factor is rejected.
    #[test]
    fn negative_u_factor_returned_as_error() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 3600
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"

[[windows]]
id = "win-1"
area_m2 = 2.0
u_factor_w_m2_k = -0.5
shgc = 0.7
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let result = build_synthetic_building(&config, None, None, None, None);
        assert!(result.is_err(), "negative u_factor should be rejected");
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("u_factor_w_m2_k"),
            "error message must reference u_factor field, got: {err}"
        );
    }

    /// Verifies that all BESTEST Case 600-series TOML fixture windows use the
    /// SHGC = 0.769 from ASHRAE 140-2017 Addendum a (2020) Annex B6.1 Table B6-1.
    ///
    /// The addendum's WINDOW 7 program output for the updated BESTEST Case 600
    /// window (double-pane, clear glass 3.048 mm, 12 mm air gap, tauSol=0.834,
    /// rhoSol=0.075 per pane) reports SHGCc = 0.769 at normal incidence (0°).
    /// Glazing layer properties are cross-verified against the LBNL Modelica
    /// Buildings library reference implementation (Win600 and Glass600 records).
    ///
    /// Fixtures covered: 600, 600ff, 640, 900, 900ff (all share the same window).
    #[test]
    fn bestest_fixture_shgc_matches_ashrae_140_authoritative_value() {
        let workspace_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap();
        let fixture_dir = workspace_root.join("tests/fixtures/bestest");

        let cases_with_south_windows = ["600", "600ff", "640", "900", "900ff"];
        for case_id in &cases_with_south_windows {
            let path = fixture_dir.join(format!("{case_id}.toml"));
            assert!(
                path.exists(),
                "BESTEST fixture must exist: {}",
                path.display()
            );
            let toml_str = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
            let config: SyntheticTomlConfig = toml::from_str(&toml_str)
                .unwrap_or_else(|e| panic!("failed to parse {}: {e}", path.display()));

            let windows = config
                .windows
                .as_ref()
                .unwrap_or_else(|| panic!("{} must have [[windows]]", path.display()));
            assert!(
                !windows.is_empty(),
                "{} must have at least one window",
                path.display()
            );
            for win in windows {
                assert!(
                    (win.shgc - 0.769).abs() < 1e-10,
                    "{} window {} shgc = {}; expected 0.769 per ASHRAE 140-2017 Addendum a (2020) Annex B6.1 Table B6-1 WINDOW 7 output",
                    path.display(),
                    win.id,
                    win.shgc
                );
            }
        }
    }

    /// `wall_area_m2` was a parsed-but-never-read geometry key kept "for
    /// backward compatibility"; its removal means a geometry block that
    /// still carries it is a typed error naming the key, not a silently
    /// ignored one.
    #[test]
    fn synthetic_geometry_rejects_wall_area_m2() {
        let toml = r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 86400
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0
wall_area_m2 = 100.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "None"

[weather]
outdoor_temp_c = 10.0
diurnal_amplitude_c = 10.0
"#;
        let err = toml::from_str::<SyntheticTomlConfig>(toml)
            .expect_err("a removed geometry key is an error naming the key");
        assert!(
            err.to_string().contains("wall_area_m2"),
            "the error names the key, got: {err}"
        );
    }

    /// The synthetic TOML's [event_load] table with the old power spelling
    /// fails naming the replacement; an unknown key fails naming itself.
    #[test]
    fn synthetic_event_load_removed_key_names_its_replacement() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("synthetic_removed_key.toml");
        std::fs::write(
            &path,
            r#"
building_id = 1

[simulation]
start_time = "2023-06-01T00:00:00-07:00"
duration = 3600
time_res = 900

[event_load]
active_power_kw = 1.0
"#,
        )
        .unwrap();
        let err = {
            use crate::dwelling::Dwelling;
            Dwelling::from_toml_config(&path)
                .map(|_| ())
                .expect_err("the old key fails")
        };
        assert!(
            err.to_string()
                .contains("EventBasedLoad.active_power_w (W)"),
            "the error must name the replacement, got: {err}"
        );

        std::fs::write(
            &path,
            r#"
building_id = 1

[simulation]
start_time = "2023-06-01T00:00:00-07:00"
duration = 3600
time_res = 900

[event_load]
x = 1.0
"#,
        )
        .unwrap();
        let err = {
            use crate::dwelling::Dwelling;
            Dwelling::from_toml_config(&path)
                .map(|_| ())
                .expect_err("an unknown key fails")
        };
        assert!(
            err.to_string().contains("unknown field `x`"),
            "the error must name the key, got: {err}"
        );
    }

    // ── Operable-window natural ventilation ─────────────────────────

    /// A synthetic TOML base with one operable south window, parameterised by
    /// the operable fraction and the `[natural_ventilation]` table body (an
    /// empty body omits the table entirely).
    fn nv_toml(fraction_operable: f64, nv_body: &str) -> String {
        let nv_section = if nv_body.is_empty() {
            String::new()
        } else {
            format!("\n[natural_ventilation]\n{nv_body}\n")
        };
        format!(
            r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 3600

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "IdealHVAC"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0
deadband_c = 0.0

[setpoints]
heating_c = 20.0
cooling_c = 27.0

[infiltration]
ach = 0.5

[schedule]
occupancy = 0.0
occupants_present = false

[[windows]]
id = "win-1"
area_m2 = 6.0
azimuth_deg = 180.0
u_factor_w_m2_k = 3.0
shgc = 0.7
attached_to_wall_id = "wall-south"
fraction_operable = {fraction_operable}
{nv_section}"#
        )
    }

    fn write_and_build(toml: &str) -> Result<crate::dwelling::Dwelling> {
        let dir = tempfile::tempdir().expect("temp dir");
        let toml_path = dir.path().join("nv.toml");
        std::fs::write(&toml_path, toml).expect("write temp TOML");
        crate::dwelling::Dwelling::from_toml_config(&toml_path)
    }

    /// The build error of a TOML that must fail closed. `Dwelling` is not
    /// `Debug`, so `expect_err` is unavailable.
    fn build_error(toml: &str) -> HaresError {
        match write_and_build(toml) {
            Ok(_) => panic!("the synthetic dwelling must fail to build"),
            Err(err) => err,
        }
    }

    /// The `[natural_ventilation]` table's 24-hour schedule expands to a
    /// column, reaches the resolved read-back, and drives the assembled solver.
    #[test]
    fn synthetic_natural_ventilation_schedule_reaches_the_dwelling() {
        let schedule = format!(
            "[{}]",
            std::iter::repeat_n("0.5", 24)
                .collect::<Vec<_>>()
                .join(", ")
        );
        let toml = nv_toml(
            0.67,
            &format!(
                "mode = \"scheduled\"\nclose_on_hvac = false\nopen_fraction_schedule = {schedule}"
            ),
        );
        let mut dwelling = write_and_build(&toml).expect("the scheduled NV dwelling builds");
        let nv = dwelling
            .resolved_model()
            .natural_ventilation
            .as_ref()
            .expect("the dwelling reports natural ventilation");
        assert_eq!(nv.mode, hares_input::NaturalVentilationMode::Scheduled);
        assert_eq!(nv.schedule_kind, Some("column reference"));
        assert_eq!(nv.openings.len(), 1, "one aperture for the operable window");

        dwelling
            .step()
            .expect("the scheduled synthetic dwelling steps");
        assert!(
            dwelling
                .thermal_solver()
                .component_gains()
                .natural_vent_m3_s
                > 0.0,
            "the expanded schedule column drives a real AFN solve"
        );
    }

    /// The 24-hour convenience schedule follows the run's civil hour even
    /// when a short run starts after midnight.
    #[test]
    fn synthetic_natural_ventilation_schedule_uses_the_civil_hour() {
        let mut hours = [0.0; 24];
        hours[5] = 1.0;
        let schedule = format!(
            "[{}]",
            hours
                .iter()
                .map(|value| value.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
        let toml = nv_toml(
            0.67,
            &format!(
                "mode = \"scheduled\"\nclose_on_hvac = false\n\
                 open_fraction_schedule = {schedule}"
            ),
        )
        .replace(
            "start_time = \"2024-01-01T00:00:00Z\"",
            "start_time = \"2024-01-01T05:00:00Z\"",
        );
        let mut dwelling = write_and_build(&toml).expect("the scheduled dwelling builds");
        dwelling.step().expect("the 05:00 step runs");
        assert!(
            dwelling
                .thermal_solver()
                .component_gains()
                .natural_vent_m3_s
                > 0.0,
            "the 05:00 step reads the open 05:00 schedule entry"
        );
    }

    /// Hourly schedules retain the civil hour when the timestep does not
    /// divide a day and the run starts between absolute timestep rows.
    #[test]
    fn synthetic_natural_ventilation_schedule_supports_non_day_dividing_steps() {
        let mut hours = [0.0; 24];
        hours[22] = 1.0;
        let schedule = format!(
            "[{}]",
            hours
                .iter()
                .map(|value| value.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
        let toml = nv_toml(
            0.67,
            &format!(
                "mode = \"scheduled\"\nclose_on_hvac = false\n\
                 open_fraction_schedule = {schedule}"
            ),
        )
        .replace(
            "start_time = \"2024-01-01T00:00:00Z\"",
            "start_time = \"2024-01-01T22:00:00Z\"",
        )
        .replace("time_res = 3600", "time_res = 18000")
        .replace("duration = 3600", "duration = 18000");
        let mut dwelling = write_and_build(&toml).expect("the five-hour-step dwelling builds");
        dwelling.step().expect("the 22:00 step runs");
        assert!(
            dwelling
                .thermal_solver()
                .component_gains()
                .natural_vent_m3_s
                > 0.0,
            "the 22:00 step reads the open 22:00 schedule entry"
        );
    }

    /// A fixed window (the default `fraction_operable = 0.0`) leaves the
    /// dwelling without natural ventilation, preserving the existing
    /// synthetic fixtures bitwise.
    #[test]
    fn synthetic_fixed_window_has_no_natural_ventilation() {
        let toml = nv_toml(0.0, "");
        let dwelling = write_and_build(&toml).expect("the fixed-window dwelling builds");
        assert!(
            dwelling.resolved_model().natural_ventilation.is_none(),
            "a zero operable fraction reports no natural ventilation"
        );
    }

    /// An active mode with no operable window area fails closed; `no_vent` is
    /// accepted and reports a distinct entry.
    #[test]
    fn synthetic_active_mode_without_operable_area_fails_closed() {
        let toml = nv_toml(0.0, "mode = \"forced_open\"");
        let err = build_error(&toml);
        assert!(
            err.to_string().contains("operable window area"),
            "the error names the missing area: {err}"
        );

        let toml = nv_toml(0.0, "mode = \"no_vent\"");
        let dwelling = write_and_build(&toml).expect("no_vent builds without operable area");
        let nv = dwelling
            .resolved_model()
            .natural_ventilation
            .as_ref()
            .expect("no_vent reports an entry");
        assert_eq!(nv.mode, hares_input::NaturalVentilationMode::NoVent);
    }

    /// The two schedule declarations are mutually exclusive.
    #[test]
    fn synthetic_natural_ventilation_rejects_conflicting_schedules() {
        let schedule = format!(
            "[{}]",
            std::iter::repeat_n("0.5", 24)
                .collect::<Vec<_>>()
                .join(", ")
        );
        let toml = nv_toml(
            0.67,
            &format!(
                "mode = \"scheduled\"\nopen_fraction_schedule = {schedule}\n\
                 schedule = {{ kind = \"daily_profile\", weekday = {schedule}, weekend = {schedule} }}"
            ),
        );
        let err = build_error(&toml);
        assert!(
            err.to_string().contains("mutually exclusive"),
            "the error names the conflict: {err}"
        );
    }

    /// The synthetic `[natural_ventilation]` table and a canonical
    /// `overrides.natural_ventilation` cannot both be declared.
    #[test]
    fn synthetic_natural_ventilation_rejects_the_override_duplicate() {
        let toml = format!(
            "{}\n[overrides.natural_ventilation]\nmode = \"no_vent\"\n",
            nv_toml(0.67, "mode = \"forced_open\"")
        );
        let err = build_error(&toml);
        assert!(
            err.to_string().contains("mutually exclusive"),
            "the error names the conflict: {err}"
        );
    }

    /// Operable-window fractions and their hourly schedules fail closed at
    /// the TOML boundary when they leave their declared shape or band.
    #[test]
    fn synthetic_natural_ventilation_fraction_inputs_fail_closed() {
        let hours = |count, value| {
            format!(
                "[{}]",
                std::iter::repeat_n(value, count)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        let scheduled = |schedule: String| {
            nv_toml(
                0.67,
                &format!("mode = \"scheduled\"\nopen_fraction_schedule = {schedule}"),
            )
        };
        for (toml, field) in [
            (nv_toml(1.5, "mode = \"forced_open\""), "fraction_operable"),
            (scheduled(hours(23, "0.5")), "open_fraction_schedule"),
            (scheduled(hours(24, "1.5")), "open_fraction_schedule"),
        ] {
            let err = build_error(&toml);
            assert!(
                err.to_string().contains(field),
                "the error names {field}: {err}"
            );
        }
    }

    /// A window height above the storey ceiling fails the synthetic build.
    #[test]
    fn synthetic_window_height_above_the_ceiling_fails() {
        let toml = nv_toml(0.67, "mode = \"forced_open\"").replace(
            "fraction_operable = 0.67",
            "fraction_operable = 0.67\nheight_m = 10.0",
        );
        let err = build_error(&toml);
        assert!(
            err.to_string().contains("height_m"),
            "the error names the field: {err}"
        );
    }

    /// The optional `site_type` deserialises straight into the HPXML enum,
    /// fails closed on an unknown value, and drives the assembled building's
    /// terrain class; an omitted field keeps the suburban default.
    #[test]
    fn synthetic_site_type_deserializes_and_sets_terrain() {
        use hares_physics::infiltration::TerrainClass;

        let body = |site_type: &str| {
            format!(
                r#"
{site_type}
[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 3600
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6
[materials]
wall_r_value_m2_k_w = 2.0
[hvac]
equipment_name = "None"
"#
            )
        };

        for (field, expected, terrain) in [
            (
                "site_type = \"rural\"",
                Some(hares_input::hpxml::SiteType::Rural),
                TerrainClass::Rural,
            ),
            (
                "site_type = \"suburban\"",
                Some(hares_input::hpxml::SiteType::Suburban),
                TerrainClass::Suburban,
            ),
            (
                "site_type = \"urban\"",
                Some(hares_input::hpxml::SiteType::Urban),
                TerrainClass::Urban,
            ),
            ("", None, TerrainClass::Suburban),
        ] {
            let config: SyntheticTomlConfig = toml::from_str(&body(field)).expect("parse");
            assert_eq!(config.site_type, expected, "{field}");
            let building = build_synthetic_building(&config, None, None, None, None)
                .expect("build synthetic building");
            assert_eq!(building.site.site_type, expected, "{field}");
            assert_eq!(
                crate::dwelling::conversions::site_type_to_terrain(
                    building.site.site_type.as_ref()
                ),
                terrain,
                "{field}"
            );
        }

        let err = toml::from_str::<SyntheticTomlConfig>(&body("site_type = \"coastal\""))
            .expect_err("an unknown site_type must fail at parse time");
        assert!(
            err.to_string().contains("coastal") || err.to_string().contains("unknown variant"),
            "the parse error must name the rejected site type: {err}"
        );
    }
    #[test]
    fn synthetic_single_zone_building_stays_single_zone_with_legacy_key() {
        let toml = r#"
building_id = 1
[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 3600
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0
[materials]
wall_r_value_m2_k_w = 2.0
[hvac]
equipment_name = "None"
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let building =
            build_synthetic_building(&config, None, None, None, None).expect("synthetic building");
        assert_eq!(building.zones.len(), 1);
        assert!(!building.is_multi_zone());
        let zone = &building.zones[0];
        assert_eq!(zone.key.as_str(), "conditioned");
        assert_eq!(zone.kind, hares_types::SpaceKind::Indoor);
        assert_eq!(zone.conditioning, hares_types::Conditioning::Conditioned);
        assert_eq!(
            zone.derived_zone_type(),
            hares_input::hpxml::ZoneType::Conditioned
        );
        assert!(zone.display_name.is_none());
        assert!(building.boundaries.iter().all(|boundary| {
            boundary.interior == hares_types::ZoneRef::modelled("conditioned")
        }));
    }

    /// `weather.ground_temp_c` rejects non-finite values identically on both
    /// the EPW and generated-weather paths, before either branch consumes it.
    #[test]
    fn synthetic_ground_temp_override_rejects_non_finite_values_for_both_suppliers() {
        let epw =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/examples/USA_CO_Denver.epw");
        for bad in ["nan", "inf"] {
            for (label, weather_table) in [
                (
                    "generated",
                    format!("[weather]\nbuilding_placeholder = 0\nground_temp_c = {bad}\n"),
                ),
                (
                    "epw",
                    format!(
                        "[weather]\nepw_path = \"{}\"\nground_temp_c = {bad}\n",
                        epw.display()
                    ),
                ),
            ] {
                let weather_table = weather_table.replace("building_placeholder = 0\n", "");
                let toml = format!(
                    r#"building_id = 1
[simulation]
start_time = "2023-01-01T00:00:00-07:00"
time_res = 3600
duration = 3600
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6
[materials]
wall_r_value_m2_k_w = 2.0
[hvac]
equipment_name = "None"
{weather_table}"#
                );
                let config: SyntheticTomlConfig =
                    toml::from_str(&toml).unwrap_or_else(|err| panic!("{label} {bad}: {err}"));
                let err = match build_synthetic_weather(&config, Path::new(".")) {
                    Ok(_) => panic!("{label} {bad}: non-finite ground_temp_c must be rejected"),
                    Err(err) => err,
                };
                assert!(
                    err.to_string()
                        .contains("weather.ground_temp_c must be finite"),
                    "{label} {bad}: the error must name the finite boundary, got: {err}"
                );
            }
        }
    }

    /// An EPW-backed synthetic fixture leaves undeclared site fields unset so
    /// the resolver reports the weather header as the per-field source rather
    /// than mislabelling its fallback values as HPXML declarations.
    #[test]
    fn synthetic_epw_site_provenance_reports_the_weather_file() {
        use crate::dwelling::Dwelling;
        use hares_input::FieldSource;
        use std::fs;

        let epw =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/examples/USA_CO_Denver.epw");
        let dir = tempfile::tempdir().expect("temp dir");
        let toml_path = dir.path().join("epw-site.toml");
        let toml = format!(
            r#"building_id = 1
[simulation]
start_time = "2023-01-01T00:00:00-07:00"
time_res = 3600
duration = 3600
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6
[materials]
wall_r_value_m2_k_w = 2.0
[hvac]
equipment_name = "None"
[infiltration]
ach = 0.5
[schedule]
occupancy = 0.0
occupants_present = false
[weather]
epw_path = "{}"
"#,
            epw.display()
        );
        fs::write(&toml_path, toml).expect("write temp TOML");

        let dwelling = Dwelling::from_toml_config(&toml_path).expect("the EPW fixture builds");
        let site = dwelling.resolved_model().site;
        assert_eq!(site.latitude_deg, 39.83);
        assert_eq!(site.longitude_deg, -104.65);
        assert_eq!(site.elevation_m, 1650.0);
        assert_eq!(site.utc_offset_h, -7.0);
        assert_eq!(site.latitude_source, FieldSource::WeatherFile);
        assert_eq!(site.longitude_source, FieldSource::WeatherFile);
        assert_eq!(site.elevation_source, FieldSource::WeatherFile);
        assert_eq!(site.utc_offset_source, FieldSource::WeatherFile);
    }

    /// Generated clear-sky weather and its metadata follow a declared
    /// non-Denver site override, with the legacy Denver constants only as the
    /// fallback, and produce no spurious disagreement diagnostics.
    #[test]
    fn synthetic_generated_weather_uses_the_declared_site_override() {
        use hares_input::{FieldSource, SiteDiagnostic, resolve_site_location_with_diagnostics};
        use std::fs;

        let toml = r#"building_id = 1
[simulation]
start_time = "2023-01-01T00:00:00-06:00"
time_res = 3600
duration = 3600
[simulation.site_location]
latitude_deg = 33.52
longitude_deg = -86.81
elevation_m = 180.0
utc_offset_h = -6.0
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6
[materials]
wall_r_value_m2_k_w = 2.0
[hvac]
equipment_name = "None"
[infiltration]
ach = 0.5
[schedule]
occupancy = 0.0
occupants_present = false
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let weather = build_synthetic_weather(&config, Path::new(".")).expect("weather");
        assert_eq!(weather.meta.latitude, 33.52);
        assert_eq!(weather.meta.longitude, -86.81);
        assert_eq!(weather.meta.elevation_m, 180.0);
        assert_eq!(weather.meta.timezone_offset_h, -6.0);
        assert_eq!(
            weather.meta.timezone_source,
            WeatherTimezoneSource::Explicit
        );

        // July 21 solar noon at longitude -86.81 in standard time (UTC-6)
        // is near local hour 12.
        let july_21_start = (202 - 1) * 24;
        let mut peak_ghi = 0.0_f64;
        let mut peak_hour = 0;
        for hour in july_21_start..july_21_start + 24 {
            if weather.ghi_w_m2[hour] > peak_ghi {
                peak_ghi = weather.ghi_w_m2[hour];
                peak_hour = hour;
            }
        }
        let hour_of_day = peak_hour % 24;
        assert!(peak_ghi > 500.0, "peak GHI {peak_ghi} W/m^2 too low");
        assert!(
            (11..=13).contains(&hour_of_day),
            "peak hour_of_day {hour_of_day} should be near 12 local standard time for longitude -86.81"
        );
        let altitude = solar_altitude_spencer(
            weather.meta.latitude,
            weather.meta.longitude,
            weather.meta.timezone_offset_h,
            peak_hour as u32,
        )
        .expect("site offset is valid");
        let (_, _, expected_ghi) =
            hares_physics::solar::clear_sky_irradiance((peak_hour / 24) as u32 + 1, altitude);
        assert!(
            (peak_ghi - expected_ghi).abs() < 1e-9,
            "clear-sky GHI must use the declared site coordinates"
        );

        let building = build_synthetic_building(&config, None, None, None, None).expect("building");
        let (resolved, diagnostics) = resolve_site_location_with_diagnostics(
            &building.site,
            &weather.meta,
            &config.simulation.site_location,
        );
        assert_eq!(resolved.latitude_deg, 33.52);
        assert_eq!(resolved.longitude_deg, -86.81);
        assert_eq!(resolved.elevation_m, 180.0);
        assert_eq!(resolved.utc_offset_h, -6.0);
        assert_eq!(resolved.latitude_source, FieldSource::CallerOverride);
        assert!(
            !diagnostics
                .iter()
                .any(|event| matches!(event, SiteDiagnostic::Disagreement { .. })),
            "declared generated-weather site must not disagree with itself: {diagnostics:?}"
        );

        // The runtime assembly resolves the same declared site.
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("non-denver.toml");
        fs::write(&path, toml).expect("write temp TOML");
        let dwelling = crate::dwelling::Dwelling::from_toml_config(&path)
            .expect("the non-Denver generated fixture builds");
        let site = dwelling.resolved_model().site;
        assert_eq!(site.latitude_deg, 33.52);
        assert_eq!(site.longitude_deg, -86.81);
        assert_eq!(site.elevation_m, 180.0);
        assert_eq!(site.latitude_source, FieldSource::CallerOverride);
    }

    /// A partial generated-weather site override without `utc_offset_h`
    /// resolves the offset by coordinate timezone lookup and labels the
    /// synthetic metadata's offset coordinate-derived, not explicit.
    #[test]
    fn synthetic_generated_weather_partial_override_marks_offset_coordinate_derived() {
        let toml = r#"building_id = 1
[simulation]
start_time = "2023-01-01T00:00:00-06:00"
time_res = 3600
duration = 3600
[simulation.site_location]
latitude_deg = 33.52
longitude_deg = -86.81
elevation_m = 180.0
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6
[materials]
wall_r_value_m2_k_w = 2.0
[hvac]
equipment_name = "None"
[infiltration]
ach = 0.5
[schedule]
occupancy = 0.0
occupants_present = false
"#;
        let config: SyntheticTomlConfig = toml::from_str(toml).expect("parse");
        let weather = build_synthetic_weather(&config, Path::new(".")).expect("weather");
        assert_eq!(weather.meta.latitude, 33.52);
        assert_eq!(weather.meta.longitude, -86.81);
        assert_eq!(weather.meta.elevation_m, 180.0);
        assert_eq!(weather.meta.timezone_offset_h, -6.0);
        assert_eq!(
            weather.meta.timezone_source,
            WeatherTimezoneSource::CoordinateDerived
        );
    }
}
