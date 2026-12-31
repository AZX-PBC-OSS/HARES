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

use hares_control::{DispatchRequest, DispatchTarget, PriorityTier};
use hares_core::Dwelling;
use hares_envelope::NaturalVentilationConfig;
use hares_equipment::{
    ElectricBaseboardConfig, EquipmentConfig, EquipmentRegistry, HvacSetpointConfig,
    IdealHvacConfig, RoomAcConfig,
};
use hares_types::{ControlCapabilities, ControlSignal, OperatingMode, telemetry_keys as tk};

mod common;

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

fn canonical_weather() -> PathBuf {
    project_root().join("data/examples/USA_CO_Denver.epw")
}

fn build(hpxml: &Path, schedule: &Path, weather: &Path) -> Dwelling {
    build_with_overrides(hpxml, schedule, weather, None)
}

fn build_cz4a() -> Dwelling {
    let dir = fixture_dir("parity/cz4a_ashp_hpwh");
    build(
        &dir.join("building.xml"),
        &dir.join("schedule.csv"),
        &canonical_weather(),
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
        &canonical_weather(),
    )
}

fn natural_ventilation(dwelling: &Dwelling) -> &NaturalVentilationConfig {
    dwelling
        .thermal_solver()
        .config()
        .primary_natural_ventilation()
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
        &canonical_weather(),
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
    let mut dwelling = build(&hpxml, &cz4a.join("schedule.csv"), &canonical_weather());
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
        &canonical_weather(),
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
            .last_prepared_natural_vent_flow_m3_s(),
        0.0,
        "the January fixture's -18 C outdoor temperature crosses the 10 C cutoff"
    );
}

#[test]
fn forced_open_and_no_vent_execute_through_the_dwelling() {
    use hares_input::NaturalVentilationMode;

    // The cz4a heat pump calls in January, so the interlock would close the
    // windows; opt out to isolate the forced-open comfort-gate bypass.
    let mut forced = cz4a_with_overrides(serde_json::json!({
        "natural_ventilation": {
            "mode": "forced_open",
            "open_fraction": 1.0,
            "close_on_hvac": false
        }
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

/// Builds a synthetic single-zone dwelling with a fully operable south window
/// and an `IdealHVAC` unit, so the interlock can be exercised with precise
/// control over the setpoints, the HVAC call, and the window state. The
/// natural-ventilation mode is `forced_open`, which bypasses the comfort gate
/// so the only thing that can close the windows is the HVAC interlock.
fn synthetic_interlock_dwelling(
    heating_c: f64,
    cooling_c: f64,
    deadband_c: f64,
    close_on_hvac: bool,
) -> Dwelling {
    let nv_section =
        format!("mode = \"forced_open\"\nopen_fraction = 1.0\nclose_on_hvac = {close_on_hvac}");
    synthetic_ventilation_dwelling(heating_c, cooling_c, deadband_c, &nv_section)
}

/// Builds a synthetic single-zone dwelling with an operable south window and
/// the supplied `[natural_ventilation]` table body.
fn synthetic_ventilation_dwelling(
    heating_c: f64,
    cooling_c: f64,
    deadband_c: f64,
    nv_section: &str,
) -> Dwelling {
    common::synthetic_natural_ventilation_dwelling(heating_c, cooling_c, deadband_c, nv_section)
}

/// The synthetic fixture options with warm-up disabled and explicit weather so
/// every build starts from the same initial zone temperature with empty solver
/// caches.
const NO_WARMUP_NATURAL_VENTILATION_OPTIONS: common::SyntheticNaturalVentilationOptions =
    common::SyntheticNaturalVentilationOptions {
        warmup_disabled: true,
        explicit_weather: true,
    };

/// Builds a deterministic synthetic dwelling with warm-up disabled so every
/// build starts from the same initial zone temperature with empty solver
/// caches, and the heating and cooling setpoints drive the supplied
/// `[natural_ventilation]` table body.
fn synthetic_no_warmup_ventilation_dwelling(
    heating_c: f64,
    cooling_c: f64,
    deadband_c: f64,
    nv_section: &str,
) -> Dwelling {
    common::synthetic_natural_ventilation_dwelling_with_options(
        heating_c,
        cooling_c,
        deadband_c,
        nv_section,
        NO_WARMUP_NATURAL_VENTILATION_OPTIONS,
    )
}

/// Builds a deterministic synthetic dwelling for override comparisons:
/// warm-up is disabled so two builds with the same seed start from the same
/// initial zone temperature, and the heating setpoint warms the zone past the
/// comfort base with the HVAC interlock disabled in the supplied
/// `[natural_ventilation]` table body.
fn synthetic_override_ventilation_dwelling(nv_section: &str) -> Dwelling {
    synthetic_no_warmup_ventilation_dwelling(26.0, 39.0, 0.0, nv_section)
}

fn hourly_schedule_array(value: f64) -> String {
    let values = vec![format!("{value}"); 24].join(", ");
    format!("[{values}]")
}

/// A cz4a dwelling with a natural-ventilation override and a multi-step run.
fn cz4a_with_natural_ventilation(hours: i64, overrides: serde_json::Value) -> Dwelling {
    let dir = fixture_dir("parity/cz4a_ashp_hpwh");
    Dwelling::from_hpxml(
        &dir.join("building.xml"),
        &dir.join("schedule.csv"),
        &canonical_weather(),
        chrono::DateTime::parse_from_rfc3339("2023-01-01T00:00:00-07:00")
            .expect("the fixture start time parses"),
        chrono::Duration::hours(1),
        chrono::Duration::hours(hours),
        Some(overrides),
        &project_root().join("python/hares/defaults"),
    )
    .expect("the fixture dwelling builds")
}

/// A cz4a dwelling with fully open operable windows and a multi-step run,
/// so the January heat pump calls across several steps.
fn cz4a_forced_open(hours: i64) -> Dwelling {
    cz4a_with_natural_ventilation(
        hours,
        serde_json::json!({
            "natural_ventilation": {"mode": "forced_open", "open_fraction": 1.0}
        }),
    )
}

/// The name of the first indoor space-conditioning unit that takes a mode
/// override, or panic when the fixture has none.
fn first_mode_overridable_indoor_hvac(dwelling: &Dwelling) -> String {
    dwelling
        .equipment()
        .iter()
        .find(|eq| {
            eq.descriptor().end_use.is_hvac()
                && eq
                    .descriptor()
                    .control_capabilities
                    .contains(ControlCapabilities::MODE_OVERRIDE)
        })
        .map(|eq| eq.descriptor().name.clone())
        .expect("the fixture carries an indoor HVAC unit with mode override")
}

/// Steps until the dwelling's HVAC delivers heating, returning the step's
/// delivered heating watts, or panics when heating never engages.
fn step_until_heating(dwelling: &mut Dwelling) -> f64 {
    for _ in 0..48 {
        let result = dwelling.step().expect("the fixture step succeeds");
        if result.hvac_heating_w > 0.0 {
            return result.hvac_heating_w;
        }
    }
    panic!("the fixture never delivers heating");
}

/// An indoor HVAC unit that calls closes the operable windows; the same
/// dwelling with `close_on_hvac = false` keeps them open.
#[test]
fn hvac_interlock_closes_operable_windows_while_hvac_calls() {
    let mut interlocked = synthetic_interlock_dwelling(38.0, 39.0, 0.0, true);
    let heating_w = step_until_heating(&mut interlocked);
    assert!(heating_w > 0.0, "the high heating setpoint forces a call");
    assert_eq!(
        interlocked
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s(),
        0.0,
        "the interlock closes the forced-open windows while the unit calls"
    );

    let mut simultaneous = synthetic_interlock_dwelling(38.0, 39.0, 0.0, false);
    step_until_heating(&mut simultaneous);
    assert!(
        simultaneous
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s()
            > 0.0,
        "close_on_hvac = false keeps the windows open while the unit calls"
    );

    #[cfg(feature = "observe")]
    {
        let closed = interlocked.thermal_solver().component_gains();
        assert_eq!(closed.natural_ventilation_scheduled_open_fraction, 1.0);
        assert_eq!(closed.natural_ventilation_open_fraction_eff, 0.0);
        assert!(closed.natural_ventilation_hvac_interlocked);
        assert!(closed.natural_ventilation_hvac_delivery_call);

        let open = simultaneous.thermal_solver().component_gains();
        assert_eq!(open.natural_ventilation_scheduled_open_fraction, 1.0);
        assert_eq!(open.natural_ventilation_open_fraction_eff, 1.0);
        assert!(!open.natural_ventilation_hvac_interlocked);
        assert!(open.natural_ventilation_hvac_delivery_call);
    }
}

/// With no HVAC call the operable windows stay open.
#[test]
fn hvac_interlock_leaves_windows_open_when_hvac_is_idle() {
    let mut idle = synthetic_interlock_dwelling(5.0, 39.0, 0.0, true);
    for _ in 0..4 {
        let result = idle.step().expect("the idle fixture step succeeds");
        assert_eq!(
            result.hvac_heating_w, 0.0,
            "the low heating setpoint never calls for heat"
        );
    }
    assert!(
        idle.thermal_solver().last_prepared_natural_vent_flow_m3_s() > 0.0,
        "an idle unit leaves the operable windows open"
    );
}

/// An actor-forced `Off` on the only calling unit reopens the windows on the
/// same step and the unit delivers no heat.
#[test]
fn actor_forced_off_reopens_the_interlocked_windows() {
    let mut dwelling = cz4a_forced_open(6);
    let name = first_mode_overridable_indoor_hvac(&dwelling);
    step_until_heating(&mut dwelling);
    assert_eq!(
        dwelling
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s(),
        0.0,
        "the baseline step is interlocked closed"
    );

    dwelling.apply_control(
        &name,
        ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        },
    );
    let forced = dwelling.step().expect("the forced-off step succeeds");
    assert_eq!(
        forced.hvac_heating_w, 0.0,
        "the forced-off unit delivers no heat"
    );
    assert!(
        dwelling
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s()
            > 0.0,
        "the windows reopen once the only calling unit is forced off"
    );
}

/// Water heating and ventilation-only fans do not close operable windows:
/// only indoor space-conditioning units participate. The run covers active
/// heat-pump water-heater and exhaust-fan steps and checks both prepare and
/// integration, whose actual-port failsafe must not mistake the water
/// heater's dehumidification-category heat removal for a dehumidifier.
#[test]
fn water_heater_and_ventilation_fan_do_not_close_the_windows() {
    let mut dwelling = cz4a_forced_open(48);
    let hvac = first_mode_overridable_indoor_hvac(&dwelling);
    let mut active_water_heating_steps = 0usize;
    let mut active_ventilation_steps = 0usize;

    for step in 0..48 {
        // Keep the space-conditioning unit off every step so no equipment
        // may close the windows through the HVAC interlock.
        dwelling.apply_control(
            &hvac,
            ControlSignal::ModeOverride {
                mode: OperatingMode::Off,
            },
        );
        let result = dwelling.step().expect("the water-heater step succeeds");
        assert_eq!(
            result.hvac_heating_w, 0.0,
            "the forced-off HVAC delivers no heat"
        );
        assert!(
            dwelling
                .thermal_solver()
                .last_prepared_natural_vent_flow_m3_s()
                > 0.0,
            "water heating and ventilation-only fans must not close the windows"
        );
        let gains = dwelling.thermal_solver().component_gains();
        assert!(
            gains.natural_vent_m3_s > 0.0,
            "the integrated airflow must stay open with no space-conditioning call: \
             step {step}, dehumidification port {} W",
            gains.hvac_dehumidification_w
        );
        active_water_heating_steps += usize::from(gains.hvac_dehumidification_w.abs() > 1.0);
        active_ventilation_steps += usize::from(dwelling.equipment().iter().any(|eq| {
            eq.descriptor().end_use == hares_types::EndUse::VENTILATION
                && eq
                    .core_output()
                    .flows
                    .electric_w
                    .is_some_and(|power| power.signed_w().abs() > 1.0)
        }));
        #[cfg(feature = "observe")]
        {
            assert!(!gains.natural_ventilation_hvac_interlocked);
            assert!(!gains.natural_ventilation_hvac_delivery_call);
        }
    }
    assert!(
        active_water_heating_steps > 0,
        "the fixture must exercise the water heater's indoor dehumidification port"
    );
    assert!(
        active_ventilation_steps > 0,
        "the fixture must exercise an active ventilation-only fan"
    );
}

/// A portable resistance heater is a plug load, not central HVAC: it runs
/// in the Independent stage, never closes the operable windows, and ignores
/// central heating setpoint changes.
#[test]
fn portable_heater_does_not_close_the_windows_and_ignores_central_setpoints() {
    let mut dwelling = synthetic_interlock_dwelling(5.0, 39.0, 0.0, true);
    let mut spec =
        common::sample_equipment_spec("Portable Heater", "Portable Heater", serde_json::json!({}));
    spec.parameters
        .insert("initial_on".into(), serde_json::json!(true));
    spec.parameters
        .insert("rated_power_w".into(), serde_json::json!(1500.0));
    spec.parameters
        .insert("radiant_fraction".into(), serde_json::json!(0.25));
    dwelling
        .add_equipment_spec(spec)
        .expect("portable heater adds live");

    {
        let heater = dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == "Portable Heater")
            .expect("portable heater is live");
        assert_eq!(heater.descriptor().end_use, hares_types::EndUse::PLUG_LOADS);
        assert_eq!(
            heater.descriptor().stage,
            hares_types::ExecutionStage::Independent
        );
        assert!(heater.thermostat_axes().is_none());
        assert!(heater.hvac_load_fraction().is_none());
        assert!(!heater.preview_hvac_call(dwelling.latest_env()));
    }

    let portable_power = |dwelling: &Dwelling| {
        dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == "Portable Heater")
            .and_then(|eq| eq.telemetry().get(tk::ELECTRIC_KW))
            .expect("portable heater reports electric power")
    };

    for step in 0..4 {
        let result = dwelling.step().expect("portable-heater step succeeds");
        assert_eq!(
            result.hvac_heating_w, 0.0,
            "step {step}: the portable heater is not HVAC heating delivery"
        );
        assert!(
            dwelling
                .thermal_solver()
                .last_prepared_natural_vent_flow_m3_s()
                > 0.0,
            "step {step}: the portable heater must not close the operable windows"
        );
        assert!(
            dwelling
                .thermal_solver()
                .component_gains()
                .natural_vent_m3_s
                > 0.0,
            "step {step}: integrated airflow stays open while the portable heater runs"
        );
        assert_eq!(portable_power(&dwelling), 1500.0);
    }

    let central_hvac = dwelling
        .equipment()
        .iter()
        .find(|eq| {
            eq.descriptor().end_use == hares_types::EndUse::HVAC_HEATING
                && eq.descriptor().stage == hares_types::ExecutionStage::Thermal
        })
        .map(|eq| eq.descriptor().name.clone())
        .expect("the synthetic interlock dwelling carries central heating");
    dwelling
        .apply_control_validated(
            &central_hvac,
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(38.0),
                cooling_setpoint_c: Some(39.0),
                deadband_c: Some(0.0),
            },
            None,
        )
        .expect("central heating setpoint accepts");
    let before = portable_power(&dwelling);
    let mut central_called = false;
    for _ in 0..8 {
        let central_step = dwelling.step().expect("central-call step succeeds");
        assert_eq!(
            portable_power(&dwelling).to_bits(),
            before.to_bits(),
            "a central heating setpoint change must not change the portable heater output"
        );
        central_called |= central_step.hvac_heating_w > 0.0;
    }
    assert!(
        central_called,
        "the central unit calls after its setpoint change"
    );
}

/// The interlock's re-prepare and the integrate build evaluate the
/// environment exactly once per step, including the step whose HVAC call
/// closes the windows.
#[test]
fn interlock_step_evaluates_the_environment_once() {
    let mut dwelling = synthetic_interlock_dwelling(38.0, 39.0, 0.0, true);
    dwelling.step().expect("the first step");
    let before = dwelling.thermal_solver().environment_evaluations();
    dwelling.step().expect("the second step");
    let after = dwelling.thermal_solver().environment_evaluations();
    assert_eq!(
        after - before,
        1,
        "one environment evaluation per interlocked step"
    );
}

/// The rare Step 2c actor-override reconciliation re-prepares the solver but
/// reuses the captured environment half, so the step still evaluates it once.
#[test]
fn actor_override_reconciliation_evaluates_the_environment_once() {
    let mut dwelling = synthetic_interlock_dwelling(38.0, 39.0, 0.0, true);
    let name = first_mode_overridable_indoor_hvac(&dwelling);
    step_until_heating(&mut dwelling);
    let before = dwelling.thermal_solver().environment_evaluations();
    dwelling.apply_control(
        &name,
        ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        },
    );
    dwelling.step().expect("the actor-override step");
    let after = dwelling.thermal_solver().environment_evaluations();
    assert_eq!(
        after - before,
        1,
        "the Step 2c reconciliation reuses the environment capture"
    );
}

/// An idle natural-ventilation preview step runs one lightweight context
/// preview and one committing full prepare, with the open airflow solve.
#[test]
fn idle_interlock_step_runs_one_lightweight_preview_and_one_prepare() {
    let mut dwelling = synthetic_no_warmup_ventilation_dwelling(
        5.0,
        39.0,
        0.0,
        "mode = \"forced_open\"\nopen_fraction = 1.0\nclose_on_hvac = true",
    );
    let solver = dwelling.thermal_solver();
    let prepares = solver.full_prepare_calls();
    let previews = solver.preview_duct_context_calls();
    let environment = solver.environment_evaluations();
    let airflows = solver.airflow_computations();

    let result = dwelling.step().expect("the idle step succeeds");
    assert_eq!(result.hvac_heating_w, 0.0);
    let solver = dwelling.thermal_solver();
    assert_eq!(solver.full_prepare_calls() - prepares, 1);
    assert_eq!(solver.preview_duct_context_calls() - previews, 1);
    assert_eq!(solver.environment_evaluations() - environment, 1);
    assert_eq!(solver.airflow_computations() - airflows, 1);
}

/// A calling natural-ventilation step computes the lightweight preview
/// context instead of an open preview prepare, then runs one closed committing
/// full prepare and one closed airflow solve.
#[test]
fn calling_interlock_step_runs_one_lightweight_preview_and_one_prepare() {
    let mut dwelling = synthetic_no_warmup_ventilation_dwelling(
        38.0,
        39.0,
        0.0,
        "mode = \"forced_open\"\nopen_fraction = 1.0\nclose_on_hvac = true",
    );
    let solver = dwelling.thermal_solver();
    let prepares = solver.full_prepare_calls();
    let previews = solver.preview_duct_context_calls();
    let environment = solver.environment_evaluations();
    let airflows = solver.airflow_computations();

    let result = dwelling.step().expect("the calling step succeeds");
    assert!(
        result.hvac_heating_w > 0.0,
        "the high heating setpoint forces a call"
    );
    let solver = dwelling.thermal_solver();
    assert_eq!(solver.full_prepare_calls() - prepares, 1);
    assert_eq!(solver.preview_duct_context_calls() - previews, 1);
    assert_eq!(solver.environment_evaluations() - environment, 1);
    assert_eq!(solver.airflow_computations() - airflows, 1);
    assert_eq!(
        solver.last_prepared_natural_vent_flow_m3_s(),
        0.0,
        "the committing prepare closes the windows for the call"
    );
}

/// ScriptF keeps the full open preview prepare because its interior-longwave
/// warm starts advance on every prepare, then runs the closed commit prepare.
#[cfg(feature = "experimental-scriptf")]
#[test]
fn scriptf_calling_step_keeps_open_preview_and_closed_commit_prepares() {
    let toml = common::synthetic_natural_ventilation_toml(
        38.0,
        39.0,
        0.0,
        "mode = \"forced_open\"\nopen_fraction = 1.0\nclose_on_hvac = true",
        NO_WARMUP_NATURAL_VENTILATION_OPTIONS,
    );
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("scriptf-interlock.toml");
    std::fs::write(&path, toml).expect("write the ScriptF interlock TOML");
    let mut dwelling = Dwelling::from_toml_config_with_interior_lwr_method(
        &path,
        None,
        hares_envelope::InteriorLwrMethod::ScriptF,
    )
    .expect("the ScriptF interlock dwelling builds");

    let result = dwelling.step().expect("the ScriptF calling step succeeds");
    assert!(result.hvac_heating_w > 0.0);
    let solver = dwelling.thermal_solver();
    assert!(!solver.can_drop_open_preview_prepare());
    assert_eq!(solver.full_prepare_calls(), 2);
    assert_eq!(solver.preview_duct_context_calls(), 0);
    assert_eq!(solver.environment_evaluations(), 1);
    assert_eq!(solver.airflow_computations(), 2);
    assert_eq!(solver.last_prepared_natural_vent_flow_m3_s(), 0.0);
}

/// With `close_on_hvac = false`, the observation-only preview path is gated on
/// the observe feature; either way the step runs one committing prepare and
/// one airflow solve.
#[test]
fn close_on_hvac_opt_out_preview_follows_the_feature_gate() {
    let mut dwelling = synthetic_no_warmup_ventilation_dwelling(
        38.0,
        39.0,
        0.0,
        "mode = \"forced_open\"\nopen_fraction = 1.0\nclose_on_hvac = false",
    );
    let solver = dwelling.thermal_solver();
    let prepares = solver.full_prepare_calls();
    let previews = solver.preview_duct_context_calls();
    let environment = solver.environment_evaluations();
    let airflows = solver.airflow_computations();

    let result = dwelling.step().expect("the calling step succeeds");
    assert!(result.hvac_heating_w > 0.0);
    let solver = dwelling.thermal_solver();
    assert_eq!(solver.full_prepare_calls() - prepares, 1);
    if cfg!(feature = "observe") {
        assert_eq!(
            solver.preview_duct_context_calls() - previews,
            1,
            "observe keeps the configured natural-ventilation delivery preview"
        );
    } else {
        assert_eq!(
            solver.preview_duct_context_calls() - previews,
            0,
            "without observe and without close_on_hvac no call preview runs"
        );
    }
    assert_eq!(solver.environment_evaluations() - environment, 1);
    assert_eq!(solver.airflow_computations() - airflows, 1);
    assert!(
        solver.last_prepared_natural_vent_flow_m3_s() > 0.0,
        "close_on_hvac = false keeps the windows open under the call"
    );
}

/// The Step 2c actor-override reconciliation still re-prepares after the
/// lightweight preview; the preview does not add a full prepare or an airflow
/// solve to the reconcile sequence.
#[test]
fn reconcile_step_keeps_one_preview_and_the_existing_full_prepares() {
    let mut dwelling = synthetic_no_warmup_ventilation_dwelling(
        38.0,
        39.0,
        0.0,
        "mode = \"forced_open\"\nopen_fraction = 1.0\nclose_on_hvac = true",
    );
    let name = first_mode_overridable_indoor_hvac(&dwelling);
    dwelling
        .add_actor(Box::new(IndoorHvacSignalActor {
            target: DispatchTarget::ByName(name.as_str().into()),
            signal: ControlSignal::ModeOverride {
                mode: OperatingMode::Off,
            },
            priority: PriorityTier::Grid,
        }))
        .expect("the forcing actor registers");

    let forced = dwelling.step().expect("the reconcile step succeeds");
    assert_eq!(forced.hvac_heating_w, 0.0);
    let solver = dwelling.thermal_solver();
    assert_eq!(solver.preview_duct_context_calls(), 1);
    assert_eq!(solver.full_prepare_calls(), 3);
    assert_eq!(solver.environment_evaluations(), 1);
    assert_eq!(solver.airflow_computations(), 2);
}

#[derive(Clone, Copy)]
enum VentilationCheckpointCase {
    AutomaticComfort,
    Scheduled,
    ForcedOpen,
    MidbandIdeal,
    ActorOverride,
}

fn ventilation_checkpoint_dwelling(case: VentilationCheckpointCase) -> Dwelling {
    match case {
        VentilationCheckpointCase::AutomaticComfort => cz4a_with_natural_ventilation(
            8,
            serde_json::json!({
                "natural_ventilation": {"mode": "automatic_comfort", "open_fraction": 1.0}
            }),
        ),
        VentilationCheckpointCase::Scheduled => cz4a_with_natural_ventilation(
            8,
            serde_json::json!({
                "natural_ventilation": {
                    "mode": "scheduled",
                    "open_fraction": 1.0,
                    "schedule": daily_profile(1.0)
                }
            }),
        ),
        VentilationCheckpointCase::ForcedOpen => {
            synthetic_interlock_dwelling(38.0, 39.0, 0.0, true)
        }
        VentilationCheckpointCase::MidbandIdeal => {
            synthetic_interlock_dwelling(20.0, 27.0, 4.0, true)
        }
        VentilationCheckpointCase::ActorOverride => {
            let mut dwelling = synthetic_interlock_dwelling(38.0, 39.0, 0.0, true);
            let name = first_mode_overridable_indoor_hvac(&dwelling);
            dwelling
                .add_actor(Box::new(IndoorHvacSignalActor {
                    target: DispatchTarget::ByName(name.as_str().into()),
                    signal: ControlSignal::ModeOverride {
                        mode: OperatingMode::Off,
                    },
                    priority: PriorityTier::Grid,
                }))
                .expect("the override actor registers");
            dwelling
        }
    }
}

/// Every natural-ventilation control path resumes bitwise: the step-local
/// interlock state is derived from checkpointed equipment and environment,
/// including the solve and actor reconciliation that follow a restore.
#[test]
fn natural_ventilation_checkpoint_restore_matches_continuous_run() {
    for case in [
        VentilationCheckpointCase::AutomaticComfort,
        VentilationCheckpointCase::Scheduled,
        VentilationCheckpointCase::ForcedOpen,
        VentilationCheckpointCase::MidbandIdeal,
        VentilationCheckpointCase::ActorOverride,
    ] {
        let step_count = if matches!(case, VentilationCheckpointCase::MidbandIdeal) {
            48
        } else {
            8
        };
        let checkpoint_step = step_count / 2;
        let mut continuous = ventilation_checkpoint_dwelling(case);
        let mut expected = Vec::new();
        for _ in 0..step_count {
            let result = continuous.step().expect("the continuous step succeeds");
            let flow = continuous
                .thermal_solver()
                .component_gains()
                .natural_vent_m3_s;
            expected.push((result, flow.to_bits()));
        }

        if matches!(case, VentilationCheckpointCase::MidbandIdeal) {
            assert!(
                expected.iter().skip(checkpoint_step).any(|(result, flow)| {
                    result.hvac_heating_w > 0.0 && f64::from_bits(*flow) == 0.0
                }),
                "the restored segment must exercise mid-band ideal-only closure"
            );
        }
        if matches!(case, VentilationCheckpointCase::ActorOverride) {
            assert!(
                expected
                    .iter()
                    .all(|(result, _)| result.hvac_heating_w == 0.0),
                "the actor must suppress the otherwise-calling unit"
            );
            assert!(
                expected.iter().any(|(_, flow)| f64::from_bits(*flow) > 0.0),
                "the actor-override case must exercise window reopening"
            );
        }

        let mut split = ventilation_checkpoint_dwelling(case);
        for _ in 0..checkpoint_step {
            split.step().expect("the split warm-in step succeeds");
        }
        let checkpoint = split.save_checkpoint().expect("the checkpoint saves");
        assert_eq!(checkpoint.format_version, hares_core::CHECKPOINT_VERSION);
        let mut restored = ventilation_checkpoint_dwelling(case);
        restored
            .load_checkpoint(checkpoint)
            .expect("the checkpoint restores");
        let mut actual = Vec::new();
        for _ in checkpoint_step..step_count {
            let result = restored.step().expect("the restored step succeeds");
            let flow = restored
                .thermal_solver()
                .component_gains()
                .natural_vent_m3_s;
            actual.push((result, flow.to_bits()));
        }
        assert_eq!(
            actual,
            expected[checkpoint_step..],
            "the restored run must reproduce the continuous run bitwise"
        );
    }
}

/// A mid-band `IdealHVAC` solve that delivers positive heat closes the
/// windows; the negative-sign counterpart (an idle unit) is covered by
/// `hvac_interlock_leaves_windows_open_when_hvac_is_idle`.
#[test]
fn ideal_midband_positive_solve_closes_the_windows() {
    // A 4 C deadband lets the zone sit between the setpoints across many
    // steps; the positive heating-bound solve closes the windows.
    let mut dwelling = synthetic_interlock_dwelling(20.0, 27.0, 4.0, true);
    let mut interlocked_delivery = 0usize;
    for _ in 0..48 {
        let result = dwelling.step().expect("the mid-band step succeeds");
        let flow = dwelling
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s();
        if result.hvac_heating_w > 0.0 && flow == 0.0 {
            interlocked_delivery += 1;
        }
    }
    assert!(
        interlocked_delivery > 0,
        "a positive mid-band ideal solve must close the windows"
    );
}

/// An actor-forced heating mode on a unit that was not calling closes the
/// windows through the Step 2c reconciliation, and the forced unit delivers
/// heat. The unit is first forced `Off` so the windows reopen and the Step 1c
/// preview reads no call.
#[test]
fn actor_forced_on_closes_the_windows() {
    let mut dwelling = cz4a_forced_open(6);
    let name = first_mode_overridable_indoor_hvac(&dwelling);

    dwelling.apply_control(
        &name,
        ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        },
    );
    dwelling.step().expect("the forced-off step succeeds");
    assert!(
        dwelling
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s()
            > 0.0,
        "the forced-off unit leaves the windows open"
    );

    dwelling.apply_control(
        &name,
        ControlSignal::ModeOverride {
            mode: OperatingMode::HeatingHP,
        },
    );
    let forced = dwelling.step().expect("the forced-on step succeeds");
    assert!(
        forced.hvac_heating_w > 0.0,
        "the forced-on heat pump delivers heat"
    );
    assert_eq!(
        dwelling
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s(),
        0.0,
        "the forced-on unit closes the windows through the reconciliation"
    );
}

/// A minimal in-step actor, so Step 2c reconciliation rather than Step 1a'
/// external dispatch owns the resulting control and window change.
struct IndoorHvacSignalActor {
    target: DispatchTarget,
    signal: ControlSignal,
    priority: PriorityTier,
}

impl hares_core::actor::Actor for IndoorHvacSignalActor {
    fn name(&self) -> &str {
        "IndoorHvacSignalActor"
    }

    fn output_variables(&self) -> &[hares_types::TelemetryField] {
        &[]
    }

    fn decide(&mut self, _env: &hares_types::EnvironmentState, out: &mut Vec<DispatchRequest>) {
        out.push(DispatchRequest {
            target: self.target.clone(),
            signal: self.signal.clone(),
            priority: self.priority,
        });
    }
}

/// An in-step actor that forces the only calling unit `Off` reopens the
/// windows through the Step 2c reconciliation: the Step 1c preview still saw
/// the call, so the closure must be undone under the corrected committed
/// state.
#[test]
fn in_step_actor_forced_off_reopens_the_interlocked_windows() {
    let mut dwelling = synthetic_interlock_dwelling(38.0, 39.0, 0.0, true);
    let name = first_mode_overridable_indoor_hvac(&dwelling);
    dwelling
        .add_actor(Box::new(IndoorHvacSignalActor {
            target: DispatchTarget::ByName(name.as_str().into()),
            signal: ControlSignal::ModeOverride {
                mode: OperatingMode::Off,
            },
            priority: PriorityTier::Grid,
        }))
        .expect("the forcing actor registers");

    let forced = dwelling.step().expect("the in-step override step succeeds");
    assert_eq!(
        forced.hvac_heating_w, 0.0,
        "the in-step forced-off unit delivers no heat"
    );
    assert!(
        dwelling
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s()
            > 0.0,
        "the Step 2c reconciliation reopens the windows"
    );
    #[cfg(feature = "observe")]
    assert!(
        !dwelling
            .thermal_solver()
            .component_gains()
            .natural_ventilation_hvac_delivery_call,
        "the reopened step reports no HVAC delivery call"
    );
}

/// An in-step actor that forces the unit into heating closes the windows
/// through the Step 2c reconciliation: the Step 1c preview read no call (the
/// unit was held off), so the closure is the reconciliation's.
#[test]
fn in_step_actor_forced_on_closes_the_windows() {
    let mut dwelling = cz4a_forced_open(6);
    let name = first_mode_overridable_indoor_hvac(&dwelling);
    // Hold the unit off for the first step so the Step 1c preview of the
    // second step reads no call.
    dwelling.apply_control(
        &name,
        ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        },
    );
    dwelling.step().expect("the held-off step succeeds");
    assert!(
        dwelling
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s()
            > 0.0,
        "the held-off unit leaves the windows open"
    );

    dwelling
        .add_actor(Box::new(IndoorHvacSignalActor {
            target: DispatchTarget::ByName(name.as_str().into()),
            signal: ControlSignal::ModeOverride {
                mode: OperatingMode::HeatingHP,
            },
            priority: PriorityTier::Grid,
        }))
        .expect("the forcing actor registers");
    let forced = dwelling
        .step()
        .expect("the in-step forced-on step succeeds");
    assert!(
        forced.hvac_heating_w > 0.0,
        "the in-step forced-on unit delivers heat"
    );
    assert_eq!(
        dwelling
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s(),
        0.0,
        "the Step 2c reconciliation closes the windows"
    );
}

/// An in-step setpoint change replaces the capacity solved for the old
/// target, so the zone reaches the new target on that same step. The
/// higher-priority setpoint must not suppress its own reconciled capacity.
#[test]
fn in_step_setpoint_change_reaches_the_new_target() {
    let mut dwelling = synthetic_interlock_dwelling(38.0, 39.0, 0.0, true);
    let name = first_mode_overridable_indoor_hvac(&dwelling);
    dwelling
        .add_actor(Box::new(IndoorHvacSignalActor {
            target: DispatchTarget::ByName(name.as_str().into()),
            signal: ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(35.0),
                cooling_setpoint_c: None,
                deadband_c: None,
            },
            priority: PriorityTier::UserOverride,
        }))
        .expect("the setpoint actor registers");

    let result = dwelling.step().expect("the in-step setpoint step succeeds");
    let zone_c = result
        .zone_temperatures_c
        .iter()
        .map(|(_, temperature_c)| *temperature_c)
        .next()
        .expect("the synthetic dwelling has one zone");
    assert!(
        (zone_c - 35.0).abs() < 0.05,
        "the reconciled capacity must reach the new 35 C target, got {zone_c} C"
    );
    assert!(
        result.hvac_heating_w > 0.0,
        "the new heating target still requires delivery"
    );
}

/// A setpoint change that leaves the thermostat in its deadband can still
/// create a positive ideal-capacity request. Step 2c must latch the windows
/// closed after seeing that delivery and size the final request against the
/// closed airflow rather than integrating the open-window solve.
#[test]
fn midband_setpoint_change_closes_before_ideal_delivery() {
    let mut dwelling = synthetic_interlock_dwelling(5.0, 39.0, 4.0, true);
    let name = first_mode_overridable_indoor_hvac(&dwelling);
    dwelling
        .add_actor(Box::new(IndoorHvacSignalActor {
            target: DispatchTarget::ByName(name.as_str().into()),
            signal: ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(14.0),
                cooling_setpoint_c: None,
                deadband_c: None,
            },
            priority: PriorityTier::UserOverride,
        }))
        .expect("the setpoint actor registers");

    let evaluations_before = dwelling.thermal_solver().environment_evaluations();
    let result = dwelling
        .step()
        .expect("the mid-band setpoint step succeeds");
    assert_eq!(
        dwelling.thermal_solver().environment_evaluations() - evaluations_before,
        1,
        "the extra closed re-prepare must reuse the step's environment capture"
    );
    assert!(
        result.hvac_heating_w > 0.0,
        "the changed heating bound requires ideal delivery"
    );
    let zone_c = result
        .zone_temperatures_c
        .iter()
        .map(|(_, temperature_c)| *temperature_c)
        .next()
        .expect("the synthetic dwelling has one zone");
    assert!(
        (zone_c - 14.0).abs() < 0.05,
        "the delivered request must come from the closed solve and reach 14 C, got {zone_c} C"
    );
    assert_eq!(
        dwelling
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s(),
        0.0,
        "the final ideal-capacity solve must be re-prepared with closed windows"
    );
    assert_eq!(
        dwelling
            .thermal_solver()
            .component_gains()
            .natural_vent_m3_s,
        0.0,
        "the final ideal delivery must not run against open windows"
    );
    #[cfg(feature = "observe")]
    {
        let gains = dwelling.thermal_solver().component_gains();
        assert!(gains.natural_ventilation_hvac_delivery_call);
        assert!(gains.natural_ventilation_hvac_interlocked);
        assert_eq!(gains.natural_ventilation_open_fraction_eff, 0.0);
    }
}

/// A zero load fraction suppresses a mid-band ideal-only delivery after the
/// open solve has latched the windows closed. The committed control must
/// reopen them rather than leaving the stale ideal-only closure in place.
#[test]
fn load_shed_reopens_after_midband_ideal_closure() {
    let mut baseline = synthetic_interlock_dwelling(22.0, 39.0, 4.0, true);
    let baseline_result = baseline
        .step()
        .expect("the baseline mid-band step succeeds");
    assert!(
        baseline_result.hvac_heating_w > 0.0,
        "the baseline must exercise positive mid-band ideal delivery"
    );
    assert_eq!(
        baseline
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s(),
        0.0,
        "the control must exercise ideal-only closure before the load shed"
    );

    let mut dwelling = synthetic_interlock_dwelling(22.0, 39.0, 4.0, true);
    let name = first_mode_overridable_indoor_hvac(&dwelling);
    dwelling
        .add_actor(Box::new(IndoorHvacSignalActor {
            target: DispatchTarget::ByName(name.as_str().into()),
            signal: ControlSignal::LoadFraction { fraction: 0.0 },
            priority: PriorityTier::Grid,
        }))
        .expect("the load-shed actor registers");

    let result = dwelling.step().expect("the load-shed step succeeds");
    assert_eq!(result.hvac_heating_w, 0.0);
    assert_eq!(
        dwelling.health().rejected_control_signals,
        0,
        "the ideal unit must accept its load-fraction control"
    );
    assert!(
        dwelling
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s()
            > 0.0,
        "the suppressed ideal-only delivery must not leave the windows closed"
    );
}

/// Restoring an ideal unit from a zero load fraction during actor dispatch
/// must size its new mid-band delivery against closed windows, just like the
/// opposite load-shed transition must reopen them.
#[test]
fn load_restoration_closes_before_midband_ideal_delivery() {
    let mut dwelling = synthetic_interlock_dwelling(20.0, 39.0, 4.0, true);
    let name = first_mode_overridable_indoor_hvac(&dwelling);
    dwelling.apply_control(&name, ControlSignal::LoadFraction { fraction: 0.0 });
    dwelling
        .add_actor(Box::new(IndoorHvacSignalActor {
            target: DispatchTarget::ByName(name.as_str().into()),
            signal: ControlSignal::LoadFraction { fraction: 1.0 },
            priority: PriorityTier::Grid,
        }))
        .expect("the load-restoration actor registers");

    let evaluations_before = dwelling.thermal_solver().environment_evaluations();
    let result = dwelling.step().expect("the load-restoration step succeeds");
    assert!(
        result.hvac_heating_w > 0.0,
        "the restored mid-band ideal unit delivers heat"
    );
    assert_eq!(
        dwelling.health().rejected_control_signals,
        0,
        "both load-fraction controls must reach the ideal unit"
    );
    assert_eq!(
        dwelling.thermal_solver().environment_evaluations() - evaluations_before,
        1,
        "the closed re-prepare must reuse the step's environment capture"
    );
    let zone_c = result
        .zone_temperatures_c
        .iter()
        .map(|(_, temperature_c)| *temperature_c)
        .next()
        .expect("the synthetic dwelling has one zone");
    assert!(
        (zone_c - 20.0).abs() < 0.05,
        "the delivered request must come from the closed solve and reach 20 C, got {zone_c} C"
    );
    assert_eq!(
        dwelling
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s(),
        0.0,
        "the final ideal-capacity solve must use closed windows"
    );
    assert_eq!(
        dwelling
            .thermal_solver()
            .component_gains()
            .natural_vent_m3_s,
        0.0,
        "the restored delivery must integrate against the same closed windows"
    );
}

/// A heat pump's load shed must reopen windows that its earlier thermostat
/// call closed when the shed suppresses all compressor and backup delivery.
#[test]
fn heat_pump_load_shed_reopens_the_interlocked_windows() {
    let dir = fixture_dir("parity/cz4a_ashp_hpwh");
    let mut dwelling = Dwelling::from_hpxml(
        &dir.join("building.xml"),
        &dir.join("schedule.csv"),
        &canonical_weather(),
        chrono::DateTime::parse_from_rfc3339("2023-01-01T00:00:00-07:00")
            .expect("the fixture start time parses"),
        chrono::Duration::hours(1),
        chrono::Duration::hours(6),
        Some(serde_json::json!({
            "natural_ventilation": {"mode": "forced_open", "open_fraction": 1.0},
            "ASHP Heater": {"backup_capacity_w": 0.0}
        })),
        &project_root().join("python/hares/defaults"),
    )
    .expect("the compressor-only fixture dwelling builds");
    let name = first_mode_overridable_indoor_hvac(&dwelling);
    step_until_heating(&mut dwelling);
    dwelling
        .add_actor(Box::new(IndoorHvacSignalActor {
            target: DispatchTarget::ByName(name.as_str().into()),
            signal: ControlSignal::LoadFraction { fraction: 0.0 },
            priority: PriorityTier::Grid,
        }))
        .expect("the load-shed actor registers");

    let result = dwelling
        .step()
        .expect("the heat-pump load-shed step succeeds");
    assert_eq!(result.hvac_heating_w, 0.0);
    assert!(
        dwelling
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s()
            > 0.0,
        "the load-shed step must reopen the windows"
    );
}

/// A small declared heating share must evaluate the window interlock against
/// its own sequential request, not the full zone load. The full-fraction
/// reference closes the windows on the same winter step, so the small-share
/// case distinguishes scaled delivery from an otherwise idle fixture.
#[test]
fn small_sequential_heating_share_does_not_close_windows_on_the_full_zone_load() {
    let build = |fraction: f64| {
        cz4a_with_overrides(serde_json::json!({
            "natural_ventilation": {"mode": "forced_open", "open_fraction": 1.0},
            "ASHP Heater": {
                "fraction_heating_load_served": fraction,
                "backup_capacity_w": 0.0
            }
        }))
    };
    let mut full = build(1.0);
    full.step().expect("the full-fraction reference steps");
    assert_eq!(
        full.thermal_solver().last_prepared_natural_vent_flow_m3_s(),
        0.0,
        "the full-fraction heat pump must close the windows on this heating call"
    );

    let mut zero = build(0.0);
    zero.step().expect("the zero-fraction reference steps");
    assert!(
        zero.thermal_solver().last_prepared_natural_vent_flow_m3_s() > 0.0,
        "the zero-fraction control must leave the windows open"
    );

    let mut partial = build(0.00001);
    let fraction = partial
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "ASHP Heater")
        .and_then(|eq| eq.hvac_load_fraction())
        .expect("the heat pump reports its fraction");
    assert_eq!(fraction, 0.00001);
    let result = partial.step().expect("the small-share dwelling steps");
    assert!(
        result.hvac_heating_w > 0.0 && result.hvac_heating_w <= 1.0,
        "this fixture must isolate the sub-threshold real delivery boundary: {}",
        result.hvac_heating_w
    );
    assert!(
        partial
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s()
            > 0.0,
        "the full zone load must not close windows when the unit's own share is below its delivery threshold"
    );
}

/// Add a dual-axis unit with a small declaration on both axes and explicit
/// comfort bounds for the scenario under test.
fn add_partial_dual_axis_unit(dwelling: &mut Dwelling, heating_c: f64, cooling_c: f64) {
    let config = EquipmentConfig::from_typed(
        "Partial Dual Axis".to_string(),
        "Ideal HVAC".to_string(),
        IdealHvacConfig {
            zone_id: Some(1),
            heating_capacity_w: Some(50_000.0),
            cooling_capacity_w: Some(50_000.0),
            fraction_heating_load_served: Some(0.01),
            fraction_cooling_load_served: Some(0.01),
            ideal_capacity_mode: Some(
                hares_equipment::hvac::heating_config::IdealCapacityModeConfig::On,
            ),
            deadband_c: Some(0.0),
            setpoint: HvacSetpointConfig {
                heating_setpoint_c: Some(heating_c),
                cooling_setpoint_c: Some(cooling_c),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .expect("the dual-axis config builds");
    let mut equipment = EquipmentRegistry::new()
        .create("Ideal HVAC", config.clone())
        .expect("the dual-axis unit creates");
    equipment
        .init(&config, dwelling.latest_env())
        .expect("the dual-axis unit initializes");
    dwelling
        .add_equipment(equipment)
        .expect("the dual-axis unit joins the roster");
}

/// A dual-axis unit must evaluate the interlock on the axis that is actually
/// calling. Its zero cooling share must not hide a real partial heating call.
#[test]
fn dual_axis_unit_closes_windows_on_its_active_axis_share() {
    let mut dwelling = synthetic_interlock_dwelling(38.0, 39.0, 0.0, true);
    dwelling
        .remove_equipment("Ideal HVAC")
        .expect("the host ideal unit leaves before the mixed roster is added");
    let registry = EquipmentRegistry::new();

    // The full cooling system leads the cooling sequence. The dual-axis unit's
    // subsequent 0.01 declaration therefore has a zero cooling share, while
    // it remains the only real heating member and carries a 0.01 heating share.
    let cooling_typed: RoomAcConfig = serde_json::from_value(serde_json::json!({
        "zone_id": 1,
        "capacity_w": 10_000.0,
        "eir": 0.3,
        "fraction_load_served": 1.0,
        "setpoint": {"cooling_setpoint_c": 39.0}
    }))
    .expect("the room AC config deserializes");
    let cooling_config = EquipmentConfig::from_typed(
        "Full Cooling".to_string(),
        "Room AC".to_string(),
        cooling_typed,
    )
    .expect("the room AC config builds");
    let mut cooling = registry
        .create("Room AC", cooling_config.clone())
        .expect("the room AC creates");
    cooling
        .init(&cooling_config, dwelling.latest_env())
        .expect("the room AC initializes");
    dwelling
        .add_equipment(cooling)
        .expect("the full cooling system joins first");

    add_partial_dual_axis_unit(&mut dwelling, 38.0, 39.0);

    let result = dwelling.step().expect("the mixed-roster dwelling steps");
    assert!(
        result.hvac_heating_w > 1.0,
        "the fixture must produce a real heating call above the interlock threshold: {} W",
        result.hvac_heating_w
    );
    assert_eq!(
        dwelling
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s(),
        0.0,
        "the active heating share must close the windows even though the cooling share is zero"
    );
}

/// The negative-solve counterpart: a zero heating share must not hide a real
/// partial cooling call on the same kind of dual-axis roster.
#[test]
fn dual_axis_unit_closes_windows_on_an_active_cooling_share() {
    let mut dwelling = synthetic_interlock_dwelling(5.0, 6.0, 0.0, true);
    dwelling
        .remove_equipment("Ideal HVAC")
        .expect("the host ideal unit leaves before the mixed roster is added");

    let heating_config = EquipmentConfig::from_typed(
        "Full Heating".to_string(),
        "Electric Baseboard".to_string(),
        ElectricBaseboardConfig {
            equipment_id: None,
            zone_id: Some(1),
            capacity_w: 10_000.0,
            eir: 1.0,
            fraction_load_served: Some(1.0),
            setpoint: HvacSetpointConfig {
                heating_setpoint_c: Some(5.0),
                ..Default::default()
            },
        },
    )
    .expect("the baseboard config builds");
    let mut heating = EquipmentRegistry::new()
        .create("Electric Baseboard", heating_config.clone())
        .expect("the baseboard creates");
    heating
        .init(&heating_config, dwelling.latest_env())
        .expect("the baseboard initializes");
    dwelling
        .add_equipment(heating)
        .expect("the full heating system joins first");
    add_partial_dual_axis_unit(&mut dwelling, 5.0, 6.0);

    let result = dwelling.step().expect("the mixed-roster dwelling steps");
    assert!(
        result.hvac_cooling_w > 1.0,
        "the fixture must produce a real cooling call above the interlock threshold: {} W",
        result.hvac_cooling_w
    );
    assert_eq!(
        dwelling
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s(),
        0.0,
        "the active cooling share must close the windows even though the heating share is zero"
    );
}

/// An active indoor dehumidifier closes the operable windows (it is indoor
/// space-conditioning equipment), without activating ASHRAE 152 duct leakage.
#[test]
fn active_dehumidifier_closes_the_windows() {
    let root = project_root();
    let mut dwelling = Dwelling::from_hpxml(
        &root.join("tests/fixtures/hpxml/ochre_samples/base-appliances-dehumidifier.xml"),
        &root.join("data/examples/BEopt_example_schedule.csv"),
        &root.join("data/examples/USA_CO_Denver.epw"),
        chrono::DateTime::parse_from_rfc3339("2023-06-01T12:00:00-07:00")
            .expect("the fixture start time parses"),
        chrono::Duration::hours(1),
        chrono::Duration::hours(2),
        Some(serde_json::json!({
            "natural_ventilation": {"mode": "forced_open", "open_fraction": 1.0}
        })),
        &root.join("python/hares/defaults"),
    )
    .expect("the dehumidifier fixture dwelling builds");
    let dehumidifier = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().end_use == hares_types::EndUse::DEHUMIDIFIER)
        .map(|eq| eq.descriptor().name.clone())
        .expect("the fixture carries a dehumidifier");

    dwelling.apply_control(
        &dehumidifier,
        ControlSignal::ModeOverride {
            mode: OperatingMode::Cooling,
        },
    );
    dwelling.step().expect("the dehumidifier step succeeds");
    assert_eq!(
        dwelling
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s(),
        0.0,
        "an active dehumidifier closes the operable windows"
    );
    let gains = dwelling.thermal_solver().component_gains();
    assert!(
        gains.hvac_dehumidification_w.abs() > 1.0,
        "the fixture must deliver through the actual dehumidification port"
    );
    assert_eq!(
        gains.natural_vent_m3_s, 0.0,
        "the actual standalone dehumidifier also closes the integrated airflow"
    );
}

/// The committed-Tz diagnostic closure through the assembled dwelling: the
/// reported airflow gains must re-evaluate against the post-step zone
/// temperature the integration committed, not the pre-step temperature the
/// airflow solve read. The synthetic interlock fixture carries no forced
/// ventilation, so its prepared natural-ventilation flow is the flow the
/// gain's conductance used, and the gain must equal the conductance times
/// the committed driving gap exactly. The identity is asserted on idle
/// open-window steps, on a step where the HVAC delivers with
/// `close_on_hvac = false` (open windows beside active delivery), and the
/// interlocked step's gain must be exactly zero.
#[test]
fn airflow_diagnostics_close_at_the_committed_zone_temperature_through_the_dwelling() {
    use hares_physics::air_properties::moist_air_density_kg_m3;
    use hares_physics::constants::CP_DRY_AIR_J_KG_K;

    let assert_closes = |dwelling: &Dwelling, label: String| {
        let weather = &dwelling.latest_env().weather;
        let t_out = weather.outdoor_temp_c;
        let rho =
            moist_air_density_kg_m3(weather.pressure_pa(), t_out, weather.outdoor_humidity_ratio);
        let flow_m3_s = dwelling
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s();
        let t_committed = dwelling
            .thermal_solver()
            .zone_temperatures_c()
            .into_iter()
            .next()
            .expect("the synthetic interlock dwelling has one zone")
            .1;
        let gains = dwelling.thermal_solver().component_gains();
        // The gain's conductance was built as `rho * flow * cp` in that
        // order, so the recomputation repeats it; the recomputed gain itself
        // multiplies the committed driving gap.
        let expected_w = rho * flow_m3_s * CP_DRY_AIR_J_KG_K * (t_out - t_committed);
        assert!(
            (gains.natural_ventilation_w - expected_w).abs() <= 1e-9 * expected_w.abs().max(1.0),
            "{label}: the natural-ventilation gain must close at the committed \
             zone temperature: reported {} W, expected {expected_w} W \
             (t_out {t_out} C, committed {t_committed} C, flow {flow_m3_s} m3/s)",
            gains.natural_ventilation_w
        );
        let decomposition_w =
            gains.infiltration_w + gains.ventilation_w + gains.natural_ventilation_w;
        assert!(
            (decomposition_w - gains.combined_airflow_sensible_w).abs() < 1e-9,
            "{label}: the airflow components must partition the combined \
             sensible gain: {} + {} + {} against {} W",
            gains.infiltration_w,
            gains.ventilation_w,
            gains.natural_ventilation_w,
            gains.combined_airflow_sensible_w
        );
    };

    // Idle HVAC, windows open: the natural-ventilation coupling flows.
    let mut open_idle = synthetic_interlock_dwelling(5.0, 39.0, 0.0, false);
    for step in 0..3 {
        open_idle
            .step()
            .unwrap_or_else(|err| panic!("step {step} succeeds: {err}"));
        assert!(
            open_idle
                .thermal_solver()
                .last_prepared_natural_vent_flow_m3_s()
                > 0.0,
            "step {step}: the open windows must carry natural-ventilation flow"
        );
        assert_closes(&open_idle, format!("open-window idle step {step}"));
    }

    // Active delivery with the interlock opted out: the windows stay open
    // while the ideal unit delivers, and the gain still closes at the
    // committed temperature on that same step.
    let mut open_delivering = synthetic_interlock_dwelling(38.0, 39.0, 0.0, false);
    step_until_heating(&mut open_delivering);
    assert_closes(&open_delivering, "open-window heating step".to_string());

    // Active delivery under the default interlock: the windows close, so the
    // committed-temperature recomputation of the zero coupling is exact zero.
    let mut interlocked = synthetic_interlock_dwelling(38.0, 39.0, 0.0, true);
    step_until_heating(&mut interlocked);
    assert_eq!(
        interlocked
            .thermal_solver()
            .component_gains()
            .natural_ventilation_w,
        0.0,
        "the interlocked step's natural-ventilation gain must be exactly zero"
    );
}

/// Custom actor that emits an optional Step 2 signal in `decide` and a late
/// PV-time indoor-HVAC revision in `adjust_for_pv`.
struct PvTimeIndoorHvacActor {
    target: DispatchTarget,
    decide_signal: Option<ControlSignal>,
    pv_signal: ControlSignal,
    priority: PriorityTier,
}

impl hares_core::actor::Actor for PvTimeIndoorHvacActor {
    fn name(&self) -> &str {
        "PvTimeIndoorHvacActor"
    }

    fn output_variables(&self) -> &[hares_types::TelemetryField] {
        &[]
    }

    fn decide(&mut self, _env: &hares_types::EnvironmentState, out: &mut Vec<DispatchRequest>) {
        if let Some(signal) = &self.decide_signal {
            out.push(DispatchRequest {
                target: self.target.clone(),
                signal: signal.clone(),
                priority: self.priority,
            });
        }
    }

    fn adjust_for_pv(
        &mut self,
        _pv_w: f64,
        _env: &hares_types::EnvironmentState,
        out: &mut Vec<DispatchRequest>,
    ) {
        out.push(DispatchRequest {
            target: self.target.clone(),
            signal: self.pv_signal.clone(),
            priority: self.priority,
        });
    }
}

/// An indoor-HVAC forced-off emitted during PV-time actor re-evaluation must
/// reopen the operable windows before thermal delivery and integration, while
/// preserving single-evaluation environment caching.
#[test]
fn pv_reeval_actor_forced_off_reopens_the_interlocked_windows() {
    let mut dwelling = synthetic_interlock_dwelling(38.0, 39.0, 0.0, true);
    let name = first_mode_overridable_indoor_hvac(&dwelling);
    dwelling
        .add_actor(Box::new(PvTimeIndoorHvacActor {
            target: DispatchTarget::ByName(name.as_str().into()),
            decide_signal: None,
            pv_signal: ControlSignal::ModeOverride {
                mode: OperatingMode::Off,
            },
            priority: PriorityTier::Grid,
        }))
        .expect("the PV-time forcing actor registers");

    let evaluations_before = dwelling.thermal_solver().environment_evaluations();
    let result = dwelling
        .step()
        .expect("the PV-time forced-off step succeeds");
    assert_eq!(
        dwelling.thermal_solver().environment_evaluations() - evaluations_before,
        1,
        "PV-time window reconciliation must reuse the step's environment capture"
    );
    assert_eq!(
        result.hvac_heating_w, 0.0,
        "the PV-time forced-off unit must deliver no heat"
    );
    assert!(
        dwelling
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s()
            > 0.0,
        "PV-time reconciliation must reopen the prepared natural-ventilation flow"
    );
    assert!(
        dwelling
            .thermal_solver()
            .component_gains()
            .natural_vent_m3_s
            > 0.0,
        "the envelope integration must run with the reopened windows"
    );
    #[cfg(feature = "observe")]
    {
        let gains = dwelling.thermal_solver().component_gains();
        assert!(!gains.natural_ventilation_hvac_interlocked);
        assert!(!gains.natural_ventilation_hvac_delivery_call);
        assert!(gains.natural_ventilation_open_fraction_eff > 0.0);
    }
}

/// An indoor-HVAC load restoration emitted during PV-time actor re-evaluation
/// must close the operable windows and re-size ideal capacity against the
/// closed airflow before thermal delivery so ideal sizing and integration agree.
#[test]
fn pv_reeval_actor_load_restoration_closes_windows_before_ideal_delivery() {
    let build_compressor_only = || {
        let dir = fixture_dir("parity/cz4a_ashp_hpwh");
        Dwelling::from_hpxml(
            &dir.join("building.xml"),
            &dir.join("schedule.csv"),
            &canonical_weather(),
            chrono::DateTime::parse_from_rfc3339("2023-01-01T00:00:00-07:00")
                .expect("the fixture start time parses"),
            chrono::Duration::hours(1),
            chrono::Duration::hours(6),
            Some(serde_json::json!({
                "natural_ventilation": {"mode": "forced_open", "open_fraction": 1.0},
                "ASHP Heater": {"backup_capacity_w": 0.0}
            })),
            &project_root().join("python/hares/defaults"),
        )
        .expect("the compressor-only fixture dwelling builds")
    };

    // Baseline 1: uninterrupted closed-window heating step on the identical state.
    let mut reference = build_compressor_only();
    let ref_result = reference.step().expect("reference step succeeds");
    assert!(
        ref_result.hvac_heating_w > 0.0,
        "the reference step must call for heating on the first winter hour"
    );
    assert_eq!(
        reference
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s(),
        0.0,
        "the reference step closes windows before ideal sizing"
    );
    let ref_indoor_c = ref_result.zone_temperatures_c[0].1;

    // Baseline 2: open-window heating demand (`close_on_hvac = false`) on the
    // same winter hour, confirming that an un-reconciled open-window ideal
    // solve would request substantially more heat than the closed solve.
    let dir = fixture_dir("parity/cz4a_ashp_hpwh");
    let mut open_ref = Dwelling::from_hpxml(
        &dir.join("building.xml"),
        &dir.join("schedule.csv"),
        &canonical_weather(),
        chrono::DateTime::parse_from_rfc3339("2023-01-01T00:00:00-07:00")
            .expect("the fixture start time parses"),
        chrono::Duration::hours(1),
        chrono::Duration::hours(6),
        Some(serde_json::json!({
            "natural_ventilation": {
                "mode": "forced_open",
                "open_fraction": 1.0,
                "close_on_hvac": false
            },
            "ASHP Heater": {"backup_capacity_w": 0.0}
        })),
        &project_root().join("python/hares/defaults"),
    )
    .expect("the open-window reference dwelling builds");
    let open_result = open_ref.step().expect("open-window reference succeeds");
    assert!(
        open_result.hvac_heating_w > ref_result.hvac_heating_w + 500.0,
        "open-window heating ({} W) must exceed closed-window heating ({} W)",
        open_result.hvac_heating_w,
        ref_result.hvac_heating_w
    );

    // Subject: Step 2 sheds load to 0.0 (reopening windows in Step 2c), then
    // `adjust_for_pv` restores load to 1.0 before thermal delivery.
    let mut dwelling = build_compressor_only();
    let name = first_mode_overridable_indoor_hvac(&dwelling);
    dwelling
        .add_actor(Box::new(PvTimeIndoorHvacActor {
            target: DispatchTarget::ByName(name.as_str().into()),
            decide_signal: Some(ControlSignal::LoadFraction { fraction: 0.0 }),
            pv_signal: ControlSignal::LoadFraction { fraction: 1.0 },
            priority: PriorityTier::Grid,
        }))
        .expect("the PV-time restoration actor registers");

    let evaluations_before = dwelling.thermal_solver().environment_evaluations();
    let result = dwelling
        .step()
        .expect("the PV-time load-restoration step succeeds");
    assert_eq!(
        dwelling.thermal_solver().environment_evaluations() - evaluations_before,
        1,
        "PV-time window reconciliation must reuse the step's environment capture"
    );
    assert_eq!(
        dwelling
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s(),
        0.0,
        "the final ideal-capacity solve must run against closed windows"
    );
    assert_eq!(
        dwelling
            .thermal_solver()
            .component_gains()
            .natural_vent_m3_s,
        0.0,
        "envelope integration must run against the same closed windows"
    );
    // PV-time reconciliation runs after Independent-stage internal gains have
    // deposited to ports, so its closed-window solve accounts for those gains
    // and lands right on the closed-window target temperature rather than
    // carrying the much larger open-window heating request.
    let indoor_c = result.zone_temperatures_c[0].1;
    assert!(
        result.hvac_heating_w > 0.0
            && (result.hvac_heating_w - ref_result.hvac_heating_w).abs() < 200.0
            && result.hvac_heating_w < open_result.hvac_heating_w - 500.0,
        "PV-restored delivery ({} W) must come from the closed solve (ref {} W, open {} W)",
        result.hvac_heating_w,
        ref_result.hvac_heating_w,
        open_result.hvac_heating_w
    );
    // The PV-restored step and the plain reference differ only by the
    // actor-path re-evaluation, which the 200 W heating tolerance above
    // already admits. One step's zone response is about 0.19 C per 200 W,
    // so the temperature check carries the same tolerance the heating
    // check does.
    assert!(
        (indoor_c - ref_indoor_c).abs() < 0.2,
        "PV-restored zone temp ({indoor_c} C) must match closed-window target ({ref_indoor_c} C)"
    );
    #[cfg(feature = "observe")]
    {
        let gains = dwelling.thermal_solver().component_gains();
        assert!(gains.natural_ventilation_hvac_interlocked);
        assert!(gains.natural_ventilation_hvac_delivery_call);
        assert_eq!(gains.natural_ventilation_open_fraction_eff, 0.0);
    }
}

/// PV-time reconciliation must apply the same scaled sequential-delivery
/// threshold as the earlier control passes. An actor touching the equipment
/// must not reintroduce the full-zone direct-call preview and close windows
/// for a real request below 1 W.
#[test]
fn pv_reeval_preserves_open_windows_for_a_subthreshold_sequential_share() {
    let mut dwelling = cz4a_with_overrides(serde_json::json!({
        "natural_ventilation": {"mode": "forced_open", "open_fraction": 1.0},
        "ASHP Heater": {
            "fraction_heating_load_served": 0.00001,
            "backup_capacity_w": 0.0
        }
    }));
    let name = first_mode_overridable_indoor_hvac(&dwelling);
    dwelling
        .add_actor(Box::new(PvTimeIndoorHvacActor {
            target: DispatchTarget::ByName(name.as_str().into()),
            decide_signal: None,
            pv_signal: ControlSignal::LoadFraction { fraction: 1.0 },
            priority: PriorityTier::Grid,
        }))
        .expect("the PV-time actor registers");

    let result = dwelling.step().expect("the PV-time step succeeds");
    assert!(
        result.hvac_heating_w > 0.0 && result.hvac_heating_w <= 1.0,
        "the fixture must isolate the sub-threshold real request: {}",
        result.hvac_heating_w
    );
    assert!(
        dwelling
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s()
            > 0.0,
        "PV-time reconciliation must not close windows on the full-zone load"
    );
}

/// The Dwelling setter validation matches the solver contract: a fresh
/// dwelling reports no override, out-of-domain values are rejected without
/// changing the latch, and -0.0 canonicalizes to +0.0.
#[test]
fn natural_ventilation_override_validates_at_the_dwelling_boundary() {
    let mut dwelling = synthetic_interlock_dwelling(5.0, 39.0, 0.0, true);
    assert_eq!(dwelling.natural_ventilation_open_fraction_override(), None);
    for bad in [-0.001, 1.001, f64::NAN, f64::INFINITY] {
        let err = dwelling
            .set_natural_ventilation_open_fraction_override(Some(bad))
            .expect_err("an out-of-domain override must be rejected");
        assert!(
            err.to_string().contains("open-fraction override"),
            "the error names the control: {err}"
        );
        assert_eq!(
            dwelling.natural_ventilation_open_fraction_override(),
            None,
            "a rejected override leaves the latch unchanged"
        );
    }
    dwelling
        .set_natural_ventilation_open_fraction_override(Some(-0.0))
        .expect("signed zero is valid");
    assert_eq!(
        dwelling
            .natural_ventilation_open_fraction_override()
            .expect("override set")
            .to_bits(),
        0.0_f64.to_bits(),
        "-0.0 canonicalizes to +0.0"
    );
    dwelling
        .set_natural_ventilation_open_fraction_override(None)
        .expect("clearing is valid");
    assert_eq!(dwelling.natural_ventilation_open_fraction_override(), None);
    dwelling.step().expect("the run steps");
    let result = dwelling.finish().expect("the run finishes");
    assert!(
        result
            .provenance
            .replay_blockers
            .contains(&hares_types::ReplayBlocker::ExternalInput),
        "a caller-supplied operable-window override must prevent exact replay"
    );
}

/// A stochastic reset reseeds random streams without releasing the latched
/// operable-window override.
#[test]
fn natural_ventilation_override_survives_stochastic_reset() {
    let mut dwelling = synthetic_interlock_dwelling(5.0, 39.0, 0.0, true);
    dwelling
        .set_natural_ventilation_open_fraction_override(Some(0.4))
        .expect("valid override");

    dwelling.reseed(11).expect("reseed");

    assert_eq!(
        dwelling.natural_ventilation_open_fraction_override(),
        Some(0.4)
    );
}

/// The override reaches the dwelling's solver for every policy: Scheduled
/// and ForcedOpen replace the configured fraction, AutomaticComfort keeps
/// its comfort gate and adjustment, and NoVent cannot be enabled.
/// Steps an overridden dwelling and its configured-fraction reference in
/// lockstep, proving the override's step results and airflow match the
/// reference bitwise and open the windows within `steps`.
fn assert_override_matches_reference(
    label: &str,
    nv_override: &str,
    nv_reference: &str,
    steps: usize,
) {
    let mut overridden = synthetic_override_ventilation_dwelling(nv_override);
    let mut reference = synthetic_override_ventilation_dwelling(nv_reference);
    overridden
        .set_natural_ventilation_open_fraction_override(Some(0.8))
        .expect("valid override");
    let mut opened = false;
    for _ in 0..steps {
        let override_step = overridden.step().expect("override step");
        let reference_step = reference.step().expect("reference step");
        let override_flow = overridden
            .thermal_solver()
            .component_gains()
            .natural_vent_m3_s;
        let reference_flow = reference
            .thermal_solver()
            .component_gains()
            .natural_vent_m3_s;
        assert_eq!(
            override_flow.to_bits(),
            reference_flow.to_bits(),
            "{label}: override flow must match the configured 0.8 reference"
        );
        assert_eq!(override_step, reference_step, "{label}: step results");
        opened |= override_flow > 0.0;
    }
    assert!(opened, "{label}: the override must open the windows");
}

#[test]
fn natural_ventilation_override_reaches_the_dwelling_for_each_policy() {
    // Scheduled: a 0.5 schedule times configured 0.4 is replaced outright by
    // the 0.8 override, matching configured 0.8 with a unit schedule.
    assert_override_matches_reference(
        "scheduled 0.5 with override 0.8",
        &format!(
            "mode = \"scheduled\"\nopen_fraction = 0.4\nclose_on_hvac = false\nopen_fraction_schedule = {}",
            hourly_schedule_array(0.5)
        ),
        &format!(
            "mode = \"scheduled\"\nopen_fraction = 0.8\nclose_on_hvac = false\nopen_fraction_schedule = {}",
            hourly_schedule_array(1.0)
        ),
        3,
    );

    // ForcedOpen: the override replaces the configured fraction outright.
    assert_override_matches_reference(
        "forced_open",
        "mode = \"forced_open\"\nopen_fraction = 0.4\nclose_on_hvac = false",
        "mode = \"forced_open\"\nopen_fraction = 0.8\nclose_on_hvac = false",
        3,
    );

    // AutomaticComfort: heating warms the zone past the comfort base; the
    // override then matches configured 0.8 through the comfort gate and
    // adjustment.
    assert_override_matches_reference(
        "automatic_comfort",
        "mode = \"automatic_comfort\"\nopen_fraction = 0.4\nclose_on_hvac = false\nmax_outdoor_humidity_ratio = 0.02",
        "mode = \"automatic_comfort\"\nopen_fraction = 0.8\nclose_on_hvac = false\nmax_outdoor_humidity_ratio = 0.02",
        6,
    );

    // NoVent: the override is stored without enabling the AFN.
    let mut no_vent = synthetic_override_ventilation_dwelling("mode = \"no_vent\"");
    no_vent
        .set_natural_ventilation_open_fraction_override(Some(1.0))
        .expect("the override latches on a NoVent home");
    no_vent.step().expect("no-vent step");
    assert_eq!(
        no_vent.thermal_solver().component_gains().natural_vent_m3_s,
        0.0
    );
    assert_eq!(
        no_vent.natural_ventilation_open_fraction_override(),
        Some(1.0),
        "the override is stored even while NoVent suppresses flow"
    );
}

/// The HVAC interlock stays authoritative over an override through the
/// dwelling's prepare and integrate phases.
#[test]
fn natural_ventilation_override_keeps_the_dwelling_hvac_interlock() {
    let mut interlocked = synthetic_interlock_dwelling(38.0, 39.0, 0.0, true);
    interlocked
        .set_natural_ventilation_open_fraction_override(Some(0.5))
        .expect("valid override");
    let heating_w = step_until_heating(&mut interlocked);
    assert!(heating_w > 0.0);
    assert_eq!(
        interlocked
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s(),
        0.0,
        "the predictive interlock closes overridden windows"
    );
    assert_eq!(
        interlocked
            .thermal_solver()
            .component_gains()
            .natural_vent_m3_s,
        0.0,
        "the integrated airflow is closed too"
    );

    let mut open = synthetic_interlock_dwelling(38.0, 39.0, 0.0, false);
    open.set_natural_ventilation_open_fraction_override(Some(0.5))
        .expect("valid override");
    step_until_heating(&mut open);
    assert!(
        open.thermal_solver().last_prepared_natural_vent_flow_m3_s() > 0.0,
        "close_on_hvac = false keeps the overridden windows open"
    );
}

/// The override rides the thermal snapshot across both full checkpoint
/// restore and building-state restore, reproducing the next step bitwise.
#[test]
fn natural_ventilation_override_persists_across_checkpoint_and_building_restore() {
    let build = || synthetic_interlock_dwelling(5.0, 39.0, 0.0, true);

    let mut continuous = build();
    continuous
        .set_natural_ventilation_open_fraction_override(Some(0.4))
        .expect("valid override");
    continuous.step().expect("warm step");
    let checkpoint = continuous.save_checkpoint().expect("save checkpoint");
    assert_eq!(checkpoint.format_version, hares_core::CHECKPOINT_VERSION);
    assert_eq!(
        checkpoint.thermal.schema_version,
        hares_envelope::THERMAL_SNAPSHOT_SCHEMA_VERSION
    );
    assert_eq!(
        checkpoint
            .thermal
            .natural_ventilation_open_fraction_override,
        Some(0.4)
    );

    let expected_step = continuous.step().expect("continuous next step");
    let expected_flow = continuous
        .thermal_solver()
        .component_gains()
        .natural_vent_m3_s;
    assert!(expected_flow > 0.0);

    let mut restored = build();
    restored
        .set_natural_ventilation_open_fraction_override(Some(0.9))
        .expect("valid override");
    restored
        .load_checkpoint(checkpoint.clone())
        .expect("load checkpoint");
    assert_eq!(
        restored.natural_ventilation_open_fraction_override(),
        Some(0.4),
        "load_checkpoint restores the thermal snapshot override"
    );
    let actual_step = restored.step().expect("restored next step");
    let actual_flow = restored
        .thermal_solver()
        .component_gains()
        .natural_vent_m3_s;
    assert_eq!(actual_step, expected_step);
    assert_eq!(actual_flow.to_bits(), expected_flow.to_bits());

    let mut segment = build();
    assert_eq!(segment.natural_ventilation_open_fraction_override(), None);
    segment
        .restore_building_state(&checkpoint)
        .expect("building state restores");
    assert_eq!(
        segment.natural_ventilation_open_fraction_override(),
        Some(0.4),
        "restore_building_state transfers the thermal snapshot override"
    );
    segment.step().expect("segment step");
    assert!(
        segment.thermal_solver().component_gains().natural_vent_m3_s > 0.0,
        "the restored override governs the segment's airflow"
    );
}

/// A cz4a dwelling at an explicit timestep, forced-open windows, and the
/// natural-ventilation override.
fn cz4a_forced_open_at(time_res: chrono::Duration, duration: chrono::Duration) -> Dwelling {
    let dir = fixture_dir("parity/cz4a_ashp_hpwh");
    Dwelling::from_hpxml(
        &dir.join("building.xml"),
        &dir.join("schedule.csv"),
        &canonical_weather(),
        chrono::DateTime::parse_from_rfc3339("2023-01-01T00:00:00-07:00")
            .expect("the fixture start time parses"),
        time_res,
        duration,
        Some(serde_json::json!({
            "natural_ventilation": {"mode": "forced_open", "open_fraction": 1.0},
            "ASHP Heater": {"backup_capacity_w": 0.0}
        })),
        &project_root().join("python/hares/defaults"),
    )
    .expect("the 60 s cz4a dwelling builds")
}

fn ashp_heater_telemetry(dwelling: &Dwelling, key: &str) -> f64 {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "ASHP Heater")
        .and_then(|eq| eq.telemetry().get(key))
        .unwrap_or(0.0)
}

/// At 60 s the dynamic-ducted ASHP closes the operable windows only when the
/// solver request passes `ideal_capacity_has_delivery`: a positive delivering
/// request closes them, a suppressed zero-load-fraction request and a
/// wrong-sign setpoint request leave the windows open.
#[test]
fn sixty_second_ideal_capacity_delivery_governs_window_closure() {
    let mut dwelling =
        cz4a_forced_open_at(chrono::Duration::seconds(60), chrono::Duration::hours(4));
    let name = "ASHP Heater".to_string();
    let mut active_step = None;
    for step_index in 0..16 {
        let step = dwelling.step().expect("the 60 s interlock step succeeds");
        if step.hvac_heating_w <= 0.0 {
            continue;
        }
        assert_eq!(
            dwelling
                .thermal_solver()
                .last_prepared_natural_vent_flow_m3_s(),
            0.0,
            "step {step_index}: a delivering ideal request must close the windows"
        );
        let duct_infiltration = ashp_heater_telemetry(&dwelling, tk::DUCT_INFILTRATION_W);
        let duct_loss = ashp_heater_telemetry(&dwelling, tk::DUCT_LOSS_W);
        // A full-defrost step delivers fan heat only (zero coil capacity and
        // zero duct loss); keep stepping until a delivering coil step proves
        // the dynamic duct path.
        if duct_infiltration.abs() > 1e-9 || duct_loss.abs() > 1e-9 {
            active_step = Some((
                step_index,
                step.hvac_heating_w,
                duct_infiltration,
                duct_loss,
            ));
            break;
        }
    }
    let (active_index, active_w, duct_infiltration, duct_loss) = active_step.expect(
        "the cz4a 60 s run must produce a delivering step that exercises the dynamic duct path",
    );
    assert!(
        active_w > 0.0,
        "step {active_index}: the positive request must deliver heat"
    );
    assert!(
        duct_infiltration.abs() > 1e-9 || duct_loss.abs() > 1e-9,
        "the cz4a 60 s run must exercise the dynamic duct path: \
         infiltration={duct_infiltration} duct_loss={duct_loss}"
    );

    // A wrong-sign request (the zone is far above the lowered heating
    // setpoint) must not deliver and must leave the windows open.
    dwelling.apply_control(
        &name,
        ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(-20.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        },
    );
    let wrong_sign = dwelling.step().expect("the wrong-sign step succeeds");
    assert_eq!(
        wrong_sign.hvac_heating_w, 0.0,
        "a wrong-sign ideal request must not deliver heat"
    );
    assert!(
        dwelling
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s()
            > 0.0,
        "a wrong-sign ideal request must leave the operable windows open"
    );

    // Raising the setpoint back above the zone restores the positive
    // delivery and closes the windows again.
    dwelling.apply_control(
        &name,
        ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(25.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        },
    );
    let restored = dwelling
        .step()
        .expect("the restored positive step succeeds");
    assert!(
        restored.hvac_heating_w > 0.0,
        "the restored positive request must deliver heat again"
    );
    assert_eq!(
        dwelling
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s(),
        0.0,
        "the restored positive delivery must close the windows again"
    );

    // A positive solve suppressed by a zero load fraction is a zero delivery
    // in `ideal_capacity_has_delivery`: the windows must reopen as well.
    dwelling.apply_control(&name, ControlSignal::LoadFraction { fraction: 0.0 });
    let suppressed = dwelling.step().expect("the load-shed step succeeds");
    assert_eq!(
        suppressed.hvac_heating_w, 0.0,
        "a LoadFraction 0 request must suppress heating delivery"
    );
    assert!(
        dwelling
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s()
            > 0.0,
        "a suppressed ideal request must leave the operable windows open"
    );

    // Releasing the load fraction restores the positive delivery and closes
    // the windows again on the next 60 s step.
    dwelling.apply_control(&name, ControlSignal::LoadFraction { fraction: 1.0 });
    let reclosed = dwelling.step().expect("the load-restored step succeeds");
    assert!(
        reclosed.hvac_heating_w > 0.0,
        "the load-restored positive request must deliver heat again"
    );
    assert_eq!(
        dwelling
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s(),
        0.0,
        "the load-restored positive delivery must close the windows again"
    );
}

/// On a warming morning after a heating step, a simple heating unit's
/// thermostat remains latched in `Heating` at the 20 C setpoint (below its
/// deadband turn-off), so Step 1c previews a direct heating call and closes
/// the operable windows. When warm outdoor air and solar gains then make the
/// closed-window ideal-capacity solve return zero heat, Step 2 dispatches
/// `IdealCapacity(0 W)` from SolverFeedback with no actor touching indoor
/// HVAC. Step 2a/2c must not reuse the pre-solver preview to leave the
/// windows closed while the unit delivers nothing.
#[test]
fn zero_ideal_request_reopens_windows_after_early_heating_call_preview() {
    // The exact interior-exchange physics ends the heating call earlier than
    // the legacy model, so a 16 C mean keeps the prior heating step and puts
    // the zero-request step above 25 C.
    let toml = r#"
building_id = 1

[simulation]
start_time = "2024-06-21T08:00:00Z"
time_res = 3600
duration = 21600
warmup = "disabled"

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "ElectricResistance"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0

[weather]
outdoor_temp_c = 16.0
diurnal_amplitude_c = 12.0
dew_point_c = 8.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.5

[schedule]
occupancy = 4.0
occupants_present = true

[[windows]]
id = "win-1"
area_m2 = 6.0
azimuth_deg = 180.0
u_factor_w_m2_k = 3.0
shgc = 0.7
attached_to_wall_id = "wall-south"
fraction_operable = 0.67

[natural_ventilation]
mode = "forced_open"
open_fraction = 1.0
close_on_hvac = true
"#;
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("zero_ideal_interlock.toml");
    std::fs::write(&path, toml).expect("write synthetic zero-ideal interlock TOML");
    let mut dwelling = Dwelling::from_toml_config(&path)
        .expect("the synthetic zero-ideal interlock dwelling builds");

    assert!(
        dwelling
            .equipment()
            .iter()
            .any(|eq| eq.descriptor().equipment_type == "Electric Baseboard"),
        "expected a ductless Electric Baseboard indoor heating unit"
    );

    // Advance through the cool-morning heating steps so the baseboard's
    // thermostat is latched in `Heating` at the 20 C setpoint (below its
    // deadband turn-off) entering the first warm step where the closed-window
    // ideal solve drops to zero.
    let mut saw_prior_heating_step = false;
    let mut zero_request_step = None;
    for _ in 0..6 {
        let step = dwelling.step().expect("morning transition step succeeds");
        let flow = dwelling
            .thermal_solver()
            .last_prepared_natural_vent_flow_m3_s();
        if step.hvac_heating_w > 0.0 {
            assert_eq!(
                flow, 0.0,
                "active heating steps must keep the interlocked windows closed"
            );
            saw_prior_heating_step = true;
            continue;
        }
        if saw_prior_heating_step {
            zero_request_step = Some((step, flow));
            break;
        }
    }

    let (step, flow) = zero_request_step
        .expect("the warming morning must transition from active heating to a zero-request step");
    let outdoor_temp_c = dwelling.latest_env().weather.outdoor_temp_c;
    assert!(
        outdoor_temp_c > 25.0,
        "outdoor air ({outdoor_temp_c} C) must exceed the 20 C heating setpoint so opening the \
         windows neither induces a heating load nor lacks a stack temperature difference"
    );
    assert_eq!(
        step.hvac_heating_w, 0.0,
        "the zero ideal-capacity request must hold off heating delivery"
    );
    assert_eq!(
        step.hvac_cooling_w, 0.0,
        "no cooling runs on the zero-request heating step"
    );
    assert!(
        flow > 0.0,
        "a zero ideal-capacity request that holds off heating delivery must reopen the \
         interlocked windows rather than leaving them closed from the pre-solver preview"
    );

    #[cfg(feature = "observe")]
    {
        let gains = dwelling.thermal_solver().component_gains();
        assert!(
            !gains.natural_ventilation_hvac_interlocked,
            "the zero-request step must not remain marked HVAC-interlocked"
        );
        assert!(
            !gains.natural_ventilation_hvac_delivery_call,
            "the zero-request step must not report an active HVAC delivery call"
        );
    }
}
