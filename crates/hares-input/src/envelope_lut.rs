//! Envelope LUT parser for loading OCHRE's pre-computed RC values from CSV files.
//!
//! Parses CSV files from the `defaults/envelope/` directory:
//! - `Envelope Boundaries.csv` -- boundary name mappings keyed by
//!   [`BoundaryLookupKey`] (surface class, boundary type, zone pair,
//!   floor/ceiling orientation)
//! - `Envelope Boundary Types.csv` -- construction variants with assembly R-values
//! - `Envelope Materials.csv` -- per-layer resistance and capacitance values
//!
//! Boundary name resolution consults the CSV-derived map first and falls back
//! to the built-in hardcoded mapping (see `resolve_boundary_name`).

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use thiserror::Error;

use crate::hpxml::building::{BoundaryType, FloorOrCeiling, ZoneType};

// ── CSV sources ─────────────────────────────────────────────────────────────

/// One LUT file's source bytes: the replacement's content when the path is
/// the swapped one, else the base file's bytes.
fn lut_source_bytes(path: &Path, swap: Option<(&Path, &str)>) -> Result<Vec<u8>, EnvelopeLutError> {
    match swap {
        Some((swapped, content)) if swapped == path => Ok(content.as_bytes().to_vec()),
        _ => std::fs::read(path).map_err(|source| EnvelopeLutError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// The CSV reader over one LUT file's [`lut_source_bytes`].
fn csv_reader(
    path: &Path,
    swap: Option<(&Path, &str)>,
) -> Result<csv::Reader<std::io::Cursor<Vec<u8>>>, EnvelopeLutError> {
    Ok(csv::Reader::from_reader(std::io::Cursor::new(
        lut_source_bytes(path, swap)?,
    )))
}

// ── Error type ──────────────────────────────────────────────────────────────

#[derive(Debug, Error)]
pub enum EnvelopeLutError {
    #[error("CSV parse error in {path}: {reason}")]
    CsvParse { path: PathBuf, reason: String },
    #[error("I/O error reading {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("missing envelope CSV: {0}")]
    MissingFile(PathBuf),
    #[error("duplicate boundary key in {path}: {key:?} maps to both '{previous}' and '{new}'")]
    DuplicateBoundaryKey {
        path: PathBuf,
        /// Boxed to keep the error small enough to return by value.
        key: Box<BoundaryLookupKey>,
        previous: String,
        new: String,
    },
}

// ── Boundary key space ──────────────────────────────────────────────────────

/// Which family of `Envelope Boundaries.csv` rows a key belongs to.
///
/// OCHRE's CSV uses the same `(BoundaryType, interior, exterior)` shape for
/// three distinct families that collide when flattened together: the ordinary
/// zone-pair constructions, the multifamily party constructions (whose CSV
/// rows carry the *same* modelled zone on both sides, e.g. `Adjacent Wall` at
/// `LIV/LIV`), and the same-zone furniture masses (`Indoor Furniture` at
/// `LIV/LIV`). The class keeps the key space collision-free so no row can
/// silently overwrite another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BoundarySurfaceClass {
    /// An ordinary zone-pair construction (`Exterior Wall`, `Attic Floor`, ...).
    Standard,
    /// A multifamily party construction (`Adjacent Wall`, `Adjacent Ceiling`, ...).
    Party,
    /// A same-zone furniture mass (`Indoor Furniture`, ...).
    Furniture,
}

/// The collision-free lookup key for one `Envelope Boundaries.csv` row.
///
/// `floor_or_ceiling` separates `Adjacent Floor` from `Adjacent Ceiling`,
/// which share `(Party, Floor, LIV, LIV)`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BoundaryLookupKey {
    pub class: BoundarySurfaceClass,
    pub boundary_type: BoundaryType,
    pub interior_zone: ZoneType,
    pub exterior_zone: ZoneType,
    pub floor_or_ceiling: Option<FloorOrCeiling>,
}

// ── Public types ────────────────────────────────────────────────────────────

/// Pre-computed RC layer from OCHRE's material database.
#[derive(Debug, Clone, PartialEq)]
pub struct PrecomputedLayer {
    pub resistance_m2_k_w: f64,
    pub capacitance_kj_m2_k: f64,
    /// The row's material thickness (m) when the CSV declares one; `None`
    /// for a fixture whose `Thickness (m)` column is absent.
    pub thickness_m: Option<f64>,
}

/// The three optional construction filters supplied to one envelope LUT lookup.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EnvelopeLookupFilters<'a> {
    pub construction_type: Option<&'a str>,
    pub finish_type: Option<&'a str>,
    pub insulation_details: Option<&'a str>,
}

/// How a lookup treats a supplied filter that matches no candidate row.
///
/// [`LutFilterPolicy::FailClosed`] is the default for [`EnvelopeLookup::lookup`]:
/// a filter that matches nothing is an error, so a caller never silently
/// receives a construction the input did not ask for.
/// [`LutFilterPolicy::RelaxAndWarn`] records the miss in the returned
/// provenance and keeps the wider candidate set, for callers that
/// deliberately preserve the legacy fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LutFilterPolicy {
    RelaxAndWarn,
    FailClosed,
}

/// One of the three construction filters applied in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LutFilterColumn {
    ConstructionType,
    FinishType,
    InsulationDetails,
}

/// What one supplied filter did to the candidate set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilterOutcome {
    /// The filter narrowed the candidates to `remaining_rows` rows.
    Matched {
        column: LutFilterColumn,
        value: String,
        remaining_rows: usize,
    },
    /// Every candidate in scope leaves the column blank, so the filter
    /// selected nothing and the candidates are unchanged.
    ColumnUnused {
        column: LutFilterColumn,
        provided: String,
    },
    /// No candidate in scope carried the value. The candidates are
    /// unchanged; `available_in_scope` lists the values that were present.
    NoMatch {
        column: LutFilterColumn,
        requested: String,
        available_in_scope: Vec<String>,
    },
}

/// Identity of one `Envelope Boundary Types.csv` row.
#[derive(Debug, Clone, PartialEq)]
pub struct LutRowRef {
    /// 1-based physical line of the row in its CSV file.
    pub csv_line: u64,
    pub boundary_name: String,
    pub boundary_type: String,
    /// The row's material-only `Assembly R Value` [m²·K/W].
    pub assembly_r_value_m2_k_w: f64,
}

/// How the winning row was selected from its candidate set.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum RowSelection {
    /// Exactly one candidate row matched.
    ExactSingleRow,
    /// One candidate survived post-filter deduplication; `shadowed_rows`
    /// are the same-`boundary_type` rows it replaced.
    OverlayLastRow { shadowed_rows: Vec<LutRowRef> },
    /// A unique nearest-R match, or a tie whose rows are physically
    /// equivalent. `tied_rows` are the rows at `delta_r_m2_k_w`.
    NearestR {
        target_r_m2_k_w: f64,
        delta_r_m2_k_w: f64,
        tied_rows: Vec<LutRowRef>,
    },
    /// Several distinct constructions matched and the input carried no R
    /// hint; the last CSV row was selected under [`LutFilterPolicy::RelaxAndWarn`].
    AmbiguousLastRow { candidate_rows: Vec<LutRowRef> },
    /// Nearest-R tied rows that differ physically; the first tied row was
    /// selected under [`LutFilterPolicy::RelaxAndWarn`].
    AmbiguousRTie {
        target_r_m2_k_w: f64,
        delta_r_m2_k_w: f64,
        tied_rows: Vec<LutRowRef>,
    },
    /// A declared R at or above the minimal-R threshold was clamped to the
    /// minimal construction, discarding `bypassed_filters`.
    HighRMinimalFallback {
        requested_r_m2_k_w: f64,
        clamped_target_r_m2_k_w: f64,
        bypassed_filters: Vec<(LutFilterColumn, String)>,
    },
}

/// Full provenance of one successful envelope LUT lookup.
#[derive(Debug, Clone, PartialEq)]
pub struct EnvelopeLutProvenance {
    /// The winning row.
    pub row: LutRowRef,
    /// How the winner was chosen.
    pub selection: RowSelection,
    /// What each supplied filter did, in application order.
    pub filter_outcomes: Vec<FilterOutcome>,
}

/// Result of an envelope LUT lookup.
#[derive(Debug, Clone, PartialEq)]
pub struct EnvelopeLookupResult {
    pub layers: Vec<PrecomputedLayer>,
    pub provenance: EnvelopeLutProvenance,
}

/// Why an envelope LUT lookup failed.
#[derive(Debug, Clone, PartialEq, Error)]
#[non_exhaustive]
pub enum EnvelopeLookupError {
    /// No `Envelope Boundary Types.csv` row carries the boundary name.
    #[error("no envelope LUT construction is named '{boundary_name}'")]
    UnknownBoundaryName { boundary_name: String },
    /// The declared assembly R-value is not finite.
    #[error("boundary '{boundary_name}' has a non-finite assembly R-value {value}")]
    InvalidRValue { boundary_name: String, value: f64 },
    /// A supplied filter matched no candidate row.
    #[error(
        "boundary '{boundary_name}': the {column:?} filter '{requested}' matched no row; \
         available values are {available_in_scope:?}"
    )]
    UnmatchedFilter {
        boundary_name: String,
        column: LutFilterColumn,
        requested: String,
        available_in_scope: Vec<String>,
        matched_filters: Vec<(LutFilterColumn, String)>,
    },
    /// Several distinct rows matched and the input could not choose one.
    #[error(
        "boundary '{boundary_name}': {candidate_rows:?} matched but the input is ambiguous \
         (R hint {r_hint:?})"
    )]
    AmbiguousRows {
        boundary_name: String,
        r_hint: Option<f64>,
        candidate_rows: Vec<LutRowRef>,
    },
    /// A minimal-R request would discard filters that did match.
    #[error(
        "boundary '{boundary_name}': assembly R-value {requested_r_m2_k_w} is at or above the \
         minimal threshold and would discard filters {bypassed_filters:?}"
    )]
    HighRFilterBypass {
        boundary_name: String,
        requested_r_m2_k_w: f64,
        bypassed_filters: Vec<(LutFilterColumn, String)>,
    },
    /// The winning row has no material layers.
    #[error("no envelope LUT materials exist for {row:?}")]
    MissingMaterials { row: LutRowRef },
}

// ── CSV row types ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize)]
struct BoundaryTypeRow {
    #[serde(rename = "Boundary Name")]
    boundary_name: String,
    #[serde(rename = "Boundary Type")]
    boundary_type: String,
    #[serde(rename = "Finish Type")]
    finish_type: String,
    #[serde(rename = "Construction Type")]
    construction_type: String,
    #[serde(rename = "Insulation Details")]
    insulation_details: String,
    #[serde(rename = "Assembly R Value")]
    assembly_r_value: f64,
    /// 1-based physical line of the row in its CSV file, filled from the
    /// record's position after deserialization so a preceding record with
    /// quoted newlines cannot shift it.
    #[serde(default)]
    csv_line: u64,
}

#[derive(Debug, Clone, Deserialize)]
struct MaterialRow {
    #[serde(rename = "Boundary Name")]
    boundary_name: String,
    #[serde(rename = "Boundary Type")]
    boundary_type: String,
    #[serde(rename = "Resistance (m^2-K/W)")]
    resistance: f64,
    #[serde(rename = "Capacitance (kJ/m^2-K)")]
    capacitance: f64,
    #[serde(rename = "Thickness (m)", default)]
    thickness_m: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
struct BoundaryRow {
    #[serde(rename = "Boundary Name")]
    boundary_name: String,
    #[serde(rename = "Exterior Zone Label")]
    exterior_zone_label: String,
    #[serde(rename = "Interior Zone Label")]
    interior_zone_label: String,
}

/// Map OCHRE short zone label to HARES `ZoneType`.
fn zone_label_to_type(label: &str) -> Option<ZoneType> {
    match label {
        "LIV" => Some(ZoneType::Conditioned),
        "EXT" => Some(ZoneType::Outdoor),
        "GND" => Some(ZoneType::Ground),
        "FND" => Some(ZoneType::Foundation),
        "ATC" => Some(ZoneType::Attic),
        "GAR" => Some(ZoneType::Garage),
        _ => None,
    }
}

/// Map an OCHRE boundary name to the associated HPXML `BoundaryType`.
///
/// OCHRE defines boundary names that are more specific than HPXML's
/// generic `Wall`/`Roof`/`Floor` types. This function classifies an
/// OCHRE name into its HPXML type for the CSV-derived lookup table.
fn boundary_type_from_boundary_name(name: &str) -> Option<BoundaryType> {
    match name {
        // Wall boundaries
        "Exterior Wall"
        | "Interior Wall"
        | "Attic Wall"
        | "Garage Wall"
        | "Garage Attached Wall" => Some(BoundaryType::Wall),
        // Roof boundaries
        "Roof" | "Attic Roof" | "Garage Roof" => Some(BoundaryType::Roof),
        // Floor boundaries (horizontal, exposed to unconditioned spaces)
        "Raised Floor"
        | "Attic Floor"
        | "Foundation Ceiling"
        | "Garage Interior Ceiling"
        | "Garage Ceiling" => Some(BoundaryType::Floor),
        // Slab boundaries (on-grade, ground contact)
        "Floor" | "Foundation Floor" | "Garage Floor" => Some(BoundaryType::Slab),
        "Window" => Some(BoundaryType::Window),
        "Skylight" => Some(BoundaryType::Skylight),
        "Door" | "Garage Door" => Some(BoundaryType::Door),
        "Foundation Wall" => Some(BoundaryType::FoundationWall),
        "Foundation Wall (Walkout)" => Some(BoundaryType::Wall),
        "Rim Joist" => Some(BoundaryType::RimJoist),
        // The `Adjacent*` and `* Furniture` families are owned by
        // `classify_boundary_row`, which keeps them in their own key classes.
        _ => None,
    }
}

// ── Film R-value constants ──────────────────────────────────────────────────

/// Boundary names that use the higher film R-value (floors/ceilings).
const FLOOR_CEILING_BOUNDARIES: &[&str] = &[
    "Attic Floor",
    "Garage Interior Ceiling",
    "Garage Ceiling",
    "Foundation Ceiling",
    "Adjacent Ceiling",
    "Adjacent Floor",
];

/// Film R-value for floor/ceiling boundaries [m²·K/W].
const FILM_R_FLOOR_CEILING: f64 = 0.2642;
/// Film R-value for wall/roof boundaries [m²·K/W].
const FILM_R_WALL_ROOF: f64 = 0.1585;

/// A declared assembly R at or above this [m²·K/W] selects OCHRE's
/// "Minimal" construction (the 100 IP threshold).
const HIGH_R_CLAMP_THRESHOLD_M2_K_W: f64 = 17.6;
/// The target R the minimal construction is selected against [m²·K/W]
/// (OCHRE's 500 IP clamp).
const HIGH_R_CLAMP_TARGET_M2_K_W: f64 = 88.0;

// ── EnvelopeLookup ──────────────────────────────────────────────────────────

/// Split a variant label into (prefix, insulation_rank).
///
/// "Ceiling R-13" → Some(("Ceiling ", 13))
/// "WoodStud, aluminum siding, R-11" → Some(("WoodStud, aluminum siding, ", 11))
/// "Uninsulated" → Some(("", 0))
/// "Minimal" or unrecognised → None
///
/// This allows monotonicity checks to group variants that differ only in
/// insulation level, not in construction type or siding material.
#[cfg(test)]
fn split_r_variant(variant: &str) -> Option<(&str, u32)> {
    if variant.eq_ignore_ascii_case("Uninsulated") {
        return Some(("", 0));
    }
    // Find "R-<digits>" pattern. Look for "R-" followed by at least one digit.
    if let Some(r_pos) = variant.find("R-") {
        let after_r = &variant[r_pos + 2..];
        let digits_end = after_r
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(after_r.len());
        let digits_str = &after_r[..digits_end];
        if let Ok(rank) = digits_str.parse::<f64>() {
            let int_rank = rank as u32;
            let prefix = &variant[..r_pos];
            return Some((prefix, int_rank));
        }
    }
    None
}

/// Loaded and indexed envelope lookup tables.
///
/// Overlay semantics differ between the two tables. In
/// `Envelope Boundary Types.csv`, same-key last-row replacement on
/// `(Boundary Name, Boundary Type)` runs after filtering and applies only
/// among rows that survive the supplied filters, so an appended override
/// replaces the earlier row in both policies only when its filter columns
/// match (see [`Self::lookup_with_policy`]). `Envelope Materials.csv` layers
/// append per key instead, so an overlay there must replace the full
/// `(Boundary Name, Boundary Type)` block or introduce a distinct
/// `Boundary Type`.
#[derive(Debug, Clone)]
pub struct EnvelopeLookup {
    /// Boundary type rows grouped by boundary name.
    boundary_types: HashMap<String, Vec<BoundaryTypeRow>>,
    /// Material rows grouped by (boundary_name, boundary_type).
    materials: HashMap<(String, String), Vec<MaterialRow>>,
    /// CSV-derived boundary name map, keyed by the collision-free
    /// [`BoundaryLookupKey`]. Populated from `Envelope Boundaries.csv`.
    boundary_names: HashMap<BoundaryLookupKey, String>,
}

impl EnvelopeLookup {
    /// A conservative estimate of the bytes retained by the loaded lookup
    /// tables. Arithmetic saturates at `usize::MAX`.
    #[must_use]
    pub fn estimated_memory_bytes(&self) -> usize {
        use crate::memory::{add, hash_map_bytes, string_bytes, vec_bytes};
        let mut bytes = std::mem::size_of::<Self>();
        bytes = add(bytes, hash_map_bytes(&self.boundary_types));
        for (key, rows) in &self.boundary_types {
            bytes = add(bytes, string_bytes(key));
            bytes = add(bytes, vec_bytes(rows));
            for row in rows {
                bytes = add(bytes, std::mem::size_of::<BoundaryTypeRow>());
                bytes = add(bytes, string_bytes(&row.boundary_name));
                bytes = add(bytes, string_bytes(&row.boundary_type));
                bytes = add(bytes, string_bytes(&row.finish_type));
                bytes = add(bytes, string_bytes(&row.construction_type));
                bytes = add(bytes, string_bytes(&row.insulation_details));
            }
        }
        bytes = add(bytes, hash_map_bytes(&self.materials));
        for ((boundary_name, boundary_type), rows) in &self.materials {
            bytes = add(bytes, string_bytes(boundary_name));
            bytes = add(bytes, string_bytes(boundary_type));
            bytes = add(bytes, vec_bytes(rows));
            for row in rows {
                bytes = add(bytes, std::mem::size_of::<MaterialRow>());
                bytes = add(bytes, string_bytes(&row.boundary_name));
                bytes = add(bytes, string_bytes(&row.boundary_type));
            }
        }
        bytes = add(bytes, hash_map_bytes(&self.boundary_names));
        for (key, name) in &self.boundary_names {
            if let ZoneType::Other(raw) = &key.interior_zone {
                bytes = add(bytes, string_bytes(raw));
            }
            if let ZoneType::Other(raw) = &key.exterior_zone {
                bytes = add(bytes, string_bytes(raw));
            }
            if let BoundaryType::Other(raw) = &key.boundary_type {
                bytes = add(bytes, string_bytes(raw));
            }
            bytes = add(bytes, string_bytes(name));
        }
        bytes
    }

    /// Parse the envelope CSV files from `dir`.
    ///
    /// All three files are required: `Envelope Boundary Types.csv`,
    /// `Envelope Materials.csv` and `Envelope Boundaries.csv`. A missing
    /// one is an [`EnvelopeLutError::MissingFile`] naming it: the
    /// hardcoded boundary-name fallback would resolve constructions the
    /// CSV table resolves differently, so the defaults load fails instead
    /// of degrading.
    pub fn load(dir: &Path) -> Result<Self, EnvelopeLutError> {
        Self::load_with_swap_and_log(
            dir,
            None,
            dir,
            &mut crate::defaults::DefaultsInputLog::new(),
        )
    }

    /// [`Self::load`] with one CSV's content substituted: the replacement
    /// file's content is parsed instead of the base file's bytes, every
    /// other file loads from the directory as today. The per-file
    /// replacement path in the defaults store's overrides.
    pub fn load_with_swap(
        dir: &Path,
        swap: Option<(&Path, &str)>,
    ) -> Result<Self, EnvelopeLutError> {
        Self::load_with_swap_and_log(
            dir,
            swap,
            dir,
            &mut crate::defaults::DefaultsInputLog::new(),
        )
    }

    /// [`Self::load`], logging every CSV file the load read into `log` as
    /// (path relative to `base`, bytes), in load order: the defaults
    /// load's input digest covers the envelope CSVs it read.
    pub fn load_with_log(
        dir: &Path,
        base: &Path,
        log: &mut crate::defaults::DefaultsInputLog,
    ) -> Result<Self, EnvelopeLutError> {
        Self::load_with_swap_and_log(dir, None, base, log)
    }

    /// [`Self::load_with_swap`], logging every CSV file the load read into
    /// `log` as (path relative to `base`, bytes), in load order: the
    /// defaults load's input digest covers the envelope CSVs it read. A
    /// swapped file's entry is the replacement's content, the bytes the
    /// load actually used.
    pub fn load_with_swap_and_log(
        dir: &Path,
        swap: Option<(&Path, &str)>,
        base: &Path,
        log: &mut crate::defaults::DefaultsInputLog,
    ) -> Result<Self, EnvelopeLutError> {
        let bt_path = dir.join("Envelope Boundary Types.csv");
        let mat_path = dir.join("Envelope Materials.csv");
        let boundaries_path = dir.join("Envelope Boundaries.csv");

        let is_swapped = |path: &Path| swap.is_some_and(|(p, _)| p == path);
        if !bt_path.exists() && !is_swapped(&bt_path) {
            return Err(EnvelopeLutError::MissingFile(bt_path));
        }
        if !mat_path.exists() && !is_swapped(&mat_path) {
            return Err(EnvelopeLutError::MissingFile(mat_path));
        }
        if !boundaries_path.exists() && !is_swapped(&boundaries_path) {
            return Err(EnvelopeLutError::MissingFile(boundaries_path));
        }

        crate::defaults::log_used(base, log, &bt_path, swap);
        let boundary_types = Self::load_boundary_types(&bt_path, swap)?;
        crate::defaults::log_used(base, log, &mat_path, swap);
        let materials = Self::load_materials(&mat_path, swap)?;
        crate::defaults::log_used(base, log, &boundaries_path, swap);
        let boundary_names = Self::load_boundaries(&boundaries_path, swap)?;

        Ok(Self {
            boundary_types,
            materials,
            boundary_names,
        })
    }

    /// Replace only the construction rows, preserving replacements already
    /// applied to the other envelope CSVs on this handle.
    pub(crate) fn with_boundary_types_swap(
        &self,
        path: &Path,
        swap: Option<(&Path, &str)>,
    ) -> Result<Self, EnvelopeLutError> {
        let mut replaced = self.clone();
        replaced.boundary_types = Self::load_boundary_types(path, swap)?;
        Ok(replaced)
    }

    /// Replace only the material rows, preserving replacements already
    /// applied to the other envelope CSVs on this handle.
    pub(crate) fn with_materials_swap(
        &self,
        path: &Path,
        swap: Option<(&Path, &str)>,
    ) -> Result<Self, EnvelopeLutError> {
        let mut replaced = self.clone();
        replaced.materials = Self::load_materials(path, swap)?;
        Ok(replaced)
    }

    /// Replace only the boundary-name rows, preserving replacements already
    /// applied to the other envelope CSVs on this handle.
    pub(crate) fn with_boundaries_swap(
        &self,
        path: &Path,
        swap: Option<(&Path, &str)>,
    ) -> Result<Self, EnvelopeLutError> {
        let mut replaced = self.clone();
        replaced.boundary_names = Self::load_boundaries(path, swap)?;
        Ok(replaced)
    }

    /// Resolve a boundary name from the CSV-derived lookup table.
    ///
    /// When `Envelope Boundaries.csv` was loaded, this returns the boundary
    /// name for the given boundary type and zone pair. Falls back to the
    /// hardcoded [`resolve_boundary_name`] when the CSV does not contain a
    /// matching entry.
    ///
    /// `floor_or_ceiling` separates an adjacent `Floor` from an adjacent
    /// `Ceiling`, which share the party key `(Party, Floor, LIV, LIV)`.
    pub fn resolve_name(
        &self,
        boundary_type: &BoundaryType,
        interior_zone: Option<&ZoneType>,
        exterior_zone: Option<&ZoneType>,
        floor_or_ceiling: Option<FloorOrCeiling>,
    ) -> Option<&str> {
        let default_int = ZoneType::Conditioned;
        let default_ext = default_exterior_zone(boundary_type);
        let int = interior_zone.unwrap_or(&default_int);
        let ext = exterior_zone.unwrap_or(&default_ext);

        // Adjacent (adiabatic) boundaries first, before any same-zone check:
        // the CSV party rows carry the modelled zone on both sides, so the
        // non-adjacent zone is the key's zone. Consult the party class first,
        // then the hardcoded party mapping.
        if *int == ZoneType::Adjacent || *ext == ZoneType::Adjacent {
            let other = if *int == ZoneType::Adjacent { ext } else { int };
            let key_zone = if *other == ZoneType::Adjacent {
                &ZoneType::Conditioned
            } else {
                other
            };
            if let Some(name) = self.party_boundary_name(boundary_type, key_zone, floor_or_ceiling)
            {
                return Some(name);
            }
            return resolve_boundary_name(boundary_type, Some(int), Some(ext), floor_or_ceiling);
        }

        // Remaining same-zone pairs: only the conditioned partition wall has
        // a construction. Every other same-zone pair fails closed here; the
        // furniture masses always carry an explicit `lut_boundary_name`.
        if int == ext {
            if *boundary_type == BoundaryType::Wall && *int == ZoneType::Conditioned {
                if let Some(name) = self.standard_boundary_name(boundary_type, int, ext) {
                    return Some(name);
                }
                return resolve_boundary_name(
                    boundary_type,
                    Some(int),
                    Some(ext),
                    floor_or_ceiling,
                );
            }
            return None;
        }

        // Ordinary zone pair: CSV-derived lookup first (the single source of
        // truth when available), then the hardcoded fallback.
        if let Some(name) = self.standard_boundary_name(boundary_type, int, ext) {
            return Some(name);
        }
        resolve_boundary_name(boundary_type, Some(int), Some(ext), floor_or_ceiling)
    }

    /// The CSV name for an ordinary zone pair, keyed by the `Standard` class.
    fn standard_boundary_name(
        &self,
        boundary_type: &BoundaryType,
        interior_zone: &ZoneType,
        exterior_zone: &ZoneType,
    ) -> Option<&str> {
        let key = BoundaryLookupKey {
            class: BoundarySurfaceClass::Standard,
            boundary_type: boundary_type.clone(),
            interior_zone: interior_zone.clone(),
            exterior_zone: exterior_zone.clone(),
            floor_or_ceiling: None,
        };
        self.boundary_names.get(&key).map(String::as_str)
    }

    /// The CSV name for a party construction, keyed by the `Party` class:
    /// the CSV row carries the modelled zone on both sides, so `zone` fills
    /// both key slots.
    fn party_boundary_name(
        &self,
        boundary_type: &BoundaryType,
        zone: &ZoneType,
        floor_or_ceiling: Option<FloorOrCeiling>,
    ) -> Option<&str> {
        let key = BoundaryLookupKey {
            class: BoundarySurfaceClass::Party,
            boundary_type: boundary_type.clone(),
            interior_zone: zone.clone(),
            exterior_zone: zone.clone(),
            floor_or_ceiling,
        };
        self.boundary_names.get(&key).map(String::as_str)
    }

    /// Verify CSV-derived boundary names match the hardcoded mapping.
    ///
    /// Returns one finding per `Standard` or `Party` key where the CSV name
    /// and the hardcoded name disagree. The map holds no `Furniture` keys
    /// (`load_boundaries` skips them); the arm is kept for exhaustiveness.
    /// Test-only: the shipped LUT is static and the property is pinned by a
    /// unit test.
    #[cfg(test)]
    fn check_csv_vs_hardcoded_consistency(&self) -> Vec<String> {
        let mut findings = Vec::new();
        for (key, csv_name) in &self.boundary_names {
            let hardcoded_name = match key.class {
                BoundarySurfaceClass::Furniture => continue,
                BoundarySurfaceClass::Standard => resolve_boundary_name(
                    &key.boundary_type,
                    Some(&key.interior_zone),
                    Some(&key.exterior_zone),
                    key.floor_or_ceiling,
                ),
                BoundarySurfaceClass::Party => resolve_boundary_name(
                    &key.boundary_type,
                    Some(&key.interior_zone),
                    Some(&ZoneType::Adjacent),
                    key.floor_or_ceiling,
                ),
            };
            if let Some(hardcoded_name) = hardcoded_name
                && csv_name != hardcoded_name
            {
                findings.push(format!(
                    "boundary name mismatch between CSV and hardcoded mapping: \
                     {:?} {:?}/{:?}: csv='{csv_name}' hardcoded='{hardcoded_name}'",
                    key.boundary_type, key.interior_zone, key.exterior_zone
                ));
            }
        }
        findings
    }

    /// Verify STUD AND CAVITY R-values are monotonic within each boundary-name
    /// group and flag layers whose conductivity exceeds a physically plausible
    /// threshold for insulated cavities.
    ///
    /// Returns one `(group, finding)` pair per violation, the group being the
    /// `boundary_name/prefix` key. Test-only: the shipped LUT is static and
    /// its known findings are pinned by a unit test.
    #[cfg(test)]
    fn check_material_invariants(&self, mat_path: &Path) -> Vec<(String, String)> {
        let mut findings: Vec<(String, String)> = Vec::new();
        let mut rdr = match csv::Reader::from_path(mat_path) {
            Ok(r) => r,
            Err(e) => {
                findings.push((
                    "materials CSV".into(),
                    format!("cannot open materials CSV for invariant check: {e}"),
                ));
                return findings;
            }
        };
        let headers = match rdr.headers() {
            Ok(h) => h.clone(),
            Err(e) => {
                findings.push((
                    "materials CSV".into(),
                    format!("cannot read materials CSV headers: {e}"),
                ));
                return findings;
            }
        };

        let boundary_name_idx = match headers.iter().position(|h| h == "Boundary Name") {
            Some(i) => i,
            None => {
                findings.push(("materials CSV".into(), "no Boundary Name column".into()));
                return findings;
            }
        };
        let boundary_type_idx = match headers.iter().position(|h| h == "Boundary Type") {
            Some(i) => i,
            None => {
                findings.push(("materials CSV".into(), "no Boundary Type column".into()));
                return findings;
            }
        };
        let material_name_idx = match headers.iter().position(|h| h == "Material Name") {
            Some(i) => i,
            None => {
                findings.push(("materials CSV".into(), "no Material Name column".into()));
                return findings;
            }
        };
        let resistance_idx = match headers.iter().position(|h| h == "Resistance (m^2-K/W)") {
            Some(i) => i,
            None => {
                findings.push((
                    "materials CSV".into(),
                    "no Resistance (m^2-K/W) column".into(),
                ));
                return findings;
            }
        };
        let conductivity_idx = match headers.iter().position(|h| h == "Conductivity (W/m-K)") {
            Some(i) => i,
            None => {
                findings.push((
                    "materials CSV".into(),
                    "no Conductivity (W/m-K) column".into(),
                ));
                return findings;
            }
        };

        // Group rows by (boundary_name, variant_prefix) where variant_prefix is
        // the portion of the Boundary Type that excludes the R-value label.
        // This ensures we only compare variants that differ in insulation level,
        // not in construction type or siding material.
        use std::collections::BTreeMap;
        let mut groups: BTreeMap<(String, String), BTreeMap<u32, (f64, f64)>> = BTreeMap::new();
        //     (boundary_name, prefix) → insulation_rank → (resistance, conductivity)

        for result in rdr.records() {
            let record = match result {
                Ok(r) => r,
                Err(_) => continue,
            };
            let material = record.get(material_name_idx).unwrap_or("");
            if !material.contains("STUD AND CAVITY") {
                continue;
            }
            let boundary_name = record.get(boundary_name_idx).unwrap_or("");
            let boundary_type = record.get(boundary_type_idx).unwrap_or("");
            let r_str = record.get(resistance_idx).unwrap_or("");
            let k_str = record.get(conductivity_idx).unwrap_or("");

            if boundary_name.is_empty()
                || boundary_type.is_empty()
                || r_str.is_empty()
                || k_str.is_empty()
            {
                continue;
            }
            let r: f64 = match r_str.parse() {
                Ok(v) => v,
                Err(_) => continue,
            };
            let k: f64 = match k_str.parse() {
                Ok(v) => v,
                Err(_) => continue,
            };

            // Split variant into (prefix, insulation_rank).
            // "Ceiling R-13" → ("Ceiling ", 13)
            // "WoodStud, aluminum siding, R-11" → ("WoodStud, aluminum siding, ", 11)
            // "Uninsulated" → ("", 0)
            // "Minimal" or unrecognised → skip
            let (prefix, rank) = match split_r_variant(boundary_type) {
                Some(v) => v,
                None => continue,
            };

            let key = (boundary_name.to_string(), prefix.to_string());
            groups.entry(key).or_default().insert(rank, (r, k));
        }

        // Check monotonicity within each (boundary_name, prefix) group.
        for ((boundary_name, prefix), variants) in &groups {
            if variants.len() < 2 {
                continue;
            }
            let ordered: Vec<(u32, f64, f64)> = variants
                .iter()
                .map(|(rank, &(r, k))| (*rank, r, k))
                .collect();
            // Already sorted by BTreeMap key.

            for window in ordered.windows(2) {
                let (prev_rank, prev_r, _prev_k) = window[0];
                let (next_rank, next_r, _next_k) = window[1];
                if next_r < prev_r {
                    let group = format!("{boundary_name}/{prefix}");
                    findings.push((
                        group,
                        format!(
                            "non-monotonic stud cavity R-value: rank {prev_rank} \
                             (R={prev_r:.4}) → rank {next_rank} (R={next_r:.4})"
                        ),
                    ));
                }
            }

            // Check conductivities: flag insulated stud-cavity layers with
            // implausibly high k (> 0.5 W/m·K). Uninsulated cavities (rank 0)
            // naturally have higher k due to air convection and are excluded.
            // ASHRAE HoF 2021 Ch.26: still air k ≈ 0.026 W/m·K. An insulated
            // stud cavity typically has k_eff ≈ 0.04–0.10 W/m·K. Values above
            // 0.5 W/m·K for an insulated cavity indicate a back-calculation
            // forced the layer to act as a near-zero-resistance thermal short.
            const MAX_PLAUSIBLE_CAVITY_K: f64 = 0.5;
            for (&rank, &(_r, k)) in variants.iter() {
                if rank > 0 && k > MAX_PLAUSIBLE_CAVITY_K {
                    let group = format!("{boundary_name}/{prefix}");
                    findings.push((
                        group,
                        format!(
                            "insulated stud cavity conductivity {k:.4} W/m·K exceeds \
                             plausible maximum {MAX_PLAUSIBLE_CAVITY_K:.4} W/m·K (rank {rank}); \
                             back-calculation may have produced physically wrong \
                             per-layer properties"
                        ),
                    ));
                }
            }
        }
        findings
    }

    /// Legacy OCHRE two-constant film resistance for a boundary name: the
    /// interior-plus-exterior film sum (OCHRE's frozen films) added to the
    /// LUT's material-only `Assembly R Value` when comparing it with a
    /// film-inclusive declared R.
    ///
    /// Kept as the compatibility wrapper for [`Self::lookup`] and
    /// [`Self::lookup_with_policy`]; production boundary assembly computes
    /// the OpenStudio-HPXML standard film sum per boundary and passes it to
    /// [`Self::lookup_with_standard_films`].
    #[must_use]
    pub fn convention_films(&self, boundary_name: &str) -> f64 {
        if FLOOR_CEILING_BOUNDARIES.contains(&boundary_name) {
            FILM_R_FLOOR_CEILING
        } else {
            FILM_R_WALL_ROOF
        }
    }

    /// Implements OCHRE's `get_boundary_rc_values` matching algorithm.
    ///
    /// Fails closed ([`LutFilterPolicy::FailClosed`]): an unmatched filter,
    /// an ambiguous candidate set, or a minimal-R request that would discard
    /// matched filters returns a typed [`EnvelopeLookupError`] rather than
    /// silently selecting a construction the input did not ask for. Callers
    /// that deliberately preserve the legacy fallback use
    /// [`Self::lookup_with_policy`] with [`LutFilterPolicy::RelaxAndWarn`].
    #[must_use = "the result carries the selected construction's provenance"]
    pub fn lookup(
        &self,
        boundary_name: &str,
        construction_type: Option<&str>,
        finish_type: Option<&str>,
        insulation_details: Option<&str>,
        assembly_r_value: Option<f64>,
    ) -> Result<EnvelopeLookupResult, EnvelopeLookupError> {
        self.lookup_with_policy(
            boundary_name,
            construction_type,
            finish_type,
            insulation_details,
            assembly_r_value,
            LutFilterPolicy::FailClosed,
        )
    }

    /// [`Self::lookup`] with an explicit [`LutFilterPolicy`].
    ///
    /// The pipeline is: validate the input; apply the three filters
    /// case-insensitively and progressively; deduplicate same-`boundary_type`
    /// overlay rows keeping the last CSV row; check the minimal-R sentinel
    /// before a single-row match; then select the row and its material stack.
    /// Row selection uses the legacy [`Self::convention_films`] sum; callers
    /// with a computed standard film sum use
    /// [`Self::lookup_with_standard_films`].
    #[must_use = "the result carries the selected construction's provenance"]
    pub fn lookup_with_policy(
        &self,
        boundary_name: &str,
        construction_type: Option<&str>,
        finish_type: Option<&str>,
        insulation_details: Option<&str>,
        assembly_r_value: Option<f64>,
        policy: LutFilterPolicy,
    ) -> Result<EnvelopeLookupResult, EnvelopeLookupError> {
        self.lookup_with_standard_films(
            boundary_name,
            EnvelopeLookupFilters {
                construction_type,
                finish_type,
                insulation_details,
            },
            assembly_r_value,
            self.convention_films(boundary_name),
            policy,
        )
    }

    /// [`Self::lookup`] with an explicit combined standard film sum
    /// [m^2*K/W] for nearest-row selection, replacing the legacy
    /// [`Self::convention_films`] constants.
    ///
    /// Production boundary assembly computes the OpenStudio-HPXML standard
    /// film sum once per boundary and passes it here so row selection and
    /// layer scaling speak the same film convention as the declared
    /// `AssemblyEffectiveRValue`.
    #[must_use = "the result carries the selected construction's provenance"]
    pub fn lookup_with_standard_films(
        &self,
        boundary_name: &str,
        filters: EnvelopeLookupFilters<'_>,
        assembly_r_value: Option<f64>,
        standard_films_m2_k_w: f64,
        policy: LutFilterPolicy,
    ) -> Result<EnvelopeLookupResult, EnvelopeLookupError> {
        let candidates = self
            .boundary_types
            .get(boundary_name)
            .filter(|rows| !rows.is_empty())
            .ok_or_else(|| EnvelopeLookupError::UnknownBoundaryName {
                boundary_name: boundary_name.to_string(),
            })?;

        if let Some(value) = assembly_r_value
            && !value.is_finite()
        {
            return Err(EnvelopeLookupError::InvalidRValue {
                boundary_name: boundary_name.to_string(),
                value,
            });
        }

        // Step 1: progressive ASCII case-insensitive filtering.
        let mut filtered: Vec<&BoundaryTypeRow> = candidates.iter().collect();
        let mut filter_outcomes: Vec<FilterOutcome> = Vec::new();
        for (column, provided) in [
            (LutFilterColumn::ConstructionType, filters.construction_type),
            (LutFilterColumn::FinishType, filters.finish_type),
            (
                LutFilterColumn::InsulationDetails,
                filters.insulation_details,
            ),
        ] {
            let Some(provided) = provided.filter(|value| !value.trim().is_empty()) else {
                continue;
            };
            if filtered
                .iter()
                .all(|row| column_value(column, row).is_empty())
            {
                filter_outcomes.push(FilterOutcome::ColumnUnused {
                    column,
                    provided: provided.to_string(),
                });
                continue;
            }
            let narrowed: Vec<&BoundaryTypeRow> = filtered
                .iter()
                .filter(|row| column_value(column, row).eq_ignore_ascii_case(provided))
                .copied()
                .collect();
            if narrowed.is_empty() {
                let available_in_scope = sorted_column_values(&filtered, column);
                match policy {
                    LutFilterPolicy::FailClosed => {
                        return Err(EnvelopeLookupError::UnmatchedFilter {
                            boundary_name: boundary_name.to_string(),
                            column,
                            requested: provided.to_string(),
                            available_in_scope,
                            matched_filters: matched_filters(&filter_outcomes),
                        });
                    }
                    LutFilterPolicy::RelaxAndWarn => {
                        filter_outcomes.push(FilterOutcome::NoMatch {
                            column,
                            requested: provided.to_string(),
                            available_in_scope,
                        });
                    }
                }
            } else {
                filter_outcomes.push(FilterOutcome::Matched {
                    column,
                    value: provided.to_string(),
                    remaining_rows: narrowed.len(),
                });
                filtered = narrowed;
            }
        }

        // Step 2: collapse same-`boundary_type` overlay rows, last CSV row wins.
        let (deduped, shadowed_by_type) = deduplicate_by_boundary_type(&filtered);

        // Steps 3 and 4: select the winning row.
        let (winner, selection) = if let Some(r_val) = assembly_r_value
            && r_val >= HIGH_R_CLAMP_THRESHOLD_M2_K_W
        {
            let bypassed_filters = matched_filters(&filter_outcomes);
            if policy == LutFilterPolicy::FailClosed && !bypassed_filters.is_empty() {
                return Err(EnvelopeLookupError::HighRFilterBypass {
                    boundary_name: boundary_name.to_string(),
                    requested_r_m2_k_w: r_val,
                    bypassed_filters,
                });
            }
            // The sentinel is checked before a single-row match and selects
            // against the full post-dedup group, not the narrowed set.
            let full: Vec<&BoundaryTypeRow> = candidates.iter().collect();
            let (full_deduped, _) = deduplicate_by_boundary_type(&full);
            let (tied, _) = nearest_rows(
                &full_deduped,
                standard_films_m2_k_w,
                HIGH_R_CLAMP_TARGET_M2_K_W,
            );
            (
                pool_head(&tied, boundary_name)?,
                RowSelection::HighRMinimalFallback {
                    requested_r_m2_k_w: r_val,
                    clamped_target_r_m2_k_w: HIGH_R_CLAMP_TARGET_M2_K_W,
                    bypassed_filters,
                },
            )
        } else if deduped.len() == 1 {
            let row = pool_head(&deduped, boundary_name)?;
            let shadowed_rows = shadowed_by_type
                .get(&row.boundary_type)
                .cloned()
                .unwrap_or_default();
            let selection = if shadowed_rows.is_empty() {
                RowSelection::ExactSingleRow
            } else {
                RowSelection::OverlayLastRow { shadowed_rows }
            };
            (row, selection)
        } else if let Some(r_val) = assembly_r_value {
            let (tied, delta_r_m2_k_w) = nearest_rows(&deduped, standard_films_m2_k_w, r_val);
            let winner = pool_head(&tied, boundary_name)?;
            let tied_rows: Vec<LutRowRef> = tied.iter().map(|row| lut_row_ref(row)).collect();
            if tied.len() == 1 || self.tied_rows_equivalent(boundary_name, &tied) {
                (
                    winner,
                    RowSelection::NearestR {
                        target_r_m2_k_w: r_val,
                        delta_r_m2_k_w,
                        tied_rows,
                    },
                )
            } else {
                match policy {
                    LutFilterPolicy::FailClosed => {
                        return Err(EnvelopeLookupError::AmbiguousRows {
                            boundary_name: boundary_name.to_string(),
                            r_hint: Some(r_val),
                            candidate_rows: tied_rows,
                        });
                    }
                    LutFilterPolicy::RelaxAndWarn => (
                        winner,
                        RowSelection::AmbiguousRTie {
                            target_r_m2_k_w: r_val,
                            delta_r_m2_k_w,
                            tied_rows,
                        },
                    ),
                }
            }
        } else {
            let candidate_rows: Vec<LutRowRef> =
                deduped.iter().map(|row| lut_row_ref(row)).collect();
            match policy {
                LutFilterPolicy::FailClosed => {
                    return Err(EnvelopeLookupError::AmbiguousRows {
                        boundary_name: boundary_name.to_string(),
                        r_hint: None,
                        candidate_rows,
                    });
                }
                LutFilterPolicy::RelaxAndWarn => (
                    deduped.last().copied().ok_or_else(|| {
                        EnvelopeLookupError::UnknownBoundaryName {
                            boundary_name: boundary_name.to_string(),
                        }
                    })?,
                    RowSelection::AmbiguousLastRow { candidate_rows },
                ),
            }
        };

        // Step 5: material lookup.
        let mat_rows = self
            .materials
            .get(&(boundary_name.to_string(), winner.boundary_type.clone()))
            .filter(|rows| !rows.is_empty())
            .ok_or_else(|| EnvelopeLookupError::MissingMaterials {
                row: lut_row_ref(winner),
            })?;

        let layers: Vec<PrecomputedLayer> = mat_rows
            .iter()
            .map(|m| PrecomputedLayer {
                resistance_m2_k_w: m.resistance,
                capacitance_kj_m2_k: m.capacitance,
                thickness_m: m.thickness_m,
            })
            .collect();

        Ok(EnvelopeLookupResult {
            layers,
            provenance: EnvelopeLutProvenance {
                row: lut_row_ref(winner),
                selection,
                filter_outcomes,
            },
        })
    }

    /// Whether every tied row names the same construction physically:
    /// identical raw `Assembly R Value` bits and an identical ordered
    /// `(resistance, capacitance, thickness_m)` material stack.
    fn tied_rows_equivalent(&self, boundary_name: &str, rows: &[&BoundaryTypeRow]) -> bool {
        let Some(first) = rows.first() else {
            return true;
        };
        let first_bits = first.assembly_r_value.to_bits();
        let first_stack = self.material_stack(boundary_name, first);
        rows.iter().all(|row| {
            row.assembly_r_value.to_bits() == first_bits
                && self.material_stack(boundary_name, row) == first_stack
        })
    }

    /// The ordered material stack of one row, empty when none is loaded.
    fn material_stack(
        &self,
        boundary_name: &str,
        row: &BoundaryTypeRow,
    ) -> Vec<(f64, f64, Option<f64>)> {
        self.materials
            .get(&(boundary_name.to_string(), row.boundary_type.clone()))
            .map(|rows| {
                rows.iter()
                    .map(|m| (m.resistance, m.capacitance, m.thickness_m))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn load_boundary_types(
        path: &Path,
        swap: Option<(&Path, &str)>,
    ) -> Result<HashMap<String, Vec<BoundaryTypeRow>>, EnvelopeLutError> {
        // Parse from the source bytes, not through `csv_reader`: a row's
        // physical line is derived from those same bytes below, and one
        // in-memory source keeps the two consistent.
        let source = lut_source_bytes(path, swap)?;
        // Physical line provenance over the same bytes the reader reads; the
        // shared index owns the CRLF/CR/blank-line rationale.
        let lines = crate::schedule::PhysicalLineIndex::new(&source);
        let mut rdr = csv::Reader::from_reader(std::io::Cursor::new(&source[..]));
        let headers = rdr
            .headers()
            .map_err(|e| EnvelopeLutError::CsvParse {
                path: path.to_path_buf(),
                reason: e.to_string(),
            })?
            .clone();

        let mut map: HashMap<String, Vec<BoundaryTypeRow>> = HashMap::new();
        for result in rdr.records() {
            let record = result.map_err(|e| EnvelopeLutError::CsvParse {
                path: path.to_path_buf(),
                reason: e.to_string(),
            })?;
            // The record's physical 1-based line, so a preceding record
            // containing quoted newlines cannot shift it. The shared
            // `PhysicalLineIndex` owns the CRLF/CR/blank-line rationale.
            let csv_line = record.position().map_or(0, |pos| lines.line_at(pos.byte()));
            let mut row: BoundaryTypeRow =
                record
                    .deserialize(Some(&headers))
                    .map_err(|e| EnvelopeLutError::CsvParse {
                        path: path.to_path_buf(),
                        reason: e.to_string(),
                    })?;
            row.csv_line = csv_line;
            map.entry(row.boundary_name.clone()).or_default().push(row);
        }
        Ok(map)
    }

    /// Parse `Envelope Materials.csv` into a `(boundary name, boundary type)`
    /// to ordered-layer map.
    ///
    /// Layers append per key, so two rows sharing a key contribute two layers
    /// to one stack rather than replacing one another. An overlay that
    /// replaces a construction must therefore replace the whole key block or
    /// introduce a distinct `Boundary Type`.
    fn load_materials(
        path: &Path,
        swap: Option<(&Path, &str)>,
    ) -> Result<HashMap<(String, String), Vec<MaterialRow>>, EnvelopeLutError> {
        let mut rdr = csv_reader(path, swap)?;

        let mut map: HashMap<(String, String), Vec<MaterialRow>> = HashMap::new();
        for result in rdr.deserialize() {
            let row: MaterialRow = result.map_err(|e| EnvelopeLutError::CsvParse {
                path: path.to_path_buf(),
                reason: e.to_string(),
            })?;
            let key = (row.boundary_name.clone(), row.boundary_type.clone());
            map.entry(key).or_default().push(row);
        }
        Ok(map)
    }

    /// Parse `Envelope Boundaries.csv` into a [`BoundaryLookupKey`] to boundary-name map.
    fn load_boundaries(
        path: &Path,
        swap: Option<(&Path, &str)>,
    ) -> Result<HashMap<BoundaryLookupKey, String>, EnvelopeLutError> {
        let mut rdr = csv_reader(path, swap)?;

        let mut map: HashMap<BoundaryLookupKey, String> = HashMap::new();
        for result in rdr.deserialize() {
            let row: BoundaryRow = result.map_err(|e| EnvelopeLutError::CsvParse {
                path: path.to_path_buf(),
                reason: e.to_string(),
            })?;

            let ext = match zone_label_to_type(&row.exterior_zone_label) {
                Some(z) => z,
                None => {
                    tracing::warn!(
                        label = %row.exterior_zone_label,
                        boundary = %row.boundary_name,
                        "unrecognized exterior zone label in Envelope Boundaries.csv; skipping row"
                    );
                    continue;
                }
            };
            let int = match zone_label_to_type(&row.interior_zone_label) {
                Some(z) => z,
                None => {
                    tracing::warn!(
                        label = %row.interior_zone_label,
                        boundary = %row.boundary_name,
                        "unrecognized interior zone label in Envelope Boundaries.csv; skipping row"
                    );
                    continue;
                }
            };
            let (class, boundary_type, floor_or_ceiling) =
                match classify_boundary_row(&row.boundary_name) {
                    Some(classified) => classified,
                    None => continue,
                };

            // The furniture masses are not resolved through the map (the
            // parser stamps their names explicitly); the `Furniture` class
            // exists so their names never shadow the same-zone `Standard`
            // rows. Only the resolvable Standard and Party rows are indexed.
            if class == BoundarySurfaceClass::Furniture {
                continue;
            }

            let key = BoundaryLookupKey {
                class,
                boundary_type,
                interior_zone: int,
                exterior_zone: ext,
                floor_or_ceiling,
            };
            if let Some(previous) = map.insert(key.clone(), row.boundary_name.clone()) {
                return Err(EnvelopeLutError::DuplicateBoundaryKey {
                    path: path.to_path_buf(),
                    key: Box::new(key),
                    previous,
                    new: row.boundary_name.clone(),
                });
            }
        }
        Ok(map)
    }
}

/// The value of `column` on `row`.
fn column_value(column: LutFilterColumn, row: &BoundaryTypeRow) -> &str {
    match column {
        LutFilterColumn::ConstructionType => &row.construction_type,
        LutFilterColumn::FinishType => &row.finish_type,
        LutFilterColumn::InsulationDetails => &row.insulation_details,
    }
}

/// The unique non-empty values `column` takes across `rows`, sorted.
fn sorted_column_values(rows: &[&BoundaryTypeRow], column: LutFilterColumn) -> Vec<String> {
    rows.iter()
        .map(|row| column_value(column, row))
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// The filters that narrowed the candidate set, in application order.
fn matched_filters(outcomes: &[FilterOutcome]) -> Vec<(LutFilterColumn, String)> {
    outcomes
        .iter()
        .filter_map(|outcome| match outcome {
            FilterOutcome::Matched { column, value, .. } => Some((*column, value.clone())),
            FilterOutcome::ColumnUnused { .. } | FilterOutcome::NoMatch { .. } => None,
        })
        .collect()
}

/// A row's identity for provenance.
fn lut_row_ref(row: &BoundaryTypeRow) -> LutRowRef {
    LutRowRef {
        csv_line: row.csv_line,
        boundary_name: row.boundary_name.clone(),
        boundary_type: row.boundary_type.clone(),
        assembly_r_value_m2_k_w: row.assembly_r_value,
    }
}

/// Collapse rows sharing a `boundary_type`, keeping the last CSV row per
/// type and recording the earlier rows it shadowed.
fn deduplicate_by_boundary_type<'a>(
    rows: &[&'a BoundaryTypeRow],
) -> (Vec<&'a BoundaryTypeRow>, HashMap<String, Vec<LutRowRef>>) {
    let mut last_index: HashMap<&str, usize> = HashMap::new();
    for (idx, row) in rows.iter().enumerate() {
        last_index.insert(row.boundary_type.as_str(), idx);
    }
    let mut kept = Vec::new();
    let mut shadowed: HashMap<String, Vec<LutRowRef>> = HashMap::new();
    for (idx, row) in rows.iter().enumerate() {
        if last_index.get(row.boundary_type.as_str()).copied() == Some(idx) {
            kept.push(*row);
        } else {
            shadowed
                .entry(row.boundary_type.clone())
                .or_default()
                .push(lut_row_ref(row));
        }
    }
    (kept, shadowed)
}

/// The rows whose film-inclusive R is nearest `target_r`, in CSV order,
/// together with the smallest distance.
fn nearest_rows<'a>(
    rows: &[&'a BoundaryTypeRow],
    film_r: f64,
    target_r: f64,
) -> (Vec<&'a BoundaryTypeRow>, f64) {
    let mut best = f64::INFINITY;
    let mut tied: Vec<&'a BoundaryTypeRow> = Vec::new();
    for &row in rows {
        let dist = ((row.assembly_r_value + film_r) - target_r).abs();
        if dist < best {
            best = dist;
            tied.clear();
            tied.push(row);
        } else if dist == best {
            tied.push(row);
        }
    }
    (tied, best)
}

/// The first row of a candidate pool. The pool is non-empty by construction
/// (it starts from a non-empty `boundary_types` entry and every step narrows
/// or preserves it), so this fails closed on the unreachable empty case
/// rather than panicking.
fn pool_head<'a>(
    rows: &[&'a BoundaryTypeRow],
    boundary_name: &str,
) -> Result<&'a BoundaryTypeRow, EnvelopeLookupError> {
    rows.first()
        .copied()
        .ok_or_else(|| EnvelopeLookupError::UnknownBoundaryName {
            boundary_name: boundary_name.to_string(),
        })
}

/// Classify one `Envelope Boundaries.csv` boundary name into its surface
/// class, HPXML boundary type, and floor/ceiling orientation.
///
/// Party rows carry the modelled zone on both CSV sides, so they are keyed
/// by the `Party` class (the modelled zone is the key's zone on both slots)
/// rather than colliding with the ordinary `Interior Wall` row. Furniture
/// rows are keyed by the `Furniture` class so they never shadow the ordinary
/// `Interior Wall` entry. Everything else is `Standard` with the type its
/// name implies.
fn classify_boundary_row(
    name: &str,
) -> Option<(BoundarySurfaceClass, BoundaryType, Option<FloorOrCeiling>)> {
    let classified = match name {
        "Adjacent Wall" | "Adjacent Attic Wall" | "Adjacent Garage Wall" => {
            (BoundarySurfaceClass::Party, BoundaryType::Wall, None)
        }
        "Adjacent Floor" => (
            BoundarySurfaceClass::Party,
            BoundaryType::Floor,
            Some(FloorOrCeiling::Floor),
        ),
        "Adjacent Ceiling" => (
            BoundarySurfaceClass::Party,
            BoundaryType::Floor,
            Some(FloorOrCeiling::Ceiling),
        ),
        "Adjacent Foundation Wall" => (
            BoundarySurfaceClass::Party,
            BoundaryType::FoundationWall,
            None,
        ),
        "Adjacent Rim Joist" => (BoundarySurfaceClass::Party, BoundaryType::RimJoist, None),
        "Indoor Furniture" | "Foundation Furniture" | "Attic Furniture" | "Garage Furniture" => {
            (BoundarySurfaceClass::Furniture, BoundaryType::Wall, None)
        }
        other => (
            BoundarySurfaceClass::Standard,
            boundary_type_from_boundary_name(other)?,
            None,
        ),
    };
    Some(classified)
}

// ── Boundary name resolution ────────────────────────────────────────────────

/// Map HPXML boundary type + zone info to OCHRE boundary name.
///
/// Returns `None` for unmapped combinations (e.g. Window, which has its own
/// U-factor path). An adjacent (adiabatic) party surface resolves through
/// `adjacent_boundary_name`; `floor_or_ceiling` separates an adjacent
/// `Floor` from an adjacent `Ceiling`. Same-zone pairs resolve only for the
/// conditioned partition wall; every other same-zone pair fails closed
/// because the furniture masses carry explicit names.
pub fn resolve_boundary_name(
    boundary_type: &BoundaryType,
    interior_zone: Option<&ZoneType>,
    exterior_zone: Option<&ZoneType>,
    floor_or_ceiling: Option<FloorOrCeiling>,
) -> Option<&'static str> {
    // Use sensible defaults when zones are missing -- OCHRE infers these
    // from boundary type conventions.
    let default_int = ZoneType::Conditioned;
    let default_ext = default_exterior_zone(boundary_type);
    let int = interior_zone.unwrap_or(&default_int);
    let ext = exterior_zone.unwrap_or(&default_ext);

    // Adjacent (adiabatic) boundaries -- multifamily party walls/floors.
    // Checked before the same-zone guard so an Adjacent/Adjacent pair still
    // resolves as a party surface rather than taking the same-zone branch.
    if *int == ZoneType::Adjacent || *ext == ZoneType::Adjacent {
        let other = if *int == ZoneType::Adjacent { ext } else { int };
        return adjacent_boundary_name(boundary_type, other, floor_or_ceiling);
    }

    // Same-zone boundaries: the conditioned partition wall is the only
    // construction the CSV carries for a modelled-zone pair; furniture and
    // every other same-zone pair fail closed.
    if int == ext {
        return match (boundary_type, int) {
            (BoundaryType::Wall, ZoneType::Conditioned) => Some("Interior Wall"),
            _ => None,
        };
    }

    match boundary_type {
        BoundaryType::Wall => match (int, ext) {
            (ZoneType::Conditioned, ZoneType::Outdoor) => Some("Exterior Wall"),
            (ZoneType::Attic, ZoneType::Outdoor) => Some("Attic Wall"),
            (ZoneType::Garage, ZoneType::Outdoor) => Some("Garage Wall"),
            (ZoneType::Garage, ZoneType::Conditioned)
            | (ZoneType::Conditioned, ZoneType::Garage) => Some("Garage Attached Wall"),
            (ZoneType::Foundation, ZoneType::Outdoor) => Some("Foundation Wall (Walkout)"),
            _ => {
                // wildcard catch-all — unrecognized zone pair; falls back to
                // Exterior Wall as the least-wrong generic default for walls.
                let result = "Exterior Wall";
                tracing::warn!(
                    boundary_type = ?boundary_type,
                    interior_zone = ?int,
                    exterior_zone = ?ext,
                    fallback = %result,
                    "Unrecognized boundary mapping; falling back to hardcoded default"
                );
                Some(result)
            }
        },
        BoundaryType::Roof => match (int, ext) {
            (ZoneType::Attic, ZoneType::Outdoor) => Some("Attic Roof"),
            (ZoneType::Garage, ZoneType::Outdoor) => Some("Garage Roof"),
            (ZoneType::Conditioned, ZoneType::Outdoor) => Some("Roof"),
            _ => Some("Attic Roof"),
        },
        BoundaryType::Floor => match (int, ext) {
            (ZoneType::Conditioned, ZoneType::Attic) => Some("Attic Floor"),
            (ZoneType::Conditioned, ZoneType::Foundation) => Some("Foundation Ceiling"),
            (ZoneType::Conditioned, ZoneType::Garage) => Some("Garage Interior Ceiling"),
            (ZoneType::Garage, ZoneType::Attic) => Some("Garage Ceiling"),
            (ZoneType::Conditioned, ZoneType::Outdoor) => Some("Raised Floor"),
            _ => Some("Attic Floor"),
        },
        BoundaryType::Slab => match (int, ext) {
            (ZoneType::Foundation, _) => Some("Foundation Floor"),
            (ZoneType::Conditioned, _) => Some("Floor"),
            (ZoneType::Garage, _) => Some("Garage Floor"),
            _ => Some("Foundation Floor"),
        },
        BoundaryType::FoundationWall => Some("Foundation Wall"),
        BoundaryType::RimJoist => Some("Rim Joist"),
        BoundaryType::Door => match (int, ext) {
            (ZoneType::Garage, ZoneType::Outdoor) => Some("Garage Door"),
            _ => Some("Door"),
        },
        BoundaryType::Window | BoundaryType::Skylight | BoundaryType::Other(_) => None,
    }
}

/// OCHRE's inferred exterior zone for a boundary type whose HPXML omits
/// `<ExteriorAdjacentTo>`.
fn default_exterior_zone(boundary_type: &BoundaryType) -> ZoneType {
    match boundary_type {
        BoundaryType::Roof | BoundaryType::Wall | BoundaryType::Door | BoundaryType::RimJoist => {
            ZoneType::Outdoor
        }
        BoundaryType::Slab | BoundaryType::FoundationWall => ZoneType::Ground,
        BoundaryType::Floor => ZoneType::Attic,
        _ => ZoneType::Outdoor,
    }
}

/// The OCHRE party construction for an adiabatic surface, given the
/// non-adjacent modelled zone (`other`) and the surface orientation.
fn adjacent_boundary_name(
    boundary_type: &BoundaryType,
    other: &ZoneType,
    floor_or_ceiling: Option<FloorOrCeiling>,
) -> Option<&'static str> {
    match (boundary_type, other) {
        (BoundaryType::Wall, ZoneType::Attic) => Some("Adjacent Attic Wall"),
        (BoundaryType::Wall, ZoneType::Garage) => Some("Adjacent Garage Wall"),
        (BoundaryType::Wall, _) => Some("Adjacent Wall"),
        (BoundaryType::Floor, _) => match floor_or_ceiling {
            Some(FloorOrCeiling::Floor) => Some("Adjacent Floor"),
            Some(FloorOrCeiling::Ceiling) => Some("Adjacent Ceiling"),
            None => None,
        },
        (BoundaryType::Roof, _) => Some("Adjacent Ceiling"),
        (BoundaryType::FoundationWall, _) => Some("Adjacent Foundation Wall"),
        (BoundaryType::RimJoist, _) => Some("Adjacent Rim Joist"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hpxml::{BoundaryType, ZoneType};

    #[test]
    fn raised_floor_boundary_name() {
        assert_eq!(
            resolve_boundary_name(
                &BoundaryType::Floor,
                Some(&ZoneType::Conditioned),
                Some(&ZoneType::Outdoor),
                None,
            ),
            Some("Raised Floor")
        );
    }

    #[test]
    fn attic_floor_boundary_name() {
        assert_eq!(
            resolve_boundary_name(
                &BoundaryType::Floor,
                Some(&ZoneType::Conditioned),
                Some(&ZoneType::Attic),
                None,
            ),
            Some("Attic Floor")
        );
    }

    #[test]
    fn foundation_ceiling_boundary_name() {
        assert_eq!(
            resolve_boundary_name(
                &BoundaryType::Floor,
                Some(&ZoneType::Conditioned),
                Some(&ZoneType::Foundation),
                None,
            ),
            Some("Foundation Ceiling")
        );
    }

    #[test]
    fn slab_on_grade_boundary_name() {
        assert_eq!(
            resolve_boundary_name(
                &BoundaryType::Slab,
                Some(&ZoneType::Conditioned),
                Some(&ZoneType::Ground),
                None,
            ),
            Some("Floor")
        );
    }

    #[test]
    fn foundation_wall_boundary_name() {
        assert_eq!(
            resolve_boundary_name(
                &BoundaryType::FoundationWall,
                Some(&ZoneType::Foundation),
                Some(&ZoneType::Ground),
                None,
            ),
            Some("Foundation Wall")
        );
    }

    #[test]
    fn window_returns_none() {
        assert_eq!(
            resolve_boundary_name(
                &BoundaryType::Window,
                Some(&ZoneType::Conditioned),
                Some(&ZoneType::Outdoor),
                None,
            ),
            None
        );
    }

    #[test]
    fn skylight_returns_none() {
        // Skylights, like windows, bypass the LUT and use the Window struct's
        // U-factor/SHGC code path (EnergyPlus Simple Window Model Step 1).
        assert_eq!(
            resolve_boundary_name(
                &BoundaryType::Skylight,
                Some(&ZoneType::Conditioned),
                Some(&ZoneType::Outdoor),
                None,
            ),
            None
        );
        // Attic skylight also returns None
        assert_eq!(
            resolve_boundary_name(
                &BoundaryType::Skylight,
                Some(&ZoneType::Attic),
                Some(&ZoneType::Outdoor),
                None,
            ),
            None
        );
    }

    /// The shipped LUT's CSV-derived boundary names must agree with the
    /// hardcoded mapping on every `Standard` and `Party` key the CSV carries
    /// (the runtime check moved here: the shipped data is static). The party
    /// rows are the seven `Adjacent*` constructions; the conditioned
    /// partition wall is the one same-zone `Standard` entry.
    #[test]
    fn shipped_lut_names_match_hardcoded_mapping() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("python/hares/defaults")
            .join("envelope");
        let lut = EnvelopeLookup::load(&dir).expect("shipped envelope LUT loads");
        let findings = lut.check_csv_vs_hardcoded_consistency();
        assert!(
            findings.is_empty(),
            "shipped envelope LUT names must match the hardcoded mapping: {findings:?}"
        );
    }

    /// The party rows resolve from the CSV through the `Party` class, and the
    /// adjacent floor/ceiling rows stay distinct by `floor_or_ceiling`.
    #[test]
    fn adjacent_rows_resolve_through_the_party_class() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("python/hares/defaults")
            .join("envelope");
        let lut = EnvelopeLookup::load(&dir).expect("shipped envelope LUT loads");
        let conditioned = Some(&ZoneType::Conditioned);
        let attic = Some(&ZoneType::Attic);
        let garage = Some(&ZoneType::Garage);
        let foundation = Some(&ZoneType::Foundation);
        assert_eq!(
            lut.resolve_name(
                &BoundaryType::Wall,
                conditioned,
                Some(&ZoneType::Adjacent),
                None,
            ),
            Some("Adjacent Wall")
        );
        assert_eq!(
            lut.resolve_name(&BoundaryType::Wall, attic, Some(&ZoneType::Adjacent), None),
            Some("Adjacent Attic Wall")
        );
        assert_eq!(
            lut.resolve_name(&BoundaryType::Wall, garage, Some(&ZoneType::Adjacent), None,),
            Some("Adjacent Garage Wall")
        );
        assert_eq!(
            lut.resolve_name(
                &BoundaryType::Floor,
                conditioned,
                Some(&ZoneType::Adjacent),
                Some(FloorOrCeiling::Floor),
            ),
            Some("Adjacent Floor")
        );
        assert_eq!(
            lut.resolve_name(
                &BoundaryType::Floor,
                conditioned,
                Some(&ZoneType::Adjacent),
                Some(FloorOrCeiling::Ceiling),
            ),
            Some("Adjacent Ceiling")
        );
        // An adjacent Floor without its orientation cannot name a
        // construction: the caller must fail closed, not guess.
        assert_eq!(
            lut.resolve_name(
                &BoundaryType::Floor,
                conditioned,
                Some(&ZoneType::Adjacent),
                None,
            ),
            None
        );
        assert_eq!(
            lut.resolve_name(
                &BoundaryType::FoundationWall,
                foundation,
                Some(&ZoneType::Adjacent),
                None,
            ),
            Some("Adjacent Foundation Wall")
        );
        assert_eq!(
            lut.resolve_name(
                &BoundaryType::RimJoist,
                foundation,
                Some(&ZoneType::Adjacent),
                None,
            ),
            Some("Adjacent Rim Joist")
        );
    }

    /// A duplicate CSV key is a hard error naming the path and both rows,
    /// never a silent overwrite.
    #[test]
    fn duplicate_boundary_key_is_an_error() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let env_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("python/hares/defaults")
            .join("envelope");
        for file_name in &["Envelope Boundary Types.csv", "Envelope Materials.csv"] {
            std::fs::copy(env_dir.join(file_name), dir.path().join(file_name))
                .expect("copy required CSV");
        }
        let boundaries = "\
Boundary Name,Boundary Label,Exterior Zone Label,Interior Zone Label
Exterior Wall,EW,EXT,LIV
Exterior Wall,EW2,EXT,LIV
";
        std::fs::write(dir.path().join("Envelope Boundaries.csv"), boundaries).expect("write CSV");
        let err = EnvelopeLookup::load(dir.path()).expect_err("a duplicate key must fail the load");
        match err {
            EnvelopeLutError::DuplicateBoundaryKey {
                previous, new, key, ..
            } => {
                assert_eq!(previous, "Exterior Wall");
                assert_eq!(new, "Exterior Wall");
                assert_eq!(key.class, BoundarySurfaceClass::Standard);
            }
            other => panic!("expected DuplicateBoundaryKey, got {other:?}"),
        }
    }

    /// The shipped materials LUT must keep its known per-layer property set:
    /// the per-layer R values are back-calculated from assembly R-values, so
    /// several variant groups are legitimately non-monotonic and a few
    /// insulated cavities exceed the plausible conductivity threshold. The
    /// runtime check moved here; the pinned (group, count) summary fails when
    /// a data edit changes the LUT's derived per-layer properties.
    #[test]
    fn shipped_lut_materials_monotone_and_plausible() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("python/hares/defaults")
            .join("envelope");
        let lut = EnvelopeLookup::load(&dir).expect("shipped envelope LUT loads");
        let findings = lut.check_material_invariants(&dir.join("Envelope Materials.csv"));

        let mut by_group: std::collections::BTreeMap<String, usize> =
            std::collections::BTreeMap::new();
        for (group, _finding) in &findings {
            *by_group.entry(group.clone()).or_default() += 1;
        }
        let expected: &[(&str, usize)] = &[
            ("Attic Floor/", 2),
            ("Exterior Wall/WoodStud, aluminum siding, ", 1),
            ("Exterior Wall/WoodStud, asbestos siding, ", 1),
            ("Exterior Wall/WoodStud, brick veneer, ", 1),
            ("Exterior Wall/WoodStud, composite shingle siding, ", 1),
            ("Exterior Wall/WoodStud, fiber cement siding, ", 1),
            ("Exterior Wall/WoodStud, stucco, ", 1),
            ("Exterior Wall/WoodStud, vinyl siding, ", 1),
            ("Exterior Wall/WoodStud, wood siding, ", 1),
            ("Garage Attached Wall/WoodStud, brick veneer, ", 1),
            (
                "Garage Attached Wall/WoodStud, composite shingle siding, ",
                1,
            ),
            ("Garage Attached Wall/WoodStud, stucco, ", 1),
            ("Garage Attached Wall/WoodStud, vinyl siding, ", 1),
            ("Garage Attached Wall/WoodStud, wood siding, ", 2),
            ("Rim Joist/aluminum siding, ", 1),
            ("Rim Joist/asbestos siding, ", 1),
            ("Rim Joist/brick veneer, ", 1),
            ("Rim Joist/composite shingle siding, ", 1),
            ("Rim Joist/fiber cement siding, ", 1),
            ("Rim Joist/none, ", 1),
            ("Rim Joist/stucco, ", 1),
            ("Rim Joist/vinyl siding, ", 1),
            ("Rim Joist/wood siding, ", 1),
            ("Roof/asphalt or fiberglass shingles, Finished, ", 3),
            ("Roof/metal surfacing, Finished, ", 3),
            ("Roof/slate or tile shingles, Finished, ", 3),
            ("Roof/wood shingles or shakes, Finished, ", 3),
        ];
        let actual: Vec<(String, usize)> = by_group.into_iter().collect();
        let expected: Vec<(String, usize)> = expected
            .iter()
            .map(|(g, n)| ((*g).to_string(), *n))
            .collect();
        assert_eq!(
            actual, expected,
            "shipped envelope materials findings changed: {findings:?}"
        );
    }
}
