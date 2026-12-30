//! Pinning test: ResStock 2025.1 bldg0000002 (a gas boiler with
//! hydronic baseboard distribution and a room AC sharing the conditioned
//! zone, Connecticut weather G0900090, January).
//!
//! Two behaviours found by the investigation and fixed are pinned here:
//!
//! 1. The boiler's equivalent-battery telemetry publishes its energy window
//!    every step (OCHRE publishes each end use's EBM window every step
//!    regardless of the thermostat's call, HVAC.py:601-602 and 620-641).
//!    The window used to vanish to zeros whenever the thermostat FSM rested
//!    in Deadband, which at coarse resolution is every step of an ideal-run
//!    dwelling. (`boiler_ebm_window_publishes_while_delivering`, observe.)
//! 2. The room AC never reaches cooling mode in January: the ideal dispatch
//!    delivers the HVAC's own share of the zone sensible column (the
//!    non-HVAC gains no longer double-counted), so the zone tracks the
//!    heating setpoint profile instead of riding the gains' bias above it.
//!    The HPXML pair (heating 67/70 F, cooling the constant 67 F) reconciles
//!    by strict inversion: the 70 F hours move to the 68.5 F midpoint and the
//!    67 F hours pass verbatim, while winter envelope losses keep the
//!    dwelling heating-dominated so the room AC never enters cooling mode.
//!    (`the_ac_never_cools_bldg2_in_january_and_the_zone_holds_the_heating_band`.)

use hares_core::DwellingSettings;
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{Duration, FixedOffset, TimeZone};
use hares_core::{Dwelling, DwellingConfig, SimulationConfig};

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn weather_for(bldg_dir: &Path) -> PathBuf {
    let xml = fs::read_to_string(bldg_dir.join("home.xml")).unwrap();
    let fips = parse_fips(&xml);
    let wdir = project_root().join("tests/fixtures/resstock/2025.1/weather");
    [format!("{fips}_2018.csv"), format!("{fips}.csv")]
        .iter()
        .map(|n| wdir.join(n))
        .find(|p| p.exists())
        .unwrap_or_else(|| wdir.join(format!("{fips}_2018.csv")))
}

fn parse_fips(xml: &str) -> String {
    for line in xml.lines() {
        if let Some(s) = line.find("<Name>") {
            let inner = &line[s + 6..];
            if let Some(e) = inner.find("</Name>") {
                let n = &inner[..e];
                if n.starts_with('G') {
                    return n.trim().to_string();
                }
            }
        }
    }
    "UNKNOWN".into()
}

fn bldg2_january_config() -> DwellingConfig {
    let bldg_dir = project_root().join("tests/fixtures/resstock/2025.1/bldg0000002");
    DwellingConfig {
        hpxml: InputSource::Path(bldg_dir.join("home.xml")),
        schedule: Some(InputSource::Path(bldg_dir.join("in.schedules.csv"))),
        weather: WeatherInput::Path(weather_for(&bldg_dir)),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            SimulationConfig {
                metrics_min_hvac_runtime_fraction:
                    hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
                metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
                daylight_saving: hares_input::DaylightSavingMode::default(),
                grid: Default::default(),
                max_memory_rows: None,
                scenario_seed: None,
                schedule_diversity: Default::default(),
                start_time: FixedOffset::west_opt(5 * 3600)
                    .unwrap()
                    .with_ymd_and_hms(2018, 1, 1, 0, 0, 0)
                    .unwrap(),
                duration: Duration::days(7),
                time_res: Duration::hours(1),
                reports: Vec::new(),
                diagnostics: false,
                metrics: false,
                output_chunk_size: 1024,
                setpoint_deadband_c: None,
                master_seed: 0,
                civil_timezone: None,
                site_location: hares_input::SiteLocationOverride::default(),
                max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
                health_policy: hares_input::HealthPolicy::default(),
                first_hour_interpolation: Default::default(),
                weather_year: hares_input::WeatherYear::default(),
                warmup: hares_input::Warmup::default(),
                strict_envelope_lut: false,
                physics_profile: hares_input::PhysicsProfile::default(),
            },
            None,
            2,
            None,
        ),
        zone_manifest: None,
    }
}

/// The zone tracks the reconciled heating setpoint profile (the 67 F hours
/// pass verbatim at 19.44 C, the 70 F hours move to the 68.5 F midpoint at
/// 20.28 C) and no cooling energy is delivered in January. The zone bound
/// accommodates the coarse 1 h step's overshoot in this heating-dominated
/// winter week, while the separate energy assertion proves no cooling is
/// delivered.
#[test]
fn the_ac_never_cools_bldg2_in_january_and_the_zone_holds_the_heating_band() {
    let mut dwelling = Dwelling::from_config(bldg2_january_config()).expect("build dwelling");
    // The step history is gone: the horizon's step results are what the
    // stepping loop itself collects.
    let total = dwelling.clock.total_steps();
    assert!(total >= 168, "a week at 1 h");
    let mut steps = Vec::new();
    for _ in 0..total {
        steps.push(dwelling.step().expect("step"));
    }

    let mut zone_min_c = f64::INFINITY;
    let mut zone_max_c = f64::NEG_INFINITY;
    let mut cooling_kwh = 0.0;
    for step in &steps {
        for (_, temp_c) in &step.zone_temperatures_c {
            zone_min_c = zone_min_c.min(*temp_c);
            zone_max_c = zone_max_c.max(*temp_c);
        }
        cooling_kwh += step.hvac_cooling_w / 1000.0;
    }
    assert!(
        cooling_kwh.abs() < 1e-9,
        "the room AC must deliver no cooling in a heating-dominated January, \
         got {cooling_kwh:.3} kWh"
    );
    assert!(
        zone_max_c < 21.3,
        "the zone must remain near the reconciled heating setpoint (max 20.28 C) on the \
         coarse 1 h steps in January, max {zone_max_c:.3}"
    );
    assert!(
        zone_min_c > 15.0,
        "the zone must not crash below the heating band in January, min {zone_min_c:.3}"
    );
}

/// The boiler's EBM window publishes on every step it delivers.
#[cfg(feature = "observe")]
#[test]
fn boiler_ebm_window_publishes_while_delivering() {
    use hares_types::telemetry_keys as tk;

    let mut dwelling = Dwelling::from_config(bldg2_january_config()).expect("build dwelling");
    dwelling.enable_observer(500);
    dwelling.simulate().expect("simulate");
    let snapshots = dwelling.drain_observations();
    assert!(
        snapshots.len() >= 160,
        "a week at 1 h: {} snapshots",
        snapshots.len()
    );

    let mut boiler_delivery_steps = 0;
    let mut boiler_delivered_with_ebm_window = 0;
    let mut ac_cooling_mode_steps = 0;

    for snap in &snapshots {
        let Some(phase) = snap.phases.post_thermal_equipment.as_ref() else {
            continue;
        };
        for eq in &phase.equipment {
            if eq.name == "Gas Boiler" {
                let delivering = eq
                    .telemetry
                    .get(tk::THERMAL_OUTPUT_W)
                    .is_some_and(|w| w > 0.0);
                if delivering {
                    boiler_delivery_steps += 1;
                    // The EBM window publishes while the unit delivers: the
                    // energy state (capacitance x (zone temp - 10 C)) is
                    // nonzero for any zone temp above 10 C and the max power
                    // is the rated capacity.
                    let energy = eq.telemetry.get(tk::EBM_ENERGY_KWH);
                    let max_power = eq.telemetry.get(tk::EBM_MAX_POWER_KW);
                    if energy.is_some_and(|e| e != 0.0) && max_power.is_some_and(|p| p > 0.0) {
                        boiler_delivered_with_ebm_window += 1;
                    }
                }
            }
            if eq.name == "Room AC"
                && eq
                    .telemetry
                    .get(tk::OPERATING_MODE)
                    .is_some_and(|m| m == 2.0)
            {
                ac_cooling_mode_steps += 1;
            }
        }
    }

    assert!(
        boiler_delivery_steps > 100,
        "a January week must call the boiler most steps, got {boiler_delivery_steps}"
    );
    assert_eq!(
        boiler_delivered_with_ebm_window, boiler_delivery_steps,
        "the boiler's EBM window must publish on every step it delivers \
         (OCHRE HVAC.py:601-602, 620-641): {boiler_delivered_with_ebm_window} of \
         {boiler_delivery_steps}"
    );
    assert_eq!(
        ac_cooling_mode_steps, 0,
        "the room AC must never reach cooling mode in a heating-dominated January"
    );
}
