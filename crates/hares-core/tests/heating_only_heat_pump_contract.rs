//! An autosized heating-only heat pump keeps the core-output contract.
//!
//! The OS-HPXML heating-only autosize samples declare a heat pump with no
//! HeatingCapacity or CoolingCapacity (both autosized) and
//! `FractionCoolLoadServed = 0`. The cooling side's space-fraction-scaled
//! extensive surfaces are all zero on every step, so on a warm step its
//! thermostat calls for cooling but the unit serves nothing: the published
//! operating mode resolves to Standby (an active mode backed by no flow
//! would violate the mode-flow guard), and the core output must satisfy
//! `validate_core_contract` on every step of the day.
//!
//! The ground-to-air heating-only sample is not among these cases: it fails
//! construction because its two-speed heat pump declares one heating
//! capacity where the heater init demands one value per speed, a separate
//! defect from the cooling-side contract violation fixed here.

use hares_core::DwellingSettings;
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use std::path::PathBuf;

use chrono::{Duration, TimeZone};
use hares_core::{Dwelling, DwellingConfig};

#[path = "../../../tests/support/denver_offset.rs"]
mod denver_offset;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

const HEATING_ONLY_SAMPLES: [&str; 2] = [
    "base-hvac-autosize-air-to-air-heat-pump-1-speed-heating-only.xml",
    "base-hvac-autosize-mini-split-heat-pump-ducted-heating-only.xml",
];

fn build_sample(sample: &str, month: u32) -> Dwelling {
    let sample_path = project_root()
        .join("vendors/OCHRE/test/OS-HPXML Sample Files")
        .join(sample);
    // The samples declare a heating-season setpoint only; the cooling
    // setpoint comes from the defaults. Inject a 71 °F cooling setpoint so
    // the July day deterministically calls for cooling: with the conditioned
    // basement merged into the conditioned space (OS-HPXML
    // geometry.rb `create_or_get_space`, 1704-1716), the ground-coupled
    // basement holds the zone under the defaulted 78 °F on a Denver July
    // day, and the mode contract the test pins (the cooler's operating mode
    // while its thermostat calls) would otherwise never be exercised.
    let xml = std::fs::read_to_string(&sample_path)
        .unwrap_or_else(|err| panic!("{sample} must be readable: {err}"));
    let with_cooling = xml.replace(
        "<SetpointTempHeatingSeason>68.0</SetpointTempHeatingSeason>",
        "<SetpointTempHeatingSeason>68.0</SetpointTempHeatingSeason>\n            \
         <SetpointTempCoolingSeason>71.0</SetpointTempCoolingSeason>",
    );
    assert_ne!(xml, with_cooling, "{sample} must carry a heating setpoint");
    let dir = tempfile::tempdir().expect("temp dir for the patched sample");
    let hpxml_path = dir.path().join(sample);
    std::fs::write(&hpxml_path, &with_cooling)
        .unwrap_or_else(|err| panic!("{sample} patch must be writable: {err}"));

    let start_time = denver_offset::denver_offset()
        .with_ymd_and_hms(2023, month, 15, 0, 0, 0)
        .single()
        .expect("valid start time");
    let config = DwellingConfig {
        hpxml: InputSource::Path(hpxml_path),
        schedule: None,
        weather: WeatherInput::Path(
            project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            hares_input::SimulationConfig {
                metrics_min_hvac_runtime_fraction:
                    hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
                metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
                daylight_saving: hares_input::DaylightSavingMode::default(),
                grid: Default::default(),
                max_memory_rows: None,
                scenario_seed: None,
                schedule_diversity: Default::default(),
                start_time,
                duration: Duration::hours(24),
                time_res: Duration::seconds(900),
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
                warmup: hares_input::Warmup::Disabled,
                strict_envelope_lut: false,
                physics_profile: hares_input::PhysicsProfile::default(),
            },
            None,
            1,
            None,
        ),
        // No schedule file: the dwelling generates the schedule from the
        // defaults profiles, the sweep's generated-schedule condition.
        zone_manifest: None,
    };
    Dwelling::from_config(config)
        .unwrap_or_else(|err| panic!("{sample} must build with autosized capacities: {err}"))
}

fn step_a_day(mut dwelling: Dwelling, sample: &str, month: u32) {
    let steps = 24 * 3600 / 900;
    let mut saw_standby_cooling_call = false;
    for step in 0..steps {
        dwelling.step().unwrap_or_else(|err| {
            panic!("{sample} month {month} step {step} must step without an error: {err}")
        });
        // The contract is enforced by the dwelling on every step (a
        // violation fails the run), but the mode check below keeps this test
        // meaningful if the step-path validation ever moved: a zero space
        // fraction serves no flow, so the cooler must never report an active
        // Cooling mode (the pre-fix defect delivered zone cooling with a
        // zero electric draw).
        for eq in dwelling.equipment() {
            if eq.descriptor().name.ends_with(" Cooler") {
                let mode = eq.telemetry().get("operating_mode").unwrap_or(0.0);
                // 2 = OperatingMode::Cooling, 4 = OperatingMode::Standby.
                assert_ne!(
                    mode, 2.0,
                    "{sample} month {month} step {step}: the cooler must not report \
                     an active Cooling mode while the zero space fraction serves no flow"
                );
                if mode == 4.0 {
                    saw_standby_cooling_call = true;
                }
            }
        }
    }
    if month == 7 {
        assert!(
            saw_standby_cooling_call,
            "{sample}: the July day must exercise a cooling call that the zero \
             space fraction resolves to Standby"
        );
    }
}

#[test]
fn autosize_heating_only_samples_step_a_day_without_a_contract_violation() {
    for sample in HEATING_ONLY_SAMPLES {
        for month in [1, 7] {
            let dwelling = build_sample(sample, month);
            step_a_day(dwelling, sample, month);
        }
    }
}
