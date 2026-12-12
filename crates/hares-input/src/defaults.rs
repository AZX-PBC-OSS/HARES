//! Default parameter loading from the `defaults/` directory tree.
//!
//! The [`DefaultsStore`] loads equipment ZIP parameters and HVAC biquadratic
//! coefficient sets at startup so that equipment specs can be fully resolved
//! before simulation begins.
//!
//! OCHRE defaults mapping (source -> HARES entry):
//! - `ochre/defaults/ZIP Parameters.csv` -> `defaults/zip_parameters.toml` -> [`ZipLoad`]
//! - `ochre/defaults/HVAC Cooling/Biquadratic *.csv` -> `defaults/hvac_cooling/*.toml` -> [`HvacCurveSet`]
//! - `ochre/defaults/HVAC Heating/Biquadratic *.csv` -> `defaults/hvac_heating/*.toml` -> [`HvacCurveSet`]
//! - `ochre/defaults/Battery/*` -> `defaults/battery/*.toml`
//! - `ochre/defaults/Envelope/*` -> `defaults/envelope/*.toml`
//! - `ochre/defaults/EV/*` -> `defaults/ev/*.toml`
//! - `ochre/defaults/Gas Generator/*` -> `defaults/generator/*.toml`
//! - `ochre/defaults/PV/*` -> `defaults/pv/*.toml`
//! - `ochre/defaults/Water Heating/*` -> `defaults/water_heating/*.toml` and `defaults/water_heating/default_paramters.csv`
//! - appliance and event schedule defaults -> `defaults/loads/*.toml`
//!
//! ## Required defaults files
//!
//! Every file the loader reads is required: a missing, unreadable or
//! malformed file is a [`DefaultsError`] naming the path, never a warning
//! plus a degraded store. The equipment's resolved defaults (ZIP
//! sidecars, HVAC curve sets, the multispeed table, the water-heating
//! parameters, the envelope LUT) would silently fall to class tables or
//! lumped fallbacks and the run would report success on different
//! numbers, so the loader has one behaviour, the strict one: there is no
//! environment variable and no relaxed mode.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hares_types::HaresError;

use crate::inputs::InputSource;
use crate::schedule::PhysicalLineIndex;
use crate::schedule_resolve::DEFAULT_SCHEDULES_CSV;

use hares_physics::biquadratic::BiquadraticCurve;
use hares_physics::constants::BTU_PER_HR_PER_W;
/// ZIP load model parameters for voltage-dependent power modelling.
///
/// Re-exported from the shared physics crate: `defaults/zip_parameters.toml`
/// rows deserialize directly into [`ZipLoad`] (field names `zp`/`ip`/`pp`/
/// `zq`/`iq`/`pq`/`pf` match; `v0` defaults to 1.0). The toml and the in-code
/// class table [`hares_physics::zip::zip_defaults_for_class`] are dual
/// representations of the same data — a drift test in this module keeps them
/// in exact agreement.
pub use hares_physics::zip::{ZipLoad, ZipOverride};

pub use crate::hvac_rating::{
    COMBUSTION_EXTRAPOLATED_EFF_MAX, COMBUSTION_EXTRAPOLATED_EFF_MIN, CanonicalRating,
    DX_EXTRAPOLATED_COP_MAX, DX_EXTRAPOLATED_COP_MIN, HVAC_MULTISPEED_EXACT_TOL,
    HvacMultispeedParameters, HvacRating, HvacRatingKind, MultispeedMatch, MultispeedQuery,
    MultispeedResolveError, RatingConversion, RatingMatch, ResolvedMultispeed, SpeedMatch,
    canonicalize_cspf_ductless_vsd, canonicalize_rating,
};
use hares_types::parse_trimmed_f64;
use serde::Deserialize;
use thiserror::Error;

/// A named set of biquadratic curves for one HVAC speed variant.
///
/// Each variant (e.g. "Single_1", "Variable_2") contains curves for
/// capacity and EIR as functions of temperature, flow fraction, and
/// part-load ratio, plus operating bounds.
#[derive(Debug, Clone, PartialEq)]
pub struct HvacCurveVariant {
    pub name: String,
    pub cap_t: BiquadraticCurve,
    pub cap_ff: [f64; 3],
    pub eir_t: BiquadraticCurve,
    pub eir_ff: [f64; 3],
    pub eir_plr: [f64; 3],
    pub ff_bounds: Option<(f64, f64)>,
    pub plf_bounds: Option<(f64, f64)>,
    /// Whether the source genuinely declared both temperature-bound axes.
    ///
    /// A missing temperature-bound row (CSV) or the OCHRE +/-100 Fahrenheit
    /// sentinel is not a declaration: the loader substitutes a fallback
    /// Celsius range and marks this `false` so a typed-curve emitter can
    /// leave the temperature bounds absent and let the equipment's physical
    /// operating envelope govern instead of pinning the synthetic fallback.
    pub temperature_bounds_declared: bool,
}

/// Collection of HVAC biquadratic curve variants for one equipment type.
#[derive(Debug, Clone, PartialEq)]
pub struct HvacCurveSet {
    pub variants: Vec<HvacCurveVariant>,
}

/// API alias for HVAC coefficient lookups.
pub type BiquadraticCoefficients = HvacCurveSet;

/// PV panel specification loaded from a TOML file in `defaults/pv/`.
///
/// Each TOML file defines one panel model's physical and performance
/// parameters. Fields map to the PV sizing module's override parameters
/// and to PVWatts v8 module type configuration.
///
/// Source citations:
/// - NOCT defaults from SAM PVWatts v8 (NREL/TP-7A40-80694 §2.4)
/// - Module type gammas from SAM PVWatts v8 SSC defaults
/// - System losses default 0.14 from EnergyPlus PVWatts V26-1-0 field N6
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct PvPanelDefaults {
    /// Human-readable panel model name (e.g. "Standard 440W").
    pub name: String,
    /// STC nameplate wattage (W).
    pub panel_watts: u32,
    /// Module footprint area (m²).
    pub panel_area_m2: f64,
    /// Nominal Operating Cell Temperature (°C) per IEC 61215.
    /// PVWatts v8 default: 45°C for standard, 43°C for premium.
    #[serde(default = "PvPanelDefaults::default_noct_c")]
    pub noct_c: f64,
    /// Module type string matching PVWatts v8 enumeration:
    /// "standard", "premium", "thin_film".
    #[serde(default = "PvPanelDefaults::default_module_type")]
    pub module_type: String,
    /// Total system derate fraction (wiring, soiling, mismatch,
    /// inverter, shading). EnergyPlus PVWatts default = 0.14.
    #[serde(default = "PvPanelDefaults::default_system_losses")]
    pub system_losses_fraction: f64,
    /// Marks this spec as the panel used when the caller provides no
    /// explicit panel parameters. Exactly one spec in `defaults/pv/`
    /// should set `default = true`; consumers fall back to the
    /// lexicographically-first key when none is marked, so adding a new
    /// panel spec never silently changes the default selection.
    #[serde(default)]
    pub default: bool,
}

impl PvPanelDefaults {
    fn default_noct_c() -> f64 {
        45.0
    }
    fn default_module_type() -> String {
        "standard".to_string()
    }
    fn default_system_losses() -> f64 {
        0.14
    }
}

/// One point in the generator efficiency curve (TOML deserialization only).
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct GeneratorCurvePointToml {
    /// Normalized electric output fraction [0, 1].
    pub capacity_ratio: f64,
    /// Efficiency scaling factor at this capacity ratio.
    pub efficiency_ratio: f64,
}

/// Generator part-load efficiency curve loaded from
/// `defaults/generator/efficiency_curve.toml`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct GeneratorEfficiencyCurve {
    #[serde(rename = "points")]
    pub points: Vec<GeneratorCurvePointToml>,
}

/// Generic default parameters loaded from a TOML file in any equipment
/// subdirectory.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(transparent)]
pub struct EquipmentDefaults {
    pub params: HashMap<String, toml::Value>,
}

/// Known unit strings for water heater default parameters.
/// Each unit is either a direct SI unit (no conversion) or requires scaling.
const KNOWN_WATER_HEATING_UNITS: &[&str] = &[
    "degC",
    "deltaC",
    "K",
    "W",
    "kW",
    "m3",
    "L",
    "m",
    "W_per_K",
    "m2_K_per_W",
    "L_per_day",
    "kg_per_s",
    "dimensionless",
    // Legacy aliases accepted but equivalent to the canonical form above.
    "C",
];

/// Convert a value from its declared unit to the SI equivalent stored internally.
///
/// Returns the converted value (always in SI). Unrecognized units pass through
/// without conversion — the invariant checker flags them at startup.
///
/// Conversion factors:
/// - kW → W: the uom kilowatt-to-watt conversion (1 kW = 1000 W, NIST SP 330 §7.3)
fn convert_water_heating_value_to_si(value: f64, unit: &str) -> f64 {
    match unit {
        // Power: kW → W conversion. HARES stores electric element power in W
        // (see wh_config.rs validation ranges). If a CSV row declares kW, the
        // value must be multiplied by 1000 to match the SI internal convention.
        "kW" => uom::si::f64::Power::new::<uom::si::power::kilowatt>(value)
            .get::<uom::si::power::watt>(),
        // All other known units are already in SI or are dimensionless — no conversion needed.
        "W" | "degC" | "deltaC" | "K" | "C" | "m3" | "L" | "m" | "W_per_K" | "m2_K_per_W"
        | "L_per_day" | "kg_per_s" | "dimensionless" | "" => value,
        unrecognized => {
            tracing::warn!(
                unit = unrecognized,
                value,
                "unrecognized unit in water heating defaults; value passed through \
                 without conversion — verify it is in SI. Known units: {}",
                KNOWN_WATER_HEATING_UNITS.join(", ")
            );
            value
        }
    }
}

/// One row from `defaults/water_heating/default_paramters.csv`.
#[derive(Debug, Clone, PartialEq)]
struct WaterHeatingDefaultRow {
    description: String,
    name: String,
    /// Value in SI units after conversion.
    value: f64,
    /// Unit string as declared in the CSV.
    units: String,
}

/// One row from `defaults/ev/vehicle_mapping.csv`.
///
/// Maps one of the 50 anonymous vehicle columns in `EV Profiles.csv` to its
/// vehicle type, driving-behaviour archetype profile file, and key physical
/// parameters.
#[derive(Debug, Clone, PartialEq)]
pub struct VehicleMappingEntry {
    /// Column name in `EV Profiles.csv` (e.g. `Vehicle 1`).
    pub profile_column: String,
    /// Vehicle type (e.g. `MY2030_BEV_SUV`, `MY2030_PHEV_SUV`).
    pub vehicle_type: String,
    /// Per-vehicle driving profile archetype (e.g. `pdf_Veh1`).
    pub profile_file: String,
    /// Battery capacity (J): the CSV's kWh column converted once, with
    /// uom, where the loader reads it.
    pub capacity_j: f64,
    /// Maximum onboard charger power (W): the CSV's kW column converted
    /// once, with uom, where the loader reads it.
    pub charger_power_w: f64,
    /// Grid-to-battery charging efficiency (0.0–1.0).
    pub efficiency: f64,
}

/// Parsed vehicle-to-type mapping loaded from `defaults/ev/vehicle_mapping.csv`.
///
/// The 50 anonymous vehicle columns in `EV Profiles.csv` (`Vehicle 1` through
/// `Vehicle 50`) are all variants of the same two vehicle types
/// (`MY2030_BEV_SUV` at 117.6 kWh and `MY2030_PHEV_SUV` at 14.8 kWh) with
/// stochastic driving-behaviour differences captured by 4 archetype profiles
/// (`pdf_Veh1` through `pdf_Veh4`). There are no distinct physical vehicle
/// models beyond these two types; the 50 columns differ only in their
/// aggregate charging load patterns (frequency, timing, duration).
///
/// Source citations:
/// - Vehicle parameters: capacity, charger power, and efficiency sourced from
///   the BEV/PHEV aggregate session CSV files in `defaults/ev/` (generated via
///   NREL EVI-Pro / EVERMI mid-size SUV 2030 projections)
/// - Vehicle fleet mix: 35 BEV / 15 PHEV (70%/30%), consistent with NREL
///   Electrification Futures Study 2030 medium-electrification scenario
/// - Driving archetypes: round-robin assignment of 4 pdf_Veh profiles across
///   each vehicle type; the non-zero charging-event counts in `EV Profiles.csv`
///   informed the threshold between low-activity vehicles (assigned PHEV) and
///   higher-activity vehicles (assigned BEV)
#[derive(Debug, Clone, Default)]
pub struct VehicleMapping {
    entries: Vec<VehicleMappingEntry>,
}

impl VehicleMapping {
    /// Look up a mapping entry by `EV Profiles.csv` column name.
    #[must_use]
    pub fn get(&self, profile_column: &str) -> Option<&VehicleMappingEntry> {
        self.entries
            .iter()
            .find(|e| e.profile_column == profile_column)
    }

    /// Number of mapping entries loaded.
    #[must_use]
    pub fn count(&self) -> usize {
        self.entries.len()
    }

    /// Iterator over all mapping entries.
    pub fn iter(&self) -> impl Iterator<Item = &VehicleMappingEntry> {
        self.entries.iter()
    }
}

/// Parsed water heater default parameters loaded from
/// `defaults/water_heating/default_paramters.csv`.
///
/// Provides typed lookups for tank volumes, UA values, UEF/EF efficiency
/// ratings, heating capacity, draw profiles, and setpoint schedules.
///
/// Source citations:
/// - Tank volumes: standard US residential sizes, ASHRAE HoF 2021 Ch.51
/// - UEF values: representative of typical installed residential stock
///   (pre-2015 vintage); these are not DOE 10 CFR Part 430, Subpart B, App. E
///   minimum-compliance baselines, which are higher for electric-resistance
///   units under the 2017 rule
/// - UA values: surface-area-derived from cylindrical tank geometry with
///   R-10/R-12 jacket insulation (insulation R-values per ASHRAE HoF 2021
///   Ch.26 Table 2) and a plumbing/fitting correction factor of ~1.15 applied
///   to the pure cylindrical area to account for pipe connections and
///   uninsulated tank top/bottom sections
/// - Draw profiles: DOE UEF test procedure medium draw bin (208.2 L/day);
///   low/high from ASHRAE HoF 2021 Ch.51 typical residential ranges
#[derive(Debug, Clone, Default)]
pub struct WaterHeatingDefaults {
    rows: Vec<WaterHeatingDefaultRow>,
}

impl WaterHeatingDefaults {
    /// Look up a numeric value by its CSV row name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<f64> {
        self.rows.iter().find(|r| r.name == name).map(|r| r.value)
    }

    /// Look up a numeric value by its CSV row name, returning `default` if absent.
    #[must_use]
    pub fn get_or(&self, name: &str, default: f64) -> f64 {
        self.get(name).unwrap_or(default)
    }

    /// Look up the description text by its CSV row name.
    #[must_use]
    pub fn description(&self, name: &str) -> Option<&str> {
        self.rows
            .iter()
            .find(|r| r.name == name)
            .map(|r| r.description.as_str())
    }

    /// Number of parameter rows loaded.
    #[must_use]
    pub fn row_count(&self) -> usize {
        self.rows.len()
    }

    /// Iterator over all tank volume gallon sizes present in the defaults.
    pub fn tank_sizes_gal(&self) -> impl Iterator<Item = u8> + '_ {
        [30u8, 40, 50, 65, 80]
            .into_iter()
            .filter(|gal| self.get(&format!("Vol_{gal}gal_m3")).is_some())
    }

    /// Tank volume in m³ for a given gallon size.
    #[must_use]
    pub fn tank_volume_m3(&self, gallons: u8) -> Option<f64> {
        self.get(&format!("Vol_{gallons}gal_m3"))
    }

    /// Tank height in m for a given gallon size.
    #[must_use]
    pub fn tank_height_m(&self, gallons: u8) -> Option<f64> {
        self.get(&format!("H_{gallons}gal"))
    }

    /// UA heat loss coefficient in W/K for a given gallon size with R-12 insulation.
    #[must_use]
    pub fn ua_r12_w_per_k(&self, gallons: u8) -> Option<f64> {
        self.get(&format!("UA_{gallons}gal_R12"))
    }

    /// UA heat loss coefficient in W/K for a given gallon size with R-10 insulation.
    #[must_use]
    pub fn ua_r10_w_per_k(&self, gallons: u8) -> Option<f64> {
        self.get(&format!("UA_{gallons}gal_R10"))
    }

    /// Look up a UEF value by row name (e.g. "UEF_GasStorage_50gal").
    #[must_use]
    pub fn uef(&self, name: &str) -> Option<f64> {
        self.get(name)
    }

    /// Look up heating capacity in W by row name.
    #[must_use]
    pub fn heating_capacity_w(&self, name: &str) -> Option<f64> {
        self.get(name)
    }
}

/// Central store for all default parameters loaded from the `defaults/` tree.
///
/// The tables are `Arc`-shared: a store cloned from a loaded handle (the
/// per-file replacement's `ParsedDefaults::with_file`) shares every table
/// with the handle and re-parses only the replaced file's group.
#[derive(Debug, Clone, Default)]
pub struct DefaultsStore {
    zip_by_equipment: Arc<HashMap<String, ZipLoad>>,
    hvac_cooling: Arc<HashMap<String, HvacCurveSet>>,
    hvac_heating: Arc<HashMap<String, HvacCurveSet>>,
    hvac_multispeed: Arc<Vec<HvacMultispeedParameters>>,
    /// The load-time sorted family index over `hvac_multispeed`.
    hvac_multispeed_index: Arc<HvacMultispeedIndex>,
    battery: Arc<HashMap<String, EquipmentDefaults>>,
    envelope: Arc<HashMap<String, EquipmentDefaults>>,
    ev: Arc<HashMap<String, EquipmentDefaults>>,
    generator: Arc<HashMap<String, EquipmentDefaults>>,
    loads: Arc<HashMap<String, EquipmentDefaults>>,
    pv: Arc<HashMap<String, EquipmentDefaults>>,
    /// Typed PV panel specifications loaded from `defaults/pv/*.toml`.
    pv_panel: Arc<HashMap<String, PvPanelDefaults>>,
    water_heating: Arc<HashMap<String, EquipmentDefaults>>,
    /// Typed water heater defaults loaded from `defaults/water_heating/default_paramters.csv`.
    water_heating_csv: Option<WaterHeatingDefaults>,
    /// EV vehicle-to-type mapping loaded from `defaults/ev/vehicle_mapping.csv`.
    ev_mapping: Option<VehicleMapping>,
    envelope_lut: Option<crate::envelope_lut::EnvelopeLookup>,
    /// Typed generator efficiency curve loaded from
    /// `defaults/generator/efficiency_curve.toml`.
    pub generator_curve: Option<GeneratorEfficiencyCurve>,
    /// The bytes of every file the load read, in load order: the input
    /// digest's material.
    input_log: DefaultsInputLog,
}

/// The load-time sorted family index over the multispeed rows.
///
/// Keyed by `(normalized equipment name, rating kind, stage count)`, each
/// entry lists the row indices of that family sorted ascending by
/// `efficiency_value` (`f64::total_cmp`). The shipped CSV carries families in
/// input order rather than efficiency order (for example the 2-speed
/// `ASHP Heater` rows), so the sort is what makes `partition_point` valid.
#[derive(Debug, Clone, Default)]
struct HvacMultispeedIndex {
    /// `equipment key -> (rating kind, stage count) -> sorted row indices`.
    /// The outer key is a `String` so a lookup borrows the caller's key as
    /// `&str` without allocating a composite key.
    families: HashMap<String, HashMap<(HvacRatingKind, usize), Vec<usize>>>,
}

impl HvacMultispeedIndex {
    /// Build the index from validated rows.
    fn build(rows: &[HvacMultispeedParameters]) -> Self {
        let mut families: HashMap<String, HashMap<(HvacRatingKind, usize), Vec<usize>>> =
            HashMap::new();
        for (idx, row) in rows.iter().enumerate() {
            families
                .entry(normalize_equipment_key(&row.hvac_name))
                .or_default()
                .entry((row.efficiency_kind, row.number_of_speeds))
                .or_default()
                .push(idx);
        }
        for stage_map in families.values_mut() {
            for indices in stage_map.values_mut() {
                indices.sort_by(|&a, &b| {
                    rows[a]
                        .efficiency_value
                        .total_cmp(&rows[b].efficiency_value)
                });
            }
        }
        Self { families }
    }

    /// The sorted row indices of one family, when present.
    fn family(&self, equipment_key: &str, kind: HvacRatingKind, speeds: usize) -> Option<&[usize]> {
        self.families
            .get(equipment_key)?
            .get(&(kind, speeds))
            .map(Vec::as_slice)
    }

    /// The smallest available stage count strictly greater than `speeds` for
    /// the same equipment and rating kind, when one exists.
    fn smallest_larger_family(
        &self,
        equipment_key: &str,
        kind: HvacRatingKind,
        speeds: usize,
    ) -> Option<usize> {
        self.families
            .get(equipment_key)?
            .keys()
            .filter(|(k, m)| *k == kind && *m > speeds)
            .map(|(_, m)| *m)
            .min()
    }

    /// The rating kinds and stage counts the store carries for an equipment,
    /// sorted and deduplicated.
    fn available(&self, equipment_key: &str) -> (Vec<HvacRatingKind>, Vec<usize>) {
        let Some(stage_map) = self.families.get(equipment_key) else {
            return (Vec::new(), Vec::new());
        };
        let mut kinds: Vec<HvacRatingKind> = stage_map.keys().map(|(k, _)| *k).collect();
        // Sort by the canonical spelling so the operator-facing order is
        // stable and alphabetical rather than following variant declaration.
        kinds.sort_by_key(|kind| kind.as_str());
        kinds.dedup();
        let mut speeds: Vec<usize> = stage_map.keys().map(|(_, m)| *m).collect();
        speeds.sort_unstable();
        speeds.dedup();
        (kinds, speeds)
    }
}

#[derive(Debug, Error)]
pub enum DefaultsError {
    #[error("missing defaults file: {0}")]
    MissingFile(PathBuf),
    #[error("malformed TOML in {path}: {reason}")]
    MalformedToml { path: PathBuf, reason: String },
    #[error("I/O error reading {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("missing critical row '{row_name}' in {path}")]
    MissingRow { path: PathBuf, row_name: String },
    #[error("invalid multispeed row in {path}: {reason}")]
    InvalidMultispeedRow { path: PathBuf, reason: String },
    /// An EV vehicle-mapping load failure from
    /// `load_vehicle_mapping_csv`: the message names the path, the row
    /// number and the field.
    #[error(transparent)]
    VehicleMapping(#[from] HaresError),
    /// An envelope LUT load failure from `EnvelopeLookup::load`: the
    /// message names the CSV the LUT could not read.
    #[error(transparent)]
    EnvelopeLut(#[from] crate::envelope_lut::EnvelopeLutError),
    /// A per-file replacement naming a file the defaults tree does not
    /// carry: the message names the path and every known file.
    #[error("'{path}' is not a file the defaults tree carries; the known files are: {known}")]
    UnknownDefaultsFile { path: String, known: String },
}

/// The bytes every defaults file a load read contributed, in load order:
/// (path relative to the defaults directory, bytes). The input digest's
/// material.
pub(crate) type DefaultsInputLog = Vec<(String, Vec<u8>)>;

/// Log one defaults file's bytes for the load's input log: the path
/// relative to the base, and the bytes of this read. The guarantee is
/// about this read, not the parse's: the digest records the bytes read
/// at the log's read, and a file changing between the two reads records
/// a digest over bytes the parse never saw. That window is disclosed
/// here; the read-once-and-hash-the-consumed-bytes improvement belongs
/// to the shared-inputs row. A file this re-read cannot fetch is a file
/// the parse read fails on next, so the load never succeeds with a
/// silently incomplete log.
pub(crate) fn log_read(base: &Path, log: &mut DefaultsInputLog, path: &Path) {
    let Ok(bytes) = std::fs::read(path) else {
        return;
    };
    let relative = path
        .strip_prefix(base)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned();
    log.push((relative, bytes));
}

/// [`Self::log_read`] for the swap: a swapped path's log entry is the
/// replacement's content (the bytes the load actually used), the base
/// file's bytes otherwise, through [`log_read`].
pub(crate) fn log_used(base: &Path, log: &mut DefaultsInputLog, path: &Path, swap: Swap<'_>) {
    if let Some((swapped, content)) = swap
        && swapped == path
    {
        let relative = path
            .strip_prefix(base)
            .unwrap_or(path)
            .to_string_lossy()
            .into_owned();
        log.push((relative, content.as_bytes().to_vec()));
        return;
    }
    log_read(base, log, path);
}

/// The directory's entries sorted by file name: the load order inside one
/// directory is part of the input digest, so it must not follow the
/// operating system's read order.
fn sorted_entries(dir: &Path) -> Result<Vec<std::path::PathBuf>, DefaultsError> {
    let mut paths: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| DefaultsError::Io {
            path: dir.to_path_buf(),
            source: e,
        })?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| DefaultsError::Io {
            path: dir.to_path_buf(),
            source: e,
        })?
        .into_iter()
        .map(|entry| entry.path())
        .collect();
    paths.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    Ok(paths)
}

impl DefaultsStore {
    /// Create an empty store (useful for tests without filesystem fixtures).
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// A store carrying only the supplied multi-speed rows, for resolver tests
    /// that exercise stage-table resolution without a full defaults tree.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn from_multispeed_rows(rows: Vec<HvacMultispeedParameters>) -> Self {
        let mut store = Self::default();
        store.hvac_multispeed = Arc::new(rows);
        store.hvac_multispeed_index = Arc::new(HvacMultispeedIndex::build(&store.hvac_multispeed));
        store
    }

    /// Load all default parameters from the given directory tree.
    ///
    /// Expected layout:
    /// ```text
    /// defaults/
    ///   zip_parameters.toml
    ///   hvac_cooling/
    ///   hvac_heating/
    ///   battery/
    ///   envelope/
    ///   ev/
    ///   generator/
    ///   loads/
    ///   pv/
    ///   water_heating/
    /// ```
    /// Load all default parameters from the given directory tree.
    ///
    /// Every file the loader reads is required: a missing, unreadable or
    /// malformed file is a [`DefaultsError`] naming the path, never a
    /// warning plus a degraded store (the loader has one behaviour, the
    /// strict one).
    ///
    /// Expected layout:
    /// ```text
    /// defaults/
    ///   zip_parameters.toml
    ///   HVAC Multispeed Parameters.csv
    ///   hvac_cooling/
    ///   hvac_heating/
    ///   battery/
    ///   envelope/
    ///   ev/
    ///   generator/
    ///   loads/
    ///   pv/
    ///   water_heating/
    /// ```
    pub fn load(defaults_dir: &Path) -> Result<Self, DefaultsError> {
        crate::parse_counts::bump_defaults();
        tracing::debug!(
            path = %defaults_dir.display(),
            "defaults directory resolved"
        );
        let mut store = Self::default();
        let mut log = DefaultsInputLog::new();

        let zip_path = defaults_dir.join("zip_parameters.toml");
        if !zip_path.exists() {
            return Err(DefaultsError::MissingFile(zip_path));
        }
        store.zip_by_equipment = Arc::new(load_zip_parameters(
            defaults_dir,
            &mut log,
            &zip_path,
            None,
        )?);

        store.hvac_cooling = Arc::new(load_hvac_curves_dir(
            defaults_dir,
            &mut log,
            &defaults_dir.join("hvac_cooling"),
            None,
        )?);
        store.hvac_heating = Arc::new(load_hvac_curves_dir(
            defaults_dir,
            &mut log,
            &defaults_dir.join("hvac_heating"),
            None,
        )?);
        store.hvac_multispeed = Arc::new(load_hvac_multispeed_csv(
            defaults_dir,
            &mut log,
            &defaults_dir.join("HVAC Multispeed Parameters.csv"),
            None,
        )?);
        store.hvac_multispeed_index = Arc::new(HvacMultispeedIndex::build(&store.hvac_multispeed));

        // The envelope LUT: a load failure is an error naming the CSV,
        // never a warning plus the lumped fallback-R path.
        store.envelope_lut = Some(crate::envelope_lut::EnvelopeLookup::load_with_log(
            &defaults_dir.join("envelope"),
            defaults_dir,
            &mut log,
        )?);

        store.battery = Arc::new(load_toml_dir(
            defaults_dir,
            &mut log,
            &defaults_dir.join("battery"),
            None,
        )?);
        store.envelope = Arc::new(load_toml_dir(
            defaults_dir,
            &mut log,
            &defaults_dir.join("envelope"),
            None,
        )?);
        store.ev = Arc::new(load_toml_dir(
            defaults_dir,
            &mut log,
            &defaults_dir.join("ev"),
            None,
        )?);
        store.generator = Arc::new(load_toml_dir(
            defaults_dir,
            &mut log,
            &defaults_dir.join("generator"),
            None,
        )?);
        store.generator_curve = Some(load_generator_curve(
            defaults_dir,
            &mut log,
            &defaults_dir.join("generator/efficiency_curve.toml"),
            None,
        )?);
        store.loads = Arc::new(load_toml_dir(
            defaults_dir,
            &mut log,
            &defaults_dir.join("loads"),
            None,
        )?);
        store.pv = Arc::new(load_toml_dir(
            defaults_dir,
            &mut log,
            &defaults_dir.join("pv"),
            None,
        )?);
        store.pv_panel = Arc::new(load_pv_panel_defaults(
            defaults_dir,
            &mut log,
            &defaults_dir.join("pv"),
            None,
        )?);
        store.water_heating = Arc::new(load_toml_dir(
            defaults_dir,
            &mut log,
            &defaults_dir.join("water_heating"),
            None,
        )?);
        store.water_heating_csv = Some(load_water_heating_csv(
            defaults_dir,
            &mut log,
            &defaults_dir
                .join("water_heating")
                .join("default_paramters.csv"),
            None,
        )?);
        store.ev_mapping = Some(load_vehicle_mapping_csv(
            defaults_dir,
            &mut log,
            &defaults_dir.join("ev/vehicle_mapping.csv"),
            None,
        )?);

        store.input_log = log;
        Ok(store)
    }

    /// Every defaults file the load read, in load order: (path relative to
    /// the defaults directory, bytes). The digest over these, computed by
    /// [`crate::input::defaults_files_digest`], is the load's input digest.
    #[must_use]
    pub fn input_log(&self) -> &[(String, Vec<u8>)] {
        &self.input_log
    }

    /// Load the defaults tree with per-file replacements: every file the
    /// tree carries loads from `base` except the ones `files` names, which
    /// load from the replacement's content. An override naming a file the
    /// tree does not carry is an error naming the known files.
    pub fn load_with_overrides(
        base: &Path,
        files: &BTreeMap<String, InputSource>,
    ) -> Result<Self, DefaultsError> {
        let mut store = Self::load(base)?;
        for (relative, source) in files {
            let content = source.read_text().map_err(|err| DefaultsError::Io {
                path: base.join(relative),
                source: std::io::Error::other(err.to_string()),
            })?;
            store.apply_override(base, relative, &content)?;
        }
        Ok(store)
    }

    /// The store with one file's group re-parsed over the shared tables:
    /// the receiver's tables are `Arc`-shared with the result, the
    /// replaced file's group re-parsed from the replacement's content over
    /// the base's rest. The per-file replacement's
    /// `ParsedDefaults::with_file` path; the parse counter reads one
    /// group.
    pub(crate) fn with_replaced_group(
        &self,
        base: &Path,
        relative: &str,
        content: &str,
    ) -> Result<Self, DefaultsError> {
        crate::parse_counts::bump_defaults();
        let mut store = self.clone();
        store.apply_override(base, relative, content)?;
        Ok(store)
    }

    /// Re-parse the one defaults group the replaced file belongs to, from
    /// the replacement's content, leaving every other table as loaded. The
    /// display path in every error is the file's place in the base tree,
    /// where the replacement would live.
    fn apply_override(
        &mut self,
        base: &Path,
        relative: &str,
        content: &str,
    ) -> Result<(), DefaultsError> {
        let display = base.join(relative);
        let swap = Some((display.as_path(), content));
        // The re-parse's log is the throwaway here: the base load logged
        // every tree file's bytes already, and the replacement's bytes are
        // what this re-parse actually used, so the store's own log entry
        // for the path becomes them.
        let mut log = DefaultsInputLog::new();
        match relative {
            "zip_parameters.toml" => {
                self.zip_by_equipment =
                    Arc::new(load_zip_parameters(base, &mut log, &display, swap)?);
            }
            "HVAC Multispeed Parameters.csv" => {
                self.hvac_multispeed =
                    Arc::new(load_hvac_multispeed_csv(base, &mut log, &display, swap)?);
                self.hvac_multispeed_index =
                    Arc::new(HvacMultispeedIndex::build(&self.hvac_multispeed));
            }
            "water_heating/default_paramters.csv" => {
                self.water_heating_csv =
                    Some(load_water_heating_csv(base, &mut log, &display, swap)?);
            }
            "ev/vehicle_mapping.csv" => {
                self.ev_mapping = Some(load_vehicle_mapping_csv(base, &mut log, &display, swap)?);
            }
            DEFAULT_SCHEDULES_CSV => {
                // The default schedule profiles are the schedule side's
                // table: the store carries none, the handle re-parses its
                // own profiles and composes their bytes into the digest.
                return Ok(());
            }
            _ => {
                // Directory dispatch reads only files the tree carries: a
                // relative path that resolves to no file on disk is an
                // unknown override, not a silent no-op.
                if !display.is_file() {
                    return Err(unknown_defaults_file(base, relative));
                }
                let parent = Path::new(relative)
                    .parent()
                    .and_then(|parent| parent.to_str())
                    .unwrap_or_default();
                let file_name = Path::new(relative)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default();
                match (parent, file_name) {
                    (
                        "envelope",
                        "Envelope Materials.csv"
                        | "Envelope Boundaries.csv"
                        | "Envelope Boundary Types.csv",
                    ) => {
                        self.envelope_lut = Some(self.reload_envelope_lut(&display, swap)?);
                    }
                    ("hvac_cooling" | "hvac_heating", _)
                        if relative.ends_with(".toml") || relative.ends_with(".csv") =>
                    {
                        let dir = display
                            .parent()
                            .expect("the file has a parent")
                            .to_path_buf();
                        let map = load_hvac_curves_dir(base, &mut log, &dir, swap)?;
                        if parent == "hvac_cooling" {
                            self.hvac_cooling = Arc::new(merged_with_replaced_entry(
                                &self.hvac_cooling,
                                &map,
                                relative,
                            ));
                        } else {
                            self.hvac_heating = Arc::new(merged_with_replaced_entry(
                                &self.hvac_heating,
                                &map,
                                relative,
                            ));
                        }
                    }
                    (
                        dir @ ("battery" | "envelope" | "ev" | "generator" | "loads" | "pv"
                        | "water_heating"),
                        _,
                    ) if relative.ends_with(".toml") => {
                        let toml_dir = display
                            .parent()
                            .expect("the file has a parent")
                            .to_path_buf();
                        let map = load_toml_dir(base, &mut log, &toml_dir, swap)?;
                        // The group reload sees base siblings, but those
                        // siblings may already carry earlier replacements.
                        // Only the current file's entry changes.
                        let current = match dir {
                            "battery" => &self.battery,
                            "envelope" => &self.envelope,
                            "ev" => &self.ev,
                            "generator" => &self.generator,
                            "loads" => &self.loads,
                            "pv" => &self.pv,
                            "water_heating" => &self.water_heating,
                            _ => unreachable!("the outer match guards the directory set"),
                        };
                        let merged = Arc::new(merged_with_replaced_entry(current, &map, relative));
                        match dir {
                            "battery" => self.battery = merged,
                            "envelope" => self.envelope = merged,
                            "ev" => self.ev = merged,
                            "generator" => {
                                // Two loaders walk the generator directory:
                                // the equipment defaults' tomls and the
                                // typed efficiency curve. A replacement of
                                // the curve reloads both views.
                                self.generator = merged;
                                if file_name == "efficiency_curve.toml" {
                                    self.generator_curve =
                                        Some(load_generator_curve(base, &mut log, &display, swap)?);
                                }
                            }
                            "loads" => self.loads = merged,
                            "pv" => {
                                // Two loaders walk the pv directory: the
                                // equipment defaults' tomls and the panel
                                // specifications'. Both re-parse with the
                                // swap, each skipping what it does not read.
                                self.pv = merged;
                                let panels =
                                    load_pv_panel_defaults(base, &mut log, &toml_dir, swap)?;
                                let key = normalize_equipment_key(
                                    &Path::new(relative)
                                        .file_stem()
                                        .unwrap_or_default()
                                        .to_string_lossy(),
                                );
                                let mut merged = self.pv_panel.as_ref().clone();
                                if let Some(panel) = panels.get(&key) {
                                    merged.insert(key, panel.clone());
                                } else {
                                    merged.remove(&key);
                                }
                                self.pv_panel = Arc::new(merged);
                            }
                            "water_heating" => self.water_heating = merged,
                            _ => unreachable!("the outer match guards the directory set"),
                        }
                    }
                    _ => {
                        return Err(unknown_defaults_file(base, relative));
                    }
                }
            }
        }
        // The replacement's bytes are this store's log entry for the path
        // now. A file two loaders read (the generator curve, the pv panel
        // specs) is logged once per loader, so update every matching entry:
        // the digest over the log is the digest over the content the
        // store's tables actually came from.
        let replacement = content.as_bytes();
        let mut replaced = false;
        for (path, bytes) in &mut self.input_log {
            if path == relative {
                bytes.clear();
                bytes.extend_from_slice(replacement);
                replaced = true;
            }
        }
        if !replaced {
            self.input_log
                .push((relative.to_string(), replacement.to_vec()));
        }
        Ok(())
    }

    /// The envelope LUT with one replaced CSV. Replacing only that CSV's
    /// parsed map preserves earlier replacements of the group's other files.
    /// A parse failure returns its typed error rather than degrading the store.
    fn reload_envelope_lut(
        &mut self,
        display: &Path,
        swap: crate::defaults::Swap<'_>,
    ) -> Result<crate::envelope_lut::EnvelopeLookup, DefaultsError> {
        let dir = display
            .parent()
            .expect("the file has a parent")
            .to_path_buf();
        let Some(lut) = self.envelope_lut.as_ref() else {
            return Ok(crate::envelope_lut::EnvelopeLookup::load_with_swap(
                &dir, swap,
            )?);
        };
        Ok(match display.file_name().and_then(|name| name.to_str()) {
            Some("Envelope Boundary Types.csv") => lut.with_boundary_types_swap(display, swap)?,
            Some("Envelope Materials.csv") => lut.with_materials_swap(display, swap)?,
            Some("Envelope Boundaries.csv") => lut.with_boundaries_swap(display, swap)?,
            _ => crate::envelope_lut::EnvelopeLookup::load_with_swap(&dir, swap)?,
        })
    }

    /// Look up ZIP parameters by equipment type name.
    ///
    /// Name matching is canonicalized to lowercase snake case.
    #[must_use]
    pub fn zip_params(&self, equipment_type: &str) -> Option<&ZipLoad> {
        self.zip_by_equipment
            .get(&normalize_equipment_key(equipment_type))
    }

    /// Look up HVAC cooling biquadratic coefficient set by equipment type.
    #[must_use]
    pub fn hvac_cooling_coefficients(
        &self,
        equipment_type: &str,
    ) -> Option<&BiquadraticCoefficients> {
        self.hvac_cooling
            .get(&normalize_equipment_key(equipment_type))
    }

    /// Look up HVAC heating biquadratic coefficient set by equipment type.
    #[must_use]
    pub fn hvac_heating_coefficients(
        &self,
        equipment_type: &str,
    ) -> Option<&BiquadraticCoefficients> {
        self.hvac_heating
            .get(&normalize_equipment_key(equipment_type))
    }

    /// Look up HVAC cooling biquadratic curve set by equipment type.
    #[must_use]
    pub fn hvac_cooling_curves(&self, equipment_type: &str) -> Option<&HvacCurveSet> {
        self.hvac_cooling
            .get(&normalize_equipment_key(equipment_type))
    }

    /// Look up HVAC heating biquadratic curve set by equipment type.
    #[must_use]
    pub fn hvac_heating_curves(&self, equipment_type: &str) -> Option<&HvacCurveSet> {
        self.hvac_heating
            .get(&normalize_equipment_key(equipment_type))
    }

    /// Resolve a continuous multi-speed stage table for one equipment family.
    ///
    /// The lookup is strictly within the query's rating kind: a `CSPF` query
    /// never falls back to `SEER` rows. Within a family the efficiency axis is
    /// sorted at load, so a rating within [`HVAC_MULTISPEED_EXACT_TOL`] of an
    /// anchor is an exact hit returning `Cow::Borrowed(row)`; a rating between
    /// anchors is linearly interpolated; a rating outside the range is
    /// extrapolated proportionally from the boundary anchor and clamped to the
    /// metric's physical bounds. A family with more stages than requested is
    /// downsampled; a family with fewer is never upsampled.
    pub fn resolve_hvac_multispeed(
        &self,
        query: MultispeedQuery<'_>,
    ) -> Result<ResolvedMultispeed<'_>, MultispeedResolveError> {
        if !query.value.is_finite() || query.value <= 0.0 {
            return Err(MultispeedResolveError::InvalidRating);
        }
        if query.speeds == 0 {
            return Err(MultispeedResolveError::UnsupportedSpeedCount);
        }
        let eq_key = normalize_equipment_key(query.equipment_name);

        // An exact `(equipment, kind, speeds)` family first; otherwise, for a
        // request of two or more speeds, the smallest larger family of the
        // same kind. A one-speed request never borrows a multi-speed family:
        // the single-speed policy is analytical and belongs to the resolver.
        let (source_speeds, indices) = if let Some(indices) =
            self.hvac_multispeed_index
                .family(&eq_key, query.kind, query.speeds)
        {
            (query.speeds, indices)
        } else if query.speeds >= 2 {
            match self.hvac_multispeed_index.smallest_larger_family(
                &eq_key,
                query.kind,
                query.speeds,
            ) {
                Some(source_speeds) => (
                    source_speeds,
                    self.hvac_multispeed_index
                        .family(&eq_key, query.kind, source_speeds)
                        .expect("a selected larger family is present in the index"),
                ),
                None => {
                    return Err(self.no_family_error(&eq_key));
                }
            }
        } else {
            return Err(self.no_family_error(&eq_key));
        };

        let (source_row, rating, airflow_mismatch) = resolve_multispeed_rating_axis(
            &self.hvac_multispeed,
            indices,
            query.kind,
            query.value,
            source_speeds,
        )?;

        let speed = if source_speeds == query.speeds {
            SpeedMatch::Declared
        } else {
            let indices = downsample_indices(source_speeds, query.speeds);
            SpeedMatch::Downsampled {
                source_speeds,
                source_top_capacity_ratio: source_row
                    .capacity_ratios
                    .last()
                    .copied()
                    .unwrap_or(1.0),
                indices,
            }
        };

        let match_kind = MultispeedMatch {
            rating,
            speed,
            airflow_mismatch,
            // Curve-family selection is a resolver decision (the store
            // resolves stage tables, not curves): the resolver sets this on
            // the returned match before it reports the resolution.
            curve_fallback: None,
        };

        let row = match &match_kind.speed {
            SpeedMatch::Declared => source_row,
            SpeedMatch::Downsampled { indices, .. } => {
                let mut row = source_row.into_owned();
                row.capacity_ratios = pick_stages(&row.capacity_ratios, indices);
                row.airflow_ratios = pick_stages(&row.airflow_ratios, indices);
                row.cops = pick_stages(&row.cops, indices);
                row.shrs = pick_stages(&row.shrs, indices);
                row.number_of_speeds = query.speeds;
                Cow::Owned(row)
            }
        };

        Ok(ResolvedMultispeed { row, match_kind })
    }

    /// The [`MultispeedResolveError::NoFamily`] carrying what the store does
    /// carry for the equipment.
    fn no_family_error(&self, equipment_key: &str) -> MultispeedResolveError {
        let (available_kinds, available_speeds) =
            self.hvac_multispeed_index.available(equipment_key);
        MultispeedResolveError::NoFamily {
            available_kinds,
            available_speeds,
        }
    }

    /// Whether the multispeed CSV carries any rows at all.
    ///
    /// A caller that missed the requested kind uses this to tell a genuine
    /// cross-kind or speed-count refusal (the table is loaded and a different
    /// row was needed, including for an equipment family the CSV does not
    /// cover at all) from the synthetic empty store, where no defaults are
    /// consulted and the HPXML-derived speed stands.
    #[must_use]
    pub fn hvac_multispeed_has_data(&self) -> bool {
        !self.hvac_multispeed.is_empty()
    }

    /// The rating kinds the multispeed CSV carries for one equipment, sorted
    /// and deduplicated.
    ///
    /// A caller whose requested kind found no family reports these so the
    /// operator can see which unit the equipment must be rated in; the lookup
    /// itself never substitutes a different kind.
    #[must_use]
    pub fn hvac_multispeed_available_kinds(&self, equipment_type: &str) -> Vec<HvacRatingKind> {
        let eq_key = normalize_equipment_key(equipment_type);
        self.hvac_multispeed_index.available(&eq_key).0
    }

    /// Look up generic defaults for a category and equipment type.
    #[must_use]
    pub fn equipment_defaults(
        &self,
        category: DefaultsCategory,
        equipment_type: &str,
    ) -> Option<&EquipmentDefaults> {
        let map = match category {
            DefaultsCategory::Battery => &self.battery,
            DefaultsCategory::Envelope => &self.envelope,
            DefaultsCategory::Ev => &self.ev,
            DefaultsCategory::Generator => &self.generator,
            DefaultsCategory::Loads => &self.loads,
            DefaultsCategory::Pv => &self.pv,
            DefaultsCategory::WaterHeating => &self.water_heating,
        };
        map.get(&normalize_equipment_key(equipment_type))
    }

    /// Access the envelope LUT (if loaded successfully).
    #[must_use]
    pub fn envelope_lut(&self) -> Option<&crate::envelope_lut::EnvelopeLookup> {
        self.envelope_lut.as_ref()
    }

    /// Look up a PV panel specification by file-stem name (canonicalized
    /// to lowercase snake case).
    #[must_use]
    pub fn pv_panel_defaults(&self, name: &str) -> Option<&PvPanelDefaults> {
        self.pv_panel.get(&normalize_equipment_key(name))
    }

    /// Number of PV panel specifications loaded.
    #[must_use]
    pub fn pv_panel_count(&self) -> usize {
        self.pv_panel.len()
    }

    /// The loaded PV panel defaults map, shared by reference: the dwelling
    /// build reads the map by reference and clones the `Arc`, so builds
    /// from one parsed defaults tree share the map.
    #[must_use]
    pub fn pv_panel_map(&self) -> Arc<HashMap<String, PvPanelDefaults>> {
        Arc::clone(&self.pv_panel)
    }

    /// Number of ZIP parameter entries loaded.
    #[must_use]
    pub fn zip_count(&self) -> usize {
        self.zip_by_equipment.len()
    }

    /// The effective ZIP rows by normalized equipment key: the class-level
    /// override path reads the current table (including any earlier
    /// `zip_parameters.toml` replacement) to merge onto. Read-only: no
    /// caller mutates the store's table in place.
    #[must_use]
    pub(crate) fn zip_rows(&self) -> &HashMap<String, ZipLoad> {
        &self.zip_by_equipment
    }

    /// Number of entries loaded for one generic defaults category.
    #[must_use]
    pub fn category_count(&self, category: DefaultsCategory) -> usize {
        match category {
            DefaultsCategory::Battery => self.battery.len(),
            DefaultsCategory::Envelope => self.envelope.len(),
            DefaultsCategory::Ev => self.ev.len(),
            DefaultsCategory::Generator => self.generator.len(),
            DefaultsCategory::Loads => self.loads.len(),
            DefaultsCategory::Pv => self.pv.len(),
            DefaultsCategory::WaterHeating => self.water_heating.len(),
        }
    }

    /// Access typed water heater defaults loaded from
    /// `defaults/water_heating/default_paramters.csv`.
    #[must_use]
    pub fn water_heating_defaults(&self) -> Option<&WaterHeatingDefaults> {
        self.water_heating_csv.as_ref()
    }

    /// Whether the water heater CSV defaults were loaded successfully.
    #[must_use]
    pub fn has_water_heating_defaults(&self) -> bool {
        self.water_heating_csv.is_some()
    }

    /// Access the EV vehicle-to-type mapping loaded from
    /// `defaults/ev/vehicle_mapping.csv`.
    #[must_use]
    pub fn ev_mapping(&self) -> Option<&VehicleMapping> {
        self.ev_mapping.as_ref()
    }

    /// Whether the EV vehicle mapping CSV was loaded successfully.
    #[must_use]
    pub fn has_ev_mapping(&self) -> bool {
        self.ev_mapping.is_some()
    }

    /// Return the loaded generator efficiency curve points, if any,
    /// converted to the runtime [`hares_equipment::GeneratorEfficiencyCurvePoint`] type.
    ///
    /// Returns `None` when the `defaults/generator/efficiency_curve.toml`
    /// file was not loaded (missing, malformed, or validation failed).
    #[must_use]
    pub fn generator_efficiency_curve_points(
        &self,
    ) -> Option<Vec<hares_equipment::GeneratorEfficiencyCurvePoint>> {
        self.generator_curve.as_ref().map(|curve| {
            curve
                .points
                .iter()
                .map(|p| hares_equipment::GeneratorEfficiencyCurvePoint {
                    capacity_ratio: p.capacity_ratio,
                    efficiency_ratio: p.efficiency_ratio,
                })
                .collect()
        })
    }
}

/// Equipment default subdirectory categories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DefaultsCategory {
    Battery,
    Envelope,
    Ev,
    Generator,
    Loads,
    Pv,
    WaterHeating,
}

// ---------------------------------------------------------------------------
// Internal loaders
// ---------------------------------------------------------------------------

/// One file's substituted content: the path the loader would read (the
/// file's place in the base tree) and the replacement's text. A loader
/// whose read site matches the path uses the text; every other file loads
/// from the base as today.
pub(crate) type Swap<'a> = Option<(&'a Path, &'a str)>;

/// A defaults file's text through the swap: the replacement's content when
/// the path is the swapped one, else the base file's bytes.
fn read_defaults_file(path: &Path, swap: Swap<'_>) -> Result<String, DefaultsError> {
    match swap {
        Some((swapped, content)) if swapped == path => Ok(content.to_string()),
        _ => std::fs::read_to_string(path).map_err(|e| DefaultsError::Io {
            path: path.to_path_buf(),
            source: e,
        }),
    }
}

/// Whether the swap supplies this path: a loader whose read site matches
/// the path reads the replacement's content, so the path need not exist
/// on disk.
fn is_swapped(path: &Path, swap: Swap<'_>) -> bool {
    matches!(swap, Some((swapped, _)) if swapped == path)
}

/// The authoritative physical 1-based line of a CSV record or parse error,
/// or `None` when the reader recorded no position.
///
/// `comment` is the reader's comment byte, so a `#`-comment-aware reader
/// resolves the record behind the comment lines it skipped; `None` counts
/// terminators only.
fn csv_physical_line(
    position: Option<&csv::Position>,
    lines: &PhysicalLineIndex<'_>,
    comment: Option<u8>,
) -> Option<u64> {
    position.map(|position| match comment {
        Some(comment) => lines.line_at_with_comment(position.byte(), comment),
        None => lines.line_at(position.byte()),
    })
}

/// The `row {n}` label for a CSV record or parse error, resolved to its
/// authoritative physical 1-based line.
fn csv_row_label(
    position: Option<&csv::Position>,
    lines: &PhysicalLineIndex<'_>,
    comment: Option<u8>,
) -> String {
    match csv_physical_line(position, lines, comment) {
        Some(line) => format!("row {line}"),
        None => "unknown row".to_string(),
    }
}

/// A `csv::Error` rendered as `{row}: {cause}`: one authoritative physical
/// row and the structured [`csv::ErrorKind`] cause, never the crate's own
/// `Display`, whose logical record and line numbers lag on CRLF and
/// comment-bearing input.
fn csv_error_reason(
    err: &csv::Error,
    lines: &PhysicalLineIndex<'_>,
    comment: Option<u8>,
) -> String {
    format!(
        "{}: {}",
        csv_row_label(err.position(), lines, comment),
        csv_error_cause(err.kind()),
    )
}

/// The structured cause of a `csv::Error`, without any logical record or
/// line numbers.
fn csv_error_cause(kind: &csv::ErrorKind) -> String {
    match kind {
        csv::ErrorKind::Io(err) => err.to_string(),
        csv::ErrorKind::Utf8 { err, .. } => {
            format!("invalid UTF-8 in field {}: {err}", err.field())
        }
        csv::ErrorKind::UnequalLengths {
            expected_len, len, ..
        } => format!("expected {expected_len} columns, found {len}"),
        csv::ErrorKind::Seek => "cannot access headers of a seeked reader".to_string(),
        csv::ErrorKind::Serialize(message) => message.clone(),
        csv::ErrorKind::Deserialize { err, .. } => err.to_string(),
        // `csv::ErrorKind` is `#[non_exhaustive]` and has no `Display` of
        // its own: a future variant still reports its structured shape
        // rather than being dropped.
        other => format!("{other:?}"),
    }
}

/// The unknown-relative-path error: the path named, and every file the
/// tree carries (the tree's own files plus the replacements), sorted.
pub(crate) fn unknown_defaults_file(base: &Path, relative: &str) -> DefaultsError {
    let mut known = Vec::new();
    collect_tree_files(base, "", &mut known);
    let known = if known.is_empty() {
        "(the defaults tree carries no files)".to_string()
    } else {
        known.sort();
        known.join(", ")
    };
    DefaultsError::UnknownDefaultsFile {
        path: relative.to_string(),
        known,
    }
}

/// Every file under `dir`, relative to it, recursive.
fn collect_tree_files(dir: &Path, relative: &str, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        let rel = if relative.is_empty() {
            name
        } else {
            format!("{relative}/{name}")
        };
        if path.is_dir() {
            collect_tree_files(&path, &rel, out);
        } else {
            out.push(rel);
        }
    }
}

fn load_zip_parameters(
    base: &Path,
    log: &mut DefaultsInputLog,
    path: &Path,
    swap: Swap<'_>,
) -> Result<HashMap<String, ZipLoad>, DefaultsError> {
    log_used(base, log, path, swap);
    let content = read_defaults_file(path, swap)?;
    let table: HashMap<String, ZipLoad> =
        toml::from_str(&content).map_err(|e| DefaultsError::MalformedToml {
            path: path.to_path_buf(),
            reason: e.to_string(),
        })?;

    // TOML parses `nan`/`inf` natively, and a non-finite coefficient is
    // silently absorbed downstream (NaN defeats the sum-based init checks
    // and every comparison it meets; an infinite `pf` clamps to 1, zeroing
    // Q; an infinite `v0` rescales real power to `pp`). Reject at the
    // boundary, naming the file, the equipment row, and the field.
    for (row_name, params) in &table {
        let fields = [
            ("zp", params.zp),
            ("ip", params.ip),
            ("pp", params.pp),
            ("zq", params.zq),
            ("iq", params.iq),
            ("pq", params.pq),
            ("pf", params.pf),
            ("v0", params.v0),
        ];
        for (field, value) in fields {
            if !value.is_finite() {
                return Err(DefaultsError::MalformedToml {
                    path: path.to_path_buf(),
                    reason: format!(
                        "row [{row_name}] field {field} is non-finite ({value}); \
                         ZIP coefficients must be finite"
                    ),
                });
            }
        }
    }

    Ok(table
        .into_iter()
        .map(|(name, params)| (normalize_equipment_key(&name), params))
        .collect())
}

fn load_toml_dir(
    base: &Path,
    log: &mut DefaultsInputLog,
    dir: &Path,
    swap: Swap<'_>,
) -> Result<HashMap<String, EquipmentDefaults>, DefaultsError> {
    let mut map = HashMap::new();
    if !dir.exists() {
        return Ok(map);
    }
    for path in sorted_entries(dir)? {
        if path.extension().is_some_and(|ext| ext == "toml") {
            let stem =
                normalize_equipment_key(&path.file_stem().unwrap_or_default().to_string_lossy());
            log_used(base, log, &path, swap);
            let content = read_defaults_file(&path, swap)?;
            let defaults: EquipmentDefaults =
                toml::from_str(&content).map_err(|e| DefaultsError::MalformedToml {
                    path: path.clone(),
                    reason: e.to_string(),
                })?;
            map.insert(stem, defaults);
        }
    }
    Ok(map)
}

/// Load typed PV panel specification TOML files from `defaults/pv/`.
///
/// Each `.toml` file is deserialized into a [`PvPanelDefaults`] keyed by
/// normalized file stem name. Errors on missing files silently produce an
/// empty map — the caller is responsible for falling back to compile-time
/// constants.
fn load_pv_panel_defaults(
    base: &Path,
    log: &mut DefaultsInputLog,
    dir: &Path,
    swap: Swap<'_>,
) -> Result<HashMap<String, PvPanelDefaults>, DefaultsError> {
    let mut map = HashMap::new();
    if !dir.exists() {
        return Ok(map);
    }
    for path in sorted_entries(dir)? {
        if path.extension().is_some_and(|ext| ext == "toml") {
            let stem =
                normalize_equipment_key(&path.file_stem().unwrap_or_default().to_string_lossy());
            log_used(base, log, &path, swap);
            let content = read_defaults_file(&path, swap)?;
            let defaults: PvPanelDefaults = match toml::from_str(&content) {
                Ok(d) => d,
                Err(e) => {
                    tracing::warn!(
                        path = %path.display(),
                        error = %e,
                        "skipping non-conforming TOML in defaults/pv/ — not a PvPanelDefaults file"
                    );
                    continue;
                }
            };
            map.insert(stem, defaults);
        }
    }
    Ok(map)
}

fn load_hvac_curves_dir(
    base: &Path,
    log: &mut DefaultsInputLog,
    dir: &Path,
    swap: Swap<'_>,
) -> Result<HashMap<String, HvacCurveSet>, DefaultsError> {
    let mut map = HashMap::new();
    if !dir.exists() {
        return Ok(map);
    }
    for path in sorted_entries(dir)? {
        let ext = path.extension().map(|e| e.to_string_lossy().to_string());
        let stem = normalize_equipment_key(&path.file_stem().unwrap_or_default().to_string_lossy());

        match ext.as_deref() {
            Some("toml") => {
                let curve_set = load_hvac_curve_file(base, log, &path, swap)?;
                map.insert(stem, curve_set);
            }
            Some("csv") => {
                let curve_set = load_hvac_csv_file(base, log, &path, swap)?;
                map.insert(stem, curve_set);
            }
            _ => {}
        }
    }
    Ok(map)
}

/// Row names that must be present in every HVAC biquadratic CSV file for the
/// curve set to be physically valid. These are the biquadratic and quadratic
/// coefficient rows that define the equipment's capacity and EIR performance
/// curves. If any of these rows is absent — e.g. due to a typo like
/// `a_eirr_t` instead of `a_eir_t` — the loader returns
/// [`DefaultsError::MissingRow`] rather than silently substituting zeros,
/// because an all-zero coefficient set produces physically impossible results
/// (e.g. EIR = 0 → zero electricity consumption).
///
/// Non-critical rows (temperature bounds, flow-fraction bounds, PLF bounds)
/// have documented fallback values and are not in this list; their absence
/// emits a `tracing::warn!` but does not fail the load.
const CRITICAL_HVAC_ROWS: &[&str] = &[
    // EIR-temperature biquadratic coefficients [a, b, c, d, e, f]
    "a_eir_t",
    "b_eir_t",
    "c_eir_t",
    "d_eir_t",
    "e_eir_t",
    "f_eir_t",
    // EIR-flow-fraction quadratic coefficients [a, b, c]
    "a_eir_ff",
    "b_eir_ff",
    "c_eir_ff",
    // EIR-part-load-ratio quadratic coefficients [a, b, c]
    "a_eir_plr",
    "b_eir_plr",
    "c_eir_plr",
    // Capacity-temperature biquadratic coefficients [a, b, c, d, e, f]
    "a_cap_t",
    "b_cap_t",
    "c_cap_t",
    "d_cap_t",
    "e_cap_t",
    "f_cap_t",
    // Capacity-flow-fraction quadratic coefficients [a, b, c]
    "a_cap_ff",
    "b_cap_ff",
    "c_cap_ff",
];

/// Non-critical row names that have documented fallback values. Their absence
/// emits a `tracing::warn!` but does not fail the load.
const NON_CRITICAL_HVAC_ROWS: &[&str] = &[
    "min_Twb", "max_Twb", "min_Tdb", "max_Tdb", "min_ff", "max_ff", "min_plf", "max_plf",
];

/// OCHRE uses ±100 (°F) as a sentinel for "effectively unbounded" temperature
/// range in its HVAC heating CSV defaults
/// (`vendors/OCHRE/ochre/defaults/HVAC Heating/Biquadratic *.csv:23-26`).
/// The value is in Fahrenheit — OCHRE's internal unit — but HARES operates in
/// Celsius (SI) internally. A ±100 °C bound has no physical meaning for any
/// heat pump and would let biquadratic curves extrapolate far outside their
/// valid domain, producing implausible capacity/EIR predictions. We detect the
/// sentinel at the I/O boundary and replace it with physically meaningful
/// Celsius fallback bounds so no Fahrenheit value ever reaches the core.
const FAHRENHEIT_SENTINEL_MIN: f64 = -100.0;
const FAHRENHEIT_SENTINEL_MAX: f64 = 100.0;

/// Fallback Celsius temperature bounds used when a Fahrenheit sentinel is
/// detected or when temperature-bound rows are absent from a CSV. These match
/// the `get_row_with_default` defaults below and represent a wide but
/// physically meaningful operating range for residential HVAC equipment.
const FALLBACK_TWB_BOUNDS: (f64, f64) = (-10.0, 50.0);
const FALLBACK_TDB_BOUNDS: (f64, f64) = (-50.0, 60.0);

/// Check whether a `(min, max)` bound pair matches the OCHRE ±100 °F sentinel
/// convention for "unbounded" temperature range.
fn is_fahrenheit_sentinel(min: f64, max: f64) -> bool {
    min == FAHRENHEIT_SENTINEL_MIN && max == FAHRENHEIT_SENTINEL_MAX
}

/// Sanitise a single `(min, max)` temperature bound pair: if it matches the
/// OCHRE ±100 °F sentinel, replace it with the given Celsius fallback and
/// return `true` (sentinel detected). Otherwise return the original bounds
/// unchanged and `false`.
///
/// `bound_label` (e.g. `"Twb"`, `"Tdb"`) and `file_path` are used in the
/// warning so the operator can identify which file and which bound triggered
/// the replacement.
fn sanitise_sentinel_bounds(
    min: f64,
    max: f64,
    fallback: (f64, f64),
    bound_label: &str,
    file_path: &Path,
) -> (f64, f64, bool) {
    if is_fahrenheit_sentinel(min, max) {
        tracing::warn!(
            path = %file_path.display(),
            bound = %bound_label,
            raw_min = min,
            raw_max = max,
            fallback_min = fallback.0,
            fallback_max = fallback.1,
            "Fahrenheit sentinel (±100) detected in temperature bounds; \
             replacing with Celsius fallback",
        );
        #[cfg(feature = "observe")]
        tracing::info!(
            target: "observe",
            column = "hvac_sentinel_replaced",
            path = %file_path.display(),
            bound = %bound_label,
            count = 1u32,
            "Fahrenheit sentinel replaced with Celsius fallback",
        );
        (fallback.0, fallback.1, true)
    } else {
        (min, max, false)
    }
}

/// TOML structure for a single HVAC curve variant.
#[derive(Debug, Deserialize)]
struct RawHvacVariant {
    name: String,
    /// Biquadratic capacity-temperature coefficients [a, b, c, d, e, f].
    cap_t: [f64; 6],
    /// Quadratic capacity-flow-fraction coefficients [a, b, c].
    cap_ff: [f64; 3],
    /// Biquadratic EIR-temperature coefficients [a, b, c, d, e, f].
    eir_t: [f64; 6],
    /// Quadratic EIR-flow-fraction coefficients [a, b, c].
    eir_ff: [f64; 3],
    /// Quadratic EIR-part-load-ratio coefficients [a, b, c].
    eir_plr: [f64; 3],
    /// [min, max] wet-bulb temperature bounds (deg C).
    twb_bounds: [f64; 2],
    /// [min, max] dry-bulb temperature bounds (deg C).
    tdb_bounds: [f64; 2],
}

#[derive(Debug, Deserialize)]
struct RawHvacFile {
    variant: Vec<RawHvacVariant>,
}

fn load_hvac_curve_file(
    base: &Path,
    log: &mut DefaultsInputLog,
    path: &Path,
    swap: Swap<'_>,
) -> Result<HvacCurveSet, DefaultsError> {
    log_used(base, log, path, swap);
    let content = read_defaults_file(path, swap)?;
    let raw: RawHvacFile = toml::from_str(&content).map_err(|e| DefaultsError::MalformedToml {
        path: path.to_path_buf(),
        reason: e.to_string(),
    })?;
    let variants = raw
        .variant
        .into_iter()
        .map(|v| {
            let (twb_min, twb_max, twb_sentinel) = sanitise_sentinel_bounds(
                v.twb_bounds[0],
                v.twb_bounds[1],
                FALLBACK_TWB_BOUNDS,
                "Twb",
                path,
            );
            let (tdb_min, tdb_max, tdb_sentinel) = sanitise_sentinel_bounds(
                v.tdb_bounds[0],
                v.tdb_bounds[1],
                FALLBACK_TDB_BOUNDS,
                "Tdb",
                path,
            );
            HvacCurveVariant {
                name: v.name,
                cap_t: BiquadraticCurve {
                    coeffs: v.cap_t,
                    x1_bounds: (twb_min, twb_max),
                    x2_bounds: (tdb_min, tdb_max),
                    warn_on_clamp: true,
                    output_min: Some(0.0),
                    output_max: None,
                },
                cap_ff: v.cap_ff,
                eir_t: BiquadraticCurve {
                    coeffs: v.eir_t,
                    x1_bounds: (twb_min, twb_max),
                    x2_bounds: (tdb_min, tdb_max),
                    warn_on_clamp: true,
                    output_min: None,
                    output_max: None,
                },
                eir_ff: v.eir_ff,
                eir_plr: v.eir_plr,
                ff_bounds: None,
                plf_bounds: None,
                temperature_bounds_declared: !twb_sentinel && !tdb_sentinel,
            }
        })
        .collect();
    Ok(HvacCurveSet { variants })
}

/// Parse OCHRE-format CSV biquadratic curves.
///
/// OCHRE CSV format: rows are coefficient names, columns are speed variants (transposed).
/// Row names: a_eir_t..f_eir_t, a_eir_ff..c_eir_ff, a_eir_plr..c_eir_plr,
///            a_cap_t..f_cap_t, a_cap_ff..c_cap_ff, min_Twb, max_Twb, min_Tdb, max_Tdb
fn load_hvac_csv_file(
    base: &Path,
    log: &mut DefaultsInputLog,
    path: &Path,
    swap: Swap<'_>,
) -> Result<HvacCurveSet, DefaultsError> {
    log_used(base, log, path, swap);
    let content = read_defaults_file(path, swap)?;
    let lines = PhysicalLineIndex::new(content.as_bytes());
    let mut rdr = csv::Reader::from_reader(content.as_bytes());

    let headers = rdr
        .headers()
        .map_err(|e| DefaultsError::MalformedToml {
            path: path.to_path_buf(),
            reason: csv_error_reason(&e, &lines, None),
        })?
        .clone();

    // First column is "Name", remaining are variant names.
    let variant_names: Vec<String> = headers.iter().skip(1).map(|s| s.to_string()).collect();
    let n_variants = variant_names.len();

    // Read all rows into a map: row_name → Vec<f64> (one per variant).
    // Each cell that is missing or fails to parse emits a `tracing::warn!`
    // with the row name, column index, and raw value, then falls back to 0.0.
    // The total count of zero-fallback events is recorded for observability.
    let mut data: HashMap<String, Vec<f64>> = HashMap::new();
    let mut zero_fallback_count = 0u32;
    for result in rdr.records() {
        let record = result.map_err(|e| DefaultsError::MalformedToml {
            path: path.to_path_buf(),
            reason: csv_error_reason(&e, &lines, None),
        })?;
        let row_name = record.get(0).unwrap_or("").to_string();
        let mut values = Vec::with_capacity(n_variants);
        for i in 1..=n_variants {
            match record.get(i) {
                None => {
                    tracing::warn!(
                        path = %path.display(),
                        row = %row_name,
                        column = i,
                        "missing column in HVAC CSV row; using 0.0 fallback",
                    );
                    zero_fallback_count += 1;
                    values.push(0.0);
                }
                Some(raw) => match raw.parse::<f64>() {
                    Ok(v) if v.is_finite() => values.push(v),
                    Ok(_) | Err(_) => {
                        tracing::warn!(
                            path = %path.display(),
                            row = %row_name,
                            column = i,
                            raw_value = raw,
                            "unparseable value in HVAC CSV row; using 0.0 fallback",
                        );
                        zero_fallback_count += 1;
                        values.push(0.0);
                    }
                },
            }
        }
        data.insert(row_name, values);
    }

    // Fail the entire file load if any critical coefficient row is absent.
    // A missing critical row (e.g. `a_eir_t` misspelled as `a_eirr_t`) would
    // silently produce all-zero coefficients, yielding physically impossible
    // results like EIR = 0 (zero electricity consumption).
    for &name in CRITICAL_HVAC_ROWS {
        if !data.contains_key(name) {
            return Err(DefaultsError::MissingRow {
                path: path.to_path_buf(),
                row_name: name.to_string(),
            });
        }
    }

    // Warn on missing non-critical rows that have documented fallback values.
    for &name in NON_CRITICAL_HVAC_ROWS {
        if !data.contains_key(name) {
            tracing::warn!(
                path = %path.display(),
                row = %name,
                "non-critical row missing in HVAC CSV; using fallback values",
            );
        }
    }

    // Observer capture: record the total zero-fallback count for this file
    // so monitoring can alert on data-quality regressions in shipped CSVs.
    #[cfg(feature = "observe")]
    if zero_fallback_count > 0 {
        tracing::info!(
            target: "observe",
            column = "hvac_csv_zero_fallback",
            path = %path.display(),
            count = zero_fallback_count,
            "zero-fallback events during HVAC CSV load",
        );
    }
    // Why: zero_fallback_count is only read by the observe feature path;
    // without that feature the count is accumulated but never consumed.
    // The count tracking is always compiled to keep the parsing logic
    // cfg-free, so we explicitly discard the value when observe is off.
    #[cfg(not(feature = "observe"))]
    let _ = zero_fallback_count;

    let get_row = |name: &str| -> Vec<f64> {
        data.get(name)
            .cloned()
            .unwrap_or_else(|| vec![0.0; n_variants])
    };
    let get_row_with_default = |name: &str, default: f64| -> Vec<f64> {
        data.get(name)
            .cloned()
            .unwrap_or_else(|| vec![default; n_variants])
    };
    let ff_min_row = data.get("min_ff").cloned();
    let ff_max_row = data.get("max_ff").cloned();
    let plf_min_row = data.get("min_plf").cloned();
    let plf_max_row = data.get("max_plf").cloned();
    // A temperature-bound axis is only genuinely declared when both of its
    // rows are present: an absent row falls back to the synthetic Celsius
    // range, which is not a declaration.
    let twb_rows_present = data.contains_key("min_Twb") && data.contains_key("max_Twb");
    let tdb_rows_present = data.contains_key("min_Tdb") && data.contains_key("max_Tdb");

    let variants: Vec<HvacCurveVariant> = (0..n_variants)
        .map(|i| {
            let eir_t = [
                get_row("a_eir_t")[i],
                get_row("b_eir_t")[i],
                get_row("c_eir_t")[i],
                get_row("d_eir_t")[i],
                get_row("e_eir_t")[i],
                get_row("f_eir_t")[i],
            ];
            let cap_t = [
                get_row("a_cap_t")[i],
                get_row("b_cap_t")[i],
                get_row("c_cap_t")[i],
                get_row("d_cap_t")[i],
                get_row("e_cap_t")[i],
                get_row("f_cap_t")[i],
            ];
            let twb_min = get_row_with_default("min_Twb", FALLBACK_TWB_BOUNDS.0)[i];
            let twb_max = get_row_with_default("max_Twb", FALLBACK_TWB_BOUNDS.1)[i];
            let tdb_min = get_row_with_default("min_Tdb", FALLBACK_TDB_BOUNDS.0)[i];
            let tdb_max = get_row_with_default("max_Tdb", FALLBACK_TDB_BOUNDS.1)[i];

            // Sanitise OCHRE ±100 °F sentinel values at the I/O boundary so
            // no Fahrenheit value reaches the internal (Celsius) model.
            let (twb_min, twb_max, twb_sentinel) =
                sanitise_sentinel_bounds(twb_min, twb_max, FALLBACK_TWB_BOUNDS, "Twb", path);
            let (tdb_min, tdb_max, tdb_sentinel) =
                sanitise_sentinel_bounds(tdb_min, tdb_max, FALLBACK_TDB_BOUNDS, "Tdb", path);

            HvacCurveVariant {
                name: variant_names[i].clone(),
                cap_t: BiquadraticCurve {
                    coeffs: cap_t,
                    x1_bounds: (twb_min, twb_max),
                    x2_bounds: (tdb_min, tdb_max),
                    warn_on_clamp: true,
                    output_min: Some(0.0),
                    output_max: None,
                },
                cap_ff: [
                    get_row("a_cap_ff")[i],
                    get_row("b_cap_ff")[i],
                    get_row("c_cap_ff")[i],
                ],
                eir_t: BiquadraticCurve {
                    coeffs: eir_t,
                    x1_bounds: (twb_min, twb_max),
                    x2_bounds: (tdb_min, tdb_max),
                    warn_on_clamp: true,
                    output_min: None,
                    output_max: None,
                },
                eir_ff: [
                    get_row("a_eir_ff")[i],
                    get_row("b_eir_ff")[i],
                    get_row("c_eir_ff")[i],
                ],
                eir_plr: [
                    get_row("a_eir_plr")[i],
                    get_row("b_eir_plr")[i],
                    get_row("c_eir_plr")[i],
                ],
                ff_bounds: match (&ff_min_row, &ff_max_row) {
                    (Some(mins), Some(maxs)) => Some((mins[i], maxs[i])),
                    _ => None,
                },
                plf_bounds: match (&plf_min_row, &plf_max_row) {
                    (Some(mins), Some(maxs)) => Some((mins[i], maxs[i])),
                    _ => None,
                },
                temperature_bounds_declared: twb_rows_present
                    && tdb_rows_present
                    && !twb_sentinel
                    && !tdb_sentinel,
            }
        })
        .collect();

    Ok(HvacCurveSet { variants })
}

/// The source stage indices selected when a family with `source_speeds`
/// stages is downsampled to `target_speeds`: `round(k * (m - 1) / (n - 1))`,
/// which preserves both endpoints and therefore the source top-capacity
/// ratio.
fn downsample_indices(source_speeds: usize, target_speeds: usize) -> Vec<usize> {
    debug_assert!(target_speeds >= 2 && source_speeds > target_speeds);
    (0..target_speeds)
        .map(|k| {
            let numerator = (k * (source_speeds - 1)) as f64;
            let index = numerator / (target_speeds - 1) as f64;
            index.round() as usize
        })
        .collect()
}

/// Select `indices` from a per-stage vector, dropping any index the source
/// vector does not carry.
fn pick_stages(values: &[f64], indices: &[usize]) -> Vec<f64> {
    indices
        .iter()
        .filter_map(|&i| values.get(i).copied())
        .collect()
}

/// Interpolate two equal-length per-stage vectors.
fn interpolate_stage_values(lower: &[f64], upper: &[f64], t: f64) -> Vec<f64> {
    lower
        .iter()
        .zip(upper)
        .map(|(&a, &b)| if a == b { a } else { (1.0 - t) * a + t * b })
        .collect()
}

/// Resolve one family's efficiency axis at `value`.
///
/// Returns the stage row (borrowed on an exact anchor hit, owned otherwise),
/// how the rating was obtained, and whether the interpolation brackets'
/// airflow ratios disagreed. The `indices` are the family's row indices
/// sorted ascending by `efficiency_value`.
fn resolve_multispeed_rating_axis<'a>(
    rows: &'a [HvacMultispeedParameters],
    indices: &[usize],
    kind: HvacRatingKind,
    value: f64,
    source_speeds: usize,
) -> Result<(Cow<'a, HvacMultispeedParameters>, RatingMatch, bool), MultispeedResolveError> {
    // `indices` is sorted ascending, so the predicate is monotonic and
    // `partition_point` gives the first anchor not below `value`.
    let pos = indices.partition_point(|&i| rows[i].efficiency_value < value);
    // The nearest anchors are `pos` and `pos - 1`; a value just above an
    // anchor lands on the next one, so both sides must be checked for an
    // exact hit. Anchors are unique within the tolerance, so at most one
    // matches.
    if pos < indices.len()
        && (rows[indices[pos]].efficiency_value - value).abs() <= HVAC_MULTISPEED_EXACT_TOL
    {
        return Ok((
            Cow::Borrowed(&rows[indices[pos]]),
            RatingMatch::Exact,
            false,
        ));
    }
    if pos > 0
        && (rows[indices[pos - 1]].efficiency_value - value).abs() <= HVAC_MULTISPEED_EXACT_TOL
    {
        return Ok((
            Cow::Borrowed(&rows[indices[pos - 1]]),
            RatingMatch::Exact,
            false,
        ));
    }

    if pos == 0 {
        return Ok(extrapolate_multispeed_axis(
            &rows[indices[0]],
            kind,
            value,
            source_speeds,
        ));
    }
    if pos == indices.len() {
        return Ok(extrapolate_multispeed_axis(
            &rows[indices[indices.len() - 1]],
            kind,
            value,
            source_speeds,
        ));
    }

    let lower = &rows[indices[pos - 1]];
    let upper = &rows[indices[pos]];
    if lower.capacity_ratios.len() != upper.capacity_ratios.len()
        || lower.cops.len() != upper.cops.len()
        || lower.shrs.len() != upper.shrs.len()
        || lower
            .capacity_ratios
            .iter()
            .zip(&upper.capacity_ratios)
            .any(|(a, b)| (a - b).abs() > HVAC_MULTISPEED_EXACT_TOL)
    {
        return Err(MultispeedResolveError::IncompatibleBracketShape);
    }

    let span = upper.efficiency_value - lower.efficiency_value;
    let t = if span == 0.0 {
        0.0
    } else {
        (value - lower.efficiency_value) / span
    };
    let cops = interpolate_stage_values(&lower.cops, &upper.cops, t);
    let shrs = interpolate_stage_values(&lower.shrs, &upper.shrs, t);
    let airflow_mismatch = lower.airflow_ratios.len() != upper.airflow_ratios.len()
        || lower
            .airflow_ratios
            .iter()
            .zip(&upper.airflow_ratios)
            .any(|(a, b)| (a - b).abs() > HVAC_MULTISPEED_EXACT_TOL);

    let row = HvacMultispeedParameters {
        hvac_name: lower.hvac_name.clone(),
        efficiency_kind: kind,
        efficiency_value: value,
        number_of_speeds: source_speeds,
        capacity_ratios: lower.capacity_ratios.clone(),
        airflow_ratios: lower.airflow_ratios.clone(),
        cops,
        shrs,
    };
    let rating = RatingMatch::Interpolated {
        lower: HvacRating::new(kind, lower.efficiency_value),
        upper: HvacRating::new(kind, upper.efficiency_value),
        fraction: t,
    };
    Ok((Cow::Owned(row), rating, airflow_mismatch))
}

/// Extrapolate one family's boundary anchor to `value` proportionally,
/// holding the capacity ratios, airflow ratios, and SHRs at the anchor and
/// clamping the scaled COPs to the metric's physical bounds.
fn extrapolate_multispeed_axis<'a>(
    anchor: &'a HvacMultispeedParameters,
    kind: HvacRatingKind,
    value: f64,
    source_speeds: usize,
) -> (Cow<'a, HvacMultispeedParameters>, RatingMatch, bool) {
    // Lower kW/ton means higher efficiency (higher COP); every other rating
    // kind is higher-is-better.
    let factor = if kind == HvacRatingKind::KwPerTon {
        anchor.efficiency_value / value
    } else {
        value / anchor.efficiency_value
    };
    let (min, max) = kind.extrapolation_bounds();
    let mut clamped = false;
    let cops = anchor
        .cops
        .iter()
        .map(|&cop| {
            let raw = cop * factor;
            let bounded = raw.clamp(min, max);
            if bounded != raw {
                clamped = true;
            }
            bounded
        })
        .collect();
    let row = HvacMultispeedParameters {
        hvac_name: anchor.hvac_name.clone(),
        efficiency_kind: kind,
        efficiency_value: value,
        number_of_speeds: source_speeds,
        capacity_ratios: anchor.capacity_ratios.clone(),
        airflow_ratios: anchor.airflow_ratios.clone(),
        cops,
        shrs: anchor.shrs.clone(),
    };
    let rating = RatingMatch::Extrapolated {
        anchor: HvacRating::new(kind, anchor.efficiency_value),
        clamped,
    };
    (Cow::Owned(row), rating, false)
}

/// Load multispeed HVAC parameters from `defaults/HVAC Multispeed Parameters.csv`.
///
/// The file is required: a missing or unreadable file is a
/// [`DefaultsError::MissingFile`] naming the path: a failed multispeed
/// resolution would otherwise run single-speed curves for a multispeed
/// system.
fn load_hvac_multispeed_csv(
    base: &Path,
    log: &mut DefaultsInputLog,
    path: &Path,
    swap: Swap<'_>,
) -> Result<Vec<HvacMultispeedParameters>, DefaultsError> {
    const MAX_HVAC_STAGES: usize = 4;

    if !is_swapped(path, swap) && !path.exists() {
        return Err(DefaultsError::MissingFile(path.to_path_buf()));
    }

    log_used(base, log, path, swap);

    let content = read_defaults_file(path, swap)?;
    let lines = PhysicalLineIndex::new(content.as_bytes());
    let mut rdr = csv::Reader::from_reader(content.as_bytes());

    let mut rows = Vec::new();
    for (row_idx, rec) in rdr.deserialize::<HashMap<String, String>>().enumerate() {
        let record = rec.map_err(|e| DefaultsError::MalformedToml {
            path: path.to_path_buf(),
            reason: csv_error_reason(&e, &lines, None),
        })?;

        let hvac_name = record
            .get("HVAC Name")
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if hvac_name.is_empty() {
            tracing::warn!(
                path = %path.display(),
                record = row_idx + 1,
                "skipping multispeed CSV row with missing or empty 'HVAC Name' column",
            );
            continue;
        }

        let speeds = match record.get("Number of Speeds").map(|s| s.trim()) {
            None | Some("") => 1,
            Some(raw) => raw
                .parse::<usize>()
                .map_err(|_| DefaultsError::InvalidMultispeedRow {
                    path: path.to_path_buf(),
                    reason: format!(
                        "row {} ({hvac_name}) has invalid Number of Speeds '{raw}'; \
                         expected an integer from 1 to {MAX_HVAC_STAGES}",
                        row_idx + 1,
                    ),
                })?,
        };
        if !(1..=MAX_HVAC_STAGES).contains(&speeds) {
            return Err(DefaultsError::InvalidMultispeedRow {
                path: path.to_path_buf(),
                reason: format!(
                    "row {} ({hvac_name}) has Number of Speeds {speeds}; \
                     expected an integer from 1 to {MAX_HVAC_STAGES}",
                    row_idx + 1,
                ),
            });
        }

        let (efficiency_value, efficiency_label) = parse_efficiency_cell(
            record
                .get("HVAC Efficiency")
                .map(String::as_str)
                .unwrap_or(""),
        );
        let Some(efficiency_kind) = efficiency_label else {
            return Err(DefaultsError::InvalidMultispeedRow {
                path: path.to_path_buf(),
                reason: format!(
                    "row {} ({hvac_name}) states an unrecognized efficiency kind",
                    row_idx + 1,
                ),
            });
        };

        // SHR is optional, but a present malformed value must not become an
        // absent value and silently select the equipment's derived default.
        for stage in 1..=speeds {
            let field = format!("SHR {stage}");
            if let Some(raw) = record.get(&field)
                && !raw.trim().is_empty()
                && parse_trimmed_f64(raw.trim()).is_none()
            {
                return Err(DefaultsError::InvalidMultispeedRow {
                    path: path.to_path_buf(),
                    reason: format!(
                        "row {} ({hvac_name}) has invalid {field} '{raw}'; expected a number",
                        row_idx + 1,
                    ),
                });
            }
        }

        let (capacity_ratios, airflow_ratios, cops, shrs) =
            parse_multispeed_stage_values(&record, speeds);

        let row = HvacMultispeedParameters {
            hvac_name,
            efficiency_kind,
            efficiency_value,
            number_of_speeds: speeds,
            capacity_ratios,
            airflow_ratios,
            cops,
            shrs,
        };
        validate_multispeed_row(path, row_idx + 1, &row)?;

        // Validate that the rated-speed COP is not anomalously low relative to the
        // SEER/EER-derived expectation.  HSPF→COP involves regional climate factors
        // and AFUE is a percentage, so this check is restricted to SEER and EER
        // entries where COP ≈ efficiency_value / BTU_PER_HR_PER_W.
        // EnergyPlus StandardRatings.hh:71 defines ConvFromSIToIP = 3.412141633.
        if matches!(
            row.efficiency_kind,
            HvacRatingKind::Seer | HvacRatingKind::Eer
        ) && let Some(&last_cop) = row.cops.last()
        {
            let expected = row.efficiency_value / BTU_PER_HR_PER_W;
            let deviation = (last_cop - expected).abs() / expected;
            if deviation > 0.30 {
                tracing::warn!(
                    hvac_name = %row.hvac_name,
                    efficiency_kind = row.efficiency_kind.as_str(),
                    efficiency_value = row.efficiency_value,
                    last_cop,
                    expected_cop = expected,
                    deviation_pct = deviation * 100.0,
                    "CSV row rated-speed COP deviates from SEER/EER-derived \
                         expectation by {:.1}% (>30%); values may be erroneous",
                    deviation * 100.0,
                );
            }
        }

        rows.push(row);
    }

    validate_multispeed_families(path, &rows)?;

    // Invariant: for equipment rows with the same name, speed count, and
    // efficiency kind, COP at each speed should increase with the efficiency
    // rating. A reversal indicates a data entry error where COPs from a
    // lower-efficiency unit were copied to a higher-rated row. The check
    // uses a 1% tolerance for floating-point rounding, comparing against the
    // proportional COP expected from the HSPF ratio; it runs as a unit test
    // over the shipped multispeed CSV (`hspf_cop_monotone_in_shipped_csv`).

    if rows.is_empty() {
        tracing::warn!(
            path = %path.display(),
            "HVAC multispeed CSV file exists but produced no valid rows; \
             multispeed parameter lookup unavailable",
        );
        #[cfg(feature = "observe")]
        tracing::info!(
            target: "observe",
            column = "multispeed_csv_empty",
            path = %path.display(),
            multispeed_csv_empty = true,
            "multispeed CSV parsed but produced no valid rows",
        );
    }

    Ok(rows)
}

fn parse_multispeed_stage_values(
    record: &HashMap<String, String>,
    stage_limit: usize,
) -> (Vec<f64>, Vec<f64>, Vec<f64>, Vec<f64>) {
    let mut capacity_ratios = Vec::new();
    let mut airflow_ratios = Vec::new();
    let mut cops = Vec::new();
    let mut shrs = Vec::new();

    for stage in 1..=stage_limit {
        let cap = parse_optional_f64(record.get(&format!("Capacity Ratio {stage}")));
        let flow = parse_optional_f64(record.get(&format!("Air Flow Ratio {stage}")));
        let cop = parse_optional_f64(record.get(&format!("COP {stage}")));
        let shr = parse_optional_f64(record.get(&format!("SHR {stage}")));

        if let (Some(cap), Some(flow), Some(cop)) = (cap, flow, cop) {
            capacity_ratios.push(cap);
            airflow_ratios.push(flow);
            cops.push(cop);
            if let Some(shr) = shr {
                shrs.push(shr);
            }
        }
    }

    (capacity_ratios, airflow_ratios, cops, shrs)
}

fn parse_optional_f64(raw: Option<&String>) -> Option<f64> {
    raw.and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            parse_trimmed_f64(trimmed)
        }
    })
}

fn parse_efficiency_cell(raw: &str) -> (f64, Option<HvacRatingKind>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (0.0, Some(HvacRatingKind::Seer));
    }

    let mut parts = trimmed.split_whitespace();
    let value = parts.next().and_then(parse_trimmed_f64).unwrap_or(0.0);
    let kind = HvacRatingKind::from_label(parts.next().unwrap_or("SEER"));
    (value, kind)
}

/// Reject a multispeed row whose values are not physically meaningful.
///
/// A malformed row would silently produce a stage table with a negative
/// capacity, a zero or non-finite COP, or an out-of-range SHR, so the load
/// fails naming the row rather than resolving with it.
fn validate_multispeed_row(
    path: &Path,
    row_number: usize,
    row: &HvacMultispeedParameters,
) -> Result<(), DefaultsError> {
    let invalid = |reason: String| DefaultsError::InvalidMultispeedRow {
        path: path.to_path_buf(),
        reason: format!(
            "row {row_number} ({}, {}): {reason}",
            row.hvac_name,
            row.efficiency_kind.as_str()
        ),
    };
    let speeds = row.number_of_speeds;
    if row.capacity_ratios.len() != speeds
        || row.airflow_ratios.len() != speeds
        || row.cops.len() != speeds
        || (!row.shrs.is_empty() && row.shrs.len() != speeds)
    {
        return Err(invalid(format!(
            "declares {speeds} speeds, but capacity/airflow/COP/SHR stage counts are \
             {}/{}/{}/{}; every stage must be complete (SHR may be empty)",
            row.capacity_ratios.len(),
            row.airflow_ratios.len(),
            row.cops.len(),
            row.shrs.len()
        )));
    }
    if !row.efficiency_value.is_finite() || row.efficiency_value <= 0.0 {
        return Err(invalid(format!(
            "efficiency value {} must be finite and positive",
            row.efficiency_value
        )));
    }
    if let Some(&bad) = row
        .capacity_ratios
        .iter()
        .find(|c| !c.is_finite() || **c <= 0.0)
    {
        return Err(invalid(format!(
            "capacity ratio {bad} must be finite and positive"
        )));
    }
    if let Some(&bad) = row.cops.iter().find(|c| !c.is_finite() || **c <= 0.0) {
        return Err(invalid(format!("COP {bad} must be finite and positive")));
    }
    if let Some(&bad) = row
        .shrs
        .iter()
        .find(|s| !s.is_finite() || **s <= 0.0 || **s > 1.0)
    {
        return Err(invalid(format!(
            "SHR {bad} must be finite and within (0, 1]"
        )));
    }
    Ok(())
}

/// Reject duplicate efficiency anchors within one
/// `(equipment, rating kind, stage count)` family.
///
/// Two anchors within [`HVAC_MULTISPEED_EXACT_TOL`] make the family's
/// efficiency axis ambiguous, so the load fails rather than resolving to
/// whichever anchor the sort happened to place first.
fn validate_multispeed_families(
    path: &Path,
    rows: &[HvacMultispeedParameters],
) -> Result<(), DefaultsError> {
    let mut families: BTreeMap<(String, HvacRatingKind, usize), Vec<f64>> = BTreeMap::new();
    for row in rows {
        families
            .entry((
                normalize_equipment_key(&row.hvac_name),
                row.efficiency_kind,
                row.number_of_speeds,
            ))
            .or_default()
            .push(row.efficiency_value);
    }
    for ((equipment, kind, speeds), mut values) in families {
        values.sort_by(f64::total_cmp);
        if let Some(window) = values
            .windows(2)
            .find(|w| w[1] - w[0] <= HVAC_MULTISPEED_EXACT_TOL)
        {
            return Err(DefaultsError::InvalidMultispeedRow {
                path: path.to_path_buf(),
                reason: format!(
                    "family '{equipment}' {} {speeds}-speed has duplicate efficiency anchors \
                     {} and {}",
                    kind.as_str(),
                    window[0],
                    window[1],
                ),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
fn check_hspf_cop_monotonicity(rows: &[HvacMultispeedParameters]) -> Vec<(String, usize)> {
    // Group rows by (hvac_name, number_of_speeds, efficiency_kind) and
    // validate that COPs at each speed are monotonically increasing with
    // the efficiency rating. A COP that is lower for a higher-rated unit
    // than for a lower-rated unit signals a data entry error.
    use std::collections::HashMap;

    let mut findings = Vec::new();
    let mut groups: HashMap<(String, usize, HvacRatingKind), Vec<&HvacMultispeedParameters>> =
        HashMap::new();
    for row in rows {
        let key = (
            normalize_equipment_key(&row.hvac_name),
            row.number_of_speeds,
            row.efficiency_kind,
        );
        groups.entry(key).or_default().push(row);
    }

    for group in groups.values() {
        if group.len() < 2 {
            continue;
        }
        // Sort by efficiency rating ascending.
        let mut sorted: Vec<&&HvacMultispeedParameters> = group.iter().collect();
        sorted.sort_by(|a, b| {
            a.efficiency_value
                .partial_cmp(&b.efficiency_value)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let n_stages = sorted[0].cops.len();
        for stage in 0..n_stages {
            for i in 1..sorted.len() {
                let cop_prev = sorted[i - 1].cops[stage];
                let cop_curr = sorted[i].cops[stage];
                let eff_prev = sorted[i - 1].efficiency_value;
                let eff_curr = sorted[i].efficiency_value;

                // Compare against proportional COP expected from the HSPF ratio.
                // 1% tolerance accounts for floating-point rounding only.
                let expected_cop = cop_prev * (eff_curr / eff_prev);
                if cop_curr < expected_cop * 0.99 {
                    let stage_num = stage + 1;
                    findings.push((sorted[i].hvac_name.clone(), stage_num));
                }
            }
        }
    }
    findings
}

/// Merge a group reload into the effective table without discarding earlier
/// replacements of sibling files. The directory loaders accept one swap, so
/// their other entries are base-tree values rather than the current state.
fn merged_with_replaced_entry<T: Clone>(
    current: &HashMap<String, T>,
    reloaded: &HashMap<String, T>,
    relative: &str,
) -> HashMap<String, T> {
    let key = normalize_equipment_key(
        &Path::new(relative)
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy(),
    );
    let replacement = reloaded
        .get(&key)
        .expect("a successfully parsed override has its file-stem entry");
    let mut merged = current.clone();
    merged.insert(key, replacement.clone());
    merged
}

pub(crate) fn normalize_equipment_key(raw: &str) -> String {
    let mut normalized = String::with_capacity(raw.len());
    let mut last_was_sep = false;

    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            normalized.push(ch.to_ascii_lowercase());
            last_was_sep = false;
        } else if !last_was_sep {
            normalized.push('_');
            last_was_sep = true;
        }
    }

    let trimmed = normalized.trim_matches('_');
    if trimmed.is_empty() {
        raw.to_ascii_lowercase()
    } else {
        trimmed.to_string()
    }
}

/// Load water heater default parameters from the CSV file at `path`.
///
/// The CSV has columns: Description, Name, Value, Units.
/// Rows whose Value field is empty or unparseable are skipped with a warning.
/// Values declared in non-SI units (e.g. kW) are converted to SI at load time.
/// The file is required: a missing or unopenable file is a
/// [`DefaultsError`] naming the path: the water heater defaults
/// returning `None` would silently run generic tank parameters.
fn load_water_heating_csv(
    base: &Path,
    log: &mut DefaultsInputLog,
    path: &Path,
    swap: Swap<'_>,
) -> Result<WaterHeatingDefaults, DefaultsError> {
    if !is_swapped(path, swap) && !path.exists() {
        return Err(DefaultsError::MissingFile(path.to_path_buf()));
    }
    log_used(base, log, path, swap);
    let content = read_defaults_file(path, swap)?;
    let lines = PhysicalLineIndex::new(content.as_bytes());
    let mut rdr = csv::ReaderBuilder::new()
        .comment(Some(b'#'))
        .from_reader(content.as_bytes());
    let mut rows = Vec::new();
    for result in rdr.records() {
        let record = match result {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(
                    path = %path.display(),
                    physical_line = csv_physical_line(e.position(), &lines, Some(b'#')),
                    error = %csv_error_cause(e.kind()),
                    "skipping malformed row in water heating defaults CSV"
                );
                continue;
            }
        };
        let description = record.get(0).unwrap_or("").to_string();
        let name = record.get(1).unwrap_or("").to_string();
        let value_str = record.get(2).unwrap_or("");
        let units = record.get(3).unwrap_or("").to_string();

        if name.is_empty() || value_str.trim().is_empty() {
            continue;
        }

        match value_str.trim().parse::<f64>() {
            Ok(v) if v.is_finite() => {
                let si_value = convert_water_heating_value_to_si(v, &units);
                #[cfg(feature = "observe")]
                {
                    tracing::info!(
                        target: "hares_input::defaults::water_heating",
                        name = %name,
                        raw_value = v,
                        units = %units,
                        si_value,
                        "water heating default parameter loaded"
                    );
                }
                rows.push(WaterHeatingDefaultRow {
                    description,
                    name,
                    value: si_value,
                    units,
                });
            }
            Ok(_) => {
                tracing::warn!(
                    name = %name,
                    value = %value_str.trim(),
                    "non-finite value in water heating defaults CSV"
                );
            }
            Err(e) => {
                tracing::warn!(
                    name = %name,
                    value = %value_str.trim(),
                    error = %e,
                    "unparseable value in water heating defaults CSV"
                );
            }
        }
    }
    Ok(WaterHeatingDefaults { rows })
}

/// Load EV vehicle-to-type mapping from `defaults/ev/vehicle_mapping.csv`.
///
/// The CSV must have columns: `profile_column`, `vehicle_type`, `profile_file`,
/// `capacity_kwh`, `charger_power_kw`, `efficiency`.
///
/// Any defect is a load error naming the path, the row number and the field:
/// a missing or unopenable file, a malformed CSV row, an empty required
/// field, a non-positive or unparseable `capacity_kwh` or `charger_power_kw`,
/// an `efficiency` outside `(0.0, 1.0]` or unparseable. Fewer than 50
/// entries (one per Vehicle 1-50 in EV Profiles.csv) is the same error
/// class.
fn load_vehicle_mapping_csv(
    base: &Path,
    log: &mut DefaultsInputLog,
    path: &Path,
    swap: Swap<'_>,
) -> Result<VehicleMapping, HaresError> {
    if !is_swapped(path, swap) && !path.exists() {
        return Err(HaresError::Io(format!(
            "EV vehicle mapping CSV not found at '{}'; \
             vehicle-to-type mapping unavailable",
            path.display()
        )));
    }
    log_used(base, log, path, swap);
    let content = read_defaults_file(path, swap).map_err(|err| {
        HaresError::Io(format!(
            "failed to open EV vehicle mapping CSV '{}': {err}",
            path.display()
        ))
    })?;
    let lines = PhysicalLineIndex::new(content.as_bytes());
    let mut rdr = csv::ReaderBuilder::new()
        .comment(Some(b'#'))
        .from_reader(content.as_bytes());
    let mut entries: Vec<VehicleMappingEntry> = Vec::new();
    for result in rdr.records() {
        let record = result.map_err(|err| {
            HaresError::Io(format!(
                "EV vehicle mapping CSV '{}': {} is malformed: {}",
                path.display(),
                csv_row_label(err.position(), &lines, Some(b'#')),
                csv_error_cause(err.kind()),
            ))
        })?;
        let row = csv_row_label(record.position(), &lines, Some(b'#'));
        let profile_column = record.get(0).unwrap_or("").trim().to_string();
        let vehicle_type = record.get(1).unwrap_or("").trim().to_string();
        let profile_file = record.get(2).unwrap_or("").trim().to_string();
        let capacity_str = record.get(3).unwrap_or("");
        let charger_str = record.get(4).unwrap_or("");
        let efficiency_str = record.get(5).unwrap_or("");

        if profile_column.is_empty() || vehicle_type.is_empty() || profile_file.is_empty() {
            let mut missing: Vec<&str> = Vec::new();
            if profile_column.is_empty() {
                missing.push("'profile_column'");
            }
            if vehicle_type.is_empty() {
                missing.push("'vehicle_type'");
            }
            if profile_file.is_empty() {
                missing.push("'profile_file'");
            }
            return Err(HaresError::Io(format!(
                "EV vehicle mapping CSV '{}': {row} has an empty required \
                 field: {}",
                path.display(),
                missing.join(", ")
            )));
        }

        // The CSV keeps its own unit columns (kWh, kW); the loader
        // converts once, with uom, into the entry's SI fields.
        let capacity_j = uom::si::f64::Energy::new::<uom::si::energy::kilowatt_hour>(
            vehicle_mapping_numeric_field(
                path,
                &row,
                "capacity_kwh",
                capacity_str,
                "a positive finite number",
                |v| v > 0.0,
            )?,
        )
        .get::<uom::si::energy::joule>();

        let charger_power_w =
            uom::si::f64::Power::new::<uom::si::power::kilowatt>(vehicle_mapping_numeric_field(
                path,
                &row,
                "charger_power_kw",
                charger_str,
                "a positive finite number",
                |v| v > 0.0,
            )?)
            .get::<uom::si::power::watt>();

        let efficiency = vehicle_mapping_numeric_field(
            path,
            &row,
            "efficiency",
            efficiency_str,
            "a finite number in (0.0, 1.0]",
            |v| v > 0.0 && v <= 1.0,
        )?;

        entries.push(VehicleMappingEntry {
            profile_column,
            vehicle_type,
            profile_file,
            capacity_j,
            charger_power_w,
            efficiency,
        });
    }

    if entries.len() < 50 {
        // EV Profiles.csv has exactly 50 vehicle columns (Vehicle 1-50).
        // Fewer than 50 mapping entries means some columns have no type
        // association and would silently produce None at query time.
        let expected = 50;
        let actual = entries.len();
        return Err(HaresError::Io(format!(
            "EV vehicle mapping CSV '{}' has only {actual} of {expected} \
             expected entries (one per Vehicle 1-50 in EV Profiles.csv): \
             every vehicle column must have a type association in \
             vehicle_mapping.csv",
            path.display()
        )));
    }

    Ok(VehicleMapping { entries })
}

/// Parse one required numeric field of a vehicle-mapping row, or fail the
/// load naming the path, the row number and the field.
fn vehicle_mapping_numeric_field(
    path: &Path,
    row: &str,
    field: &str,
    raw: &str,
    requirement: &str,
    is_valid: fn(f64) -> bool,
) -> Result<f64, HaresError> {
    let trimmed = raw.trim();
    match trimmed.parse::<f64>() {
        Ok(value) if value.is_finite() && is_valid(value) => Ok(value),
        Ok(_) => Err(HaresError::Io(format!(
            "EV vehicle mapping CSV '{}': {row} field '{field}': value \
             '{trimmed}' must be {requirement}",
            path.display()
        ))),
        Err(err) => Err(HaresError::Io(format!(
            "EV vehicle mapping CSV '{}': {row} field '{field}': unparseable \
             value '{trimmed}' ({err})",
            path.display()
        ))),
    }
}

/// Invariant checks for EV vehicle mapping loaded at startup.
///
/// Validates:
/// - Every expected vehicle column (Vehicle 1 through Vehicle 50) has exactly
///   one mapping entry.
/// - No duplicate `profile_column` values.
/// - Every `vehicle_type` is one of the two known types.
/// - Every `profile_file` is one of the four known archetypes.
/// - `capacity_kwh` values match the vehicle type's known capacity.
/// - `efficiency` is in (0.0, 1.0].
#[cfg(test)]
fn check_ev_mapping_invariants(entries: &[VehicleMappingEntry]) -> Vec<String> {
    use std::collections::HashSet;

    let mut findings = Vec::new();
    let expected_columns: HashSet<String> = (1..=50).map(|i| format!("Vehicle {i}")).collect();
    let actual_columns: HashSet<&str> = entries.iter().map(|e| e.profile_column.as_str()).collect();

    // Check for missing vehicle columns.
    let missing: Vec<String> = expected_columns
        .iter()
        .filter(|c| !actual_columns.contains(c.as_str()))
        .cloned()
        .collect();
    if !missing.is_empty() {
        findings.push(format!(
            "EV vehicle mapping CSV is missing entries for {} vehicle \
             column(s): {missing:?}. Every Vehicle 1-50 in EV Profiles.csv \
             must have a corresponding entry in vehicle_mapping.csv.",
            missing.len()
        ));
    }

    // Check for duplicate profile_column values.
    let mut seen: HashSet<&str> = HashSet::new();
    for entry in entries {
        if !seen.insert(&entry.profile_column) {
            findings.push(format!(
                "duplicate profile_column in EV vehicle mapping CSV: {}",
                entry.profile_column
            ));
        }
    }

    // Check vehicle_type values.
    const KNOWN_TYPES: &[&str] = &["MY2030_BEV_SUV", "MY2030_PHEV_SUV"];
    for entry in entries {
        if !KNOWN_TYPES.contains(&entry.vehicle_type.as_str()) {
            findings.push(format!(
                "unrecognized vehicle_type in EV vehicle mapping CSV: {} ({})",
                entry.vehicle_type, entry.profile_column
            ));
        }
    }

    // Check profile_file values.
    const KNOWN_PROFILES: &[&str] = &["pdf_Veh1", "pdf_Veh2", "pdf_Veh3", "pdf_Veh4"];
    for entry in entries {
        if !KNOWN_PROFILES.contains(&entry.profile_file.as_str()) {
            findings.push(format!(
                "unrecognized profile_file in EV vehicle mapping CSV: {} ({})",
                entry.profile_file, entry.profile_column
            ));
        }
    }

    // Check capacity_kwh matches vehicle_type.
    // BEV_SUV: 117.6 kWh (NREL EVI-Pro/EVERMI mid-size SUV 2030 projection)
    // PHEV_SUV: 14.8 kWh (NREL EVI-Pro/EVERMI mid-size SUV 2030 projection)
    for entry in entries {
        let expected_capacity = match entry.vehicle_type.as_str() {
            "MY2030_BEV_SUV" => 117.6,
            "MY2030_PHEV_SUV" => 14.8,
            _ => continue, // unrecognized types flagged above
        };
        if (entry.capacity_j - expected_capacity * 3.6e6).abs() > 0.01 {
            findings.push(format!(
                "capacity_kwh {} deviates from expected {} for vehicle_type {} ({})",
                entry.capacity_j,
                expected_capacity * 3.6e6,
                entry.vehicle_type,
                entry.profile_column
            ));
        }
    }

    // Check efficiency range.
    for entry in entries {
        if entry.efficiency <= 0.0 || entry.efficiency > 1.0 {
            findings.push(format!(
                "efficiency must be in (0.0, 1.0], got {} ({})",
                entry.efficiency, entry.profile_column
            ));
        }
    }
    findings
}

/// Invariant checks for water heater defaults.
///
/// Validates:
/// - UA values are within the physically plausible range (0.5–5.0 W/K) for residential tanks
/// - UA values increase monotonically with tank volume (larger tanks have higher heat loss)
/// - UEF values are within valid ranges (0.0–1.0 for electric/gas, 1.0–5.0 for HPWH)
/// - Tank volumes are in standard sizes with correct gallon-to-liter conversions
/// - Every required field has a corresponding entry
/// - Every row has a non-empty Units column
/// - Every unit string is in the known set; unrecognized units produce a warning
#[cfg(test)]
fn check_water_heating_invariants(wh: &WaterHeatingDefaults) -> Vec<String> {
    let mut findings = Vec::new();
    // Unit validation: every row must have a non-empty, recognized unit.
    for row in &wh.rows {
        if row.units.is_empty() {
            findings.push(format!(
                "water heating defaults row '{}' has empty Units column; \
                 use 'dimensionless' for dimensionless parameters",
                row.name
            ));
        } else if !KNOWN_WATER_HEATING_UNITS.contains(&row.units.as_str()) {
            findings.push(format!(
                "unrecognized unit '{}' for water heating defaults row '{}'; \
                 known units: {}",
                row.units,
                row.name,
                KNOWN_WATER_HEATING_UNITS.join(", ")
            ));
        }
    }

    // UA monotonicity: larger tanks must have higher UA (more surface area).
    let sizes: [u8; 5] = [30, 40, 50, 65, 80];
    let mut prev_ua: Option<f64> = None;
    for &gal in &sizes {
        if let Some(ua) = wh.ua_r12_w_per_k(gal) {
            // UA must be within physically plausible range for residential tanks.
            if !(0.5..=5.0).contains(&ua) {
                findings.push(format!(
                    "UA for {gal}-gal tank ({ua:.2} W/K) outside plausible range [0.5, 5.0] W/K"
                ));
            }
            if let Some(prev) = prev_ua
                && ua <= prev
            {
                findings.push(format!(
                    "UA for {gal}-gal tank ({ua:.2} W/K) not greater than \
                     previous size ({prev:.2} W/K); UA must increase monotonically with tank volume"
                ));
            }
            prev_ua = Some(ua);
        }
    }

    // UEF range checks.
    // Gas storage and electric resistance: valid range [0.0, 1.0].
    // HPWH: valid range [1.0, 5.0] (UEF can exceed 1.0 because the heat pump
    // moves more heat than the electrical energy it consumes).
    for (uef_name, min, max) in [
        ("UEF_GasStorage_30gal", 0.0, 1.0),
        ("UEF_GasStorage_40gal", 0.0, 1.0),
        ("UEF_GasStorage_50gal", 0.0, 1.0),
        ("UEF_GasStorage_65gal", 0.0, 1.0),
        ("UEF_GasStorage_80gal", 0.0, 1.0),
        ("UEF_ElecRes_30gal", 0.0, 1.0),
        ("UEF_ElecRes_40gal", 0.0, 1.0),
        ("UEF_ElecRes_50gal", 0.0, 1.0),
        ("UEF_ElecRes_65gal", 0.0, 1.0),
        ("UEF_ElecRes_80gal", 0.0, 1.0),
        ("UEF_HPWH_50gal", 1.0, 5.0),
        ("UEF_HPWH_65gal", 1.0, 5.0),
        ("UEF_HPWH_80gal", 1.0, 5.0),
    ] {
        if let Some(uef) = wh.uef(uef_name)
            && !(min..=max).contains(&uef)
        {
            findings.push(format!(
                "UEF value {uef} for {uef_name} outside valid range [{min}, {max}]"
            ));
        }
    }

    // Tank volume consistency: check gallon → liter → m³ conversions.
    for gal in sizes {
        let key_m3 = format!("Vol_{gal}gal_m3");
        let key_l = format!("Vol_{gal}gal_L");
        if let (Some(m3), Some(l)) = (wh.get(&key_m3), wh.get(&key_l)) {
            let expected_l = m3 * 1000.0;
            let pct_error = ((l - expected_l) / expected_l).abs() * 100.0;
            if pct_error > 1.0 {
                findings.push(format!(
                    "{gal}-gal tank: m³→L conversion error {pct_error:.2}% \
                     (m³={m3:.4} → {expected_l:.1} L, got {l:.1} L)"
                ));
            }
        }
    }

    // Required field coverage: every parameter field that the defaults CSV is
    // expected to supply must have a corresponding entry. Missing entries mean
    // downstream code silently receives None for that field.
    let required: &[&str] = &[
        // Per-size tank volumes and heights
        "Vol_30gal_m3",
        "Vol_30gal_L",
        "Vol_40gal_m3",
        "Vol_40gal_L",
        "Vol_50gal_m3",
        "Vol_50gal_L",
        "Vol_65gal_m3",
        "Vol_65gal_L",
        "Vol_80gal_m3",
        "Vol_80gal_L",
        "H_30gal",
        "H_40gal",
        "H_50gal",
        "H_65gal",
        "H_80gal",
        // Per-size UA values (R-12 and R-10)
        "UA_30gal_R12",
        "UA_40gal_R12",
        "UA_50gal_R12",
        "UA_65gal_R12",
        "UA_80gal_R12",
        "UA_30gal_R10",
        "UA_40gal_R10",
        "UA_50gal_R10",
        "UA_65gal_R10",
        "UA_80gal_R10",
        // UEF values by fuel type and tank size
        "UEF_GasStorage_30gal",
        "UEF_GasStorage_40gal",
        "UEF_GasStorage_50gal",
        "UEF_GasStorage_65gal",
        "UEF_GasStorage_80gal",
        "UEF_ElecRes_30gal",
        "UEF_ElecRes_40gal",
        "UEF_ElecRes_50gal",
        "UEF_ElecRes_65gal",
        "UEF_ElecRes_80gal",
        "UEF_HPWH_50gal",
        "UEF_HPWH_65gal",
        "UEF_HPWH_80gal",
        "UEF_TanklessGas",
        // Legacy EF values
        "EF_GasStorage_50gal",
        "EF_ElecRes_50gal",
        // Heating capacities by fuel type and tank size
        "HC_GasStorage_30gal",
        "HC_GasStorage_40gal",
        "HC_GasStorage_50gal",
        "HC_GasStorage_65gal",
        "HC_GasStorage_80gal",
        "HC_ElecRes",
        "HC_TanklessGas",
        // Conversion efficiency
        "ConvEff_GasStorage",
        // Insulation R-values
        "R_val_R10",
        "R_val_R12",
        "R_val_R16",
        // Common temperature parameters
        "T_set",
        "T_db",
        "T_max",
        "T_init",
        // Draw profiles
        "Draw_Low",
        "Draw_Medium",
        "Draw_High",
        "Draw_Flow",
        // Tank nodes and element powers
        "N_tank",
        "P_hw1",
        "P_hw2",
    ];
    for &name in required {
        if wh.get(name).is_none() {
            findings.push(format!(
                "required water heating defaults CSV field '{name}' is missing"
            ));
        }
    }
    findings
}

/// Check equipment defaults directories for CSV files whose parameter names
/// belong to a different equipment type — for example, a battery configuration
/// file placed in the generator directory.
///
/// Unrecognised CSV files are not consumed by the loader (which only reads
/// `.toml` from equipment directories via [`load_toml_dir`]), but they create
/// confusion and can mislead users. Returns one finding per misplaced
/// parameter detected.
///
/// The check inspects CSV files in the generator directory and flags any file
/// whose "Name" column contains battery-specific parameter names.
#[cfg(test)]
fn check_csv_header_invariants(defaults_dir: &Path) -> Vec<String> {
    // Battery-specific parameters that should never appear in non-battery
    // equipment parameter files. Derived from the battery defaults the
    // loader reads (the defaults/battery/*.toml tree via load_toml_dir).
    const BATTERY_ONLY_PARAMS: &[&str] = &[
        "capacity_kwh",
        "soc_init",
        "soc_max",
        "soc_min",
        "efficiency_charge",
        "efficiency_discharge",
        "efficiency_inverter",
        "discharge_pct",
        "initial_voltage",
        "v_cell",
        "ah_cell",
        "r_cell",
        "charge_start_hour",
        "discharge_start_hour",
        "charge_power",
        "discharge_power",
        "charge_from_solar",
        "import_limit",
        "export_limit",
        "thermal_r",
        "thermal_c",
    ];

    check_dir_for_foreign_csv_params(&defaults_dir.join("generator"), BATTERY_ONLY_PARAMS)
}

/// Scan an equipment defaults directory for CSV files whose "Name" column
/// values include parameter names that belong to a different equipment type.
///
/// Returns human-readable strings describing each violation found.
/// Callers convert these to warnings, errors, or test assertions.
#[cfg(test)]
fn check_dir_for_foreign_csv_params(dir: &Path, foreign_params: &[&str]) -> Vec<String> {
    let mut findings = Vec::new();
    if !dir.exists() {
        return findings;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return findings;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("csv"))
        {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        let mut reader = csv::Reader::from_reader(content.as_bytes());
        let headers = match reader.headers() {
            Ok(h) => h.clone(),
            Err(_) => continue,
        };

        // Find the index of the "Name" column (case-insensitive).
        // OCHRE-format CSV files use the "Name" column for parameter names.
        // For wide-format CSVs where headers are the parameter names, check
        // the headers directly.
        let name_idx = headers.iter().position(|h| h.eq_ignore_ascii_case("Name"));

        let mut foreign_names: Vec<String> = Vec::new();

        if let Some(name_idx) = name_idx {
            for result in reader.records() {
                let Ok(record) = result else {
                    continue;
                };
                if let Some(name) = record.get(name_idx) {
                    let name_lower = name.trim().to_ascii_lowercase();
                    if foreign_params.contains(&name_lower.as_str()) {
                        let clean = name.trim().to_string();
                        if !foreign_names.contains(&clean) {
                            foreign_names.push(clean);
                        }
                    }
                }
            }
        } else {
            // No "Name" column — check header columns directly against
            // foreign parameter names.
            for h in headers.iter() {
                let h_lower = h.trim().to_ascii_lowercase();
                if foreign_params.contains(&h_lower.as_str()) {
                    let clean = h.trim().to_string();
                    if !foreign_names.contains(&clean) {
                        foreign_names.push(clean);
                    }
                }
            }
        }

        if !foreign_names.is_empty() {
            findings.push(format!(
                "file '{}' contains battery-specific parameters {foreign_names:?} — \
                 this file does not belong in {}",
                path.file_name().unwrap_or_default().to_string_lossy(),
                dir.display()
            ));
        }
    }
    findings
}

/// Load the generator efficiency curve from
/// `defaults/generator/efficiency_curve.toml`.
///
/// The file is shipped with the defaults tree, so a missing, malformed or
/// invalid curve is a typed error naming the file, not a silent fallback to
/// a hardcoded curve.
fn load_generator_curve(
    base: &Path,
    log: &mut DefaultsInputLog,
    path: &Path,
    swap: Swap<'_>,
) -> Result<GeneratorEfficiencyCurve, DefaultsError> {
    if !is_swapped(path, swap) && !path.exists() {
        return Err(DefaultsError::MissingFile(path.to_path_buf()));
    }
    log_used(base, log, path, swap);
    let content = read_defaults_file(path, swap)?;
    let curve: GeneratorEfficiencyCurve =
        toml::from_str(&content).map_err(|e| DefaultsError::MalformedToml {
            path: path.to_path_buf(),
            reason: e.to_string(),
        })?;
    // Validate the points at load time.
    if curve.points.len() < 2 {
        return Err(DefaultsError::MalformedToml {
            path: path.to_path_buf(),
            reason: "generator efficiency curve has fewer than 2 points".into(),
        });
    }
    for point in &curve.points {
        if !point.capacity_ratio.is_finite()
            || !(0.0..=1.0).contains(&point.capacity_ratio)
            || !point.efficiency_ratio.is_finite()
            || point.efficiency_ratio < 0.0
        {
            return Err(DefaultsError::MalformedToml {
                path: path.to_path_buf(),
                reason: format!(
                    "invalid generator efficiency curve point \
                     (capacity_ratio={}, efficiency_ratio={})",
                    point.capacity_ratio, point.efficiency_ratio
                ),
            });
        }
    }
    for window in curve.points.windows(2) {
        if window[1].capacity_ratio <= window[0].capacity_ratio {
            return Err(DefaultsError::MalformedToml {
                path: path.to_path_buf(),
                reason: "generator efficiency curve points not strictly increasing".into(),
            });
        }
    }
    Ok(curve)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn create_subdirs(root: &Path, names: &[&str]) {
        for name in names {
            std::fs::create_dir_all(root.join(name)).unwrap();
        }
        // The generator efficiency curve is mandatory at load (a missing
        // file is a typed error, there is no hardcoded fallback), so every
        // fixture loading a full store ships a minimal valid one.
        if names.contains(&"generator") {
            write_minimal_generator_curve(&root.join("generator"));
        }
    }

    fn write_minimal_generator_curve(gen_dir: &Path) {
        std::fs::write(
            gen_dir.join("efficiency_curve.toml"),
            "[[points]]\ncapacity_ratio = 0.0\nefficiency_ratio = 0.0\n\
             [[points]]\ncapacity_ratio = 1.0\nefficiency_ratio = 1.0\n",
        )
        .unwrap();
    }

    /// The required sub-table files a loadable minimal tree carries: the
    /// multispeed CSV and the water-heating CSV with their header rows
    /// only, the envelope LUT's three CSVs the same. A test that needs a
    /// row writes its own over these.
    fn write_minimal_multispeed_csv(dir: &Path) {
        std::fs::write(
            dir.join("HVAC Multispeed Parameters.csv"),
            "HVAC Name,HVAC Efficiency,Number of Speeds,Capacity Ratio 1,Air Flow Ratio 1,COP 1,SHR 1\n",
        )
        .unwrap();
    }

    fn write_minimal_water_heating_csv(dir: &Path) {
        let wh_dir = dir.join("water_heating");
        std::fs::create_dir_all(&wh_dir).unwrap();
        std::fs::write(
            wh_dir.join("default_paramters.csv"),
            "Description,Name,Value,Units\n",
        )
        .unwrap();
    }

    fn write_minimal_envelope_csvs(dir: &Path) {
        let env_dir = dir.join("envelope");
        std::fs::create_dir_all(&env_dir).unwrap();
        std::fs::write(
            env_dir.join("Envelope Boundary Types.csv"),
            "Boundary Name,Boundary Type,Finish Type,Construction Type,Insulation Details,Assembly R Value\n",
        )
        .unwrap();
        std::fs::write(
            env_dir.join("Envelope Materials.csv"),
            "Boundary Name,Boundary Type,Resistance (m^2-K/W),Capacitance (kJ/m^2-K)\n",
        )
        .unwrap();
        std::fs::write(
            env_dir.join("Envelope Boundaries.csv"),
            "Boundary Name,Exterior Zone Label,Interior Zone Label\n",
        )
        .unwrap();
    }

    /// The required files one loadable minimal tree carries: the zip
    /// parameters, the generator curve, the multispeed CSV, the
    /// water-heating CSV and the envelope LUT's three CSVs, every
    /// sub-table a header-only file a test needing real rows writes over.
    fn write_minimal_zip(path: &Path) {
        std::fs::write(
            path.join("zip_parameters.toml"),
            r#"
[test_equipment]
zp = 1.0
ip = 0.0
pp = 0.0
zq = 1.0
iq = 0.0
pq = 0.0
pf = 1.0
"#,
        )
        .unwrap();
        // The generator efficiency curve is mandatory at load (a missing
        // file is a typed error, there is no hardcoded fallback), so every
        // fixture loading a full store ships a minimal valid one.
        let gen_dir = path.join("generator");
        std::fs::create_dir_all(&gen_dir).unwrap();
        write_minimal_generator_curve(&gen_dir);
    }

    /// The required sub-table files a loadable minimal tree carries: the
    /// multispeed CSV and the water-heating CSV with their header rows
    /// only, the envelope LUT's three CSVs the same. A test that needs a
    /// row writes its own over these.
    fn write_required_tables(path: &Path) {
        write_minimal_multispeed_csv(path);
        write_minimal_water_heating_csv(path);
        write_minimal_envelope_csvs(path);
    }

    /// The minimal tree that loads: every required file, every sub-table
    /// header-only. The base fixture of every test whose load must
    /// succeed; a test probing one file's absence removes it.
    fn write_loadable_tree(path: &Path) {
        write_minimal_zip(path);
        write_required_tables(path);
    }

    #[test]
    fn loads_zip_parameters_from_real_fixture() {
        let defaults_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("python/hares/defaults");
        let store = DefaultsStore::load(&defaults_dir).expect("load defaults");
        assert!(store.zip_count() > 0, "should load at least one ZIP entry");

        let ac = store
            .zip_params("Air Conditioner")
            .expect("air_conditioner ZIP");
        assert!((ac.pf - 0.96).abs() < 1e-10);
        assert!((ac.zp - 1.60).abs() < 1e-10);
        assert!((ac.pp - 2.09).abs() < 1e-10);

        assert!(
            store.pv_panel_count() >= 2,
            "should load at least two PV panel specs"
        );
        let std440 = store
            .pv_panel_defaults("standard_440")
            .expect("standard_440 PV panel spec");
        assert_eq!(std440.panel_watts, 440);
        assert!((std440.panel_area_m2 - 2.1).abs() < f64::EPSILON);
    }

    /// Drift test: `defaults/zip_parameters.toml` and the in-code class table
    /// `hares_physics::zip::zip_defaults_for_class` are dual representations of
    /// the same data. Every class name must resolve to the same coefficients
    /// through both, and the toml must contain no orphan rows.
    #[test]
    fn zip_parameters_toml_matches_class_table_exactly() {
        use hares_physics::zip::{ZIP_CLASS_NAMES, zip_defaults_for_class};

        let toml_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("python/hares/defaults")
            .join("zip_parameters.toml");
        let mut log = DefaultsInputLog::new();
        let table = load_zip_parameters(&toml_path, &mut log, &toml_path, None)
            .expect("load zip_parameters.toml");

        let mut covered_keys = std::collections::HashSet::new();
        for &name in ZIP_CLASS_NAMES {
            let expected = zip_defaults_for_class(name)
                .unwrap_or_else(|| panic!("class table missing row for {name:?}"));
            let key = normalize_equipment_key(name);
            let actual = table.get(&key).unwrap_or_else(|| {
                panic!("zip_parameters.toml missing row [{key}] for class {name:?}")
            });
            assert_eq!(
                *actual, expected,
                "toml row [{key}] diverged from zip_defaults_for_class({name:?})"
            );
            covered_keys.insert(key);
        }

        for key in table.keys() {
            assert!(
                covered_keys.contains(key),
                "zip_parameters.toml row [{key}] has no matching class in \
                 zip_defaults_for_class — add the class-table row or delete the toml row"
            );
        }
    }

    #[test]
    fn zip_params_returns_none_for_missing_equipment() {
        let store = DefaultsStore::empty();
        assert!(store.zip_params("nonexistent").is_none());
    }

    #[test]
    fn missing_zip_file_returns_typed_error() {
        let dir = tempfile::tempdir().unwrap();
        let err = DefaultsStore::load(dir.path()).unwrap_err();
        assert!(
            matches!(err, DefaultsError::MissingFile(_)),
            "expected MissingFile, got: {err:?}"
        );
    }

    #[test]
    fn malformed_toml_returns_error() {
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("zip_parameters.toml");
        std::fs::write(&zip_path, "this is { not valid toml").unwrap();
        let result = DefaultsStore::load(dir.path());
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            matches!(err, DefaultsError::MalformedToml { .. }),
            "expected MalformedToml, got: {err:?}"
        );
    }

    #[test]
    fn loads_hvac_curve_set_from_toml() {
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());

        let hvac_dir = dir.path().join("hvac_cooling");
        std::fs::create_dir_all(&hvac_dir).unwrap();
        let mut f = std::fs::File::create(hvac_dir.join("air_conditioner.toml")).unwrap();
        write!(
            f,
            r#"
[[variant]]
name = "Single_1"
cap_t = [1.5509, -0.07505, 0.0031, 0.0024, -0.00005, -0.00043]
cap_ff = [0.718605468, 0.41009989, -0.128705457]
eir_t = [-0.30428, 0.11805, -0.00342, -0.00626, 0.0007, -0.00047]
eir_ff = [1.32299905, -0.477711207, 0.154712157]
eir_plr = [0.93, 0.07, 0.0]
twb_bounds = [13.88, 23.88]
tdb_bounds = [18.33, 51.66]
"#
        )
        .unwrap();

        create_subdirs(
            dir.path(),
            &[
                "hvac_heating",
                "battery",
                "envelope",
                "ev",
                "generator",
                "loads",
                "pv",
                "water_heating",
            ],
        );

        let store = DefaultsStore::load(dir.path()).expect("load defaults");
        let curves = store
            .hvac_cooling_coefficients("Air Conditioner")
            .expect("air_conditioner curves");
        assert_eq!(curves.variants.len(), 1);
        assert_eq!(curves.variants[0].name, "Single_1");

        let cap = &curves.variants[0].cap_t;
        assert!((cap.coeffs[0] - 1.5509).abs() < 1e-10);
        assert!((cap.x1_bounds.0 - 13.88).abs() < 1e-10);
    }

    #[test]
    fn loads_equipment_defaults_from_toml_subdir() {
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());

        let battery_dir = dir.path().join("battery");
        std::fs::create_dir_all(&battery_dir).unwrap();
        std::fs::write(
            battery_dir.join("default_parameters.toml"),
            r#"
capacity_kwh = 13.5
max_power_kw = 5.0
round_trip_efficiency = 0.9
"#,
        )
        .unwrap();

        create_subdirs(
            dir.path(),
            &[
                "hvac_cooling",
                "hvac_heating",
                "envelope",
                "ev",
                "generator",
                "loads",
                "pv",
                "water_heating",
            ],
        );

        let store = DefaultsStore::load(dir.path()).expect("load defaults");
        let batt = store
            .equipment_defaults(DefaultsCategory::Battery, "Default Parameters")
            .expect("battery defaults");
        let cap = batt.params.get("capacity_kwh").expect("capacity_kwh");
        assert_eq!(cap.as_float(), Some(13.5));
    }

    #[test]
    fn multispeed_lookup_loads_capacity_cop_and_shr_arrays() {
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        std::fs::write(
            dir.path().join("HVAC Multispeed Parameters.csv"),
            "HVAC Name,HVAC Efficiency,Number of Speeds,Capacity Ratio 1,Air Flow Ratio 1,COP 1,Capacity Ratio 2,Air Flow Ratio 2,COP 2,SHR 1,SHR 2\n\
ASHP Cooler,16.0 SEER,2,0.72,0.86,4.33748,1.0,1.0,3.99889,0.71597,0.72878\n",
        )
        .unwrap();

        let store = DefaultsStore::load(dir.path()).expect("load defaults");
        let row = store
            .resolve_hvac_multispeed(MultispeedQuery {
                equipment_name: "ASHP Cooler",
                kind: HvacRatingKind::Seer,
                value: 16.0,
                speeds: 2,
            })
            .expect("multispeed row")
            .row;
        assert_eq!(row.capacity_ratios, vec![0.72, 1.0]);
        assert_eq!(row.cops, vec![4.33748, 3.99889]);
        assert_eq!(row.shrs, vec![0.71597, 0.72878]);
    }

    #[test]
    fn multispeed_available_kinds_are_sorted_and_deduplicated() {
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        std::fs::write(
            dir.path().join("HVAC Multispeed Parameters.csv"),
            "HVAC Name,HVAC Efficiency,Number of Speeds,Capacity Ratio 1,Air Flow Ratio 1,COP 1,Capacity Ratio 2,Air Flow Ratio 2,COP 2,Capacity Ratio 3,Air Flow Ratio 3,COP 3,Capacity Ratio 4,Air Flow Ratio 4,COP 4\n\
ASHP Cooler,16.0 SEER,2,0.72,0.86,4.33748,1.0,1.0,3.99889,,,,,,\n\
ASHP Cooler,17.0 SEER,2,0.72,0.86,4.64342,1.0,1.0,4.29226,,,,,,\n\
ASHP Cooler,16.0 EER,2,0.72,0.86,4.33748,1.0,1.0,3.99889,,,,,,\n\
ASHP Cooler,20.0 SEER,4,0.36,0.42,4.5,0.51,0.60,4.4,0.67,0.80,4.3,1.0,1.0,4.2\n\
ASHP Heater,9.0 HSPF,2,0.72,0.86,4.3,1.0,1.0,4.0,,,,,,\n",
        )
        .unwrap();

        let store = DefaultsStore::load(dir.path()).expect("load defaults");
        assert_eq!(
            store.hvac_multispeed_available_kinds("ASHP Cooler"),
            vec![HvacRatingKind::Eer, HvacRatingKind::Seer],
            "kinds are sorted and deduplicated across the equipment's families"
        );
        assert_eq!(
            store.hvac_multispeed_available_kinds("ASHP Heater"),
            vec![HvacRatingKind::Hspf]
        );
        assert!(
            store
                .hvac_multispeed_available_kinds("Gas Furnace")
                .is_empty(),
            "an equipment with no rows has no kinds"
        );
        assert!(
            store.hvac_multispeed_has_data(),
            "a store with rows has multi-speed data"
        );
        assert!(
            !DefaultsStore::empty().hvac_multispeed_has_data(),
            "the empty store has no multi-speed data"
        );
    }

    #[test]
    fn missing_multispeed_csv_is_a_load_error() {
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        // The multispeed CSV removed: the sub-table the loader reads is
        // required, so the load fails naming the file. There is no relaxed
        // mode: the loader has one behaviour, the strict one.
        std::fs::remove_file(dir.path().join("HVAC Multispeed Parameters.csv")).unwrap();
        let err = DefaultsStore::load(dir.path()).unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("HVAC Multispeed Parameters.csv"),
            "the error must name the missing multispeed file, got: {message}"
        );
    }

    /// The `HARES_STRICT_DEFAULTS` environment variable is gone: the load
    /// is strict with the variable set and unset alike, and the
    /// variable's presence changes nothing.
    #[test]
    fn hares_strict_defaults_env_var_is_ignored() {
        const CHILD: &str = "HARES_STRICT_DEFAULTS_ENV_TEST_CHILD";
        const CHILD_DIR: &str = "HARES_STRICT_DEFAULTS_ENV_TEST_DIR";
        const CHILD_OUT: &str = "HARES_STRICT_DEFAULTS_ENV_TEST_OUT";

        if std::env::var_os(CHILD).is_some() {
            let dir = PathBuf::from(
                std::env::var_os(CHILD_DIR).expect("the parent supplies the fixture path"),
            );
            let out = PathBuf::from(
                std::env::var_os(CHILD_OUT).expect("the parent supplies the output path"),
            );
            let error = DefaultsStore::load(&dir).unwrap_err();
            std::fs::write(&out, error.to_string()).expect("write child error message");
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let out_dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        std::fs::remove_file(dir.path().join("HVAC Multispeed Parameters.csv")).unwrap();

        // Command sets each child's environment without mutating this
        // process's, so the test is sound under nextest and cargo test alike.
        // Recording the error to a file compares the loader's exact output
        // rather than libtest's stdout (which includes wall-clock elapsed time).
        let run = |label: &str, value: Option<&str>| {
            let out_path = out_dir.path().join(label);
            let mut command = std::process::Command::new(
                std::env::current_exe().expect("this test binary's path"),
            );
            command
                .args([
                    "--exact",
                    "defaults::tests::hares_strict_defaults_env_var_is_ignored",
                ])
                .env(CHILD, "1")
                .env(CHILD_DIR, dir.path())
                .env(CHILD_OUT, &out_path);
            if let Some(value) = value {
                command.env("HARES_STRICT_DEFAULTS", value);
            } else {
                command.env_remove("HARES_STRICT_DEFAULTS");
            }
            let output = command.output().expect("spawn the defaults-policy child");
            assert!(
                output.status.success(),
                "the child test must pass: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let message = std::fs::read_to_string(&out_path).unwrap_or_else(|e| {
                panic!(
                    "the child must run the real assertion, not a zero-test filter ({e}): {}",
                    String::from_utf8_lossy(&output.stdout)
                )
            });
            assert!(
                message.contains("HVAC Multispeed Parameters.csv"),
                "the error must name the missing multispeed file, got: {message}"
            );
            message
        };
        let strict = run("strict.txt", Some("1"));
        let relaxed = run("relaxed.txt", None);
        assert_eq!(
            strict, relaxed,
            "the environment variable must not change the load's behaviour"
        );
    }

    #[test]
    fn multispeed_csv_header_only_produces_empty_result() {
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        // Header row only — no data rows, so all rows are skipped.
        std::fs::write(
            dir.path().join("HVAC Multispeed Parameters.csv"),
            "HVAC Name,HVAC Efficiency,Number of Speeds,Capacity Ratio 1,Air Flow Ratio 1,COP 1,SHR 1\n",
        )
        .unwrap();
        let store = DefaultsStore::load(dir.path()).expect("load defaults");
        assert!(
            store.hvac_multispeed.is_empty(),
            "multispeed vec should be empty when CSV has only headers"
        );
        assert_eq!(
            store.resolve_hvac_multispeed(MultispeedQuery {
                equipment_name: "ASHP Cooler",
                kind: HvacRatingKind::Seer,
                value: 16.0,
                speeds: 2,
            }),
            Err(MultispeedResolveError::NoFamily {
                available_kinds: Vec::new(),
                available_speeds: Vec::new(),
            }),
            "the empty table has no family to resolve"
        );
    }

    /// A structurally malformed multispeed row names its physical 1-based
    /// line on CRLF input, while a validation failure keeps the loader's
    /// logical data-row numbering (the first data row is `row 1` whatever
    /// its physical line).
    #[test]
    fn multispeed_csv_reports_physical_parser_rows_and_logical_validation_rows() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();

        // Physical parser error: header line 1, valid row line 2, blank
        // line 3, structurally malformed row line 4.
        let malformed_path = base.join("malformed_multispeed.csv");
        std::fs::write(
            &malformed_path,
            concat!(
                "HVAC Name,HVAC Efficiency,Number of Speeds,Capacity Ratio 1,Air Flow Ratio 1,COP 1\r\n",
                "ASHP Cooler,16.0 SEER,1,0.72,0.86,4.33748\r\n",
                "\r\n",
                "Bad Row,16.0 SEER\r\n",
            ),
        )
        .unwrap();
        let err =
            load_hvac_multispeed_csv(base, &mut DefaultsInputLog::new(), &malformed_path, None)
                .expect_err("a structurally malformed row must fail the load");
        let reason = match err {
            DefaultsError::MalformedToml { reason, .. } => reason,
            other => panic!("expected MalformedToml, got: {other:?}"),
        };
        assert!(
            reason.contains("row 4"),
            "the malformed row is physical line 4, got: {reason}"
        );
        assert!(
            reason.contains("expected 6 columns, found 2"),
            "the structured cause must be preserved, got: {reason}"
        );

        // Validation error: the first data row sits on physical line 3
        // behind a blank line, yet keeps its logical `row 1` label.
        let validation_path = base.join("validation_multispeed.csv");
        std::fs::write(
            &validation_path,
            concat!(
                "HVAC Name,HVAC Efficiency,Number of Speeds,Capacity Ratio 1,Air Flow Ratio 1,COP 1\r\n",
                "\r\n",
                "ASHP Cooler,16.0 SEER,not_a_number,0.72,0.86,4.33748\r\n",
            ),
        )
        .unwrap();
        let err =
            load_hvac_multispeed_csv(base, &mut DefaultsInputLog::new(), &validation_path, None)
                .expect_err("an invalid Number of Speeds must fail the load");
        let reason = match err {
            DefaultsError::InvalidMultispeedRow { reason, .. } => reason,
            other => panic!("expected InvalidMultispeedRow, got: {other:?}"),
        };
        assert!(
            reason.contains("row 1 (ASHP Cooler)"),
            "validation rows stay logical (data row 1, physical line 3), got: {reason}"
        );
    }

    #[test]
    fn hvac_csv_missing_temperature_bounds_uses_tightened_fallbacks_and_reads_plf_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let csv_path = dir.path().join("mshp.csv");
        std::fs::write(
            &csv_path,
            "Name,Variable_1\n\
a_eir_t,0.1\n\
b_eir_t,0.0\n\
c_eir_t,0.0\n\
d_eir_t,0.0\n\
e_eir_t,0.0\n\
f_eir_t,0.0\n\
a_eir_ff,1.0\n\
b_eir_ff,0.0\n\
c_eir_ff,0.0\n\
a_eir_plr,1.0\n\
b_eir_plr,0.0\n\
c_eir_plr,0.0\n\
a_cap_t,1.0\n\
b_cap_t,0.0\n\
c_cap_t,0.0\n\
d_cap_t,0.0\n\
e_cap_t,0.0\n\
f_cap_t,0.0\n\
a_cap_ff,1.0\n\
b_cap_ff,0.0\n\
c_cap_ff,0.0\n\
min_plf,0.48\n\
max_plf,1.0\n",
        )
        .unwrap();

        let set = load_hvac_csv_file(&csv_path, &mut DefaultsInputLog::new(), &csv_path, None)
            .expect("csv should parse");
        let v = &set.variants[0];
        assert_eq!(v.cap_t.x1_bounds, FALLBACK_TWB_BOUNDS);
        assert_eq!(v.cap_t.x2_bounds, FALLBACK_TDB_BOUNDS);
        assert_eq!(v.plf_bounds, Some((0.48, 1.0)));
        assert_eq!(v.ff_bounds, None);
        assert!(
            !v.temperature_bounds_declared,
            "absent temperature-bound rows are not a declaration"
        );
    }

    /// Write a minimal single-variant HVAC CSV with the given temperature
    /// bound rows. All coefficient rows are identity curves (output 1.0).
    fn write_minimal_hvac_csv(path: &Path, twb: (f64, f64), tdb: (f64, f64)) {
        let (twb_min, twb_max) = twb;
        let (tdb_min, tdb_max) = tdb;
        std::fs::write(
            path,
            format!(
                "Name,Single_1\n\
a_eir_t,1.0\n\
b_eir_t,0.0\n\
c_eir_t,0.0\n\
d_eir_t,0.0\n\
e_eir_t,0.0\n\
f_eir_t,0.0\n\
a_eir_ff,1.0\n\
b_eir_ff,0.0\n\
c_eir_ff,0.0\n\
a_eir_plr,1.0\n\
b_eir_plr,0.0\n\
c_eir_plr,0.0\n\
a_cap_t,1.0\n\
b_cap_t,0.0\n\
c_cap_t,0.0\n\
d_cap_t,0.0\n\
e_cap_t,0.0\n\
f_cap_t,0.0\n\
a_cap_ff,1.0\n\
b_cap_ff,0.0\n\
c_cap_ff,0.0\n\
min_Twb,{twb_min}\n\
max_Twb,{twb_max}\n\
min_Tdb,{tdb_min}\n\
max_Tdb,{tdb_max}\n",
            ),
        )
        .unwrap();
    }

    #[test]
    fn heating_bounds_sentinel_detected_and_replaced_with_celsius_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let csv_path = dir.path().join("ashp_heater.csv");
        write_minimal_hvac_csv(&csv_path, (-100.0, 100.0), (-100.0, 100.0));

        let set = load_hvac_csv_file(&csv_path, &mut DefaultsInputLog::new(), &csv_path, None)
            .expect("csv should parse");
        let v = &set.variants[0];

        assert_eq!(
            v.cap_t.x1_bounds, FALLBACK_TWB_BOUNDS,
            "sentinel Twb bounds should be replaced with Celsius fallback"
        );
        assert_eq!(
            v.cap_t.x2_bounds, FALLBACK_TDB_BOUNDS,
            "sentinel Tdb bounds should be replaced with Celsius fallback"
        );
        assert_eq!(v.eir_t.x1_bounds, FALLBACK_TWB_BOUNDS);
        assert_eq!(v.eir_t.x2_bounds, FALLBACK_TDB_BOUNDS);
        assert!(
            !v.temperature_bounds_declared,
            "a Fahrenheit sentinel is not a genuine declaration"
        );
    }

    #[test]
    fn cooling_bounds_not_flagged_as_sentinel() {
        let dir = tempfile::tempdir().unwrap();
        let csv_path = dir.path().join("ashp_cooler.csv");
        write_minimal_hvac_csv(&csv_path, (13.88, 23.88), (18.33, 51.66));

        let set = load_hvac_csv_file(&csv_path, &mut DefaultsInputLog::new(), &csv_path, None)
            .expect("csv should parse");
        let v = &set.variants[0];

        assert_eq!(
            v.cap_t.x1_bounds,
            (13.88, 23.88),
            "physically correct Celsius Twb bounds must be preserved"
        );
        assert_eq!(
            v.cap_t.x2_bounds,
            (18.33, 51.66),
            "physically correct Celsius Tdb bounds must be preserved"
        );
        assert_eq!(v.eir_t.x1_bounds, (13.88, 23.88));
        assert_eq!(v.eir_t.x2_bounds, (18.33, 51.66));
        assert!(
            v.temperature_bounds_declared,
            "genuine Celsius temperature bounds are a declaration"
        );
    }

    #[test]
    fn non_sentinel_negative_bounds_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let csv_path = dir.path().join("cold_climate_heater.csv");
        write_minimal_hvac_csv(&csv_path, (-20.0, 30.0), (-20.0, 50.0));

        let set = load_hvac_csv_file(&csv_path, &mut DefaultsInputLog::new(), &csv_path, None)
            .expect("csv should parse");
        let v = &set.variants[0];

        assert_eq!(
            v.cap_t.x1_bounds,
            (-20.0, 30.0),
            "genuinely intended negative Celsius bounds must not be replaced"
        );
        assert_eq!(
            v.cap_t.x2_bounds,
            (-20.0, 50.0),
            "genuinely intended negative Celsius bounds must not be replaced"
        );
        assert_eq!(v.eir_t.x1_bounds, (-20.0, 30.0));
        assert_eq!(v.eir_t.x2_bounds, (-20.0, 50.0));
        assert!(
            v.temperature_bounds_declared,
            "genuine negative Celsius bounds are a declaration"
        );
    }

    // ── Silent zero-fallback regression tests (T-0395) ──────────────────

    /// Write a complete single-variant HVAC CSV with all critical rows and
    /// explicit temperature bounds. Coefficient values are distinct non-zero
    /// values so that a zero-fallback is immediately detectable.
    fn write_complete_hvac_csv(path: &Path) {
        std::fs::write(
            path,
            "Name,Single_1\n\
             a_eir_t,-0.30428\n\
             b_eir_t,0.11805\n\
             c_eir_t,-0.00342\n\
             d_eir_t,-0.00626\n\
             e_eir_t,0.0007\n\
             f_eir_t,-0.00047\n\
             a_eir_ff,1.32299905\n\
             b_eir_ff,-0.477711207\n\
             c_eir_ff,0.154712157\n\
             a_eir_plr,0.93\n\
             b_eir_plr,0.07\n\
             c_eir_plr,0.0\n\
             a_cap_t,1.5509\n\
             b_cap_t,-0.07505\n\
             c_cap_t,0.0031\n\
             d_cap_t,0.0024\n\
             e_cap_t,-0.00005\n\
             f_cap_t,-0.00043\n\
             a_cap_ff,0.718605468\n\
             b_cap_ff,0.41009989\n\
             c_cap_ff,-0.128705457\n\
             min_Twb,13.88\n\
             max_Twb,23.88\n\
             min_Tdb,18.33\n\
             max_Tdb,51.66\n",
        )
        .unwrap();
    }

    #[test]
    fn missing_critical_row_fails_load() {
        let dir = tempfile::tempdir().unwrap();
        let csv_path = dir.path().join("bad.csv");
        write_complete_hvac_csv(&csv_path);

        // Remove the `a_eir_t` line to simulate a typo (e.g. `a_eirr_t`).
        let content = std::fs::read_to_string(&csv_path).unwrap();
        let modified = content
            .lines()
            .filter(|line| !line.starts_with("a_eir_t,"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&csv_path, modified).unwrap();

        let result = load_hvac_csv_file(&csv_path, &mut DefaultsInputLog::new(), &csv_path, None);
        assert!(
            matches!(
                &result,
                Err(DefaultsError::MissingRow { row_name, .. }) if row_name == "a_eir_t"
            ),
            "missing a_eir_t row must return MissingRow error, got: {result:?}",
        );
    }

    #[test]
    fn critical_row_missing_propagates_through_load_hvac_curves_dir() {
        let dir = tempfile::tempdir().unwrap();
        let hvac_dir = dir.path().join("hvac_cooling");
        std::fs::create_dir(&hvac_dir).unwrap();
        let csv_path = hvac_dir.join("bad.csv");
        write_complete_hvac_csv(&csv_path);

        let content = std::fs::read_to_string(&csv_path).unwrap();
        let modified = content
            .lines()
            .filter(|line| !line.starts_with("a_eir_t,"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&csv_path, modified).unwrap();

        let result = load_hvac_curves_dir(&hvac_dir, &mut DefaultsInputLog::new(), &hvac_dir, None);
        assert!(
            matches!(
                &result,
                Err(DefaultsError::MissingRow { row_name, .. }) if row_name == "a_eir_t"
            ),
            "missing a_eir_t row must propagate as MissingRow error through load_hvac_curves_dir, got: {result:?}",
        );
    }

    /// A structurally malformed HVAC curve row names its physical 1-based
    /// line on CRLF input, counting the blank lines the reader skipped.
    #[test]
    fn hvac_curve_csv_malformed_crlf_row_reports_its_physical_line() {
        let dir = tempfile::tempdir().unwrap();
        let csv_path = dir.path().join("malformed.csv");
        std::fs::write(
            &csv_path,
            concat!(
                "Name,Single_1\r\n",
                "\r\n",
                "\r\n",
                "a_eir_t,1.0\r\n",
                "short\r\n",
            ),
        )
        .unwrap();

        let err = load_hvac_csv_file(&csv_path, &mut DefaultsInputLog::new(), &csv_path, None)
            .expect_err("a structurally malformed row must fail the load");
        let reason = match err {
            DefaultsError::MalformedToml { reason, .. } => reason,
            other => panic!("expected MalformedToml, got: {other:?}"),
        };
        assert!(
            reason.contains("row 5"),
            "the malformed row is physical line 5, got: {reason}"
        );
        assert!(
            reason.contains("expected 2 columns, found 1"),
            "the structured cause must be preserved, got: {reason}"
        );
    }

    #[test]
    fn missing_noncritical_row_loads_with_fallbacks() {
        let dir = tempfile::tempdir().unwrap();
        let csv_path = dir.path().join("no_bounds.csv");
        write_complete_hvac_csv(&csv_path);

        // Strip the four temperature-bound rows (non-critical).
        let content = std::fs::read_to_string(&csv_path).unwrap();
        let modified = content
            .lines()
            .filter(|line| {
                !line.starts_with("min_Twb,")
                    && !line.starts_with("max_Twb,")
                    && !line.starts_with("min_Tdb,")
                    && !line.starts_with("max_Tdb,")
            })
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&csv_path, modified).unwrap();

        let set = load_hvac_csv_file(&csv_path, &mut DefaultsInputLog::new(), &csv_path, None)
            .expect("non-critical rows missing must still load");
        let v = &set.variants[0];

        // Fallback bounds must be applied when temperature rows are absent.
        assert_eq!(v.cap_t.x1_bounds, FALLBACK_TWB_BOUNDS);
        assert_eq!(v.cap_t.x2_bounds, FALLBACK_TDB_BOUNDS);
        assert_eq!(v.eir_t.x1_bounds, FALLBACK_TWB_BOUNDS);
        assert_eq!(v.eir_t.x2_bounds, FALLBACK_TDB_BOUNDS);
    }

    #[test]
    fn unparseable_value_produces_zero_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let csv_path = dir.path().join("bad_value.csv");
        write_complete_hvac_csv(&csv_path);

        // Replace the `a_eir_t` value with an unparseable string.
        let content = std::fs::read_to_string(&csv_path).unwrap();
        let modified = content.replace("a_eir_t,-0.30428", "a_eir_t,abc");
        std::fs::write(&csv_path, modified).unwrap();

        let set = load_hvac_csv_file(&csv_path, &mut DefaultsInputLog::new(), &csv_path, None)
            .expect("unparseable value must not fail the load");
        let v = &set.variants[0];

        // The unparseable cell must fall back to 0.0 while the rest of the
        // row's coefficients are parsed correctly.
        assert!(
            (v.eir_t.coeffs[0] - 0.0).abs() < f64::EPSILON,
            "unparseable a_eir_t must be 0.0, got {}",
            v.eir_t.coeffs[0],
        );
        assert!(
            (v.eir_t.coeffs[1] - 0.11805).abs() < 1e-10,
            "b_eir_t must still be parsed correctly, got {}",
            v.eir_t.coeffs[1],
        );
    }

    #[test]
    fn well_formed_csv_produces_correct_coefficients() {
        let dir = tempfile::tempdir().unwrap();
        let csv_path = dir.path().join("good.csv");
        write_complete_hvac_csv(&csv_path);

        let set = load_hvac_csv_file(&csv_path, &mut DefaultsInputLog::new(), &csv_path, None)
            .expect("well-formed CSV must load");
        let v = &set.variants[0];

        // Every coefficient must match the CSV exactly — if any zero-fallback
        // had occurred, the coefficient would be 0.0 instead.
        assert!((v.eir_t.coeffs[0] - (-0.30428)).abs() < 1e-10);
        assert!((v.eir_t.coeffs[1] - 0.11805).abs() < 1e-10);
        assert!((v.eir_t.coeffs[2] - (-0.00342)).abs() < 1e-10);
        assert!((v.eir_t.coeffs[3] - (-0.00626)).abs() < 1e-10);
        assert!((v.eir_t.coeffs[4] - 0.0007).abs() < 1e-10);
        assert!((v.eir_t.coeffs[5] - (-0.00047)).abs() < 1e-10);

        assert!((v.cap_t.coeffs[0] - 1.5509).abs() < 1e-10);
        assert!((v.cap_t.coeffs[1] - (-0.07505)).abs() < 1e-10);
        assert!((v.cap_t.coeffs[2] - 0.0031).abs() < 1e-10);

        assert!((v.cap_ff[0] - 0.718605468).abs() < 1e-10);
        assert!((v.eir_ff[0] - 1.32299905).abs() < 1e-10);
        assert!((v.eir_plr[0] - 0.93).abs() < 1e-10);

        // Temperature bounds must be preserved exactly.
        assert_eq!(v.cap_t.x1_bounds, (13.88, 23.88));
        assert_eq!(v.cap_t.x2_bounds, (18.33, 51.66));
    }

    #[test]
    fn all_shipped_hvac_csvs_load_successfully() {
        let defaults_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("python/hares/defaults");

        let csv_dirs = [
            defaults_dir.join("hvac_cooling"),
            defaults_dir.join("hvac_heating"),
        ];

        for dir in &csv_dirs {
            let entries = std::fs::read_dir(dir)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", dir.display()));
            for entry in entries {
                let path = entry.unwrap().path();
                if path.extension().is_none_or(|ext| ext != "csv") {
                    continue;
                }

                let set = load_hvac_csv_file(&path, &mut DefaultsInputLog::new(), &path, None)
                    .unwrap_or_else(|e| {
                        panic!(
                            "shipped HVAC CSV {} must load successfully: {e}",
                            path.display()
                        )
                    });

                // Each variant must have non-zero leading coefficients for
                // both the EIR and capacity biquadratic curves. A zero value
                // here would indicate a parse failure or missing row that
                // silently fell back to 0.0.
                for v in &set.variants {
                    assert!(
                        v.eir_t.coeffs[0] != 0.0,
                        "{}: variant {} has a_eir_t = 0 (zero-fallback suspected)",
                        path.display(),
                        v.name,
                    );
                    assert!(
                        v.cap_t.coeffs[0] != 0.0,
                        "{}: variant {} has a_cap_t = 0 (zero-fallback suspected)",
                        path.display(),
                        v.name,
                    );
                }
            }
        }
    }

    /// Helper: the shipped defaults tree at the repository root.
    fn shipped_defaults_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("python/hares/defaults")
    }

    /// COP at every speed must increase with the efficiency rating across
    /// the shipped multispeed CSV (the runtime check moved here: the data
    /// is static, shipped with the repository).
    ///
    /// The shipped inverter-driven mini-split part-load curves and the
    /// fixed-speed AC's top SEER bin are measured curves, not rating-scaled,
    /// so they legitimately deviate from proportional scaling (the reason
    /// the runtime check only warned. The deviating (family, speed) set is
    /// pinned: a data edit that introduces a deviation outside it fails
    /// here. OCHRE's `ASHP Heater` 11.0 HSPF row ("Manual") joins the
    /// mini-split families in the deviation set: the reference's data is
    /// the reference's data (D-020).
    #[test]
    fn hspf_cop_monotone_in_shipped_csv() {
        let defaults_dir = shipped_defaults_dir();
        let rows = load_hvac_multispeed_csv(
            &defaults_dir,
            &mut DefaultsInputLog::new(),
            &defaults_dir.join("HVAC Multispeed Parameters.csv"),
            None,
        )
        .expect("shipped multispeed CSV loads");
        let findings = check_hspf_cop_monotonicity(&rows);

        let mut by_family: std::collections::BTreeMap<String, std::collections::BTreeSet<usize>> =
            std::collections::BTreeMap::new();
        for (name, stage) in findings {
            by_family.entry(name).or_default().insert(stage);
        }
        let expected: std::collections::BTreeMap<String, std::collections::BTreeSet<usize>> = [
            ("ASHP Heater", [1, 2, 3, 4].into_iter().collect()),
            ("MSHP Heater", [1, 2, 3, 4].into_iter().collect()),
            ("MSHP Cooler", [1, 2, 3, 4].into_iter().collect()),
            ("Air Conditioner", [1].into_iter().collect()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        assert_eq!(
            by_family, expected,
            "shipped multispeed CSV COP deviations changed: edit the pin \
             only when the new curve is a measured part-load curve, not a \
             data-entry error"
        );
    }

    /// The shipped EV vehicle mapping must map every Vehicle column with
    /// known types, profiles, capacities and efficiencies.
    #[test]
    fn shipped_ev_mapping_complete_and_consistent() {
        let defaults_dir = shipped_defaults_dir();
        let mapping = load_vehicle_mapping_csv(
            &defaults_dir,
            &mut DefaultsInputLog::new(),
            &defaults_dir.join("ev/vehicle_mapping.csv"),
            None,
        )
        .expect("shipped vehicle mapping loads");
        let findings = check_ev_mapping_invariants(&mapping.entries);
        assert!(
            findings.is_empty(),
            "shipped EV vehicle mapping violates its invariants: {findings:?}"
        );
    }

    /// The shipped `defaults/ev/vehicle_mapping.csv` loads with exactly 50
    /// entries, one per Vehicle 1-50.
    #[test]
    fn vehicle_mapping_loads_the_shipped_csv() {
        let defaults_dir = shipped_defaults_dir();
        let mapping = load_vehicle_mapping_csv(
            &defaults_dir,
            &mut DefaultsInputLog::new(),
            &defaults_dir.join("ev/vehicle_mapping.csv"),
            None,
        )
        .expect("the shipped vehicle mapping loads");
        assert_eq!(mapping.count(), 50);
    }

    /// The shipped water-heating defaults CSV must satisfy every unit, UA,
    /// UEF, volume-conversion and field-coverage invariant.
    #[test]
    fn shipped_water_heating_defaults_satisfy_invariants() {
        let defaults_dir = shipped_defaults_dir();
        let wh = load_water_heating_csv(
            &defaults_dir,
            &mut DefaultsInputLog::new(),
            &defaults_dir
                .join("water_heating")
                .join("default_paramters.csv"),
            None,
        )
        .expect("shipped water-heating defaults load");
        let findings = check_water_heating_invariants(&wh);
        assert!(
            findings.is_empty(),
            "shipped water-heating defaults violate their invariants: {findings:?}"
        );
    }

    /// No shipped generator CSV may carry battery-only parameter names.
    #[test]
    fn shipped_generator_dir_has_no_foreign_csv_params() {
        let defaults_dir = shipped_defaults_dir();
        let findings = check_csv_header_invariants(&defaults_dir);
        assert!(
            findings.is_empty(),
            "shipped defaults tree has misplaced battery parameters: {findings:?}"
        );
    }

    /// Every shipped entry of `defaults/battery/` is a TOML file. The
    /// battery defaults load from this directory's `.toml` entries only
    /// ([`load_toml_dir`]); a non-TOML file shipped beside them is an
    /// unread parallel source a future reader could mistake for
    /// configuration. The `.gitkeep` placeholder keeps the otherwise
    /// empty directory in git and carries no data.
    #[test]
    fn battery_defaults_directory_holds_only_toml() {
        let battery_dir = shipped_defaults_dir().join("battery");
        let offenders: Vec<String> = std::fs::read_dir(&battery_dir)
            .expect("the shipped battery defaults directory exists")
            .filter_map(|entry| {
                let entry = entry.expect("a readable battery defaults entry");
                let name = entry.file_name().to_string_lossy().into_owned();
                if name == ".gitkeep" {
                    return None;
                }
                let is_toml = entry.path().extension().is_some_and(|ext| ext == "toml");
                (!is_toml).then_some(name)
            })
            .collect();
        assert!(
            offenders.is_empty(),
            "defaults/battery/ holds non-TOML entries {offenders:?}: the \
             battery defaults loader reads only .toml from this directory, \
             so the file is an unread parallel source; delete it or move its \
             data into the TOML tree"
        );
    }

    /// No shipped cooling row's top-speed COP may fall below half the
    /// SEER/EER-derived expectation (EnergyPlus StandardRatings.hh:71:
    /// COP = SEER / 3.412141633). A far-below value signals a data entry
    /// error; the runtime check moved here over the shipped CSV.
    #[test]
    fn top_speed_cop_not_far_below_seer_derivation() {
        const BTU_PER_HR_PER_W: f64 = 3.412141633;
        let defaults_dir = shipped_defaults_dir();
        let rows = load_hvac_multispeed_csv(
            &defaults_dir,
            &mut DefaultsInputLog::new(),
            &defaults_dir.join("HVAC Multispeed Parameters.csv"),
            None,
        )
        .expect("shipped multispeed CSV loads");
        let mut violations = Vec::new();
        for row in &rows {
            let kind = row.efficiency_kind;
            if !matches!(kind, HvacRatingKind::Seer | HvacRatingKind::Eer) {
                continue;
            }
            let Some(&last_cop) = row.cops.last() else {
                continue;
            };
            let expected_cop = row.efficiency_value / BTU_PER_HR_PER_W;
            if last_cop < expected_cop * 0.5 {
                violations.push(format!(
                    "{} ({} {}: top-speed COP {last_cop:.3}, expected >= {:.3})",
                    row.hvac_name,
                    kind.as_str(),
                    row.efficiency_value,
                    expected_cop * 0.5
                ));
            }
        }
        assert!(
            violations.is_empty(),
            "shipped multispeed CSV has top-speed COPs far below the \
             SEER/EER derivation: {violations:?}"
        );
    }

    #[test]
    fn can_load_one_entry_in_each_equipment_subdir() {
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());

        create_subdirs(
            dir.path(),
            &[
                "hvac_cooling",
                "hvac_heating",
                "battery",
                "envelope",
                "ev",
                "generator",
                "loads",
                "pv",
                "water_heating",
            ],
        );

        for category in [
            "battery",
            "envelope",
            "ev",
            "generator",
            "loads",
            "pv",
            "water_heating",
        ] {
            std::fs::write(
                dir.path().join(category).join("example.toml"),
                "example_value = 1.0\n",
            )
            .unwrap();
        }

        let store = DefaultsStore::load(dir.path()).expect("load defaults");
        assert!(store.category_count(DefaultsCategory::Battery) > 0);
        assert!(store.category_count(DefaultsCategory::Envelope) > 0);
        assert!(store.category_count(DefaultsCategory::Ev) > 0);
        assert!(store.category_count(DefaultsCategory::Generator) > 0);
        assert!(store.category_count(DefaultsCategory::Loads) > 0);
        assert!(store.category_count(DefaultsCategory::Pv) > 0);
        assert!(store.category_count(DefaultsCategory::WaterHeating) > 0);
    }

    #[test]
    fn empty_defaults_dirs_loads_successfully() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("zip_parameters.toml"), "").unwrap();
        create_subdirs(
            dir.path(),
            &[
                "hvac_cooling",
                "hvac_heating",
                "battery",
                "envelope",
                "ev",
                "generator",
                "loads",
                "pv",
                "water_heating",
            ],
        );
        write_complete_ev_mapping(dir.path());
        // The required sub-table files exist (their tables read empty);
        // the TOML directories being empty is fine, the load succeeds.
        write_required_tables(dir.path());

        let store = DefaultsStore::load(dir.path()).expect("load empty defaults");
        assert_eq!(store.zip_count(), 0);
    }

    /// The envelope LUT's own files are required: an envelope directory
    /// without them fails the load instead of warning and degrading every
    /// boundary to the lumped fallback-R path.
    #[test]
    fn envelope_lut_missing_files_are_a_load_error() {
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        create_subdirs(
            dir.path(),
            &[
                "hvac_cooling",
                "hvac_heating",
                "battery",
                "envelope",
                "ev",
                "generator",
                "loads",
                "pv",
                "water_heating",
            ],
        );

        std::fs::remove_file(
            dir.path()
                .join("envelope")
                .join("Envelope Boundary Types.csv"),
        )
        .unwrap();
        let err = DefaultsStore::load(dir.path()).unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("Envelope Boundary Types.csv"),
            "the error must name the missing envelope file, got: {message}"
        );
    }

    #[test]
    fn load_pv_panel_defaults_deserializes_complete_toml() {
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());

        let pv_dir = dir.path().join("pv");
        std::fs::create_dir_all(&pv_dir).unwrap();
        std::fs::write(
            pv_dir.join("standard_440.toml"),
            r#"
name = "Standard 440W"
panel_watts = 440
panel_area_m2 = 2.1
noct_c = 45.0
module_type = "standard"
system_losses_fraction = 0.14
"#,
        )
        .unwrap();

        create_subdirs(
            dir.path(),
            &[
                "hvac_cooling",
                "hvac_heating",
                "battery",
                "envelope",
                "ev",
                "generator",
                "loads",
                "water_heating",
            ],
        );

        let store = DefaultsStore::load(dir.path()).expect("load defaults");
        assert_eq!(store.pv_panel_count(), 1);

        let panel = store
            .pv_panel_defaults("standard_440")
            .expect("standard_440 panel");
        assert_eq!(panel.name, "Standard 440W");
        assert_eq!(panel.panel_watts, 440);
        assert!((panel.panel_area_m2 - 2.1).abs() < 1e-10);
        assert!((panel.noct_c - 45.0).abs() < 1e-10);
        assert_eq!(panel.module_type, "standard");
        assert!((panel.system_losses_fraction - 0.14).abs() < 1e-10);
    }

    #[test]
    fn load_pv_panel_defaults_falls_back_when_dir_empty() {
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());

        create_subdirs(
            dir.path(),
            &[
                "hvac_cooling",
                "hvac_heating",
                "battery",
                "envelope",
                "ev",
                "generator",
                "loads",
                "pv",
                "water_heating",
            ],
        );

        let store = DefaultsStore::load(dir.path()).expect("load defaults");
        // No .toml files in pv/, so pv_panel_count should be 0.
        // The caller should fall back to compile-time constants.
        assert_eq!(store.pv_panel_count(), 0);
        assert!(store.pv_panel_defaults("anything").is_none());
    }

    #[test]
    fn ashp_heater_4speed_cops_decline_with_speed() {
        let defaults_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("python/hares/defaults");
        let store = DefaultsStore::load(&defaults_dir).expect("load defaults");

        // Collect all ASHP Heater 4-speed HSPF rows sorted by efficiency.
        let mut ashp_heater_4sp: Vec<&HvacMultispeedParameters> = store
            .hvac_multispeed
            .iter()
            .filter(|r| {
                normalize_equipment_key(&r.hvac_name) == "ashp_heater"
                    && r.number_of_speeds == 4
                    && r.efficiency_kind == HvacRatingKind::Hspf
            })
            .collect();
        ashp_heater_4sp.sort_by(|a, b| {
            a.efficiency_value
                .partial_cmp(&b.efficiency_value)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        assert!(
            ashp_heater_4sp.len() >= 3,
            "expected at least 3 ASHP Heater 4-speed HSPF rows, got {}",
            ashp_heater_4sp.len()
        );

        // Within each row the per-stage COPs decline with speed: OCHRE's
        // rows carry this property (per-stage COPs drop as the stage rises).
        // The cross-tier proportionality a previous state of this test
        // pinned does not hold in the reference's data: its 11.0 HSPF row
        // ("Manual", COPs [4.55, 4.36, 4.17, 3.98]) sits below its 10.47
        // HSPF row, and the reference's data is the reference's data
        // (D-020).
        for row in &ashp_heater_4sp {
            for stage in 1..row.cops.len() {
                let cop_low = row.cops[stage - 1];
                let cop_curr = row.cops[stage];
                assert!(
                    cop_curr < cop_low,
                    "ASHP Heater {} HSPF COP at speed {} not below the previous speed: \
                     {cop_curr:.3} >= {cop_low:.3}",
                    row.efficiency_value,
                    stage + 1
                );
            }
        }
    }

    #[test]
    fn ashp_heater_11hspf_cop_lookup_returns_correct_values() {
        let defaults_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("python/hares/defaults");
        let store = DefaultsStore::load(&defaults_dir).expect("load defaults");

        let row = store
            .resolve_hvac_multispeed(MultispeedQuery {
                equipment_name: "ASHP Heater",
                kind: HvacRatingKind::Hspf,
                value: 11.0,
                speeds: 4,
            })
            .expect("11.0 HSPF ASHP Heater 4-speed row should exist")
            .row;

        // OCHRE's row ("Manual"): COPs [4.55, 4.36, 4.17, 3.98]. A previous
        // state of the CSV scaled the 10.47 HSPF BEopt row by 11.0/10.47;
        // the reference's data is the reference's data (D-020).
        let expected_cops = [4.55, 4.36, 4.17, 3.98];
        for (i, (&actual, &expected)) in row.cops.iter().zip(expected_cops.iter()).enumerate() {
            assert!(
                (actual - expected).abs() < 0.02,
                "COP{} expected ~{expected}, got {actual}",
                i + 1
            );
        }
    }

    // ── Water heater defaults CSV tests ──────────────────────────────────

    /// Write a minimal valid water heating defaults CSV.
    fn write_water_heating_csv(dir: &Path) {
        std::fs::write(
            dir.join("default_paramters.csv"),
            r#"# Water heater default parameters
Description,Name,Value,Units
Tank_Volume_50gal_m3,Vol_50gal_m3,0.189,m3
Tank_Volume_50gal_L,Vol_50gal_L,189.3,L
Tank_Volume_80gal_m3,Vol_80gal_m3,0.303,m3
Tank_Volume_80gal_L,Vol_80gal_L,302.8,L
Tank_Height_50gal,H_50gal,1.22,m
UA_50gal_R12,UA_50gal_R12,1.10,W_per_K
UA_80gal_R12,UA_80gal_R12,1.49,W_per_K
UEF_GasStorage_50gal,UEF_GasStorage_50gal,0.64,dimensionless
UEF_ElectricResistance_50gal,UEF_ElecRes_50gal,0.93,dimensionless
UEF_HPWH_50gal,UEF_HPWH_50gal,3.70,dimensionless
HeatingCapacity_GasStorage_50gal,HC_GasStorage_50gal,11170,W
Setpoint,T_set,51.67,degC
Deadband,T_db,5.56,deltaC
Avg_Draw_Medium_L_per_day,Draw_Medium,208.2,L_per_day
Draw_Flow_Rate_kg_s,Draw_Flow,0.1262,kg_per_s
"#,
        )
        .unwrap();
    }

    #[test]
    fn water_heating_csv_parses_successfully() {
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        let wh_dir = dir.path().join("water_heating");
        std::fs::create_dir_all(&wh_dir).unwrap();
        write_water_heating_csv(&wh_dir);
        create_subdirs(
            dir.path(),
            &[
                "hvac_cooling",
                "hvac_heating",
                "battery",
                "envelope",
                "ev",
                "generator",
                "loads",
                "pv",
            ],
        );

        let store = DefaultsStore::load(dir.path()).expect("load defaults");
        assert!(store.has_water_heating_defaults());

        let wh = store.water_heating_defaults().unwrap();
        assert!(wh.row_count() > 10, "should have many parameter rows");
    }

    #[test]
    fn water_heating_csv_lookup_returns_correct_values() {
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        let wh_dir = dir.path().join("water_heating");
        std::fs::create_dir_all(&wh_dir).unwrap();
        write_water_heating_csv(&wh_dir);
        create_subdirs(
            dir.path(),
            &[
                "hvac_cooling",
                "hvac_heating",
                "battery",
                "envelope",
                "ev",
                "generator",
                "loads",
                "pv",
            ],
        );

        let store = DefaultsStore::load(dir.path()).expect("load defaults");
        let wh = store.water_heating_defaults().unwrap();

        // Tank volumes
        assert!(
            (wh.get("Vol_50gal_m3").unwrap() - 0.189).abs() < 1e-6,
            "50-gal volume in m³"
        );
        assert!(
            (wh.get("Vol_50gal_L").unwrap() - 189.3).abs() < 0.1,
            "50-gal volume in L"
        );

        // UA values
        assert!(
            (wh.get("UA_50gal_R12").unwrap() - 1.10).abs() < 1e-6,
            "50-gal UA with R-12"
        );
        assert!(
            (wh.get("UA_80gal_R12").unwrap() - 1.49).abs() < 1e-6,
            "80-gal UA with R-12"
        );

        // UEF values
        assert!(
            (wh.uef("UEF_GasStorage_50gal").unwrap() - 0.64).abs() < 1e-6,
            "gas storage UEF"
        );
        assert!(
            (wh.uef("UEF_ElecRes_50gal").unwrap() - 0.93).abs() < 1e-6,
            "electric resistance UEF"
        );
        assert!(
            (wh.uef("UEF_HPWH_50gal").unwrap() - 3.70).abs() < 1e-6,
            "HPWH UEF"
        );

        // Common parameters
        assert!((wh.get("T_set").unwrap() - 51.67).abs() < 1e-6, "setpoint");
        assert!((wh.get("T_db").unwrap() - 5.56).abs() < 1e-6, "deadband");
    }

    #[test]
    fn ua_increases_monotonically_with_tank_volume() {
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        let wh_dir = dir.path().join("water_heating");
        std::fs::create_dir_all(&wh_dir).unwrap();
        write_water_heating_csv(&wh_dir);
        create_subdirs(
            dir.path(),
            &[
                "hvac_cooling",
                "hvac_heating",
                "battery",
                "envelope",
                "ev",
                "generator",
                "loads",
                "pv",
            ],
        );

        let store = DefaultsStore::load(dir.path()).expect("load defaults");
        let wh = store.water_heating_defaults().unwrap();

        // UA should increase monotonically with tank volume.
        let ua_50 = wh.ua_r12_w_per_k(50).expect("UA_50gal_R12");
        let ua_80 = wh.ua_r12_w_per_k(80).expect("UA_80gal_R12");
        assert!(
            ua_80 > ua_50,
            "80-gal UA ({ua_80}) must exceed 50-gal UA ({ua_50}): larger tanks have more surface area"
        );
    }

    #[test]
    fn uef_values_are_within_valid_ranges() {
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        let wh_dir = dir.path().join("water_heating");
        std::fs::create_dir_all(&wh_dir).unwrap();
        write_water_heating_csv(&wh_dir);
        create_subdirs(
            dir.path(),
            &[
                "hvac_cooling",
                "hvac_heating",
                "battery",
                "envelope",
                "ev",
                "generator",
                "loads",
                "pv",
            ],
        );

        let store = DefaultsStore::load(dir.path()).expect("load defaults");
        let wh = store.water_heating_defaults().unwrap();

        // Gas/electric UEF must be 0.0–1.0 (storage tank efficiency).
        let gas_uef = wh.uef("UEF_GasStorage_50gal").expect("gas UEF");
        assert!(
            (0.0..=1.0).contains(&gas_uef),
            "gas storage UEF {gas_uef} outside [0.0, 1.0]"
        );

        let elec_uef = wh.uef("UEF_ElecRes_50gal").expect("elec UEF");
        assert!(
            (0.0..=1.0).contains(&elec_uef),
            "electric resistance UEF {elec_uef} outside [0.0, 1.0]"
        );

        // HPWH UEF must be 1.0–5.0 (heat pump can exceed 1.0).
        let hpwh_uef = wh.uef("UEF_HPWH_50gal").expect("HPWH UEF");
        assert!(
            (1.0..=5.0).contains(&hpwh_uef),
            "HPWH UEF {hpwh_uef} outside [1.0, 5.0]"
        );
    }

    #[test]
    fn water_heating_csv_regression_does_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        let wh_dir = dir.path().join("water_heating");
        std::fs::create_dir_all(&wh_dir).unwrap();
        write_water_heating_csv(&wh_dir);
        create_subdirs(
            dir.path(),
            &[
                "hvac_cooling",
                "hvac_heating",
                "battery",
                "envelope",
                "ev",
                "generator",
                "loads",
                "pv",
            ],
        );

        // Loading should succeed without panicking.
        let store = DefaultsStore::load(dir.path()).expect("load defaults");
        let wh = store.water_heating_defaults().unwrap();

        // All typed getters should return Some or None, never panic.
        let _ = wh.tank_volume_m3(50);
        let _ = wh.tank_volume_m3(30); // not in fixture, should be None
        let _ = wh.tank_height_m(50);
        let _ = wh.ua_r12_w_per_k(50);
        let _ = wh.ua_r10_w_per_k(50);
        let _ = wh.get("T_set");
        let _ = wh.get("T_db");
        let _ = wh.get("Draw_Medium");
        let _ = wh.get("Draw_Flow");
        let _ = wh.get_or("nonexistent", 42.0);

        // tank_sizes_gal should iterate only over sizes with volume data.
        let sizes: Vec<u8> = wh.tank_sizes_gal().collect();
        assert!(!sizes.is_empty(), "should have at least one tank size");
    }

    #[test]
    fn water_heating_csv_missing_file_is_a_load_error() {
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        create_subdirs(
            dir.path(),
            &[
                "hvac_cooling",
                "hvac_heating",
                "battery",
                "envelope",
                "ev",
                "generator",
                "loads",
                "pv",
                "water_heating",
            ],
        );

        // The water-heating CSV removed: the sub-table the loader reads is
        // required, so the load fails naming the file.
        std::fs::remove_file(
            dir.path()
                .join("water_heating")
                .join("default_paramters.csv"),
        )
        .unwrap();
        let err = DefaultsStore::load(dir.path()).unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("default_paramters.csv"),
            "the error must name the missing water-heating CSV, got: {message}"
        );
    }

    #[test]
    fn water_heating_csv_malformed_rows_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        let wh_dir = dir.path().join("water_heating");
        std::fs::create_dir_all(&wh_dir).unwrap();
        std::fs::write(
            wh_dir.join("default_paramters.csv"),
            r#"Description,Name,Value,Units
Good_Row,GoodKey,42.0,units
Bad_Row,BadKey,not_a_number,units
Empty_Value,EmptyVal,,units
Another_Good,Key2,3.14,m
"#,
        )
        .unwrap();
        create_subdirs(
            dir.path(),
            &[
                "hvac_cooling",
                "hvac_heating",
                "battery",
                "envelope",
                "ev",
                "generator",
                "loads",
                "pv",
            ],
        );

        let store = DefaultsStore::load(dir.path()).expect("load defaults");
        let wh = store.water_heating_defaults().unwrap();

        assert!(
            (wh.get("GoodKey").unwrap() - 42.0).abs() < 1e-6,
            "good row should parse"
        );
        assert!(
            (wh.get("Key2").unwrap() - std::f64::consts::PI).abs() < 1e-2,
            "another good row should parse"
        );
        assert!(
            wh.get("BadKey").is_none(),
            "unparseable row should be absent"
        );
        assert!(
            wh.get("EmptyVal").is_none(),
            "empty-value row should be absent"
        );
    }

    /// A structurally malformed CRLF water-heating row warns with its exact
    /// physical line, keeps the underlying cause, and the loader continues
    /// past it to the valid rows that follow.
    #[test]
    fn water_heating_csv_malformed_crlf_row_warns_with_physical_line_and_continues() {
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        let wh_dir = dir.path().join("water_heating");
        std::fs::create_dir_all(&wh_dir).unwrap();
        // The malformed row immediately follows two `#` comments and a
        // blank line on physical line 6: the warning must resolve the
        // comment-aware physical line, not the reader's lagging logical line.
        std::fs::write(
            wh_dir.join("default_paramters.csv"),
            concat!(
                "Description,Name,Value,Units\r\n",
                "Good_Row,GoodKey,42.0,units\r\n",
                "# comment one\r\n",
                "# comment two\r\n",
                "\r\n",
                "Bad_Row,BadKey\r\n",
                "After_Row,AfterKey,3.14,m\r\n",
            ),
        )
        .unwrap();
        create_subdirs(
            dir.path(),
            &[
                "hvac_cooling",
                "hvac_heating",
                "battery",
                "envelope",
                "ev",
                "generator",
                "loads",
                "pv",
            ],
        );

        let mut loaded = None;
        let logs = crate::hpxml::test_support::captured_warnings(|| {
            loaded = Some(DefaultsStore::load(dir.path()));
        });
        let store = loaded.expect("the load ran").expect("load defaults");
        let wh = store.water_heating_defaults().unwrap();

        assert!(
            (wh.get("GoodKey").unwrap() - 42.0).abs() < 1e-6,
            "the row before the malformed one loads"
        );
        assert!(
            wh.get("AfterKey").is_some(),
            "loading continues past the malformed row"
        );
        assert!(
            logs.contains("physical_line=6"),
            "the warning must carry the malformed row's physical line 6: {logs}"
        );
        assert!(
            logs.contains("expected 4 columns, found 2"),
            "the warning must carry the structured cause: {logs}"
        );
        let warning = logs
            .lines()
            .find(|line| line.contains("skipping malformed row"))
            .expect("the malformed-row warning was captured");
        assert!(
            !warning.contains("record ")
                && !warning.contains("line:")
                && !warning.contains("byte:"),
            "the warning carries no contradictory reader location: {warning}"
        );
    }

    #[test]
    fn kw_unit_converted_to_w_at_load_time() {
        // Regression: if a CSV row declares P_hw1 as 4.5 kW, the loader must
        // convert to 4500 W internally. Without the ×1000 conversion, a parser
        // that silently assumes W would produce a 1000× error in power values.
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        let wh_dir = dir.path().join("water_heating");
        std::fs::create_dir_all(&wh_dir).unwrap();
        std::fs::write(
            wh_dir.join("default_paramters.csv"),
            r#"Description,Name,Value,Units
Element_Power_Lower_Tank,P_hw1,4.5,kW
Element_Power_Upper_Tank,P_hw2,4.5,kW
"#,
        )
        .unwrap();
        create_subdirs(
            dir.path(),
            &[
                "hvac_cooling",
                "hvac_heating",
                "battery",
                "envelope",
                "ev",
                "generator",
                "loads",
                "pv",
            ],
        );

        let store = DefaultsStore::load(dir.path()).expect("load defaults");
        let wh = store.water_heating_defaults().unwrap();

        // 4.5 kW × 1000 = 4500 W.
        assert!(
            (wh.get("P_hw1").unwrap() - 4500.0).abs() < 1e-6,
            "P_hw1 4.5 kW should convert to 4500 W, got {}",
            wh.get("P_hw1").unwrap()
        );
        assert!(
            (wh.get("P_hw2").unwrap() - 4500.0).abs() < 1e-6,
            "P_hw2 4.5 kW should convert to 4500 W, got {}",
            wh.get("P_hw2").unwrap()
        );
    }

    #[test]
    fn empty_units_row_loaded_and_flagged_by_invariant_check() {
        // The CSV parser stores rows with empty units but does not convert
        // or fabricate a unit. Rows with empty units are accepted at load
        // time (they are still parsed, value stored as-is). The invariant
        // checker is responsible for flagging empty-units rows at startup.
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        let wh_dir = dir.path().join("water_heating");
        std::fs::create_dir_all(&wh_dir).unwrap();
        std::fs::write(
            wh_dir.join("default_paramters.csv"),
            r#"Description,Name,Value,Units
Some_Parameter,P_test,42.0,
"#,
        )
        .unwrap();
        create_subdirs(
            dir.path(),
            &[
                "hvac_cooling",
                "hvac_heating",
                "battery",
                "envelope",
                "ev",
                "generator",
                "loads",
                "pv",
            ],
        );

        let store = DefaultsStore::load(dir.path()).expect("load defaults");
        let wh = store.water_heating_defaults().unwrap();

        // The value is still accessible — loading is non-fatal.
        assert!(
            (wh.get("P_test").unwrap() - 42.0).abs() < 1e-6,
            "empty-units row should still be loaded with value 42.0"
        );
    }

    #[test]
    fn all_known_unit_strings_parse_without_error() {
        // Verify that every unit in KNOWN_WATER_HEATING_UNITS is accepted
        // by the unit conversion function and produces a valid result.
        let test_units = &[
            ("degC", 25.0),
            ("deltaC", 5.0),
            ("K", 300.0),
            ("W", 4500.0),
            ("kW", 4.5), // should convert to 4500 W
            ("m3", 0.189),
            ("L", 189.3),
            ("m", 1.2),
            ("W_per_K", 2.0),
            ("m2_K_per_W", 1.76),
            ("L_per_day", 208.2),
            ("kg_per_s", 0.1262),
            ("dimensionless", 0.92),
            ("C", 51.67), // legacy alias for degC
        ];

        for (unit, raw_value) in test_units {
            let result = convert_water_heating_value_to_si(*raw_value, unit);
            if *unit == "kW" {
                assert!(
                    (result - 4500.0).abs() < 1e-6,
                    "4.5 kW should convert to 4500 W, got {result}"
                );
            }
        }

        // Empty string (CSV parser passes empty string for missing column)
        // is accepted as a valid unit — it means "no unit declared."
        // The invariant checker flags it separately.
        let _ = convert_water_heating_value_to_si(1.0, "");

        // Unrecognized unit passes through with a warning (non-fatal).
        // The invariant checker is responsible for flagging it at startup.
        let _ = convert_water_heating_value_to_si(1.0, "furlongs_per_fortnight");
    }

    #[test]
    fn partial_csv_does_not_panic_and_missing_fields_return_none() {
        // Regression: the invariant checker should catch missing required
        // fields without panicking. A CSV with only a few rows exercises the
        // partial-load path.
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        let wh_dir = dir.path().join("water_heating");
        std::fs::create_dir_all(&wh_dir).unwrap();
        std::fs::write(
            wh_dir.join("default_paramters.csv"),
            r#"Description,Name,Value,Units
Tank_Volume_50gal_m3,Vol_50gal_m3,0.189,m3
Setpoint,T_set,60.0,degC
"#,
        )
        .unwrap();
        create_subdirs(
            dir.path(),
            &[
                "hvac_cooling",
                "hvac_heating",
                "battery",
                "envelope",
                "ev",
                "generator",
                "loads",
                "pv",
            ],
        );

        let store = DefaultsStore::load(dir.path()).expect("load defaults");
        let wh = store.water_heating_defaults().unwrap();

        // Present fields are accessible.
        assert!((wh.get("Vol_50gal_m3").unwrap() - 0.189).abs() < 1e-6);
        assert!((wh.get("T_set").unwrap() - 60.0).abs() < 1e-6);

        // Absent fields return None — the loader must not fabricate values.
        assert!(wh.get("T_db").is_none(), "T_db not in CSV → None");
        assert!(wh.get("UA_50gal_R12").is_none(), "UA not in CSV → None");
        assert!(wh.get("Draw_Medium").is_none(), "Draw not in CSV → None");
        assert!(wh.get("N_tank").is_none(), "N_tank not in CSV → None");
    }

    #[test]
    fn real_water_heating_csv_loads_from_fixture() {
        let defaults_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("python/hares/defaults");
        let store = DefaultsStore::load(&defaults_dir).expect("load defaults");

        assert!(
            store.has_water_heating_defaults(),
            "real defaults/water_heating/default_paramters.csv should be present and parseable"
        );

        let wh = store.water_heating_defaults().unwrap();

        // Verify key parameters from the real CSV are loaded.
        assert!(
            wh.row_count() > 30,
            "should have many rows; got {}",
            wh.row_count()
        );

        // Tank volumes for standard sizes.
        for gal in [30u8, 40, 50, 65, 80] {
            let m3 = wh.tank_volume_m3(gal);
            assert!(m3.is_some(), "{gal}-gal tank volume should exist");
            assert!(m3.unwrap() > 0.0, "{gal}-gal volume should be positive");
        }

        // UEF values for gas, electric, HPWH.
        assert!(
            wh.uef("UEF_GasStorage_50gal").is_some(),
            "gas storage UEF for 50gal"
        );
        assert!(
            wh.uef("UEF_ElecRes_50gal").is_some(),
            "electric resistance UEF for 50gal"
        );
        assert!(wh.uef("UEF_HPWH_50gal").is_some(), "HPWH UEF for 50gal");

        // Common parameters.
        assert!(wh.get("T_set").is_some(), "setpoint");
        assert!(wh.get("T_db").is_some(), "deadband");
        assert!(wh.get("T_max").is_some(), "max tank temp");
        assert!(wh.get("N_tank").is_some(), "tank nodes");
        assert!(wh.get("Draw_Medium").is_some(), "medium draw profile");
        assert!(wh.get("Draw_Flow").is_some(), "draw flow rate");

        // UA consistency: monotonic increase with tank size.
        let mut prev_ua = None;
        for gal in [30u8, 40, 50, 65, 80] {
            if let Some(ua) = wh.ua_r12_w_per_k(gal) {
                if let Some(prev) = prev_ua {
                    assert!(
                        ua > prev,
                        "UA must increase monotonically: {gal}-gal UA={ua:.3} ≤ previous UA={prev:.3}"
                    );
                }
                prev_ua = Some(ua);
            }
        }

        // UEF values within valid ranges.
        for (name, min, max) in [
            ("UEF_GasStorage_50gal", 0.0, 1.0_f64),
            ("UEF_ElecRes_50gal", 0.0, 1.0),
            ("UEF_HPWH_50gal", 1.0, 5.0),
        ] {
            if let Some(uef) = wh.uef(name) {
                assert!(
                    (min..=max).contains(&uef),
                    "{name} UEF={uef} outside [{min}, {max}]"
                );
            }
        }
    }

    // ── Draw schedule integration tests ─────────────────────────────────

    fn load_draw_schedule_csv(path: &Path) -> Vec<(String, f64)> {
        let mut rdr = csv::Reader::from_path(path).expect("CSV must be readable");
        let headers = rdr.headers().expect("CSV must have headers").clone();
        let water_col_idx = headers
            .iter()
            .position(|h| h == "Water Heating (L/min)" || h == "hot_water_fixtures")
            .expect("draw schedule CSV must have a water heating column");
        let time_col_idx = headers
            .iter()
            .position(|h| h == "Time")
            .expect("draw schedule CSV must have a Time column");
        let mut rows: Vec<(String, f64)> = Vec::new();
        for result in rdr.records() {
            let record = result.expect("CSV row must parse");
            let time = record.get(time_col_idx).unwrap_or("").to_string();
            let value: f64 = record
                .get(water_col_idx)
                .unwrap_or("0")
                .parse()
                .unwrap_or(0.0);
            rows.push((time, value));
        }
        rows
    }

    fn hour_from_timestamp(ts: &str) -> Option<u32> {
        ts.split_whitespace()
            .nth(1)?
            .split(':')
            .next()?
            .parse()
            .ok()
    }

    fn day_from_timestamp(ts: &str) -> Option<usize> {
        ts.split_whitespace()
            .next()?
            .split('/')
            .nth(1)?
            .parse::<usize>()
            .ok()
            .map(|d| d - 1)
    }

    #[test]
    fn residential_schedule_integrates_to_240_l_per_day() {
        let defaults_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("python/hares/defaults");
        let csv_path = defaults_dir
            .join("water_heating")
            .join("WH Medium Residential Schedule.csv");
        assert!(csv_path.exists(), "residential schedule CSV must exist");
        let rows = load_draw_schedule_csv(&csv_path);
        assert!(!rows.is_empty());
        let mut day_totals: Vec<f64> = Vec::new();
        let mut cur_day: Option<usize> = None;
        let mut cur_sum = 0.0;
        for (ts, lpm) in &rows {
            let d = day_from_timestamp(ts).expect("timestamp must parse");
            if cur_day != Some(d) {
                if cur_day.is_some() {
                    day_totals.push(cur_sum);
                }
                cur_sum = 0.0;
                cur_day = Some(d);
            }
            cur_sum += lpm * 60.0;
        }
        if cur_day.is_some() {
            day_totals.push(cur_sum);
        }
        assert!(!day_totals.is_empty());
        for (i, total) in day_totals.iter().enumerate() {
            assert!(
                (total - 240.0).abs() < 5.0,
                "day {} draw {:.1} L, expected ~240 L",
                i + 1,
                total,
            );
        }
    }

    #[test]
    fn residential_schedule_has_morning_and_evening_peaks() {
        let defaults_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("python/hares/defaults");
        let csv_path = defaults_dir
            .join("water_heating")
            .join("WH Medium Residential Schedule.csv");
        let rows = load_draw_schedule_csv(&csv_path);
        let day_count = day_from_timestamp(&rows.last().unwrap().0).unwrap_or(0) + 1;
        for day_idx in 0..day_count {
            let mut hl = [0.0f64; 24];
            for (ts, lpm) in &rows {
                if day_from_timestamp(ts) != Some(day_idx) {
                    continue;
                }
                if let Some(h) = hour_from_timestamp(ts) {
                    hl[h as usize] += lpm * 60.0;
                }
            }
            let morning_max = hl[6..10].iter().cloned().fold(0.0, f64::max);
            let morning_avg = hl[6..10].iter().sum::<f64>() / 4.0;
            let evening_max = hl[17..22].iter().cloned().fold(0.0, f64::max);
            let other_avg: f64 = (0..24)
                .filter(|h| !(6..10).contains(h) && !(17..22).contains(h))
                .map(|h| hl[h])
                .sum::<f64>()
                / 15.0;
            assert!(
                morning_max > other_avg,
                "day {} morning peak ({:.1} L/h) must exceed non-peak avg ({:.1})",
                day_idx + 1,
                morning_max,
                other_avg,
            );
            let overnight_avg = hl[0..6].iter().sum::<f64>() / 6.0;
            assert!(
                morning_avg > overnight_avg,
                "day {} morning avg ({:.1}) must exceed overnight avg ({:.1})",
                day_idx + 1,
                morning_avg,
                overnight_avg,
            );
            assert!(
                evening_max > 0.0,
                "day {} must have evening draws",
                day_idx + 1
            );
        }
    }

    #[test]
    fn residential_schedule_overnight_draw_below_5_percent() {
        let defaults_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("python/hares/defaults");
        let csv_path = defaults_dir
            .join("water_heating")
            .join("WH Medium Residential Schedule.csv");
        let rows = load_draw_schedule_csv(&csv_path);
        let day_count = day_from_timestamp(&rows.last().unwrap().0).unwrap_or(0) + 1;
        for day_idx in 0..day_count {
            let mut hl = [0.0f64; 24];
            for (ts, lpm) in &rows {
                if day_from_timestamp(ts) != Some(day_idx) {
                    continue;
                }
                if let Some(h) = hour_from_timestamp(ts) {
                    hl[h as usize] += lpm * 60.0;
                }
            }
            let total: f64 = hl.iter().sum();
            let overnight = hl[22..24].iter().sum::<f64>() + hl[0..5].iter().sum::<f64>();
            let pct = 100.0 * overnight / total;
            assert!(
                pct < 5.0,
                "day {} overnight draw (22-5) is {:.1}%, must be <5%",
                day_idx + 1,
                pct,
            );
        }
    }

    #[test]
    fn uef_test_schedule_integrates_to_208_2_l_per_day() {
        let defaults_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("python/hares/defaults");
        let csv_path = defaults_dir
            .join("water_heating")
            .join("WH UEF Test Medium Draw Profile.csv");
        assert!(csv_path.exists(), "UEF test schedule must exist");
        let rows = load_draw_schedule_csv(&csv_path);
        assert!(!rows.is_empty());
        let mut day_totals: Vec<f64> = Vec::new();
        let mut cur_day: Option<usize> = None;
        let mut cur_sum = 0.0;
        for (ts, lpm) in &rows {
            let d = day_from_timestamp(ts).expect("timestamp must parse");
            if cur_day != Some(d) {
                if cur_day.is_some() {
                    day_totals.push(cur_sum);
                }
                cur_sum = 0.0;
                cur_day = Some(d);
            }
            cur_sum += lpm;
        }
        if cur_day.is_some() {
            day_totals.push(cur_sum);
        }
        let expected = 208.2;
        for (i, total) in day_totals.iter().enumerate() {
            assert!(
                (total - expected).abs() < 1.0,
                "UEF test day {} draw {:.1} L, expected {:.1} L",
                i + 1,
                total,
                expected,
            );
        }
    }

    // ── EV vehicle mapping tests ────────────────────────────────────────

    const VEHICLE_MAPPING_HEADER: &str =
        "profile_column,vehicle_type,profile_file,capacity_kwh,charger_power_kw,efficiency";

    /// The 50 vehicle-mapping rows (no header) in vehicle order, with
    /// Vehicle 25's `capacity_kwh` replaced by `vehicle_25_capacity`.
    fn vehicle_mapping_rows(vehicle_25_capacity: &str) -> Vec<String> {
        (1..=50)
            .map(|i| {
                if i == 25 {
                    return format!(
                        "Vehicle 25,MY2030_BEV_SUV,pdf_Veh1,{vehicle_25_capacity},10.26,0.9"
                    );
                }
                let (vtype, cap, chg) = if i >= 36 {
                    ("MY2030_PHEV_SUV", "14.8", "7.2")
                } else {
                    ("MY2030_BEV_SUV", "117.6", "10.26")
                };
                format!(
                    "Vehicle {i},{vtype},pdf_Veh{},{cap},{chg},0.9",
                    ((i - 1) % 4) + 1
                )
            })
            .collect()
    }

    /// Write a minimal 50-entry vehicle mapping CSV.
    fn vehicle_mapping_csv() -> String {
        let mut rows = vec![VEHICLE_MAPPING_HEADER.to_string()];
        rows.extend(vehicle_mapping_rows("117.6"));
        rows.join("\n") + "\n"
    }

    fn write_vehicle_mapping_csv(dir: &Path) {
        std::fs::write(dir.join("vehicle_mapping.csv"), vehicle_mapping_csv()).unwrap();
    }

    /// Fixture helper: a defaults tree whose EV mapping is not the subject
    /// of the test still needs a complete one, because a missing or
    /// malformed vehicle mapping CSV fails the defaults load.
    fn write_complete_ev_mapping(root: &Path) {
        let ev_dir = root.join("ev");
        std::fs::create_dir_all(&ev_dir).unwrap();
        write_vehicle_mapping_csv(&ev_dir);
    }

    #[test]
    fn vehicle_mapping_csv_parses_successfully() {
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        let ev_dir = dir.path().join("ev");
        std::fs::create_dir_all(&ev_dir).unwrap();
        write_vehicle_mapping_csv(&ev_dir);
        create_subdirs(
            dir.path(),
            &[
                "hvac_cooling",
                "hvac_heating",
                "battery",
                "envelope",
                "generator",
                "loads",
                "pv",
                "water_heating",
            ],
        );

        let store = DefaultsStore::load(dir.path()).expect("load defaults");
        assert!(store.has_ev_mapping());

        let mapping = store.ev_mapping().unwrap();
        assert_eq!(mapping.count(), 50);

        // Verify a BEV entry.
        let veh1 = mapping.get("Vehicle 1").expect("Vehicle 1 should exist");
        assert_eq!(veh1.vehicle_type, "MY2030_BEV_SUV");
        assert!((veh1.capacity_j - 117.6 * 3.6e6).abs() < 1e-4);
        assert!((veh1.charger_power_w - 10260.0).abs() < 1e-6);
        assert!((veh1.efficiency - 0.9).abs() < 1e-6);

        // Verify a PHEV entry.
        let veh50 = mapping.get("Vehicle 50").expect("Vehicle 50 should exist");
        assert_eq!(veh50.vehicle_type, "MY2030_PHEV_SUV");
        assert!((veh50.capacity_j - 14.8 * 3.6e6).abs() < 1e-4);
        assert!((veh50.charger_power_w - 7200.0).abs() < 1e-6);
    }

    #[test]
    fn vehicle_mapping_returns_none_for_missing_vehicle() {
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        let ev_dir = dir.path().join("ev");
        std::fs::create_dir_all(&ev_dir).unwrap();
        write_vehicle_mapping_csv(&ev_dir);
        create_subdirs(
            dir.path(),
            &[
                "hvac_cooling",
                "hvac_heating",
                "battery",
                "envelope",
                "generator",
                "loads",
                "pv",
                "water_heating",
            ],
        );

        let store = DefaultsStore::load(dir.path()).expect("load defaults");
        let mapping = store.ev_mapping().unwrap();

        assert!(
            mapping.get("Vehicle 999").is_none(),
            "nonexistent vehicle column should return None"
        );
        assert!(
            mapping.get("").is_none(),
            "empty column name should return None"
        );
    }

    #[test]
    fn vehicle_mapping_missing_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        create_subdirs(
            dir.path(),
            &[
                "hvac_cooling",
                "hvac_heating",
                "battery",
                "envelope",
                "ev",
                "generator",
                "loads",
                "pv",
                "water_heating",
            ],
        );

        // No vehicle_mapping.csv in ev/: the load must fail naming the path.
        let err = DefaultsStore::load(dir.path())
            .expect_err("a missing EV vehicle mapping CSV must fail the load");
        let message = err.to_string();
        assert!(
            message.contains("vehicle_mapping.csv"),
            "the error must name the missing file's path, got: {message}"
        );
    }

    #[test]
    fn vehicle_mapping_with_fewer_than_50_entries_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        let ev_dir = dir.path().join("ev");
        std::fs::create_dir_all(&ev_dir).unwrap();
        std::fs::write(
            ev_dir.join("vehicle_mapping.csv"),
            "profile_column,vehicle_type,profile_file,capacity_kwh,charger_power_kw,efficiency\n\
             Vehicle 1,MY2030_BEV_SUV,pdf_Veh1,117.6,10.26,0.9\n\
             Vehicle 2,MY2030_PHEV_SUV,pdf_Veh2,14.8,7.2,0.9\n",
        )
        .unwrap();
        create_subdirs(
            dir.path(),
            &[
                "hvac_cooling",
                "hvac_heating",
                "battery",
                "envelope",
                "generator",
                "loads",
                "pv",
                "water_heating",
            ],
        );

        let err = DefaultsStore::load(dir.path())
            .expect_err("an incomplete EV vehicle mapping must fail the load");
        let message = err.to_string();
        assert!(
            message.contains("vehicle_mapping.csv"),
            "the error must name the path, got: {message}"
        );
        assert!(
            message.contains("2 of 50"),
            "the error must name the entry shortfall, got: {message}"
        );
    }

    #[test]
    fn vehicle_mapping_numeric_error_reports_the_physical_line_for_lf_and_crlf() {
        for newline in ["\n", "\r\n"] {
            let dir = tempfile::tempdir().unwrap();
            write_loadable_tree(dir.path());
            write_complete_ev_mapping(dir.path());
            let ev_dir = dir.path().join("ev");
            std::fs::create_dir_all(&ev_dir).unwrap();

            // 50 rows for Vehicle 1-50, but Vehicle 25 carries a
            // non-numeric capacity_kwh: the whole load fails naming the
            // path, the field and the physical line (header is line 1,
            // Vehicle 25 is line 26) for both LF and CRLF input.
            let mut rows = vec![VEHICLE_MAPPING_HEADER.to_string()];
            rows.extend(vehicle_mapping_rows("not_a_number"));
            std::fs::write(
                ev_dir.join("vehicle_mapping.csv"),
                rows.join(newline) + newline,
            )
            .unwrap();
            create_subdirs(
                dir.path(),
                &[
                    "hvac_cooling",
                    "hvac_heating",
                    "battery",
                    "envelope",
                    "generator",
                    "loads",
                    "pv",
                    "water_heating",
                ],
            );

            let err = DefaultsStore::load(dir.path())
                .expect_err("a malformed EV vehicle mapping row must fail the load");
            let message = err.to_string();
            assert!(
                message.contains("vehicle_mapping.csv"),
                "newline {newline:?}: the error must name the path, got: {message}"
            );
            assert!(
                message.contains("capacity_kwh"),
                "newline {newline:?}: the error must name the field, got: {message}"
            );
            assert!(
                message.contains("row 26"),
                "newline {newline:?}: the error must name physical row 26, got: {message}"
            );
            assert_eq!(
                message.matches("row ").count(),
                1,
                "newline {newline:?}: one authoritative row label, got: {message}"
            );
        }
    }

    /// Vehicle 2 immediately follows two consecutive comments and a blank
    /// line on physical line 6. This exercises the reader position captured
    /// before it skips that comment run.
    fn vehicle_mapping_rows_after_comments() -> Vec<String> {
        let mut vehicles = vehicle_mapping_rows("117.6").into_iter();
        let mut rows = vec![
            VEHICLE_MAPPING_HEADER.to_string(),
            vehicles.next().expect("Vehicle 1 exists"),
            "# first comment".to_string(),
            "# second comment".to_string(),
            String::new(),
        ];
        rows.extend(vehicles);
        rows
    }

    /// A validation failure on a row behind comment and blank lines names
    /// its physical line, not the reader's lagging logical line.
    #[test]
    fn vehicle_mapping_validation_error_reports_the_physical_line_after_comments() {
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        let ev_dir = dir.path().join("ev");
        std::fs::create_dir_all(&ev_dir).unwrap();

        let mut rows = vehicle_mapping_rows_after_comments();
        rows[5] = "Vehicle 2,,pdf_Veh2,117.6,10.26,0.9".to_string();
        std::fs::write(
            ev_dir.join("vehicle_mapping.csv"),
            rows.join("\r\n") + "\r\n",
        )
        .unwrap();
        create_subdirs(
            dir.path(),
            &[
                "hvac_cooling",
                "hvac_heating",
                "battery",
                "envelope",
                "generator",
                "loads",
                "pv",
                "water_heating",
            ],
        );

        let err = DefaultsStore::load(dir.path())
            .expect_err("an empty required field must fail the load");
        let message = err.to_string();
        assert!(
            message.contains("row 6"),
            "the empty field immediately after the comments is on physical line 6, got: {message}"
        );
        assert!(
            message.contains("vehicle_type"),
            "the error must name the empty field, got: {message}"
        );
        assert_eq!(
            message.matches("row ").count(),
            1,
            "one authoritative row label, got: {message}"
        );
    }

    /// A structurally malformed row behind comment and blank lines names its
    /// physical line in the parser diagnostic, with the structured cause and
    /// no appended lagging logical line.
    #[test]
    fn vehicle_mapping_parser_error_reports_the_physical_line_after_comments() {
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        let ev_dir = dir.path().join("ev");
        std::fs::create_dir_all(&ev_dir).unwrap();

        let mut rows = vehicle_mapping_rows_after_comments();
        rows[5] = "Vehicle 2,MY2030_BEV_SUV,pdf_Veh2".to_string();
        std::fs::write(
            ev_dir.join("vehicle_mapping.csv"),
            rows.join("\r\n") + "\r\n",
        )
        .unwrap();
        create_subdirs(
            dir.path(),
            &[
                "hvac_cooling",
                "hvac_heating",
                "battery",
                "envelope",
                "generator",
                "loads",
                "pv",
                "water_heating",
            ],
        );

        let err = DefaultsStore::load(dir.path())
            .expect_err("a structurally malformed row must fail the load");
        let message = err.to_string();
        assert!(
            message.contains("row 6"),
            "the malformed row immediately after the comments is on physical line 6, got: {message}"
        );
        assert!(
            message.contains("expected 6 columns, found 3"),
            "the structured cause must be preserved, got: {message}"
        );
        assert_eq!(
            message.matches("row ").count(),
            1,
            "one authoritative row label, got: {message}"
        );
        assert!(
            !message.contains("record ")
                && !message.contains("line:")
                && !message.contains("byte:"),
            "no contradictory reader location is appended: {message}"
        );
    }

    #[test]
    fn water_heating_csv_non_finite_values_are_skipped() {
        // `str::parse::<f64>()` accepts "nan"/"inf": without the finiteness
        // arm, a corrupt value would be stored and silently absorbed by
        // every downstream comparison. It must be skipped like any other
        // malformed row.
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        let wh_dir = dir.path().join("water_heating");
        std::fs::create_dir_all(&wh_dir).unwrap();
        std::fs::write(
            wh_dir.join("default_paramters.csv"),
            r#"Description,Name,Value,Units
Good_Row,GoodKey,42.0,units
Nan_Row,NanKey,nan,units
Inf_Row,InfKey,inf,units
"#,
        )
        .unwrap();
        create_subdirs(
            dir.path(),
            &[
                "hvac_cooling",
                "hvac_heating",
                "battery",
                "envelope",
                "ev",
                "generator",
                "loads",
                "pv",
            ],
        );

        let store = DefaultsStore::load(dir.path()).expect("load defaults");
        let wh = store.water_heating_defaults().unwrap();
        assert!(wh.get("GoodKey").is_some(), "finite row must load");
        assert!(wh.get("NanKey").is_none(), "NaN row must be skipped");
        assert!(wh.get("InfKey").is_none(), "infinite row must be skipped");
    }

    #[test]
    fn vehicle_mapping_non_finite_values_are_an_error() {
        // Same finiteness arm on the EV mapping numeric fields: "nan"
        // parses as f64, so a corrupt capacity must fail the load like any
        // other out-of-range value.
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        let ev_dir = dir.path().join("ev");
        std::fs::create_dir_all(&ev_dir).unwrap();

        let mut csv_content = String::from(
            "profile_column,vehicle_type,profile_file,capacity_kwh,charger_power_kw,efficiency\n",
        );
        for i in 1..=50 {
            if i == 25 {
                csv_content.push_str("Vehicle 25,MY2030_BEV_SUV,pdf_Veh1,nan,10.26,0.9\n");
            } else {
                let vtype = if i >= 36 {
                    "MY2030_PHEV_SUV"
                } else {
                    "MY2030_BEV_SUV"
                };
                let cap = if i >= 36 { "14.8" } else { "117.6" };
                let chg = if i >= 36 { "7.2" } else { "10.26" };
                csv_content.push_str(&format!(
                    "Vehicle {i},{vtype},pdf_Veh{},{cap},{chg},0.9\n",
                    ((i - 1) % 4) + 1
                ));
            }
        }
        std::fs::write(ev_dir.join("vehicle_mapping.csv"), csv_content).unwrap();
        create_subdirs(
            dir.path(),
            &[
                "hvac_cooling",
                "hvac_heating",
                "battery",
                "envelope",
                "generator",
                "loads",
                "pv",
                "water_heating",
            ],
        );

        let err = DefaultsStore::load(dir.path())
            .expect_err("a non-finite EV vehicle mapping value must fail the load");
        let message = err.to_string();
        assert!(
            message.contains("vehicle_mapping.csv"),
            "the error must name the path, got: {message}"
        );
        assert!(
            message.contains("capacity_kwh"),
            "the error must name the field, got: {message}"
        );
    }

    #[test]
    fn real_vehicle_mapping_csv_loads_from_fixture() {
        let defaults_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("python/hares/defaults");
        let store = DefaultsStore::load(&defaults_dir).expect("load defaults");

        assert!(
            store.has_ev_mapping(),
            "real defaults/ev/vehicle_mapping.csv should be present and parseable"
        );

        let mapping = store.ev_mapping().unwrap();
        assert_eq!(
            mapping.count(),
            50,
            "should have 50 entries, one per Vehicle 1–50"
        );

        // Verify all 50 expected vehicle columns are present.
        for i in 1..=50 {
            let col_name = format!("Vehicle {i}");
            let entry = mapping.get(&col_name);
            assert!(
                entry.is_some(),
                "Vehicle {i} should have a mapping entry, but was not found"
            );
            let e = entry.unwrap();
            assert!(
                !e.vehicle_type.is_empty(),
                "Vehicle {i} vehicle_type must not be empty"
            );
            assert!(
                !e.profile_file.is_empty(),
                "Vehicle {i} profile_file must not be empty"
            );
            assert!(
                e.capacity_j > 0.0,
                "Vehicle {i} capacity_kwh must be positive"
            );
            assert!(
                e.charger_power_w > 0.0,
                "Vehicle {i} charger_power_kw must be positive"
            );
            assert!(
                e.efficiency > 0.0 && e.efficiency <= 1.0,
                "Vehicle {i} efficiency must be in (0.0, 1.0]"
            );
        }

        // Verify vehicle type distribution.
        let bev_count = mapping
            .iter()
            .filter(|e| e.vehicle_type == "MY2030_BEV_SUV")
            .count();
        let phev_count = mapping
            .iter()
            .filter(|e| e.vehicle_type == "MY2030_PHEV_SUV")
            .count();
        assert_eq!(bev_count + phev_count, 50);
        assert!(bev_count > 0, "should have at least one BEV");
        assert!(phev_count > 0, "should have at least one PHEV");

        // Verify parameter consistency within each vehicle type.
        for entry in mapping.iter() {
            if entry.vehicle_type == "MY2030_BEV_SUV" {
                assert!(
                    (entry.capacity_j - 117.6 * 3.6e6).abs() < 0.01,
                    "All BEV entries must have capacity 117.6 kWh, got {}",
                    entry.capacity_j
                );
                assert!(
                    (entry.charger_power_w - 10260.0).abs() < 0.01,
                    "All BEV entries must have charger_power_kw 10.26, got {}",
                    entry.charger_power_w
                );
            } else if entry.vehicle_type == "MY2030_PHEV_SUV" {
                assert!(
                    (entry.capacity_j - 14.8 * 3.6e6).abs() < 0.01,
                    "All PHEV entries must have capacity 14.8 kWh, got {}",
                    entry.capacity_j
                );
                assert!(
                    (entry.charger_power_w - 7200.0).abs() < 0.01,
                    "All PHEV entries must have charger_power_kw 7.2, got {}",
                    entry.charger_power_w
                );
            }
        }
    }

    #[test]
    fn load_generator_efficiency_curve_from_toml_populates_six_points() {
        let dir = tempfile::tempdir().unwrap();
        create_subdirs(
            dir.path(),
            &[
                "generator",
                "hvac_cooling",
                "hvac_heating",
                "battery",
                "envelope",
                "ev",
                "loads",
                "pv",
                "water_heating",
            ],
        );
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());

        // Write the 6-point efficiency curve TOML.
        let toml_content = r#"
[[points]]
capacity_ratio = 0.0
efficiency_ratio = 0.0

[[points]]
capacity_ratio = 0.1
efficiency_ratio = 0.47

[[points]]
capacity_ratio = 0.167
efficiency_ratio = 0.62

[[points]]
capacity_ratio = 0.333
efficiency_ratio = 0.78

[[points]]
capacity_ratio = 0.666
efficiency_ratio = 0.94

[[points]]
capacity_ratio = 1.0
efficiency_ratio = 1.0
"#;
        std::fs::write(
            dir.path().join("generator").join("efficiency_curve.toml"),
            toml_content,
        )
        .unwrap();

        let store = DefaultsStore::load(dir.path()).expect("load defaults");

        let points = store
            .generator_efficiency_curve_points()
            .expect("generator curve should be loaded");
        assert_eq!(points.len(), 6, "should have 6 curve points");
        assert!((points[0].capacity_ratio - 0.0).abs() < 1e-12);
        assert!((points[0].efficiency_ratio - 0.0).abs() < 1e-12);
        assert!((points[1].capacity_ratio - 0.1).abs() < 1e-12);
        assert!((points[1].efficiency_ratio - 0.47).abs() < 1e-12);
        assert!((points[5].capacity_ratio - 1.0).abs() < 1e-12);
        assert!((points[5].efficiency_ratio - 1.0).abs() < 1e-12);
    }

    #[test]
    fn missing_generator_efficiency_curve_is_a_typed_error() {
        let dir = tempfile::tempdir().unwrap();
        create_subdirs(
            dir.path(),
            &[
                "generator",
                "hvac_cooling",
                "hvac_heating",
                "battery",
                "envelope",
                "ev",
                "loads",
                "pv",
                "water_heating",
            ],
        );
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        // No efficiency_curve.toml in generator/ — simulate missing file.
        std::fs::remove_file(dir.path().join("generator").join("efficiency_curve.toml"))
            .expect("remove the curve file create_subdirs wrote");

        let err = DefaultsStore::load(dir.path()).expect_err("missing curve must fail the load");
        assert!(
            matches!(err, DefaultsError::MissingFile(ref path) if path.file_name().is_some_and(|f| f == "efficiency_curve.toml")),
            "the error must be MissingFile naming efficiency_curve.toml, got: {err}"
        );
    }

    #[test]
    fn malformed_generator_efficiency_curve_is_a_typed_error() {
        let dir = tempfile::tempdir().unwrap();
        create_subdirs(
            dir.path(),
            &[
                "generator",
                "hvac_cooling",
                "hvac_heating",
                "battery",
                "envelope",
                "ev",
                "loads",
                "pv",
                "water_heating",
            ],
        );
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());

        // Write a malformed TOML (reversed capacity_ratio order — not strictly increasing).
        let toml_content = r#"
[[points]]
capacity_ratio = 1.0
efficiency_ratio = 1.0

[[points]]
capacity_ratio = 0.0
efficiency_ratio = 0.0
"#;
        std::fs::write(
            dir.path().join("generator").join("efficiency_curve.toml"),
            toml_content,
        )
        .unwrap();

        let err = DefaultsStore::load(dir.path()).expect_err("malformed curve must fail the load");
        assert!(
            err.to_string().contains("not strictly increasing"),
            "the error must name the invalid curve, got: {err}"
        );
    }

    // -----------------------------------------------------------------------
    // CSV header invariant tests
    // -----------------------------------------------------------------------

    #[test]
    fn generator_dir_loads_cleanly_without_battery_csv() {
        // Verify that the defaults loader does not attempt to parse
        // battery-specific fields for a generator equipment type when
        // the generator directory is clean.
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        create_subdirs(
            dir.path(),
            &[
                "generator",
                "hvac_cooling",
                "hvac_heating",
                "battery",
                "envelope",
                "ev",
                "loads",
                "pv",
                "water_heating",
            ],
        );

        let store =
            DefaultsStore::load(dir.path()).expect("load defaults from clean generator dir");

        // Generator defaults are keyed under ["default-parameters"] by
        // load_toml_dir via normalize_equipment_key (which converts
        // "Default Parameters" to "default-parameters"). With no TOML files
        // in the generator directory, there should be no entries.
        let defaults = store.equipment_defaults(DefaultsCategory::Generator, "default-parameters");
        assert!(
            defaults.is_none(),
            "generator defaults should be empty when no TOML files present"
        );
    }

    #[test]
    fn generator_dir_ignores_battery_csv_with_name_column() {
        // OCHRE-format CSV (Description,Name,Value,Units header) with battery
        // parameter names placed in the generator directory. The loader must
        // succeed gracefully (CSV is ignored by load_toml_dir), and the
        // invariant check must detect the misplaced parameters.
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        create_subdirs(
            dir.path(),
            &[
                "generator",
                "hvac_cooling",
                "hvac_heating",
                "battery",
                "envelope",
                "ev",
                "loads",
                "pv",
                "water_heating",
            ],
        );

        let gen_dir = dir.path().join("generator");
        // Write a CSV file with battery-specific parameter names in the Name
        // column — this exactly replicates the original bug.
        std::fs::write(
            gen_dir.join("stale_battery_params.csv"),
            "Description,Name,Value,Units\n\
             Battery Capacity,capacity_kwh,13.5,kWh\n\
             Max Power,capacity,5.0,kW\n\
             Initial SOC,soc_init,0.5,fraction\n\
             Charge Efficiency,efficiency_charge,0.98,fraction\n",
        )
        .unwrap();

        // Loading must succeed — CSV files are not consumed by the loader.
        let store =
            DefaultsStore::load(dir.path()).expect("load defaults with misplaced battery CSV");

        // Generator EquipmentDefaults should be empty — the CSV was not parsed.
        let defaults = store.equipment_defaults(DefaultsCategory::Generator, "default-parameters");
        assert!(
            defaults.is_none(),
            "CSV should not leak into generator defaults map"
        );

        // The invariant check function also verifies: call it directly to
        // confirm it detects the foreign parameters.
        let findings = check_dir_for_foreign_csv_params(&gen_dir, BATTERY_ONLY_FOR_TEST);
        assert!(
            !findings.is_empty(),
            "invariant check should detect battery params in generator CSV"
        );
        let first = &findings[0];
        assert!(
            first.contains("capacity_kwh")
                || first.contains("soc_init")
                || first.contains("efficiency_charge"),
            "finding should name the specific battery parameters detected, got: {first}"
        );
    }

    #[test]
    fn generator_dir_ignores_csv_with_battery_header_columns() {
        // Wide-format CSV where header columns are the parameter names
        // (no Description/Name/Value/Units structure). Battery-specific
        // header columns in a generator CSV should be detected.
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        create_subdirs(
            dir.path(),
            &[
                "generator",
                "hvac_cooling",
                "hvac_heating",
                "battery",
                "envelope",
                "ev",
                "loads",
                "pv",
                "water_heating",
            ],
        );

        let gen_dir = dir.path().join("generator");
        // Wide format with battery-specific column headers — no "Name" column.
        std::fs::write(
            gen_dir.join("battery_wide_format.csv"),
            "capacity_kwh,soc_init,soc_max,efficiency_charge,discharge_pct\n\
             13.5,0.5,0.95,0.98,0.0\n",
        )
        .unwrap();

        let store = DefaultsStore::load(dir.path())
            .expect("load defaults with battery CSV in generator dir");

        // Loader must succeed.
        let defaults = store.equipment_defaults(DefaultsCategory::Generator, "default-parameters");
        assert!(
            defaults.is_none(),
            "wide-format CSV should not leak into generator defaults"
        );

        // Direct invariant check: headers should be detected as foreign.
        let findings = check_dir_for_foreign_csv_params(&gen_dir, BATTERY_ONLY_FOR_TEST);
        assert!(
            !findings.is_empty(),
            "wide-format battery CSV should be detected by header-level check"
        );
        let first = &findings[0];
        assert!(
            first.contains("capacity_kwh") || first.contains("soc_init"),
            "finding should name the battery column headers, got: {first}"
        );
    }

    /// Test-only copy of the battery-only parameter list so the invariant
    /// function can be unit-tested without duplicating the production constant.
    #[cfg(test)]
    const BATTERY_ONLY_FOR_TEST: &[&str] = &[
        "capacity_kwh",
        "soc_init",
        "soc_max",
        "soc_min",
        "efficiency_charge",
        "efficiency_discharge",
        "efficiency_inverter",
        "discharge_pct",
        "initial_voltage",
        "v_cell",
        "ah_cell",
        "r_cell",
        "charge_start_hour",
        "discharge_start_hour",
        "charge_power",
        "discharge_power",
        "charge_from_solar",
        "import_limit",
        "export_limit",
        "thermal_r",
        "thermal_c",
    ];

    /// The per-file replacement shares the untouched tables: `with_file`
    /// re-parses only the replaced file's group over the source handle's
    /// `Arc`s, the parse counter reads one group, and the replacement
    /// takes effect.
    #[test]
    fn with_file_shares_the_untouched_tables() {
        use crate::inputs::{DefaultsSource, InputSource, ParsedDefaults};
        use std::sync::Arc;

        let defaults_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("python/hares/defaults");
        let source = ParsedDefaults::parse(&DefaultsSource::directory(&defaults_dir))
            .expect("the repo defaults load");

        let edited = "[probe_equipment]\nzp = 3.0\nip = 0.0\npp = 0.0\nzq = 1.0\niq = 0.0\npq = 0.0\npf = 1.0\n";
        let before = crate::parse_counts::parse_counts_thread();
        let replaced = source
            .with_file(
                "zip_parameters.toml",
                InputSource::Text(edited.to_string().into()),
            )
            .expect("the replacement loads");
        let after = crate::parse_counts::parse_counts_thread();

        assert_eq!(
            after.defaults - before.defaults,
            1,
            "one group re-parsed, not a tree load per replaced file"
        );
        assert_eq!(
            after.profiles - before.profiles,
            0,
            "the profiles are not the replaced file's group: no profile re-parse"
        );

        let a = source.store();
        let b = replaced.store();
        for (name, shared) in [
            (
                "hvac_cooling",
                Arc::ptr_eq(&a.hvac_cooling, &b.hvac_cooling),
            ),
            (
                "hvac_heating",
                Arc::ptr_eq(&a.hvac_heating, &b.hvac_heating),
            ),
            (
                "hvac_multispeed",
                Arc::ptr_eq(&a.hvac_multispeed, &b.hvac_multispeed),
            ),
            ("battery", Arc::ptr_eq(&a.battery, &b.battery)),
            ("envelope", Arc::ptr_eq(&a.envelope, &b.envelope)),
            ("ev", Arc::ptr_eq(&a.ev, &b.ev)),
            ("generator", Arc::ptr_eq(&a.generator, &b.generator)),
            ("loads", Arc::ptr_eq(&a.loads, &b.loads)),
            ("pv", Arc::ptr_eq(&a.pv, &b.pv)),
            ("pv_panel", Arc::ptr_eq(&a.pv_panel, &b.pv_panel)),
            (
                "water_heating",
                Arc::ptr_eq(&a.water_heating, &b.water_heating),
            ),
        ] {
            assert!(
                shared,
                "the '{name}' table must be the source handle's own Arc"
            );
        }
        assert!(
            Arc::ptr_eq(&source.profiles(), &replaced.profiles()),
            "the profiles are not the replaced file's group: shared with the source"
        );

        // The replacement takes effect, the source's own table unchanged.
        assert!(a.zip_params("probe equipment").is_none());
        let probe = b
            .zip_params("probe equipment")
            .expect("the replacement's row is in the replaced store");
        assert!((probe.zp - 3.0).abs() < f64::EPSILON);
    }

    /// Overriding `ev/vehicle_mapping.csv` reloads the typed EV view and
    /// the input digest, and leaves the source handle's own view untouched.
    #[test]
    fn overriding_vehicle_mapping_updates_the_ev_view_and_digest() {
        use crate::inputs::{DefaultsSource, InputSource, ParsedDefaults};

        let defaults_dir = shipped_defaults_dir();
        let source = ParsedDefaults::parse(&DefaultsSource::directory(&defaults_dir))
            .expect("the repo defaults load");
        let base_capacity = source
            .store()
            .ev_mapping()
            .expect("the base mapping loads")
            .get("Vehicle 1")
            .expect("Vehicle 1 maps")
            .capacity_j;

        // The fixture's Vehicle 1 is a 117.6 kWh BEV, distinct from the
        // shipped PHEV row, so the override is observable.
        let replacement = vehicle_mapping_csv();
        let expected_capacity = 117.6 * 3.6e6;

        let replaced = source
            .with_file(
                "ev/vehicle_mapping.csv",
                InputSource::Text(replacement.clone().into()),
            )
            .expect("the EV mapping override loads");

        let updated = replaced
            .store()
            .ev_mapping()
            .expect("the replaced mapping loads")
            .get("Vehicle 1")
            .expect("Vehicle 1 maps")
            .capacity_j;
        assert!(
            (updated - expected_capacity).abs() < 1e-3,
            "the override's row must be in the replaced store"
        );
        assert_ne!(updated, base_capacity);
        assert_eq!(
            base_capacity,
            source
                .store()
                .ev_mapping()
                .expect("the source mapping remains")
                .get("Vehicle 1")
                .expect("Vehicle 1 maps")
                .capacity_j,
            "the source handle's mapping must be unchanged"
        );
        assert_ne!(
            source.composed_digest().expect("digest"),
            replaced.composed_digest().expect("digest"),
            "the override changes the defaults digest"
        );
        let replaced_store = replaced.store();
        let logged: Vec<&Vec<u8>> = replaced_store
            .input_log()
            .iter()
            .filter(|(path, _)| path == "ev/vehicle_mapping.csv")
            .map(|(_, bytes)| bytes)
            .collect();
        assert_eq!(logged.len(), 1, "the EV mapping is loaded once");
        assert_eq!(logged[0], replacement.as_bytes());

        // The directory-override entry point reaches the same dispatch.
        let via_overrides = DefaultsStore::load_with_overrides(
            &defaults_dir,
            &BTreeMap::from([(
                "ev/vehicle_mapping.csv".to_string(),
                InputSource::Text(replacement.into()),
            )]),
        )
        .expect("the EV mapping override loads through load_with_overrides");
        let overridden = via_overrides
            .ev_mapping()
            .expect("the replaced mapping loads")
            .get("Vehicle 1")
            .expect("Vehicle 1 maps")
            .capacity_j;
        assert!((overridden - expected_capacity).abs() < 1e-3);
    }

    /// Overriding `generator/efficiency_curve.toml` reloads both the generic
    /// generator table and the typed curve, and a malformed curve fails the
    /// override instead of leaving the typed view stale.
    #[test]
    fn overriding_generator_curve_reloads_both_views() {
        use crate::inputs::{DefaultsSource, InputSource, ParsedDefaults};

        let defaults_dir = shipped_defaults_dir();
        let source = ParsedDefaults::parse(&DefaultsSource::directory(&defaults_dir))
            .expect("the repo defaults load");
        assert!(
            source
                .store()
                .generator_efficiency_curve_points()
                .expect("the base curve loads")
                .len()
                > 2,
            "the shipped curve has several points"
        );

        let replacement = "[[points]]\ncapacity_ratio = 0.0\nefficiency_ratio = 0.1\n\
                           [[points]]\ncapacity_ratio = 1.0\nefficiency_ratio = 0.9\n";
        let replaced = source
            .with_file(
                "generator/efficiency_curve.toml",
                InputSource::Text(replacement.into()),
            )
            .expect("the generator curve override loads");

        let replaced_store = replaced.store();
        let points = replaced_store
            .generator_efficiency_curve_points()
            .expect("the replaced curve loads");
        assert_eq!(points.len(), 2);
        assert!((points[0].efficiency_ratio - 0.1).abs() < f64::EPSILON);

        // The generic generator table reloaded too: its `efficiency_curve`
        // entry carries the replacement's two points.
        let generic_points = replaced_store
            .equipment_defaults(DefaultsCategory::Generator, "efficiency_curve")
            .expect("the generator table carries the curve file")
            .params
            .get("points")
            .and_then(toml::Value::as_array)
            .expect("the generic table's points array");
        assert_eq!(generic_points.len(), 2);

        // A non-increasing curve fails the override rather than leaving the
        // typed view stale at the base curve.
        let malformed = "[[points]]\ncapacity_ratio = 1.0\nefficiency_ratio = 0.5\n\
                         [[points]]\ncapacity_ratio = 0.5\nefficiency_ratio = 0.6\n";
        let err = source
            .with_file(
                "generator/efficiency_curve.toml",
                InputSource::Text(malformed.into()),
            )
            .expect_err("a non-increasing curve must fail the override");
        let message = err.to_string();
        assert!(message.contains("efficiency_curve.toml"), "{message}");
        assert!(message.contains("strictly increasing"), "{message}");
    }

    /// Every replacement in one generator batch survives the directory
    /// reload, keeping the generic and typed curve views on the same input.
    #[test]
    fn batched_generator_overrides_preserve_every_replacement() {
        use crate::inputs::InputSource;

        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        std::fs::write(dir.path().join("generator/other.toml"), "base = true\n").unwrap();
        let curve = "[[points]]\ncapacity_ratio = 0.0\nefficiency_ratio = 0.2\n\
                     [[points]]\ncapacity_ratio = 1.0\nefficiency_ratio = 0.8\n";
        let files = BTreeMap::from([
            (
                "generator/efficiency_curve.toml".to_string(),
                InputSource::Text(curve.into()),
            ),
            (
                "generator/other.toml".to_string(),
                InputSource::Text("replacement = true\n".into()),
            ),
        ]);

        let store = DefaultsStore::load_with_overrides(dir.path(), &files)
            .expect("both generator replacements load");
        let generic_points = store
            .equipment_defaults(DefaultsCategory::Generator, "efficiency_curve")
            .expect("the generic curve remains loaded")
            .params
            .get("points")
            .and_then(toml::Value::as_array)
            .expect("the generic curve points");
        assert_eq!(
            generic_points[0]
                .get("efficiency_ratio")
                .and_then(toml::Value::as_float),
            Some(0.2)
        );
        assert_eq!(
            store
                .equipment_defaults(DefaultsCategory::Generator, "other")
                .and_then(|defaults| defaults.params.get("replacement"))
                .and_then(toml::Value::as_bool),
            Some(true)
        );
        let typed_points = store
            .generator_efficiency_curve_points()
            .expect("the typed curve remains loaded");
        assert_eq!(typed_points[0].efficiency_ratio, 0.2);
    }

    /// Batched PV replacements retain both the generic and typed views of
    /// every replaced panel, not just the last file's directory reload.
    #[test]
    fn batched_pv_overrides_preserve_every_replacement() {
        use crate::inputs::InputSource;

        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        let pv_dir = dir.path().join("pv");
        std::fs::create_dir(&pv_dir).unwrap();
        std::fs::write(
            pv_dir.join("standard_440.toml"),
            "name = \"Standard\"\npanel_watts = 440\npanel_area_m2 = 2.1\n",
        )
        .unwrap();
        std::fs::write(
            pv_dir.join("z_other.toml"),
            "name = \"Other\"\npanel_watts = 400\npanel_area_m2 = 2.0\n",
        )
        .unwrap();
        let standard = "name = \"Standard replacement\"\npanel_watts = 450\npanel_area_m2 = 2.2\n";
        let other = "name = \"Other replacement\"\npanel_watts = 410\npanel_area_m2 = 2.3\n";
        let files = BTreeMap::from([
            (
                "pv/standard_440.toml".to_string(),
                InputSource::Text(standard.into()),
            ),
            (
                "pv/z_other.toml".to_string(),
                InputSource::Text(other.into()),
            ),
        ]);

        let store = DefaultsStore::load_with_overrides(dir.path(), &files)
            .expect("both PV replacements load");
        for (name, watts) in [("standard_440", 450), ("z_other", 410)] {
            assert_eq!(
                store
                    .equipment_defaults(DefaultsCategory::Pv, name)
                    .and_then(|defaults| defaults.params.get("panel_watts"))
                    .and_then(toml::Value::as_integer),
                Some(i64::from(watts))
            );
            assert_eq!(
                store.pv_panel_defaults(name).map(|panel| panel.panel_watts),
                Some(watts)
            );
        }
    }

    /// A replacement of a file two loaders read refreshes every input-log
    /// entry for that path: no stale base bytes survive, and the entry count
    /// and load order are unchanged.
    #[test]
    fn overriding_a_dual_loaded_file_refreshes_every_log_entry() {
        use crate::inputs::{DefaultsSource, InputSource, ParsedDefaults};

        let defaults_dir = shipped_defaults_dir();
        let source = ParsedDefaults::parse(&DefaultsSource::directory(&defaults_dir))
            .expect("the repo defaults load");
        let base_paths: Vec<String> = source
            .store()
            .input_log()
            .iter()
            .map(|(path, _)| path.clone())
            .collect();
        let count = |paths: &[String], target: &str| {
            paths.iter().filter(|path| path.as_str() == target).count()
        };
        assert_eq!(
            count(&base_paths, "generator/efficiency_curve.toml"),
            2,
            "the generator curve is read by two loaders"
        );
        assert_eq!(
            count(&base_paths, "pv/standard_440.toml"),
            2,
            "the pv panel spec is read by two loaders"
        );

        for (relative, replacement) in [
            (
                "generator/efficiency_curve.toml",
                "[[points]]\ncapacity_ratio = 0.0\nefficiency_ratio = 0.1\n\
                 [[points]]\ncapacity_ratio = 1.0\nefficiency_ratio = 0.9\n",
            ),
            (
                "pv/standard_440.toml",
                "name = \"Standard 440W\"\npanel_watts = 440\npanel_area_m2 = 2.1\n",
            ),
        ] {
            let replaced = source
                .with_file(relative, InputSource::Text(replacement.into()))
                .expect("the dual-loaded override loads");
            let replaced_store = replaced.store();
            let log = replaced_store.input_log();
            let replaced_paths: Vec<String> = log.iter().map(|(path, _)| path.clone()).collect();
            assert_eq!(
                replaced_paths, base_paths,
                "the override must preserve entry count and load order"
            );
            let entries: Vec<&Vec<u8>> = log
                .iter()
                .filter(|(path, _)| path == relative)
                .map(|(_, bytes)| bytes)
                .collect();
            assert_eq!(entries.len(), 2);
            for bytes in entries {
                assert_eq!(
                    bytes,
                    replacement.as_bytes(),
                    "every entry for '{relative}' must carry the replacement, not stale base bytes"
                );
            }
        }
    }

    /// An override naming a file the tree does not carry, or a non-defaults
    /// extension inside a known directory, fails closed.
    #[test]
    fn overriding_unknown_or_non_defaults_files_fails_closed() {
        use crate::inputs::InputSource;

        let defaults_dir = shipped_defaults_dir();
        for relative in ["ev/not_in_base.toml", "hvac_cooling/not_in_base.csv"] {
            let files =
                BTreeMap::from([(relative.to_string(), InputSource::Text("irrelevant".into()))]);
            let err = DefaultsStore::load_with_overrides(&defaults_dir, &files)
                .expect_err("an unknown override path must fail closed");
            assert!(
                matches!(err, DefaultsError::UnknownDefaultsFile { .. }),
                "expected UnknownDefaultsFile for '{relative}', got: {err}"
            );
        }

        // A file that exists inside a known directory but carries a
        // non-defaults extension is rejected by the extension guard.
        let dir = tempfile::tempdir().unwrap();
        write_loadable_tree(dir.path());
        write_complete_ev_mapping(dir.path());
        create_subdirs(
            dir.path(),
            &[
                "hvac_cooling",
                "hvac_heating",
                "battery",
                "envelope",
                "ev",
                "generator",
                "loads",
                "pv",
                "water_heating",
            ],
        );
        std::fs::write(dir.path().join("hvac_cooling/notes.txt"), "not a curve\n").unwrap();
        let files = BTreeMap::from([(
            "hvac_cooling/notes.txt".to_string(),
            InputSource::Text("not a curve\n".into()),
        )]);
        let err = DefaultsStore::load_with_overrides(dir.path(), &files)
            .expect_err("a non-defaults extension must fail closed");
        assert!(
            matches!(err, DefaultsError::UnknownDefaultsFile { .. }),
            "expected UnknownDefaultsFile for the non-defaults extension, got: {err}"
        );
    }

    /// The schedule profiles live on `ParsedDefaults`, not the store. Their
    /// replacement is composed into the defaults digest once, at the same
    /// final position as a base load's profiles.
    #[test]
    fn overriding_schedule_profiles_composes_their_bytes_once() {
        use crate::inputs::{DefaultsSource, InputSource, ParsedDefaults};

        let defaults_dir = shipped_defaults_dir();
        let source = ParsedDefaults::parse(&DefaultsSource::directory(&defaults_dir))
            .expect("the repo defaults load");
        let original = std::fs::read_to_string(defaults_dir.join(DEFAULT_SCHEDULES_CSV))
            .expect("the shipped schedule profiles read");
        let replacement = original + "\n";
        let replaced = source
            .with_file(
                DEFAULT_SCHEDULES_CSV,
                InputSource::Text(replacement.clone().into()),
            )
            .expect("the schedule profiles override loads");

        let mut expected_log = source.store().input_log().to_vec();
        expected_log.push((DEFAULT_SCHEDULES_CSV.to_string(), replacement.into_bytes()));
        assert_eq!(
            replaced.composed_digest().expect("the replacement digest"),
            crate::input::defaults_files_digest(&expected_log),
            "the profiles contribute their replacement bytes exactly once"
        );
    }

    /// A swapped single-file loader reads the replacement even when the path
    /// is absent on disk: the swap, not the filesystem, is the contract.
    #[test]
    fn swapped_single_file_loaders_read_an_absent_path() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let mut log = DefaultsInputLog::new();

        let multispeed_path = base.join("absent_multispeed.csv");
        let multispeed = "HVAC Name,HVAC Efficiency,Number of Speeds\n";
        let rows = load_hvac_multispeed_csv(
            base,
            &mut log,
            &multispeed_path,
            Some((multispeed_path.as_path(), multispeed)),
        )
        .expect("a swapped multispeed CSV loads from its content");
        assert!(rows.is_empty());

        let water_path = base.join("absent_water_heating.csv");
        let water = "Description,Name,Value,Units\n";
        let wh = load_water_heating_csv(
            base,
            &mut log,
            &water_path,
            Some((water_path.as_path(), water)),
        )
        .expect("a swapped water-heating CSV loads from its content");
        assert_eq!(wh.row_count(), 0);

        let mapping_path = base.join("absent_vehicle_mapping.csv");
        let mapping_csv = vehicle_mapping_csv();
        let mapping = load_vehicle_mapping_csv(
            base,
            &mut log,
            &mapping_path,
            Some((mapping_path.as_path(), mapping_csv.as_str())),
        )
        .expect("a swapped vehicle mapping loads from its content");
        assert_eq!(mapping.count(), 50);

        let curve_path = base.join("absent_efficiency_curve.toml");
        let curve = "[[points]]\ncapacity_ratio = 0.0\nefficiency_ratio = 0.0\n\
                     [[points]]\ncapacity_ratio = 1.0\nefficiency_ratio = 1.0\n";
        let loaded = load_generator_curve(
            base,
            &mut log,
            &curve_path,
            Some((curve_path.as_path(), curve)),
        )
        .expect("a swapped generator curve loads from its content");
        assert_eq!(loaded.points.len(), 2);
    }
}
