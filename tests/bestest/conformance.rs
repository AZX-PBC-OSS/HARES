//! ASHRAE 140 Section 7 fixture conformance at the assembled solver boundary.
//!
//! The ten active BESTEST fixtures share one conformance contract: a non-leap
//! 2023 typical-year horizon of 31536000 seconds at the case's registered
//! timestep (8760 hourly steps, 35040 for the subhourly Case 640), a raised
//! floor exposed to
//! outdoor air with zero underside solar and wind, separate interior floor
//! optics, Table 5-6 `Rough` exterior texture, massless underfloor insulation
//! (`0/0`), and the Table A1-1 / EPW site metadata. These tests assemble each
//! fixture through `Dwelling::from_toml_config` and inspect the solver
//! boundary and resolved read-back the physics receives.

use chrono::Timelike;
use hares_core::Dwelling;

use super::cases::{ACTIVE_CASES, BestestCase, core_cases, extended_cases, in_depth_cases};

fn active_case(case_id: &str) -> BestestCase {
    let fixture_file = format!("{case_id}.toml");
    core_cases()
        .into_iter()
        .chain(extended_cases())
        .chain(in_depth_cases())
        .find(|case| case.fixture_file.eq_ignore_ascii_case(&fixture_file))
        .unwrap_or_else(|| panic!("case {case_id} is in the BESTEST registry"))
}

fn load(case_id: &str) -> Dwelling {
    let case = active_case(case_id);
    Dwelling::from_toml_config_with_reports(&case.fixture_path(), Some(Vec::new()))
        .unwrap_or_else(|err| panic!("case {case_id} builds: {err}"))
}

#[cfg(any(debug_assertions, feature = "observe_detailed"))]
fn floor_index(dwelling: &Dwelling) -> usize {
    dwelling
        .resolved_model()
        .boundaries
        .iter()
        .position(|boundary| boundary.id == "floor")
        .unwrap_or_else(|| panic!("the BESTEST fixture has a floor boundary"))
}

#[cfg(any(debug_assertions, feature = "observe_detailed"))]
fn floor_emittance(case_id: &str) -> f64 {
    if case_id == "195" { 0.1 } else { 0.9 }
}

/// Every active fixture runs the full non-leap 2023 typical year: 31536000
/// seconds at the case's registered timestep, including Dec 31.
#[test]
fn active_fixtures_run_the_full_non_leap_year() {
    for case_id in ACTIVE_CASES {
        let case = active_case(case_id);
        let dwelling = load(case_id);
        let expected_steps = 31_536_000_u64 / case.timestep_seconds as u64;
        assert_eq!(
            dwelling.clock.time_res.num_seconds(),
            case.timestep_seconds,
            "case {case_id}: the run steps at the case registry's registered timestep"
        );
        assert_eq!(
            dwelling.clock.total_steps(),
            expected_steps,
            "case {case_id}: the conformant typical year runs its full 31536000 s \
             horizon at the registered {} s timestep",
            case.timestep_seconds
        );
        let resolved = dwelling.resolved_model();
        assert_eq!(
            resolved.clock.steps, expected_steps,
            "case {case_id}: the resolved clock carries the full-horizon step count"
        );
        assert_eq!(
            resolved.clock.start.format("%Y-%m-%d").to_string(),
            "2023-01-01",
            "case {case_id}: the non-leap typical year starts 2023-01-01"
        );
    }
}

/// The raised-floor boundary contract at the assembled solver: the floor is
/// an exterior surface driven by outdoor air (no ground domain or interface),
/// tilt 180, zero underside solar, the case's exterior emittance, a
/// wind-sheltered zero local wind factor, and Table 5-6 Rough texture. The
/// interior face keeps its separate interior optics.
#[test]
#[cfg(any(debug_assertions, feature = "observe_detailed"))]
fn active_fixtures_assemble_the_conformant_raised_floor_boundary() {
    for case_id in ACTIVE_CASES {
        let dwelling = load(case_id);
        let floor_idx = floor_index(&dwelling);
        let emittance = floor_emittance(case_id);
        let config = dwelling.thermal_solver().config();

        let floor_surface = config
            .exterior_surfaces
            .iter()
            .find(|surface| surface.surface_id == floor_idx as u32)
            .unwrap_or_else(|| {
                panic!(
                    "case {case_id}: the raised floor is an exterior surface driven by outdoor air"
                )
            });
        assert_eq!(
            floor_surface.tilt_deg, 180.0,
            "case {case_id}: the raised floor is a tilt-180 underside"
        );
        assert_eq!(
            floor_surface.absorptance, 0.0,
            "case {case_id}: the raised-floor underside receives no solar"
        );
        assert_eq!(
            floor_surface.emissivity, emittance,
            "case {case_id}: the raised-floor exterior face carries the case emittance"
        );
        assert_eq!(
            floor_surface.local_wind_factor, 0.0,
            "case {case_id}: the raised-floor underside is wind-sheltered in the live exterior film"
        );
        assert_eq!(
            floor_surface.roughness_factor, 1.67,
            "case {case_id}: Table 5-6 gives the raised floor the Rough exterior texture"
        );
        assert!(
            config.ground_domains.is_empty() && config.ground_interfaces.is_empty(),
            "case {case_id}: the raised floor eliminates ground coupling"
        );
        let floor_diagnostic = dwelling
            .envelope_diagnostics()
            .boundaries
            .iter()
            .find(|diagnostic| diagnostic.boundary_idx == floor_idx)
            .unwrap_or_else(|| panic!("case {case_id}: the floor has an envelope diagnostic"));
        assert_eq!(
            floor_diagnostic.interior_emissivity, emittance,
            "case {case_id}: the interior floor keeps its separate emittance"
        );

        let solar_floor = config
            .interior_solar_zones
            .iter()
            .flat_map(|zone| zone.surfaces.iter())
            .find(|surface| surface.is_floor)
            .unwrap_or_else(|| panic!("case {case_id}: the interior solar model carries a floor"));
        assert_eq!(
            solar_floor.solar_absorptance, 0.6,
            "case {case_id}: the interior floor keeps its separate 0.6 absorptance"
        );
    }
}

/// ASHRAE 140 Table 5-6 declares every wall, roof, and raised-floor exterior
/// surface `Rough` (DOE-2 roughness factor 1.67); only glazing is VerySmooth.
#[test]
fn active_fixtures_assemble_rough_exterior_wall_roof_and_floor_textures() {
    for case_id in ACTIVE_CASES {
        let dwelling = load(case_id);
        let resolved = dwelling.resolved_model();
        let config = dwelling.thermal_solver().config();
        for surface in &config.exterior_surfaces {
            let boundary = resolved
                .boundaries
                .get(surface.surface_id as usize)
                .unwrap_or_else(|| {
                    panic!(
                        "case {case_id}: surface {} maps to a boundary",
                        surface.surface_id
                    )
                });
            use hares_input::hpxml::BoundaryType;
            if matches!(
                boundary.kind,
                BoundaryType::Wall | BoundaryType::Roof | BoundaryType::Floor
            ) {
                assert_eq!(
                    surface.roughness_factor, 1.67,
                    "case {case_id}: boundary {} carries Table 5-6 Rough texture",
                    boundary.id
                );
            }
        }
    }
}

const NORMATIVE_SITE_OVERRIDE: &str = r#"[simulation.site_location]
latitude_deg = 39.833
longitude_deg = -104.6509
elevation_m = 1650.0

"#;

fn write_epw_fixture_with_site_override(
    site_override: &str,
) -> (tempfile::TempDir, std::path::PathBuf) {
    let case = active_case("600");
    let original = std::fs::read_to_string(case.fixture_path()).expect("Case 600 fixture reads");
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let epw = root.join("data/examples/USA_CO_Denver.epw");
    let fixture = original
        .replace(NORMATIVE_SITE_OVERRIDE, site_override)
        .replace(
            "duration = 31536000",
            "duration = 3600\nwarmup = \"disabled\"",
        )
        .replace(
            "../../../data/examples/USA_CO_Denver.epw",
            &epw.display().to_string(),
        );
    let dir = tempfile::tempdir().expect("temporary synthetic fixture directory");
    let path = dir.path().join("600.toml");
    std::fs::write(&path, fixture).expect("synthetic fixture writes");
    (dir, path)
}

fn assert_epw_header_site(dwelling: &Dwelling) {
    let site = dwelling.resolved_model().site;
    // The EPW header rounds the normative table's more precise coordinates.
    assert_eq!(site.latitude_deg, 39.83);
    assert_eq!(site.longitude_deg, -104.65);
    assert_eq!(site.elevation_m, 1650.0);
    assert_eq!(site.utc_offset_h, -7.0);
}

/// A synthetic EPW run without a site-location override takes the weather
/// header's coordinates and elevation instead of the synthetic legacy values.
#[test]
fn synthetic_epw_weather_supplies_site_when_no_location_override_is_declared() {
    let (_dir, path) = write_epw_fixture_with_site_override("");
    let dwelling = Dwelling::from_toml_config_with_reports(&path, Some(Vec::new()))
        .expect("synthetic EPW dwelling builds without a site override");
    assert_epw_header_site(&dwelling);
}

/// A partial site-location override supplies only its declared fields; every
/// unset coordinate and elevation still falls back to the EPW header.
#[test]
fn synthetic_epw_weather_supplies_fields_missing_from_a_partial_site_override() {
    let (_dir, path) =
        write_epw_fixture_with_site_override("[simulation.site_location]\nutc_offset_h = -7.0\n\n");
    let dwelling = Dwelling::from_toml_config_with_reports(&path, Some(Vec::new()))
        .expect("synthetic EPW dwelling builds with a partial site override");
    assert_epw_header_site(&dwelling);
}

/// The Table A1-1 / EPW site metadata resolves to 1650 m, 39.833 N,
/// -104.6509 W on every active fixture (not the stale 1609 / 39.76 / -104.86).
/// The resolved elevation drives the site pressure at 1650 m, 0.506% below the
/// old 1609 m value, and therefore the fan/infiltration density and zone
/// capacitance of the conformant runs.
#[test]
fn active_fixtures_resolve_the_normative_site_metadata() {
    for case_id in ACTIVE_CASES {
        let dwelling = load(case_id);
        let site = dwelling.resolved_model().site;
        assert_eq!(
            site.latitude_deg, 39.833,
            "case {case_id}: Table A1-1 latitude"
        );
        assert_eq!(
            site.longitude_deg, -104.6509,
            "case {case_id}: Table A1-1 longitude"
        );
        assert_eq!(
            site.elevation_m, 1650.0,
            "case {case_id}: Table A1-1 elevation"
        );
        assert_eq!(
            site.utc_offset_h, -7.0,
            "case {case_id}: the Denver EPW standard-time offset"
        );
    }
}

/// ASHRAE 140-2020/2023 Section 7.2.2.1.4 specifies Case 640's morning setback
/// recovery from 07:00 to 08:00 as a linear ramp from 10 C to 20 C, with each
/// subhourly step ending at the ramped setpoint for the end of that step
/// (23:00-07:00 holds 10 C, 08:00-23:00 holds 20 C). Stepping 07:00-08:00 as a
/// discontinuous 20 C step or a single 3600 s ZOH step drives the lightweight
/// air node to ~19-20 C within minutes, inflating morning pick-up and pushing
/// annual heating load above the Annex B8 [2403, 2682] kWh band.
#[test]
fn case_640_ramps_heating_setpoint_linearly_across_morning_recovery_hour() {
    let mut dwelling = load("640");
    let construction_warnings = dwelling.take_warnings();
    assert!(
        !construction_warnings.iter().any(|warning| warning
            .message
            .contains("both the 'heating_setpoint' schedule column")),
        "Case 640's synthetic heating ramp must not report a false \
         heating_setpoint schedule-column/HPXML overlap warning: {construction_warnings:?}"
    );
    let dt_s = dwelling.clock.time_res.num_seconds();
    assert!(
        dt_s > 0 && dt_s < 3600 && 3600 % dt_s == 0,
        "case 640 must step subhourly (dt_s < 3600 dividing 3600) to resolve the \
         ASHRAE 140 Section 7.2.2.1.4 linear 07:00-08:00 setback recovery ramp, \
         got time_res = {dt_s} s"
    );

    let steps_for_nine_hours = (9 * 3600 / dt_s) as usize;
    let mut recovery_steps = 0usize;
    for _ in 0..steps_for_nine_hours {
        let step = dwelling
            .step()
            .expect("case 640 steps cleanly across Jan 1 morning recovery");
        let hour = step.timestamp.hour();
        let zone_temp_c = step.zone_temperatures_c[0].1;
        let ideal = dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name.contains("Ideal"))
            .expect("case 640 registers its Ideal HVAC unit");
        let heating_sp_c = ideal
            .telemetry()
            .get("schedule_heating_setpoint_c")
            .expect("ideal HVAC publishes its heating setpoint");

        if hour == 6 {
            assert!(
                (heating_sp_c - 10.0).abs() < 1e-6,
                "case 640 setback hour 06:00-07:00 must hold 10.0 C, got {heating_sp_c:.4} C"
            );
            assert!(
                (zone_temp_c - 10.0).abs() < 0.05,
                "case 640 zone temperature at 06:00-07:00 must hold 10.0 C, got {zone_temp_c:.4} C"
            );
        } else if hour == 7 {
            let end_secs_in_hour =
                i64::from(step.timestamp.minute()) * 60 + i64::from(step.timestamp.second()) + dt_s;
            let expected_c = 10.0 + 10.0 * (end_secs_in_hour as f64 / 3600.0);
            assert!(
                (heating_sp_c - expected_c).abs() < 1e-2,
                "case 640 recovery step at {} must target ramped setpoint {expected_c:.4} C, \
                 got {heating_sp_c:.4} C",
                step.timestamp.format("%H:%M:%S")
            );
            assert!(
                (zone_temp_c - expected_c).abs() < 0.05,
                "case 640 zone temperature at {} must track ramped setpoint {expected_c:.4} C, \
                 got {zone_temp_c:.4} C",
                step.timestamp.format("%H:%M:%S")
            );
            recovery_steps += 1;
        } else if hour == 8 {
            assert!(
                (heating_sp_c - 20.0).abs() < 1e-6,
                "case 640 post-recovery hour 08:00-09:00 must hold 20.0 C, got {heating_sp_c:.4} C"
            );
            assert!(
                (zone_temp_c - 20.0).abs() < 0.05,
                "case 640 zone temperature at 08:00-09:00 must hold 20.0 C, got {zone_temp_c:.4} C"
            );
        }
    }

    assert!(
        recovery_steps >= 2,
        "case 640 must execute multiple subhourly steps across 07:00-08:00, got {recovery_steps}"
    );
}

fn assert_case_640_recovery_start(start_time: &str, simulation_extra: &str) {
    let case = active_case("640");
    let original = std::fs::read_to_string(case.fixture_path()).expect("Case 640 fixture reads");
    let start_marker = "start_time = \"2023-01-01T00:00:00-07:00\"";
    let duration_marker = "duration = 31536000";
    let epw_marker = "../../../data/examples/USA_CO_Denver.epw";
    for marker in [start_marker, duration_marker, epw_marker] {
        assert_eq!(
            original.matches(marker).count(),
            1,
            "Case 640 fixture must carry '{marker}' exactly once to rewrite the short \
             recovery-start fixture"
        );
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let epw = root.join("data/examples/USA_CO_Denver.epw");
    let short_run = format!("duration = 3600\nwarmup = \"disabled\"\n{simulation_extra}");
    let fixture = original
        .replacen(start_marker, &format!("start_time = \"{start_time}\""), 1)
        .replacen(duration_marker, &short_run, 1)
        .replacen(epw_marker, &epw.display().to_string(), 1);
    let dir = tempfile::tempdir().expect("temporary synthetic fixture directory");
    let path = dir.path().join("640.toml");
    std::fs::write(&path, fixture).expect("synthetic fixture writes");
    let mut dwelling = Dwelling::from_toml_config_with_reports(&path, Some(Vec::new()))
        .expect("Case 640 builds at the recovery start");

    let step = dwelling.step().expect("the first recovery step runs");
    let ideal = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name.contains("Ideal"))
        .expect("case 640 registers its Ideal HVAC unit");
    let heating_sp_c = ideal
        .telemetry()
        .get("schedule_heating_setpoint_c")
        .expect("ideal HVAC publishes its heating setpoint");
    assert!(
        (heating_sp_c - 12.5).abs() < 1e-6,
        "the 07:00 row must resolve to 12.5 C, got {heating_sp_c} C"
    );
    assert!(
        step.hvac_heating_w > 0.0,
        "starting at 07:00 must heat from 10 C toward 12.5 C, not initialize at the 20 C \
         endpoint and free-float: heating={} W, cooling={} W, zone={} C",
        step.hvac_heating_w,
        step.hvac_cooling_w,
        step.zone_temperatures_c[0].1
    );
    assert_eq!(
        step.hvac_cooling_w, 0.0,
        "the recovery start must not require cooling from the hourly endpoint"
    );
    assert!(
        (step.zone_temperatures_c[0].1 - 12.5).abs() < 0.05,
        "the first 900 s step ends at the 12.5 C ramp target, got {} C",
        step.zone_temperatures_c[0].1
    );
}

/// A run that starts at 07:00 must initialize at the ramp's 10 C start, not
/// the hourly table's 20 C endpoint. Starting at the endpoint suppresses the
/// recovery heating call and leaves the first step free-floating above target.
#[test]
fn case_640_starting_at_recovery_heats_from_the_ramp_start_temperature() {
    assert_case_640_recovery_start("2023-01-01T07:00:00-07:00", "");
}

#[test]
fn case_640_recovery_start_uses_the_civil_clock_during_dst() {
    assert_case_640_recovery_start(
        "2023-03-12T06:00:00-07:00",
        "civil_timezone = \"America/Denver\"",
    );
}
