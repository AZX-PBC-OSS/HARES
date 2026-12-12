//! Equipment default tables: ZIP parameters, PV panel specs, and generator curve.

use std::collections::HashMap;
use std::path::Path;

use serde::Deserialize;

use hares_physics::zip::ZipLoad;

use super::{
    DefaultsError, DefaultsInputLog, Swap, is_swapped, log_used, normalize_equipment_key,
    read_defaults_file, sorted_entries,
};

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

pub(super) fn load_zip_parameters(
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

/// Parse one typed PV panel specification TOML document.
pub(super) fn parse_pv_panel_defaults(
    path: &Path,
    content: &str,
) -> Result<PvPanelDefaults, DefaultsError> {
    toml::from_str(content).map_err(|e| DefaultsError::MalformedToml {
        path: path.to_path_buf(),
        reason: e.to_string(),
    })
}

/// Load typed PV panel specification TOML files from `defaults/pv/`.
///
/// Each `.toml` file is deserialized into a [`PvPanelDefaults`] keyed by
/// normalized file stem name. Errors on missing files silently produce an
/// empty map — the caller is responsible for falling back to compile-time
/// constants.
pub(super) fn load_pv_panel_defaults(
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

/// Load the generator efficiency curve from
/// `defaults/generator/efficiency_curve.toml`.
///
/// The file is shipped with the defaults tree, so a missing, malformed or
/// invalid curve is a typed error naming the file, not a silent fallback to
/// a hardcoded curve.
pub(super) fn load_generator_curve(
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
    use crate::defaults::test_support::*;
    use crate::defaults::{DefaultsCategory, DefaultsStore};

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
}
