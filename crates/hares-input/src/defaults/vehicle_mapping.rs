//! EV vehicle-to-type mapping loaded from `defaults/ev/vehicle_mapping.csv`.

use std::path::Path;

use hares_types::HaresError;

use crate::schedule::PhysicalLineIndex;

use super::{
    DefaultsInputLog, Swap, csv_error_cause, csv_row_label, is_swapped, log_used,
    read_defaults_file,
};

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
///   the BEV/PHEV aggregate session CSV files in the OCHRE submodule
///   `vendors/OCHRE/ochre/defaults/EV/` (generated via NREL EVI-Pro
///   mid-size SUV 2030 projections)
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

    /// A conservative estimate of the bytes retained by this mapping.
    /// Arithmetic saturates at `usize::MAX`.
    #[must_use]
    pub fn estimated_memory_bytes(&self) -> usize {
        use crate::memory::{add, string_bytes, vec_bytes};
        let mut bytes = std::mem::size_of::<Self>();
        bytes = add(bytes, vec_bytes(&self.entries));
        for entry in &self.entries {
            bytes = add(bytes, std::mem::size_of::<VehicleMappingEntry>());
            bytes = add(bytes, string_bytes(&entry.profile_column));
            bytes = add(bytes, string_bytes(&entry.vehicle_type));
            bytes = add(bytes, string_bytes(&entry.profile_file));
        }
        bytes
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
pub(super) fn load_vehicle_mapping_csv(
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
    // BEV_SUV: 117.6 kWh (NREL EVI-Pro mid-size SUV 2030 projection)
    // PHEV_SUV: 14.8 kWh (NREL EVI-Pro mid-size SUV 2030 projection)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::defaults::DefaultsStore;
    use crate::defaults::test_support::*;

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
}
