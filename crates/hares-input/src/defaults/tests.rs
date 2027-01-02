use super::*;
use crate::defaults::test_support::*;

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
        let mut command =
            std::process::Command::new(std::env::current_exe().expect("this test binary's path"));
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

    let edited = "[replacement_equipment]\nzp = 3.0\nip = 0.0\npp = 0.0\nzq = 1.0\niq = 0.0\npq = 0.0\npf = 1.0\n";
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
    assert!(a.zip_params("replacement equipment").is_none());
    let replacement = b
        .zip_params("replacement equipment")
        .expect("the replacement's row is in the replaced store");
    assert!((replacement.zp - 3.0).abs() < f64::EPSILON);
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

    let store =
        DefaultsStore::load_with_overrides(dir.path(), &files).expect("both PV replacements load");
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

/// HVAC curve replacements compose through both public entry points: a
/// later file's directory reload must not restore an earlier sibling.
#[test]
fn hvac_overrides_preserve_sibling_replacements_through_both_public_paths() {
    use crate::inputs::{DefaultsSource, InputSource, ParsedDefaults};

    let dir = tempfile::tempdir().unwrap();
    write_loadable_tree(dir.path());
    write_complete_ev_mapping(dir.path());
    std::fs::copy(
        shipped_defaults_dir().join(DEFAULT_SCHEDULES_CSV),
        dir.path().join(DEFAULT_SCHEDULES_CSV),
    )
    .expect("the parsed-defaults fixture carries its schedule profiles");
    for parent in ["hvac_cooling", "hvac_heating"] {
        let curve_dir = dir.path().join(parent);
        std::fs::create_dir(&curve_dir).unwrap();
        for name in ["air_conditioner.csv", "ashp_cooler.csv"] {
            write_complete_hvac_csv(&curve_dir.join(name));
        }
    }

    let source = ParsedDefaults::parse(&DefaultsSource::directory(dir.path()))
        .expect("the base defaults load");
    for parent in ["hvac_cooling", "hvac_heating"] {
        let curve_dir = dir.path().join(parent);
        let replacement = |name: &str, value: &str| {
            std::fs::read_to_string(curve_dir.join(name))
                .expect("the base curve reads")
                .replace("a_eir_t,-0.30428", &format!("a_eir_t,{value}"))
        };
        let air = replacement("air_conditioner.csv", "-0.5");
        let ashp = replacement("ashp_cooler.csv", "-0.75");
        let assert_effective = |store: &DefaultsStore| {
            for (name, expected) in [("Air Conditioner", -0.5), ("ASHP Cooler", -0.75)] {
                let curves = if parent == "hvac_cooling" {
                    store.hvac_cooling_coefficients(name)
                } else {
                    store.hvac_heating_coefficients(name)
                };
                assert_eq!(
                    curves.expect("the replaced curve remains loaded").variants[0]
                        .eir_t
                        .coeffs[0],
                    expected,
                    "the sibling replacement survives for {parent}/{name}"
                );
            }
        };

        let air_path = format!("{parent}/air_conditioner.csv");
        let ashp_path = format!("{parent}/ashp_cooler.csv");
        let chained = source
            .with_file(&air_path, InputSource::Text(air.clone().into()))
            .and_then(|defaults| {
                defaults.with_file(&ashp_path, InputSource::Text(ashp.clone().into()))
            })
            .expect("chained HVAC replacements load");
        assert_effective(&chained.store());

        let files = BTreeMap::from([
            (air_path, InputSource::Text(air.into())),
            (ashp_path, InputSource::Text(ashp.into())),
        ]);
        let batched = DefaultsStore::load_with_overrides(dir.path(), &files)
            .expect("batched HVAC replacements load");
        assert_effective(&batched);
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

/// Replacing a typed PV panel spec with TOML that does not deserialize into
/// `PvPanelDefaults` fails closed through both public override entry points,
/// instead of dropping the panel and letting default selection fall back to
/// `premium_470`.
#[test]
fn overriding_pv_panel_with_missing_required_field_fails_closed() {
    use crate::inputs::{DefaultsSource, InputSource, ParsedDefaults};

    let defaults_dir = shipped_defaults_dir();
    let source = ParsedDefaults::parse(&DefaultsSource::directory(&defaults_dir))
        .expect("the repo defaults load");
    let before_count = source.store().pv_panel_count();
    let before_panel = source
        .store()
        .pv_panel_defaults("standard_440")
        .expect("standard_440 loads in the base store")
        .clone();
    assert!(before_panel.default);
    assert_eq!(before_panel.panel_watts, 440);
    assert!((before_panel.panel_area_m2 - 2.1).abs() < f64::EPSILON);

    // Valid generic TOML, but missing required `panel_area_m2`.
    let invalid_panel = "name = \"Standard 440W\"\npanel_watts = 440\ndefault = true\n";

    let err = source
        .with_file(
            "pv/standard_440.toml",
            InputSource::Text(invalid_panel.into()),
        )
        .expect_err("a typed-invalid PV panel override must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("standard_440.toml") && message.contains("panel_area_m2"),
        "expected error naming standard_440.toml and panel_area_m2, got: {message}"
    );

    // The source store stays intact without dropping `standard_440` or
    // falling back to `premium_470`.
    assert_eq!(source.store().pv_panel_count(), before_count);
    assert_eq!(
        source.store().pv_panel_defaults("standard_440"),
        Some(&before_panel)
    );

    let files = BTreeMap::from([(
        "pv/standard_440.toml".to_string(),
        InputSource::Text(invalid_panel.into()),
    )]);
    let err = DefaultsStore::load_with_overrides(&defaults_dir, &files)
        .expect_err("load_with_overrides must reject a typed-invalid PV panel override");
    assert!(
        matches!(
            err,
            DefaultsError::MalformedToml { ref path, ref reason }
                if path.file_name().is_some_and(|name| name == "standard_440.toml")
                    && reason.contains("panel_area_m2")
        ),
        "expected MalformedToml naming standard_440.toml and panel_area_m2, got: {err}"
    );
}

/// Overriding `envelope/Envelope Materials.csv` reloads the material rows,
/// leaves sibling envelope tables intact, and updates the defaults digest.
#[test]
fn overriding_envelope_materials_updates_lut_and_digest() {
    use crate::hpxml::building::{BoundaryType, ZoneType};
    use crate::inputs::{DefaultsSource, InputSource, ParsedDefaults};

    let defaults_dir = shipped_defaults_dir();
    let source = ParsedDefaults::parse(&DefaultsSource::directory(&defaults_dir))
        .expect("the repo defaults load");
    let source_store = source.store();
    let base_lut = source_store
        .envelope_lut()
        .expect("the base envelope LUT loads");
    let base_result = base_lut
        .lookup("Adjacent Attic Wall", None, None, None, None)
        .expect("Adjacent Attic Wall resolves in the base LUT");
    let base_r = base_result.layers[0].resistance_m2_k_w;
    assert!((base_r - 0.11).abs() < 1e-6);

    let original = std::fs::read_to_string(defaults_dir.join("envelope/Envelope Materials.csv"))
        .expect("the shipped Envelope Materials.csv reads");
    let target = "Adjacent Attic Wall,Standard,,,,OSB SHEATHING 0.5 IN.,0.0127,0.115,512.64,,0.11,";
    let updated =
        "Adjacent Attic Wall,Standard,,,,OSB SHEATHING 0.5 IN.,0.0127,0.115,512.64,,0.99,";
    assert!(
        original.contains(target),
        "expected target row in shipped Envelope Materials.csv"
    );
    let replacement = original.replacen(target, updated, 1);

    let replaced = source
        .with_file(
            "envelope/Envelope Materials.csv",
            InputSource::Text(replacement.into()),
        )
        .expect("the Envelope Materials override loads");

    let replaced_store = replaced.store();
    let replaced_lut = replaced_store
        .envelope_lut()
        .expect("the replaced envelope LUT loads");
    let replaced_result = replaced_lut
        .lookup("Adjacent Attic Wall", None, None, None, None)
        .expect("Adjacent Attic Wall resolves in the replaced LUT");
    assert!((replaced_result.layers[0].resistance_m2_k_w - 0.99).abs() < 1e-6);
    assert_eq!(replaced_result.provenance.row.boundary_type, "Standard");

    // Sibling envelope tables remain intact: boundary name resolution and
    // construction rows still resolve.
    assert_eq!(
        replaced_lut.resolve_name(
            &BoundaryType::Wall,
            Some(&ZoneType::Conditioned),
            Some(&ZoneType::Outdoor),
            None,
        ),
        Some("Exterior Wall")
    );
    assert!(
        replaced_lut
            .lookup("Exterior Wall", Some("WoodStud"), None, None, Some(2.0))
            .is_ok(),
        "sibling Envelope Boundary Types.csv rows remain intact"
    );

    // The source handle's own LUT is unchanged and the defaults digest updates.
    let source_after = source
        .store()
        .envelope_lut()
        .expect("the source envelope LUT remains")
        .lookup("Adjacent Attic Wall", None, None, None, None)
        .expect("Adjacent Attic Wall still resolves in the source LUT");
    assert!((source_after.layers[0].resistance_m2_k_w - base_r).abs() < 1e-6);
    assert_ne!(
        source.composed_digest().expect("base digest"),
        replaced.composed_digest().expect("replaced digest"),
        "overriding Envelope Materials.csv must update the defaults digest"
    );
}

#[test]
fn defaults_store_estimator_is_positive_and_grows_with_loaded_tree() {
    let dir = shipped_defaults_dir();
    let store = DefaultsStore::load(&dir).expect("shipped defaults load");
    let empty = DefaultsStore::empty();
    assert!(empty.estimated_memory_bytes() > 0);
    assert!(store.estimated_memory_bytes() > empty.estimated_memory_bytes());
    assert!(store.estimated_memory_bytes() >= store.input_log().len());
}
