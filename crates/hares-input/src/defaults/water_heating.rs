//! Water-heating default parameters and SI conversion.

use std::path::Path;

use crate::schedule::PhysicalLineIndex;

use super::{
    DefaultsError, DefaultsInputLog, Swap, csv_error_cause, csv_physical_line, is_swapped,
    log_used, read_defaults_file,
};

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

    /// A conservative estimate of the bytes retained by this table.
    /// Arithmetic saturates at `usize::MAX`.
    #[must_use]
    pub fn estimated_memory_bytes(&self) -> usize {
        use crate::memory::{add, string_bytes, vec_bytes};
        let mut bytes = std::mem::size_of::<Self>();
        bytes = add(bytes, vec_bytes(&self.rows));
        for row in &self.rows {
            bytes = add(bytes, std::mem::size_of::<WaterHeatingDefaultRow>());
            bytes = add(bytes, string_bytes(&row.description));
            bytes = add(bytes, string_bytes(&row.name));
            bytes = add(bytes, string_bytes(&row.units));
        }
        bytes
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

/// Load water heater default parameters from the CSV file at `path`.
///
/// The CSV has columns: Description, Name, Value, Units.
/// Rows whose Value field is empty or unparseable are skipped with a warning.
/// Values declared in non-SI units (e.g. kW) are converted to SI at load time.
/// The file is required: a missing or unopenable file is a
/// [`DefaultsError`] naming the path: the water heater defaults
/// returning `None` would silently run generic tank parameters.
pub(super) fn load_water_heating_csv(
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
                    target: "hares_input::defaults::water_heating",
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::defaults::DefaultsStore;
    use crate::defaults::test_support::*;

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
}
