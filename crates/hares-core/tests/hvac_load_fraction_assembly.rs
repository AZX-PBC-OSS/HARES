//! HPXML load-fraction assembly: a dwelling built from an HPXML document
//! whose systems declare a partial `FractionHeatLoadServed` /
//! `FractionCoolLoadServed` runs those systems at the declared fraction,
//! and a document whose fraction is outside the HPXML domain fails the
//! build before any simulation starts.
//!
//! The fraction travels the real path: `hvac_values` parses it into the
//! system, `resolve_hvac` writes it into the typed payload, and
//! `Dwelling::from_config` merges and initializes the equipment. The
//! assertions read the equipment's own published flows after a step, not
//! an internal config field.

use std::path::{Path, PathBuf};

use chrono::{Duration, TimeZone};
use hares_core::{Dwelling, DwellingConfig, DwellingSettings};
use hares_input::{
    DefaultsSource, InputSource, SimulationConfig, SiteLocationOverride, WeatherInput,
};
use hares_types::HaresError;

#[path = "../../../tests/support/denver_offset.rs"]
mod denver_offset;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fixture(name: &str) -> PathBuf {
    project_root()
        .join("tests/fixtures/hpxml/ochre_samples")
        .join(name)
}

fn config(
    hpxml: &Path,
    month: u32,
    day: u32,
    hour: u32,
    duration_hours: i64,
    overrides: Option<serde_json::Value>,
) -> DwellingConfig {
    let start_time = denver_offset::denver_offset()
        .with_ymd_and_hms(2023, month, day, hour, 0, 0)
        .single()
        .expect("valid start time");
    DwellingConfig {
        hpxml: InputSource::Path(hpxml.to_path_buf()),
        schedule: None,
        weather: WeatherInput::Path(
            project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            SimulationConfig {
                grid: Default::default(),
                max_memory_rows: None,
                scenario_seed: None,
                schedule_diversity: Default::default(),
                start_time,
                duration: Duration::hours(duration_hours),
                time_res: Duration::seconds(3600),
                reports: Vec::new(),
                diagnostics: false,
                metrics: false,
                output_chunk_size: 1024,
                setpoint_deadband_c: None,
                master_seed: 0,
                civil_timezone: None,
                site_location: SiteLocationOverride::default(),
                max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
                health_policy: hares_input::HealthPolicy::default(),
                first_hour_interpolation: Default::default(),
                weather_year: hares_input::WeatherYear::default(),
                warmup: hares_input::Warmup::Disabled,
                strict_envelope_lut: false,
            },
            overrides,
            1,
            None,
        ),
    }
}

/// The heating fraction of `base.xml` replaced with `value`, written to a
/// fresh temporary home. The anchor is the one `FractionHeatLoadServed`
/// element the fixture carries.
fn home_with_heating_fraction(value: &str) -> (tempfile::TempDir, PathBuf) {
    let base = std::fs::read_to_string(fixture("base.xml")).expect("base.xml reads");
    assert_eq!(
        base.matches("<FractionHeatLoadServed>1.0</FractionHeatLoadServed>")
            .count(),
        1,
        "the heating-fraction anchor must be unique in the fixture"
    );
    let edited = base.replacen(
        "<FractionHeatLoadServed>1.0</FractionHeatLoadServed>",
        &format!("<FractionHeatLoadServed>{value}</FractionHeatLoadServed>"),
        1,
    );
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("home.xml");
    std::fs::write(&path, edited).expect("the edited HPXML writes");
    (dir, path)
}

/// The cooling fraction of `base.xml` replaced with `value`, and the
/// cooling setpoint lowered so the assembled AC runs in the July window
/// (the shipped 78 F setpoint leaves the zone just under the AC band, so
/// the fraction would not be observable).
fn home_with_cooling_fraction(value: &str) -> (tempfile::TempDir, PathBuf) {
    let base = std::fs::read_to_string(fixture("base.xml")).expect("base.xml reads");
    assert_eq!(
        base.matches("<FractionCoolLoadServed>1.0</FractionCoolLoadServed>")
            .count(),
        1,
        "the cooling-fraction anchor must be unique in the fixture"
    );
    assert_eq!(
        base.matches("<SetpointTempCoolingSeason>78.0</SetpointTempCoolingSeason>")
            .count(),
        1,
        "the cooling-setpoint anchor must be unique in the fixture"
    );
    let edited = base.replacen(
        "<SetpointTempCoolingSeason>78.0</SetpointTempCoolingSeason>",
        "<SetpointTempCoolingSeason>71.6</SetpointTempCoolingSeason>",
        1,
    );
    let edited = edited.replacen(
        "<FractionCoolLoadServed>1.0</FractionCoolLoadServed>",
        &format!("<FractionCoolLoadServed>{value}</FractionCoolLoadServed>"),
        1,
    );
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("home.xml");
    std::fs::write(&path, edited).expect("the edited HPXML writes");
    (dir, path)
}

fn thermal_output_w(dwelling: &Dwelling, name: &str) -> f64 {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == name)
        .unwrap_or_else(|| panic!("the dwelling carries '{name}'"))
        .core_output()
        .flows
        .thermal_output_w
        .unwrap_or_else(|| panic!("'{name}' publishes thermal output"))
}

fn electric_w(dwelling: &Dwelling, name: &str) -> f64 {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == name)
        .unwrap_or_else(|| panic!("the dwelling carries '{name}'"))
        .core_output()
        .flows
        .electric_w
        .unwrap_or_else(|| panic!("'{name}' publishes electric power"))
        .net_consumption_w()
}

/// A January step built from a partial `FractionHeatLoadServed` delivers
/// the fraction of the heating the same step delivers at 1.0: the HPXML
/// fraction reaches the assembled furnace's runtime scaling. The two
/// dwellings start from the same state, so the delivered output ratio is
/// the fraction.
#[test]
fn partial_hpxml_heating_fraction_scales_the_assembled_heater() {
    let (_full_dir, full_path) = home_with_heating_fraction("1.0");
    let (_partial_dir, partial_path) = home_with_heating_fraction("0.4");

    let mut full = Dwelling::from_config(config(&full_path, 1, 15, 10, 1, None))
        .expect("the full-fraction dwelling builds");
    let mut partial = Dwelling::from_config(config(&partial_path, 1, 15, 10, 1, None))
        .expect("the partial-fraction dwelling builds");
    full.step().expect("the full-fraction dwelling steps");
    partial.step().expect("the partial-fraction dwelling steps");

    let full_thermal = thermal_output_w(&full, "Gas Furnace");
    let partial_thermal = thermal_output_w(&partial, "Gas Furnace");
    assert!(
        full_thermal > 0.0,
        "the full-fraction furnace must deliver heat in the January window"
    );
    let ratio = partial_thermal / full_thermal;
    assert!(
        (ratio - 0.4).abs() < 1e-6,
        "the 0.4 HPXML heating fraction must scale the assembled furnace's output: \
         full={full_thermal}, partial={partial_thermal}, ratio={ratio}"
    );
    let electric_ratio = electric_w(&partial, "Gas Furnace") / electric_w(&full, "Gas Furnace");
    assert!(
        (electric_ratio - 0.4).abs() < 1e-6,
        "the HPXML fraction must scale the assembled furnace's metered input too: ratio={electric_ratio}"
    );
}

/// A `fraction_load_served` override supplied through the dwelling's
/// override channel reaches the assembled furnace: the run draws the
/// fraction of the input the same run draws with no override. This is the
/// override end of the same path the HPXML document drives.
#[test]
fn fraction_load_served_override_scales_the_assembled_heater() {
    let mut baseline = Dwelling::from_config(config(&fixture("base.xml"), 1, 15, 10, 1, None))
        .expect("the baseline dwelling builds");
    let mut overridden = Dwelling::from_config(config(
        &fixture("base.xml"),
        1,
        15,
        10,
        1,
        Some(serde_json::json!({"Gas Furnace": {"fraction_load_served": 0.4}})),
    ))
    .expect("the overridden dwelling builds");
    baseline.step().expect("the baseline dwelling steps");
    overridden.step().expect("the overridden dwelling steps");

    let baseline_thermal = thermal_output_w(&baseline, "Gas Furnace");
    let overridden_thermal = thermal_output_w(&overridden, "Gas Furnace");
    assert!(
        baseline_thermal > 0.0,
        "the baseline furnace must deliver heat in the January window"
    );
    let ratio = overridden_thermal / baseline_thermal;
    assert!(
        (ratio - 0.4).abs() < 1e-6,
        "the 0.4 fraction_load_served override must scale the assembled furnace's output: \
         baseline={baseline_thermal}, overridden={overridden_thermal}, ratio={ratio}"
    );
}

/// A July step built from a partial `FractionCoolLoadServed` draws the
/// fraction of both the electricity and the served cooling the same step
/// delivers at 1.0 (First-Law conservation): the HPXML cooling fraction
/// reaches every extensive surface of the assembled air conditioner. The two
/// dwellings start from the same state, so at the first cooling step the
/// zone trajectories still agree and both ratios are the fraction.
#[test]
fn partial_hpxml_cooling_fraction_scales_the_assembled_air_conditioner() {
    let (_full_dir, full_path) = home_with_cooling_fraction("1.0");
    let (_partial_dir, partial_path) = home_with_cooling_fraction("0.5");

    let mut full = Dwelling::from_config(config(&full_path, 7, 28, 0, 24, None))
        .expect("the full-fraction dwelling builds");
    let mut partial = Dwelling::from_config(config(&partial_path, 7, 28, 0, 24, None))
        .expect("the partial-fraction dwelling builds");

    for _ in 0..24 {
        full.step().expect("the full-fraction dwelling steps");
        partial.step().expect("the partial-fraction dwelling steps");
        let full_electric = electric_w(&full, "Air Conditioner");
        if full_electric == 0.0 {
            continue;
        }
        // The first cooling step: the two dwellings share the zone state, so
        // the served cooling ratio is the fraction too.
        let electric_ratio = electric_w(&partial, "Air Conditioner") / full_electric;
        assert!(
            (electric_ratio - 0.5).abs() < 1e-6,
            "the 0.5 HPXML cooling fraction must halve the assembled air conditioner's meter: \
             full={full_electric}, ratio={electric_ratio}"
        );
        let full_thermal = thermal_output_w(&full, "Air Conditioner");
        let partial_thermal = thermal_output_w(&partial, "Air Conditioner");
        assert!(
            full_thermal < 0.0,
            "the full-fraction air conditioner must deliver cooling at its first cooling step"
        );
        let thermal_ratio = partial_thermal / full_thermal;
        assert!(
            (thermal_ratio - 0.5).abs() < 1e-6,
            "the 0.5 HPXML cooling fraction must halve the assembled air conditioner's served \
             cooling: full={full_thermal}, partial={partial_thermal}, ratio={thermal_ratio}"
        );
        return;
    }
    panic!("the full-fraction air conditioner must draw power over the July day");
}

/// An HPXML heating fraction outside `[0.0, 1.0]` (or non-finite) fails the
/// dwelling build, naming the element and the system, before any step runs.
#[test]
fn out_of_range_hpxml_heating_fraction_fails_the_build() {
    for bad in ["1.5", "-0.1", "NaN", "inf"] {
        let (_dir, path) = home_with_heating_fraction(bad);
        let err = Dwelling::from_config(config(&path, 1, 15, 10, 1, None))
            .err()
            .unwrap_or_else(|| panic!("the fraction {bad} must fail the build"));
        assert!(
            matches!(err, HaresError::Io(_)),
            "the fraction {bad} must fail at the HPXML parse boundary, got {err:?}"
        );
        let message = err.to_string();
        assert!(
            message.contains("FractionHeatLoadServed") && message.contains("HeatingSystem1"),
            "the rejection must name the element and the system: {message}"
        );
    }
}
