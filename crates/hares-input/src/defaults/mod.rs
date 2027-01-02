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

mod equipment;
mod hvac_curves;
mod multispeed;
#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;
mod vehicle_mapping;
mod water_heating;

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hares_types::HaresError;
use thiserror::Error;

use crate::inputs::InputSource;
use crate::schedule::PhysicalLineIndex;
use crate::schedule_resolve::DEFAULT_SCHEDULES_CSV;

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

use self::equipment::{
    load_generator_curve, load_pv_panel_defaults, load_zip_parameters, parse_pv_panel_defaults,
};
use self::hvac_curves::load_hvac_curves_dir;
use self::multispeed::{
    HvacMultispeedIndex, downsample_indices, load_hvac_multispeed_csv, pick_stages,
    resolve_multispeed_rating_axis,
};
use self::vehicle_mapping::load_vehicle_mapping_csv;
use self::water_heating::load_water_heating_csv;

pub use self::equipment::{
    EquipmentDefaults, GeneratorCurvePointToml, GeneratorEfficiencyCurve, PvPanelDefaults,
};
pub use self::hvac_curves::{BiquadraticCoefficients, HvacCurveSet, HvacCurveVariant};
pub use self::vehicle_mapping::{VehicleMapping, VehicleMappingEntry};
pub use self::water_heating::WaterHeatingDefaults;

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
pub(super) fn sorted_entries(dir: &Path) -> Result<Vec<std::path::PathBuf>, DefaultsError> {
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

fn toml_value_memory_bytes(value: &toml::Value) -> usize {
    use crate::memory::{add, mul, string_bytes, vec_bytes};
    let mut bytes = std::mem::size_of::<toml::Value>();
    match value {
        toml::Value::String(text) => add(bytes, string_bytes(text)),
        toml::Value::Array(values) => {
            bytes = add(bytes, vec_bytes(values));
            for value in values {
                bytes = add(bytes, toml_value_memory_bytes(value));
            }
            bytes
        }
        toml::Value::Table(table) => {
            bytes = add(
                bytes,
                mul(table.len(), std::mem::size_of::<(String, toml::Value)>()),
            );
            for (key, value) in table {
                bytes = add(bytes, string_bytes(key));
                bytes = add(bytes, toml_value_memory_bytes(value));
            }
            bytes
        }
        _ => bytes,
    }
}

fn equipment_defaults_map_memory_bytes(map: &HashMap<String, EquipmentDefaults>) -> usize {
    use crate::memory::{add, hash_map_bytes, string_bytes};
    let mut bytes = std::mem::size_of::<HashMap<String, EquipmentDefaults>>();
    bytes = add(bytes, hash_map_bytes(map));
    for (key, defaults) in map {
        bytes = add(bytes, string_bytes(key));
        let params = &defaults.params;
        bytes = add(bytes, hash_map_bytes(params));
        for (name, value) in params {
            bytes = add(bytes, string_bytes(name));
            bytes = add(bytes, toml_value_memory_bytes(value));
        }
    }
    bytes
}

fn hvac_curve_map_memory_bytes(map: &HashMap<String, HvacCurveSet>) -> usize {
    use crate::memory::{add, hash_map_bytes, string_bytes, vec_bytes};
    let mut bytes = std::mem::size_of::<HashMap<String, HvacCurveSet>>();
    bytes = add(bytes, hash_map_bytes(map));
    for (key, curves) in map {
        bytes = add(bytes, string_bytes(key));
        bytes = add(bytes, std::mem::size_of::<HvacCurveSet>());
        bytes = add(bytes, vec_bytes(&curves.variants));
        for variant in &curves.variants {
            bytes = add(bytes, std::mem::size_of::<HvacCurveVariant>());
            bytes = add(bytes, string_bytes(&variant.name));
        }
    }
    bytes
}

fn pv_panel_map_memory_bytes(map: &HashMap<String, PvPanelDefaults>) -> usize {
    use crate::memory::{add, hash_map_bytes, string_bytes};
    let mut bytes = std::mem::size_of::<HashMap<String, PvPanelDefaults>>();
    bytes = add(bytes, hash_map_bytes(map));
    for (key, panel) in map {
        bytes = add(bytes, string_bytes(key));
        bytes = add(bytes, std::mem::size_of::<PvPanelDefaults>());
        bytes = add(bytes, string_bytes(&panel.name));
        bytes = add(bytes, string_bytes(&panel.module_type));
    }
    bytes
}

impl DefaultsStore {
    /// Create an empty store (useful for tests without filesystem fixtures).
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// A conservative estimate of every byte the loaded defaults store
    /// retains: its tables, parsed values, index, LUT, and raw input log.
    /// Arithmetic saturates at `usize::MAX`.
    #[must_use]
    pub fn estimated_memory_bytes(&self) -> usize {
        use crate::memory::{add, hash_map_bytes, string_bytes, vec_bytes};
        let mut bytes = std::mem::size_of::<Self>();
        bytes = add(bytes, hash_map_bytes(&self.zip_by_equipment));
        for key in self.zip_by_equipment.keys() {
            bytes = add(bytes, string_bytes(key));
        }
        bytes = add(bytes, hvac_curve_map_memory_bytes(&self.hvac_cooling));
        bytes = add(bytes, hvac_curve_map_memory_bytes(&self.hvac_heating));
        bytes = add(bytes, vec_bytes(&self.hvac_multispeed));
        for row in self.hvac_multispeed.iter() {
            bytes = add(bytes, std::mem::size_of::<HvacMultispeedParameters>());
            bytes = add(bytes, string_bytes(&row.hvac_name));
            bytes = add(bytes, vec_bytes(&row.capacity_ratios));
            bytes = add(bytes, vec_bytes(&row.airflow_ratios));
            bytes = add(bytes, vec_bytes(&row.cops));
            bytes = add(bytes, vec_bytes(&row.shrs));
        }
        bytes = add(bytes, self.hvac_multispeed_index.estimated_memory_bytes());
        bytes = add(bytes, equipment_defaults_map_memory_bytes(&self.battery));
        bytes = add(bytes, equipment_defaults_map_memory_bytes(&self.envelope));
        bytes = add(bytes, equipment_defaults_map_memory_bytes(&self.ev));
        bytes = add(bytes, equipment_defaults_map_memory_bytes(&self.generator));
        bytes = add(bytes, equipment_defaults_map_memory_bytes(&self.loads));
        bytes = add(bytes, equipment_defaults_map_memory_bytes(&self.pv));
        bytes = add(bytes, pv_panel_map_memory_bytes(&self.pv_panel));
        bytes = add(
            bytes,
            equipment_defaults_map_memory_bytes(&self.water_heating),
        );
        if let Some(csv) = &self.water_heating_csv {
            bytes = add(bytes, csv.estimated_memory_bytes());
        }
        if let Some(mapping) = &self.ev_mapping {
            bytes = add(bytes, mapping.estimated_memory_bytes());
        }
        if let Some(lut) = &self.envelope_lut {
            bytes = add(bytes, lut.estimated_memory_bytes());
        }
        if let Some(curve) = &self.generator_curve {
            bytes = add(bytes, std::mem::size_of::<GeneratorEfficiencyCurve>());
            bytes = add(bytes, vec_bytes(&curve.points));
        }
        bytes = add(bytes, vec_bytes(&self.input_log));
        for (path, content) in &self.input_log {
            bytes = add(bytes, string_bytes(path));
            bytes = add(bytes, vec_bytes(content));
        }
        bytes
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
                                // specifications'. Replacing a typed panel spec
                                // with TOML that does not deserialize into
                                // `PvPanelDefaults` fails closed instead of
                                // dropping the entry and letting panel
                                // selection fall back to another spec.
                                let key = normalize_equipment_key(
                                    &Path::new(relative)
                                        .file_stem()
                                        .unwrap_or_default()
                                        .to_string_lossy(),
                                );
                                let panel_override =
                                    match parse_pv_panel_defaults(&display, content) {
                                        Ok(panel) => Some(panel),
                                        Err(err) if self.pv_panel.contains_key(&key) => {
                                            return Err(err);
                                        }
                                        Err(_) => None,
                                    };
                                self.pv = merged;
                                if let Some(panel) = panel_override {
                                    let mut merged_panels = self.pv_panel.as_ref().clone();
                                    merged_panels.insert(key, panel);
                                    self.pv_panel = Arc::new(merged_panels);
                                }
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
pub(super) fn read_defaults_file(path: &Path, swap: Swap<'_>) -> Result<String, DefaultsError> {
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
pub(super) fn is_swapped(path: &Path, swap: Swap<'_>) -> bool {
    matches!(swap, Some((swapped, _)) if swapped == path)
}

/// The authoritative physical 1-based line of a CSV record or parse error,
/// or `None` when the reader recorded no position.
///
/// `comment` is the reader's comment byte, so a `#`-comment-aware reader
/// resolves the record behind the comment lines it skipped; `None` counts
/// terminators only.
pub(super) fn csv_physical_line(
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
pub(super) fn csv_row_label(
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
pub(super) fn csv_error_reason(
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
pub(super) fn csv_error_cause(kind: &csv::ErrorKind) -> String {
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

pub(super) fn load_toml_dir(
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
