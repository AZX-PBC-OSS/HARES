//! End-to-end natural ventilation geometry from real HPXML fixtures.
//!
//! Each test builds a dwelling through the production `Dwelling::from_hpxml`
//! entry point and reads the AFN apertures the solver assembled from the
//! fixture's window and wall geometry. The AFN physics itself is covered in
//! `hares_physics::natural_ventilation`; this suite pins the geometry
//! resolution and its wiring into `ThermalSolverConfig`, including the
//! side-ratio gross-area recovery, the OpenStudio-HPXML open-area fraction,
//! the per-storey band distribution, and the overhang-derived aperture height.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use hares_core::Dwelling;
use hares_envelope::NaturalVentilationConfig;

/// One foot in metres, for the fixture dimensions HPXML declares in feet.
const FT_TO_M: f64 = 0.3048;

/// The rim-joist-plus-subfloor height the storey band spacing adds per storey
/// above the first (the solver's own `RIM_JOIST_PER_STOREY_M`).
const RIM_JOIST_PER_STOREY_M: f64 = 0.1524;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fixture_dir(name: &str) -> PathBuf {
    project_root().join("tests/fixtures").join(name)
}

fn build(hpxml: &Path, schedule: &Path, weather: &Path) -> Dwelling {
    build_with_overrides(hpxml, schedule, weather, None)
}

fn build_cz4a() -> Dwelling {
    let dir = fixture_dir("parity/cz4a_ashp_hpwh");
    build(
        &dir.join("building.xml"),
        &dir.join("schedule.csv"),
        &dir.join("weather.epw"),
    )
}

fn build_resstock_22() -> Dwelling {
    let dir = fixture_dir("resstock/2025.1/bldg0000022");
    build(
        &dir.join("home.xml"),
        &dir.join("in.schedules.csv"),
        &fixture_dir("resstock/2025.1/weather/G1500030_2018.csv"),
    )
}

fn build_resstock_parity() -> Dwelling {
    let dir = fixture_dir("parity/resstock_bldg0112631_24h");
    build(
        &dir.join("building.xml"),
        &dir.join("schedule.csv"),
        &dir.join("weather.epw"),
    )
}

fn natural_ventilation(dwelling: &Dwelling) -> &NaturalVentilationConfig {
    dwelling
        .thermal_solver()
        .config()
        .natural_ventilation
        .as_ref()
        .expect("the fixture dwelling declares natural ventilation")
}

fn approx_eq(actual: f64, expected: f64, tolerance: f64) -> bool {
    (actual - expected).abs() <= tolerance
}

/// The OpenStudio-HPXML open area is
/// `window_area * fraction_operable * 0.5 * 0.2`, with the ANSI/RESNET/ICC 301
/// default operable fraction of 0.67. The builder records the openable area
/// (`area * 0.67 * 0.5`) and the runtime open fraction (`0.2`) separately, so
/// their product must reproduce the OpenStudio-HPXML number exactly.
#[test]
fn cz4a_open_area_matches_the_openstudio_hpxml_fraction() {
    let dwelling = build_cz4a();
    let nv = natural_ventilation(&dwelling);
    assert!(
        approx_eq(nv.open_fraction, 0.20, 1e-12),
        "the runtime open fraction is OpenStudio-HPXML's 0.20, got {}",
        nv.open_fraction
    );

    // The north wall's 48 ft^2 window.
    let window_area_m2 = 48.0 * 0.092_903_04;
    let north = nv
        .openings
        .iter()
        .find(|opening| opening.azimuth_deg == 0.0)
        .expect("the north window produced an aperture");
    let expected_openable = window_area_m2 * 0.67 * 0.5;
    assert!(
        approx_eq(north.openable_area_m2, expected_openable, 1e-12),
        "openable area {} must equal window_area * 0.67 * 0.5 = {expected_openable}",
        north.openable_area_m2
    );
    let open_area = north.openable_area_m2 * nv.open_fraction;
    let expected_open_area = window_area_m2 * 0.67 * 0.5 * 0.2;
    assert!(
        approx_eq(open_area, expected_open_area, 1e-12),
        "open area {open_area} must equal window_area * 0.67 * 0.5 * 0.2 = {expected_open_area}"
    );
}

/// The facade side ratio is the gross exterior conditioned wall area over the
/// wider orthogonal side's area. On `cz4a` the north wall carries a 20 ft^2
/// door on top of its windows, so its net area (252 ft^2) is smaller than its
/// gross (320 ft^2): the gross ratio `320/240 = 4/3` differs from the net
/// ratio `252/204 = 1.2353` the pre-fix code would have used.
#[test]
fn gross_wall_area_reconstruction_sets_facade_side_ratios() {
    let dwelling = build_cz4a();
    let nv = natural_ventilation(&dwelling);
    assert!(
        !nv.openings.is_empty(),
        "the fixture declares operable windows"
    );
    for opening in &nv.openings {
        let expected = match opening.azimuth_deg as i64 {
            0 | 180 => 4.0 / 3.0,
            90 | 270 => 0.75,
            other => panic!("unexpected facade azimuth {other}"),
        };
        assert!(
            approx_eq(opening.side_ratio, expected, 1e-12),
            "azimuth {}: side ratio {} must be the gross ratio {expected}",
            opening.azimuth_deg,
            opening.side_ratio
        );
        assert!(
            !approx_eq(opening.side_ratio, 252.0 / 204.0, 1e-3),
            "azimuth {}: the side ratio must not use the net-of-window area",
            opening.azimuth_deg
        );
    }
}

/// A two-storey dwelling splits every window's openable area evenly across the
/// two storey bands (the `min(1, f - k)/f` weights for `f = 2`), placing each
/// band's sill one ceiling-plus-rim above the band below so the upper opening
/// drives a larger stack.
#[test]
fn multi_storey_windows_distribute_across_storey_bands() {
    let dwelling = build_resstock_22();
    let nv = natural_ventilation(&dwelling);
    assert_eq!(
        nv.openings.len(),
        20,
        "10 operable windows split across 2 storey bands"
    );

    // Group openings by their window identity: for f = 2 each window emits
    // two bands with identical geometry and half the window's openable area.
    // The grouping is order-independent, so a builder that reorders its output
    // does not break the test.
    let mut bands: BTreeMap<(u64, u64, u64, u64), Vec<f64>> = BTreeMap::new();
    for opening in &nv.openings {
        bands
            .entry((
                opening.azimuth_deg.to_bits(),
                opening.height_m.to_bits(),
                opening.side_ratio.to_bits(),
                opening.openable_area_m2.to_bits(),
            ))
            .or_default()
            .push(opening.z_bot_m);
    }
    assert!(!bands.is_empty(), "the fixture declares operable windows");

    let mut step_m: Option<f64> = None;
    for ((_, height_bits, _, _), sills) in &bands {
        let height_m = f64::from_bits(*height_bits);
        let lower = sills.iter().copied().fold(f64::INFINITY, f64::min);
        let upper = sills.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let lower_count = sills
            .iter()
            .filter(|sill| approx_eq(**sill, lower, 1e-12))
            .count();
        let upper_count = sills
            .iter()
            .filter(|sill| approx_eq(**sill, upper, 1e-12))
            .count();
        assert!(upper > lower, "the upper band sits above the lower band");
        assert_eq!(
            lower_count, upper_count,
            "a window's two bands must each carry half its openable area"
        );
        assert_eq!(lower_count + upper_count, sills.len());

        // The band spacing is the ceiling height plus the rim joist, and the
        // lower band's sill is centred in the first storey (z_fnd = 0 for a
        // slab-on-grade dwelling).
        let this_step = upper - lower;
        match step_m {
            Some(previous) => assert!(
                approx_eq(previous, this_step, 1e-9),
                "every band pair must share the ceiling height"
            ),
            None => step_m = Some(this_step),
        }
        let ceiling_m = this_step - RIM_JOIST_PER_STOREY_M;
        assert!(
            approx_eq(lower, (ceiling_m - height_m) / 2.0, 1e-9),
            "the lower sill must be centred in the first storey"
        );
    }
}

/// A fractional storey count splits a window between the full lower band and
/// the partial upper band without changing the fixture's total openable area.
#[test]
fn fractional_storeys_preserve_area_and_weight_the_partial_band() {
    let dir = fixture_dir("parity/cz4a_ashp_hpwh");
    let hpxml_path = dir.join("building.xml");
    let xml = std::fs::read_to_string(&hpxml_path).expect("the fixture HPXML reads");
    let fractional_xml = xml
        .replace(
            "<NumberofConditionedFloors>1.0</NumberofConditionedFloors>",
            "<NumberofConditionedFloors>1.5</NumberofConditionedFloors>",
        )
        .replace(
            "<NumberofConditionedFloorsAboveGrade>1.0</NumberofConditionedFloorsAboveGrade>",
            "<NumberofConditionedFloorsAboveGrade>1.5</NumberofConditionedFloorsAboveGrade>",
        );
    assert_ne!(fractional_xml, xml, "both storey declarations changed");
    let temp = tempfile::tempdir().expect("the edited fixture directory exists");
    let edited_path = temp.path().join("building.xml");
    std::fs::write(&edited_path, fractional_xml).expect("the edited HPXML writes");
    let fractional = build(
        &edited_path,
        &dir.join("schedule.csv"),
        &dir.join("weather.epw"),
    );
    let nv = natural_ventilation(&fractional);

    let mut north: Vec<_> = nv
        .openings
        .iter()
        .filter(|opening| opening.azimuth_deg == 0.0)
        .collect();
    north.sort_by(|a, b| a.z_bot_m.total_cmp(&b.z_bot_m));
    assert_eq!(north.len(), 2, "1.5 storeys produce two bands");
    let full_openable = 48.0 * 0.092_903_04 * 0.67 * 0.5;
    assert!(approx_eq(
        north[0].openable_area_m2,
        full_openable * (2.0 / 3.0),
        1e-12
    ));
    assert!(approx_eq(
        north[1].openable_area_m2,
        full_openable * (1.0 / 3.0),
        1e-12
    ));
    assert!(approx_eq(
        north.iter().map(|opening| opening.openable_area_m2).sum(),
        full_openable,
        1e-12
    ));

    let single_storey = build_cz4a();
    let single_total: f64 = natural_ventilation(&single_storey)
        .openings
        .iter()
        .map(|opening| opening.openable_area_m2)
        .sum();
    let fractional_total: f64 = nv
        .openings
        .iter()
        .map(|opening| opening.openable_area_m2)
        .sum();
    assert!(
        approx_eq(fractional_total, single_total, 1e-12),
        "storey distribution conserves every window's area: {fractional_total} vs {single_total}"
    );
}

/// The resstock parity fixture's foundation top (1 ft above grade) raises every
/// sill by the same amount relative to the slab-on-grade building it mirrors.
#[test]
fn foundation_top_raises_every_sill() {
    let parity = build_resstock_parity();
    let nv = natural_ventilation(&parity);
    assert_eq!(nv.openings.len(), 20);
    // Height 1.0668 m (3.5 ft) on the first band: centred sill
    // (2.4384 - 1.0668)/2 = 0.6858 m plus the 0.3048 m foundation top. The
    // lowest such sill is the first storey's, whatever the opening order.
    let lowest_sill_m = nv
        .openings
        .iter()
        .filter(|opening| approx_eq(opening.height_m, 3.5 * FT_TO_M, 1e-9))
        .map(|opening| opening.z_bot_m)
        .fold(f64::INFINITY, f64::min);
    assert!(lowest_sill_m.is_finite(), "a 3.5 ft aperture exists");
    assert!(
        approx_eq(lowest_sill_m, 0.6858 + FT_TO_M, 1e-6),
        "the foundation top raises the first band's sill, got {lowest_sill_m}"
    );
}

/// The parsed overhang distances set the aperture height: the resstock fixture
/// declares 3.5 ft, 3.1 ft and 3.3 ft windows, and `cz4a` declares 4.0 ft.
#[test]
fn overhang_distances_set_the_aperture_height() {
    let resstock = build_resstock_22();
    let nv = natural_ventilation(&resstock);
    let heights: Vec<f64> = nv.openings.iter().map(|opening| opening.height_m).collect();
    for expected_ft in [3.5, 3.1, 3.3] {
        assert!(
            heights
                .iter()
                .any(|height| approx_eq(*height, expected_ft * FT_TO_M, 1e-9)),
            "a {expected_ft} ft overhang aperture must be present in {heights:?}"
        );
    }

    let cz4a = build_cz4a();
    for opening in &natural_ventilation(&cz4a).openings {
        assert!(
            approx_eq(opening.height_m, 4.0 * FT_TO_M, 1e-9),
            "cz4a declares 4.0 ft overhangs, got {}",
            opening.height_m
        );
    }
}

/// A window with no `<Overhangs>` takes the OpenStudio-HPXML 4.0 ft default,
/// and a standard dwelling raises no warning: `hares-fleet` marks any warning
/// `HomeStatus::Degraded`, so a spurious natural-ventilation warning would
/// degrade an ordinary home.
#[test]
fn absent_overhangs_use_the_default_and_raise_no_warning() {
    let hpxml = project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml");
    let cz4a = fixture_dir("parity/cz4a_ashp_hpwh");
    let mut dwelling = build(
        &hpxml,
        &cz4a.join("schedule.csv"),
        &cz4a.join("weather.epw"),
    );
    let nv = natural_ventilation(&dwelling);
    assert!(
        !nv.openings.is_empty(),
        "the sample declares operable windows"
    );
    for opening in &nv.openings {
        assert!(
            approx_eq(opening.height_m, 1.2192, 1e-12),
            "an absent overhang uses the 4.0 ft default, got {}",
            opening.height_m
        );
    }

    let warnings = dwelling.take_warnings();
    assert!(
        !warnings.iter().any(|warning| {
            warning
                .message
                .to_lowercase()
                .contains("natural ventilation")
                || warning.message.to_lowercase().contains("ventilation")
        }),
        "a standard dwelling must raise no natural-ventilation warning: {warnings:?}"
    );
}

/// Build a dwelling from the fixture with an explicit override map, so the
/// natural-ventilation override reaches the assembly exactly as a caller's
/// would.
fn build_with_overrides(
    hpxml: &Path,
    schedule: &Path,
    weather: &Path,
    overrides: Option<serde_json::Value>,
) -> Dwelling {
    Dwelling::from_hpxml(
        hpxml,
        schedule,
        weather,
        chrono::DateTime::parse_from_rfc3339("2023-01-01T00:00:00-07:00")
            .expect("the fixture start time parses"),
        chrono::Duration::minutes(60),
        chrono::Duration::hours(1),
        overrides,
        &project_root().join("python/hares/defaults"),
    )
    .unwrap_or_else(|err| panic!("{}: dwelling builds: {err}", hpxml.display()))
}

fn daily_profile(fraction: f64) -> serde_json::Value {
    let hours: Vec<f64> = vec![fraction; 24];
    let months: Vec<f64> = vec![1.0; 12];
    serde_json::json!({
        "kind": "daily_profile",
        "weekday": hours,
        "weekend": hours,
        "month_multipliers": months,
        "max_value": 1.0,
    })
}

fn cz4a_with_overrides(overrides: serde_json::Value) -> Dwelling {
    let dir = fixture_dir("parity/cz4a_ashp_hpwh");
    build_with_overrides(
        &dir.join("building.xml"),
        &dir.join("schedule.csv"),
        &dir.join("weather.epw"),
        Some(overrides),
    )
}

/// The resolved read-back reports the override's mode, cutoffs and schedule
/// provenance, and the solver's assembled policy mirrors it.
#[test]
fn scheduled_natural_ventilation_reports_and_applies_the_override() {
    use hares_input::NaturalVentilationMode;

    let mut dwelling = cz4a_with_overrides(serde_json::json!({
        "natural_ventilation": {
            "mode": "scheduled",
            "schedule": daily_profile(0.5),
            "min_outdoor_temp_c": 10.0,
            "max_outdoor_temp_c": 30.0,
        }
    }));
    let nv = dwelling
        .resolved_model()
        .natural_ventilation
        .as_ref()
        .expect("the dwelling reports a natural-ventilation entry");
    assert_eq!(nv.mode, NaturalVentilationMode::Scheduled);
    assert_eq!(nv.min_outdoor_temp_c, Some(10.0));
    assert_eq!(nv.max_outdoor_temp_c, Some(30.0));
    assert_eq!(nv.max_outdoor_humidity_ratio, None);
    assert_eq!(nv.t_base_c, None);
    assert_eq!(nv.schedule_kind, Some("daily profile"));

    let policy = &natural_ventilation(&dwelling).policy;
    assert_eq!(policy.min_outdoor_temp_c(), Some(10.0));

    dwelling.step().expect("the scheduled dwelling steps");
    assert_eq!(
        dwelling
            .thermal_solver()
            .component_gains()
            .natural_vent_m3_s,
        0.0,
        "the January fixture's -18 C outdoor temperature crosses the 10 C cutoff"
    );
}

#[test]
fn forced_open_and_no_vent_execute_through_the_dwelling() {
    use hares_input::NaturalVentilationMode;

    let mut forced = cz4a_with_overrides(serde_json::json!({
        "natural_ventilation": {"mode": "forced_open", "open_fraction": 1.0}
    }));
    let nv = forced
        .resolved_model()
        .natural_ventilation
        .as_ref()
        .expect("forced_open reports an entry");
    assert_eq!(nv.mode, NaturalVentilationMode::ForcedOpen);
    assert_eq!(nv.open_fraction, 1.0);
    forced.step().expect("the forced-open dwelling steps");
    assert!(
        forced.thermal_solver().component_gains().natural_vent_m3_s > 0.0,
        "forced open bypasses the comfort gate and produces AFN flow"
    );

    let mut no_vent = cz4a_with_overrides(serde_json::json!({
        "natural_ventilation": {"mode": "no_vent"}
    }));
    let nv = no_vent
        .resolved_model()
        .natural_ventilation
        .as_ref()
        .expect("no_vent reports a distinct entry");
    assert_eq!(nv.mode, NaturalVentilationMode::NoVent);
    no_vent.step().expect("the no-vent dwelling steps");
    assert_eq!(
        no_vent.thermal_solver().component_gains().natural_vent_m3_s,
        0.0,
        "no_vent suppresses the same dwelling's AFN flow"
    );
}

/// `close_on_hvac` defaults true and can be opted out.
#[test]
fn close_on_hvac_reaches_the_solver() {
    let default = cz4a_with_overrides(serde_json::json!({
        "natural_ventilation": {"mode": "forced_open"}
    }));
    assert!(
        default
            .thermal_solver()
            .natural_ventilation_closes_on_hvac()
    );

    let opted_out = cz4a_with_overrides(serde_json::json!({
        "natural_ventilation": {"mode": "forced_open", "close_on_hvac": false}
    }));
    assert!(
        !opted_out
            .thermal_solver()
            .natural_ventilation_closes_on_hvac()
    );
}
