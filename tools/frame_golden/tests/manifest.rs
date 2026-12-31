//! Manifest acceptance tests: unknown keys are rejected, dwelling manifests
//! need exactly one home, fleet manifests carry a weight on every home and
//! a `[fleet]` table while dwelling manifests reject all three keys, a
//! manifest's `[tariff]` table is dwelling-only with a parseable zone and
//! a loadable tariff file, and compare-all selects manifests by exact
//! feature set.

use std::collections::BTreeMap;

use frame_golden::manifest::{GoldenManifest, running_features, select_manifests};

/// The flat tariff the golden fixtures point at, as JSON, for the
/// `[tariff]` file tests to corrupt.
const FLAT_TARIFF: &str = r#"{
    "name": "flat",
    "tou_schedule": [
        {
            "name": "flat",
            "schedule": [
                {"day": "Any", "start_minute": 0, "end_minute": 1440, "value": 0.0}
            ],
            "season": "All"
        }
    ],
    "demand_tou_schedule": [],
    "energy_rates": [
        {"period_name": "flat", "season": "All", "rate_per_kwh": 0.15}
    ],
    "demand_rates": [],
    "tiered_rates": [],
    "export_rate": {"mode": "None", "tou_credits": []},
    "fixed_charges": {"monthly_usd": 10.0, "daily_usd": 0.0},
    "billing_cycle": "Monthly"
}"#;

fn manifest_text(kind: &str, features: &str, homes: usize) -> String {
    let mut text = String::new();
    text.push_str(&format!("kind = \"{kind}\"\n"));
    text.push_str(&format!("features = {features}\n"));
    text.push_str("defaults = \"defaults\"\n");
    text.push_str("\n[simulation]\n");
    text.push_str("physics_profile = \"accurate\"\n");
    text.push_str("start_time = \"2023-01-01T00:00:00-07:00\"\n");
    text.push_str("duration = 86400\n");
    text.push_str("time_res = 3600\n");
    text.push_str("master_seed = 0\n");
    text.push_str(
        "\n[[simulation.reports]]\nname = \"frame\"\nselection = { verbosity = 2 }\ndestination = \"memory\"\n",
    );
    for bldg_id in 1..=homes {
        text.push_str(&format!(
            "\n[[home]]\nbldg_id = {bldg_id}\nhpxml = \"building.xml\"\nschedule = \"schedule.csv\"\nweather = \"weather.epw\"\noverrides = {{}}\n"
        ));
    }
    text
}

#[test]
fn manifest_rejects_unknown_key() {
    let base = manifest_text("dwelling", "[]", 1);

    let top_level = base.replace(
        "defaults = \"defaults\"",
        "defaults = \"defaults\"\nunknown_key = 1",
    );
    let error = GoldenManifest::parse(std::path::Path::new("fixture.toml"), &top_level)
        .expect_err("an unknown top-level key must be rejected");
    assert!(
        error.to_string().contains("unknown_key"),
        "the error names the key: {error}"
    );

    let simulation = base.replace("[simulation]", "[simulation]\nunknown_sim_key = 1");
    let error = GoldenManifest::parse(std::path::Path::new("fixture.toml"), &simulation)
        .expect_err("an unknown [simulation] key must be rejected");
    assert!(
        error.to_string().contains("unknown_sim_key"),
        "the error names the key: {error}"
    );

    let home = base.replace("overrides = {}", "overrides = {}\nunknown_home_key = 1");
    let error = GoldenManifest::parse(std::path::Path::new("fixture.toml"), &home)
        .expect_err("an unknown [[home]] key must be rejected");
    assert!(
        error.to_string().contains("unknown_home_key"),
        "the error names the key: {error}"
    );
}

#[test]
fn manifest_dwelling_kind_requires_exactly_one_home() {
    let two_homes = manifest_text("dwelling", "[]", 2);
    let error = GoldenManifest::parse(std::path::Path::new("fixture.toml"), &two_homes)
        .expect_err("a dwelling manifest with two homes must be rejected");
    assert!(
        error.to_string().contains("exactly one"),
        "the error states the rule: {error}"
    );

    let zero_homes = manifest_text("dwelling", "[]", 0);
    let error = GoldenManifest::parse(std::path::Path::new("fixture.toml"), &zero_homes)
        .expect_err("a dwelling manifest with no home must be rejected");
    assert!(error.to_string().contains("exactly one"));

    let one_home = manifest_text("dwelling", "[]", 1);
    assert!(GoldenManifest::parse(std::path::Path::new("fixture.toml"), &one_home).is_ok());

    let fleet_one = manifest_text("fleet", "[]", 1)
        .replace("overrides = {}", "weight = 1.0\noverrides = {}")
        .replace(
            "defaults = \"defaults\"",
            "defaults = \"defaults\"\n\n[fleet]\nfrequency = \"hourly\"\nselection = \"verbosity-2\"\n",
        );
    let error = GoldenManifest::parse(std::path::Path::new("fixture.toml"), &fleet_one)
        .expect_err("a fleet manifest with one home must be rejected");
    assert!(
        error.to_string().contains("two or more"),
        "the error states the rule: {error}"
    );

    let fleet_two = manifest_text("fleet", "[]", 2)
        .replace("overrides = {}", "weight = 1.0\noverrides = {}")
        .replace(
            "defaults = \"defaults\"",
            "defaults = \"defaults\"\n\n[fleet]\nfrequency = \"hourly\"\nselection = \"verbosity-2\"\n",
        );
    let manifest = GoldenManifest::parse(std::path::Path::new("fixture.toml"), &fleet_two).unwrap();
    assert_eq!(manifest.home.len(), 2);
}

/// The `[simulation]` table's `physics_profile` is required for dwelling
/// and fleet manifests (raw-key presence, no serde default masking), accepts
/// both tokens, rejects top-level `physics_profile`, and rejects unknown
/// tokens naming both valid values.
#[test]
fn manifest_dwelling_and_fleet_require_simulation_physics_profile() {
    for (kind, base) in [
        ("dwelling", manifest_text("dwelling", "[]", 1)),
        ("fleet", fleet_manifest_text()),
    ] {
        for (token, expected) in [
            ("accurate", hares_input::PhysicsProfile::Accurate),
            ("fast", hares_input::PhysicsProfile::Fast),
        ] {
            let text = base.replace(
                "physics_profile = \"accurate\"",
                &format!("physics_profile = \"{token}\""),
            );
            let manifest = GoldenManifest::parse(std::path::Path::new("fixture.toml"), &text)
                .unwrap_or_else(|error| panic!("{kind} with {token} must parse: {error}"));
            assert_eq!(manifest.physics_profile().unwrap(), expected);
            assert_eq!(
                manifest.simulation_config().unwrap().physics_profile,
                expected
            );
        }

        let missing = base.replace("physics_profile = \"accurate\"\n", "");
        let error = GoldenManifest::parse(std::path::Path::new("fixture.toml"), &missing)
            .expect_err("a manifest without [simulation].physics_profile must be rejected");
        let message = error.to_string();
        assert!(
            message.contains("physics_profile"),
            "{kind}: the error names the missing key: {message}"
        );

        // The accessor has no default either: deserialising around the
        // validator still fails rather than silently yielding Accurate.
        let unvalidated: GoldenManifest =
            toml::from_str(&missing).expect("the raw manifest deserialises");
        let error = unvalidated
            .physics_profile()
            .expect_err("the no-default accessor rejects an absent profile");
        assert!(
            error.to_string().contains("physics_profile"),
            "{kind}: the accessor error names the key: {error}"
        );

        let top_level = base.replace(
            "defaults = \"defaults\"",
            "defaults = \"defaults\"\nphysics_profile = \"accurate\"",
        );
        let error = GoldenManifest::parse(std::path::Path::new("fixture.toml"), &top_level)
            .expect_err("a top-level physics_profile must be rejected for dwelling and fleet");
        let message = error.to_string();
        assert!(
            message.contains("physics_profile") && message.contains("[simulation]"),
            "{kind}: the error names the key and its section: {message}"
        );

        let top_level_only = top_level.replace(
            "[simulation]\nphysics_profile = \"accurate\"\n",
            "[simulation]\n",
        );
        let error = GoldenManifest::parse(std::path::Path::new("fixture.toml"), &top_level_only)
            .expect_err("a top-level profile cannot satisfy the [simulation] requirement");
        assert!(
            error.to_string().contains("[simulation]"),
            "{kind}: the error names the required section: {error}"
        );

        let unknown = base.replace(
            "physics_profile = \"accurate\"",
            "physics_profile = \"turbo\"",
        );
        let error = GoldenManifest::parse(std::path::Path::new("fixture.toml"), &unknown)
            .expect_err("an unknown physics profile token must be rejected");
        let message = error.to_string();
        assert!(
            message.contains("accurate") && message.contains("fast"),
            "{kind}: the error names both valid tokens: {message}"
        );

        let non_string = base.replace("physics_profile = \"accurate\"", "physics_profile = 1");
        let error = GoldenManifest::parse(std::path::Path::new("fixture.toml"), &non_string)
            .expect_err("a non-string physics profile must be rejected");
        let message = error.to_string();
        assert!(
            message.contains("string token")
                && message.contains("accurate")
                && message.contains("fast"),
            "{kind}: the error states the expected type and valid tokens: {message}"
        );
    }
}

fn fleet_manifest_text() -> String {
    manifest_text("fleet", "[]", 2)
        .replace("overrides = {}", "weight = 1.0\noverrides = {}")
        .replace(
            "defaults = \"defaults\"",
            "defaults = \"defaults\"\n\n[fleet]\nfrequency = \"hourly\"\nselection = \"verbosity-2\"\n",
        )
}

fn resstock_manifest_text() -> String {
    r#"
kind = "resstock_fleet"
features = []
defaults = "defaults"
physics_profile = "accurate"
metadata = "metadata.parquet"
buildings_dir = "buildings"
weather_dir = "weather"
version = "2025.1"
duration = 3600

[fleet]
frequency = "hourly"
selection = "verbosity-2"
"#
    .to_string()
}

/// A `resstock_fleet` manifest requires its top-level `physics_profile`,
/// accepts both tokens, rejects an unknown token, and rejects a
/// `[simulation]` table (its sim config belongs to the ResStock
/// constructor).
#[test]
fn resstock_fleet_manifest_physics_profile_rules() {
    for (token, expected) in [
        ("accurate", hares_input::PhysicsProfile::Accurate),
        ("fast", hares_input::PhysicsProfile::Fast),
    ] {
        let text = resstock_manifest_text().replace(
            "physics_profile = \"accurate\"",
            &format!("physics_profile = \"{token}\""),
        );
        let manifest = GoldenManifest::parse(std::path::Path::new("fixture.toml"), &text)
            .unwrap_or_else(|error| panic!("resstock_fleet with {token} must parse: {error}"));
        assert_eq!(manifest.physics_profile().unwrap(), expected);
    }

    let missing = resstock_manifest_text().replace("physics_profile = \"accurate\"\n", "");
    let error = GoldenManifest::parse(std::path::Path::new("fixture.toml"), &missing)
        .expect_err("a resstock_fleet manifest without top-level physics_profile must be rejected");
    let message = error.to_string();
    assert!(
        message.contains("physics_profile"),
        "the error names the missing key: {message}"
    );
    let unvalidated: GoldenManifest =
        toml::from_str(&missing).expect("the raw manifest deserialises");
    assert!(
        unvalidated.physics_profile().is_err(),
        "the no-default accessor rejects an absent top-level profile"
    );

    let with_simulation = format!(
        "{}\n[simulation]\nphysics_profile = \"accurate\"\n",
        resstock_manifest_text()
    );
    let error = GoldenManifest::parse(std::path::Path::new("fixture.toml"), &with_simulation)
        .expect_err("a resstock_fleet manifest with [simulation] must be rejected");
    let message = error.to_string();
    assert!(
        message.contains("[simulation]"),
        "the error names the rejected table: {message}"
    );

    let simulation_only = format!("{missing}\n[simulation]\nphysics_profile = \"accurate\"\n");
    let error = GoldenManifest::parse(std::path::Path::new("fixture.toml"), &simulation_only)
        .expect_err("a [simulation] profile cannot satisfy the top-level requirement");
    assert!(
        error.to_string().contains("physics_profile"),
        "the error names the required top-level key: {error}"
    );

    let unknown = resstock_manifest_text().replace(
        "physics_profile = \"accurate\"",
        "physics_profile = \"turbo\"",
    );
    let error = GoldenManifest::parse(std::path::Path::new("fixture.toml"), &unknown)
        .expect_err("an unknown top-level physics profile token must be rejected");
    let message = error.to_string();
    assert!(
        message.contains("accurate") && message.contains("fast"),
        "the error names both valid tokens: {message}"
    );
}

#[test]
fn manifest_fleet_requires_weight_and_fleet_table() {
    // A [fleet] table but no weight on any home: the error names the
    // missing field.
    let missing_weight = manifest_text("fleet", "[]", 2).replace(
        "defaults = \"defaults\"",
        "defaults = \"defaults\"\n\n[fleet]\nfrequency = \"hourly\"\nselection = \"verbosity-2\"\n",
    );
    let error = GoldenManifest::parse(std::path::Path::new("fixture.toml"), &missing_weight)
        .expect_err("a fleet home without a weight must be rejected");
    assert!(
        error.to_string().contains("weight"),
        "the error names the field: {error}"
    );

    // Weights without a [fleet] table: the error names the missing table.
    let missing_fleet =
        manifest_text("fleet", "[]", 2).replace("overrides = {}", "weight = 1.0\noverrides = {}");
    let error = GoldenManifest::parse(std::path::Path::new("fixture.toml"), &missing_fleet)
        .expect_err("a fleet manifest without a [fleet] table must be rejected");
    assert!(
        error.to_string().contains("fleet"),
        "the error names the table: {error}"
    );

    // Both present: the manifest parses and keeps the frequency.
    let full = missing_weight.replace("overrides = {}", "weight = 1.0\noverrides = {}");
    let manifest = GoldenManifest::parse(std::path::Path::new("fixture.toml"), &full).unwrap();
    assert_eq!(
        manifest.fleet.as_ref().expect("validated").frequency,
        hares_input::Frequency::Hourly
    );

    // The minutes spelling round-trips too.
    let minutes = full.replace("frequency = \"hourly\"", "frequency = { minutes = 15 }");
    let manifest = GoldenManifest::parse(std::path::Path::new("fixture.toml"), &minutes).unwrap();
    assert_eq!(
        manifest.fleet.as_ref().expect("validated").frequency,
        hares_input::Frequency::Minutes(15.try_into().expect("15"))
    );

    // A frequency string outside the enum is rejected.
    let unknown = full.replace("frequency = \"hourly\"", "frequency = \"every_blue_moon\"");
    let error = GoldenManifest::parse(std::path::Path::new("fixture.toml"), &unknown)
        .expect_err("an unknown frequency string must be rejected");
    assert!(
        error.to_string().contains("every_blue_moon"),
        "the error names the unknown string: {error}"
    );
}

#[test]
fn manifest_dwelling_rejects_fleet_keys() {
    let weight = manifest_text("dwelling", "[]", 1)
        .replace("overrides = {}", "weight = 1.0\noverrides = {}");
    let error = GoldenManifest::parse(std::path::Path::new("fixture.toml"), &weight)
        .expect_err("a dwelling home carrying a weight must be rejected");
    let error = error.to_string();
    assert!(
        error.contains("weight"),
        "the error names the field: {error}"
    );
    assert!(
        error.contains("fleet"),
        "the error states the kind rule: {error}"
    );

    let fleet_table = manifest_text("dwelling", "[]", 1).replace(
        "defaults = \"defaults\"",
        "defaults = \"defaults\"\n\n[fleet]\nfrequency = \"hourly\"\nselection = \"verbosity-2\"\n",
    );
    let error = GoldenManifest::parse(std::path::Path::new("fixture.toml"), &fleet_table)
        .expect_err("a dwelling manifest carrying a [fleet] table must be rejected");
    let error = error.to_string();
    assert!(
        error.contains("fleet"),
        "the error names the table: {error}"
    );
}

#[test]
fn manifest_tariff_rejected_for_fleet() {
    let fleet = format!(
        "{}\n[tariff]\nfile = \"tariff.json\"\nzone = \"America/Denver\"\n",
        manifest_text("fleet", "[]", 2).replace(
            "defaults = \"defaults\"",
            "defaults = \"defaults\"\n\n[fleet]\nfrequency = \"hourly\"\nselection = \"verbosity-2\"\n",
        )
    );
    let error = GoldenManifest::parse(std::path::Path::new("fixture.toml"), &fleet)
        .expect_err("a fleet manifest with a [tariff] table must be rejected");
    assert!(
        error.to_string().contains("dwelling"),
        "the error states the rule: {error}"
    );
}

#[test]
fn manifest_tariff_rejects_unknown_zone() {
    let base = manifest_text("dwelling", "[]", 1);
    let manifest = format!("{base}\n[tariff]\nfile = \"tariff.json\"\nzone = \"Not/AZone\"\n");
    let error = GoldenManifest::parse(std::path::Path::new("fixture.toml"), &manifest)
        .expect_err("an unparseable IANA zone must be rejected");
    assert!(
        error.to_string().contains("Not/AZone"),
        "the error names the zone: {error}"
    );
}

/// A `[tariff]` file that cannot be parsed, or that fails `validate()`,
/// fails `GoldenManifest::load` naming the manifest, the `file` field and
/// the cause. The `file` value is the absolute path of a tariff file
/// written beside the manifest, which `repo_path` returns as given, so no
/// test file lands in the tree.
#[test]
fn manifest_tariff_rejects_invalid_file() {
    let dir = tempfile::tempdir().unwrap();
    let manifest_path = dir.path().join("fixture.toml");
    let base = manifest_text("dwelling", "[]", 1);

    // A tariff JSON with a misspelled key.
    let mut tariff: serde_json::Value = serde_json::from_str(FLAT_TARIFF).unwrap();
    tariff["misspelled_key"] = serde_json::json!(1);
    let misspelled_path = dir.path().join("misspelled.json");
    std::fs::write(&misspelled_path, tariff.to_string()).unwrap();
    let manifest = format!(
        "{base}\n[tariff]\nfile = \"{}\"\nzone = \"America/Denver\"\n",
        misspelled_path.display()
    );
    std::fs::write(&manifest_path, &manifest).unwrap();
    let error = GoldenManifest::load(&manifest_path)
        .expect_err("a tariff file with an unknown key must fail the load");
    let error = error.to_string();
    assert!(
        error.contains("fixture.toml"),
        "the error names the manifest: {error}"
    );
    assert!(error.contains("file"), "the error names the field: {error}");
    assert!(
        error.contains("misspelled_key"),
        "the error names the cause: {error}"
    );

    // A tariff file that is not JSON.
    let not_json_path = dir.path().join("not_json.json");
    std::fs::write(&not_json_path, "this is not json").unwrap();
    let manifest = format!(
        "{base}\n[tariff]\nfile = \"{}\"\nzone = \"America/Denver\"\n",
        not_json_path.display()
    );
    std::fs::write(&manifest_path, &manifest).unwrap();
    let error = GoldenManifest::load(&manifest_path)
        .expect_err("a tariff file that is not JSON must fail the load");
    let error = error.to_string();
    assert!(
        error.contains("fixture.toml"),
        "the error names the manifest: {error}"
    );
    assert!(error.contains("file"), "the error names the field: {error}");
    assert!(
        error.contains("expected"),
        "the error names the cause: {error}"
    );
}

#[test]
fn manifest_tariff_rejects_failed_validation() {
    let dir = tempfile::tempdir().unwrap();
    let manifest_path = dir.path().join("fixture.toml");
    let mut tariff: serde_json::Value = serde_json::from_str(FLAT_TARIFF).unwrap();
    tariff["demand_window_minutes"] = serde_json::json!(2);
    let tariff_path = dir.path().join("tariff.json");
    std::fs::write(&tariff_path, tariff.to_string()).unwrap();
    let base = manifest_text("dwelling", "[]", 1);
    let manifest = format!(
        "{base}\n[tariff]\nfile = \"{}\"\nzone = \"America/Denver\"\n",
        tariff_path.display()
    );
    std::fs::write(&manifest_path, &manifest).unwrap();

    let error = GoldenManifest::load(&manifest_path)
        .expect_err("a tariff failing validate() must fail the load");
    let error = error.to_string();
    assert!(
        error.contains("fixture.toml"),
        "the error names the manifest: {error}"
    );
    assert!(error.contains("file"), "the error names the field: {error}");
    assert!(
        error.contains("demand_window_minutes"),
        "the error names validate()'s error: {error}"
    );
}

#[test]
fn compare_all_selects_manifests_by_exact_feature_set() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("plain.toml"),
        manifest_text("dwelling", "[]", 1),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("dst.toml"),
        manifest_text("dwelling", "[\"dst\"]", 1),
    )
    .unwrap();

    let running = running_features();
    let selected: BTreeMap<String, ()> = select_manifests(dir.path(), &running)
        .unwrap()
        .into_iter()
        .map(|path| (path.file_name().unwrap().to_string_lossy().to_string(), ()))
        .collect();

    let expected = if running.iter().any(|feature| feature == "dst") {
        BTreeMap::from([("dst.toml".to_string(), ())])
    } else {
        BTreeMap::from([("plain.toml".to_string(), ())])
    };
    assert_eq!(
        selected, expected,
        "compare-all must select exactly the manifests whose feature set equals the running binary's"
    );
}
