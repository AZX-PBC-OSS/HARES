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

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use thiserror::Error;

use crate::hpxml::building::{BoundaryType, FloorOrCeiling, ZoneType};

// ── Error type ──────────────────────────────────────────────────────────────

/// The CSV reader for one LUT file: the replacement's content when the
/// path is the swapped one, else the base file.
fn csv_reader(
    path: &Path,
    swap: Option<(&Path, &str)>,
) -> Result<csv::Reader<Box<dyn std::io::Read>>, EnvelopeLutError> {
    match swap {
        Some((swapped, content)) if swapped == path => Ok(csv::Reader::from_reader(Box::new(
            std::io::Cursor::new(content.to_string()),
        ))),
        _ => csv::Reader::from_path(path)
            .map_err(|e| EnvelopeLutError::CsvParse {
                path: path.to_path_buf(),
                reason: e.to_string(),
            })
            .map(|rdr| {
                let inner: Box<dyn std::io::Read> = Box::new(rdr.into_inner());
                csv::Reader::from_reader(inner)
            }),
    }
}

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
#[derive(Debug, Clone)]
pub struct PrecomputedLayer {
    pub resistance_m2_k_w: f64,
    pub capacitance_kj_m2_k: f64,
    /// The row's material thickness (m) when the CSV declares one; `None`
    /// for a fixture whose `Thickness (m)` column is absent.
    pub thickness_m: Option<f64>,
}

/// Result of an envelope LUT lookup.
#[derive(Debug, Clone)]
pub struct EnvelopeLookupResult {
    pub layers: Vec<PrecomputedLayer>,
    pub matched_boundary_type: String,
    pub matched_r_value: f64,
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

    /// The row-selection convention's film resistance for a boundary
    /// name: the interior-plus-exterior film sum (OCHRE's frozen films)
    /// added to the LUT's material-only `Assembly R Value` when comparing
    /// it with a film-inclusive declared R. The declared
    /// assembly R speaks this same convention - HPXML's assembly R-value
    /// includes the standard films - so the opaque-R precedence's
    /// scaling (`k`, the numeric-fixes ledger's opaque-R precedence
    /// entry) and its film-sum error use it, and `lookup` uses it for
    /// the nearest-row match.
    #[must_use]
    pub fn convention_films(&self, boundary_name: &str) -> f64 {
        if FLOOR_CEILING_BOUNDARIES.contains(&boundary_name) {
            FILM_R_FLOOR_CEILING
        } else {
            FILM_R_WALL_ROOF
        }
    }

    /// Implements OCHRE's `get_boundary_rc_values` matching algorithm.
    pub fn lookup(
        &self,
        boundary_name: &str,
        construction_type: Option<&str>,
        finish_type: Option<&str>,
        insulation_details: Option<&str>,
        assembly_r_value: Option<f64>,
    ) -> Option<EnvelopeLookupResult> {
        let candidates = self.boundary_types.get(boundary_name)?;
        if candidates.is_empty() {
            return None;
        }

        // Progressive filtering
        let mut filtered: Vec<&BoundaryTypeRow> = candidates.iter().collect();

        if let Some(ct) = construction_type
            && !ct.is_empty()
        {
            let narrowed: Vec<_> = filtered
                .iter()
                .filter(|r| r.construction_type == ct)
                .copied()
                .collect();
            if !narrowed.is_empty() {
                filtered = narrowed;
            }
        }

        if let Some(ft) = finish_type
            && !ft.is_empty()
        {
            let narrowed: Vec<_> = filtered
                .iter()
                .filter(|r| r.finish_type == ft)
                .copied()
                .collect();
            if !narrowed.is_empty() {
                filtered = narrowed;
            }
        }

        if let Some(ins) = insulation_details
            && !ins.is_empty()
        {
            let narrowed: Vec<_> = filtered
                .iter()
                .filter(|r| r.insulation_details == ins)
                .copied()
                .collect();
            if !narrowed.is_empty() {
                filtered = narrowed;
            }
        }

        if filtered.is_empty() {
            return None;
        }

        let matched = if filtered.len() == 1 {
            filtered[0]
        } else if let Some(r_val) = assembly_r_value {
            // OCHRE clamps R >= 17.6 m²·K/W (100 IP) to ~88 m²·K/W (500 IP) for "Minimal" boundaries.
            // When clamping, clear all type filters so the Minimal row is reachable.
            let mut r_val = r_val;
            if r_val >= 17.6 {
                filtered = candidates.iter().collect();
                r_val = 88.0;
            }

            let film_r = self.convention_films(boundary_name);

            // Find closest adjusted R-value
            filtered
                .iter()
                .min_by(|a, b| {
                    let da = ((a.assembly_r_value + film_r) - r_val).abs();
                    let db = ((b.assembly_r_value + film_r) - r_val).abs();
                    da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
                })
                .copied()?
        } else {
            filtered[0]
        };

        // Extract material layers
        let key = (boundary_name.to_string(), matched.boundary_type.clone());
        let mat_rows = self.materials.get(&key)?;
        if mat_rows.is_empty() {
            return None;
        }

        let layers: Vec<PrecomputedLayer> = mat_rows
            .iter()
            .map(|m| PrecomputedLayer {
                resistance_m2_k_w: m.resistance,
                capacitance_kj_m2_k: m.capacitance,
                thickness_m: m.thickness_m,
            })
            .collect();

        Some(EnvelopeLookupResult {
            layers,
            matched_boundary_type: matched.boundary_type.clone(),
            matched_r_value: matched.assembly_r_value,
        })
    }

    fn load_boundary_types(
        path: &Path,
        swap: Option<(&Path, &str)>,
    ) -> Result<HashMap<String, Vec<BoundaryTypeRow>>, EnvelopeLutError> {
        let mut rdr = csv_reader(path, swap)?;

        let mut map: HashMap<String, Vec<BoundaryTypeRow>> = HashMap::new();
        for result in rdr.deserialize() {
            let row: BoundaryTypeRow = result.map_err(|e| EnvelopeLutError::CsvParse {
                path: path.to_path_buf(),
                reason: e.to_string(),
            })?;
            map.entry(row.boundary_name.clone()).or_default().push(row);
        }
        Ok(map)
    }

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
