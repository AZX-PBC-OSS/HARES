// Each bench binary compiles this module and uses a different subset of it.
#![allow(dead_code)]

use std::cell::RefCell;
use std::fs;
use std::num::{NonZeroUsize, ParseIntError};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use chrono::{DateTime, Duration, FixedOffset, TimeZone};
use hares_core::Dwelling;
use hares_core::{DwellingCheckpoint, DwellingConfig, SimulationConfig};

use hares_core::DwellingSettings;
use hares_fleet::{FleetSnapshot, SteppableFleet};
use hares_input::{
    DefaultsSource, Destination, Frequency, InputSource, PhysicsProfile, ReportSpec, Selection,
    WeatherInput,
};
use hares_types::{
    CoreCapabilities, CoreOutput, EndUse, EquipmentDescriptor, EquipmentId, ExecutionStage,
    FuelType, PortDeclaration, Telemetry,
};

#[path = "../tests/support/day_schedule_csv.rs"]
mod day_schedule_csv;
#[path = "../tests/support/ducted_hpxml.rs"]
mod ducted_hpxml;
#[path = "../tests/support/fixture_start.rs"]
mod fixture_start;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// One arm of a benchmark's physics-profile axis. The unsuffixed criterion ID
/// is the Fast arm so every existing benchmark keeps its byte-for-byte ID and
/// pairs like-for-like with the legacy base at the gate's threshold; the
/// final-segment `/accurate` ID is the Accurate arm under the same target and
/// group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProfileArm {
    pub profile: PhysicsProfile,
    suffix: &'static str,
}

impl ProfileArm {
    /// The criterion ID for `base_id` under this arm: byte-for-byte unchanged
    /// for Fast and with the final `/accurate` segment for Accurate.
    pub fn id(self, base_id: impl std::fmt::Display) -> String {
        format!("{base_id}{}", self.suffix)
    }
}

/// The Fast arm for single-run (profile-neutral) benchmark fixtures and the
/// base-paired benchmarks: the existing criterion ID stays
/// byte-for-byte stable and runs Fast explicitly.
pub const FAST_ARM: ProfileArm = ProfileArm {
    profile: PhysicsProfile::Fast,
    suffix: "",
};

/// The Accurate arm's final-segment criterion ID suffix.
const ACCURATE_ARM: ProfileArm = ProfileArm {
    profile: PhysicsProfile::Accurate,
    suffix: "/accurate",
};

/// The two arms every profile-sensitive benchmark registers: Fast first (the
/// existing unsuffixed ID), then Accurate with `/accurate` appended.
pub const PROFILE_ARMS: [ProfileArm; 2] = [FAST_ARM, ACCURATE_ARM];

/// The typed `SimulationConfig` every benchmark fixture builds. The profile is
/// a required typed argument and every shared default lives here, so no
/// fixture inherits the library default or selects a profile from the
/// environment.
pub fn bench_simulation_config(
    profile: PhysicsProfile,
    start_time: DateTime<FixedOffset>,
    duration: Duration,
    time_res: Duration,
    reports: Vec<ReportSpec>,
    diagnostics: bool,
    metrics: bool,
) -> SimulationConfig {
    SimulationConfig {
        metrics_min_hvac_runtime_fraction: hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
        metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        daylight_saving: hares_input::DaylightSavingMode::default(),
        grid: Default::default(),
        max_memory_rows: None,
        scenario_seed: None,
        schedule_diversity: Default::default(),
        start_time,
        duration,
        time_res,
        reports,
        diagnostics,
        metrics,
        output_chunk_size: 1024,
        setpoint_deadband_c: None,
        master_seed: 0,
        civil_timezone: None,
        site_location: hares_input::SiteLocationOverride::default(),
        max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
        health_policy: hares_input::HealthPolicy::default(),
        first_hour_interpolation: hares_input::FirstHour::default(),
        weather_year: hares_input::WeatherYear::default(),
        warmup: hares_input::Warmup::Disabled,
        strict_envelope_lut: false,
        physics_profile: profile,
    }
}

/// `dir/<prefix>-<n>.<ext>` with a process-wide counter `n`, so every call
/// names a new file. `dir` is the benchmark's own directory, which each
/// benchmark function creates with `tempfile::tempdir()` before any timed
/// region and which is removed with everything in it when dropped.
pub fn numbered_path(dir: &Path, prefix: &str, ext: &str) -> PathBuf {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    dir.join(format!("{prefix}-{id}.{ext}"))
}

/// The peak resident set, read once after a one-shot run: the kernel's own
/// high-water mark for the process (`VmHWM`), delegated to
/// [`hares_types::process_memory`] so the conversion and error handling have
/// one owner. Returns `None` off Linux or when the measurement is
/// unavailable, so a caller reports the value as unavailable rather than
/// failing the run.
pub fn peak_rss_kb() -> Option<u64> {
    hares_types::process_memory()
        .peak_rss_bytes
        .map(|bytes| bytes / 1024)
}

pub fn fixture_hpxml_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/hpxml/ochre_samples/base.xml")
}

/// The shipped defaults directory: the benchmark schedule has no lighting or
/// plug-load columns, so those loads take their default profiles from here.
pub fn repo_defaults_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../python/hares/defaults")
}

/// Whether the full-scale stress sizes are requested
/// (`HARES_BENCH_FULL_SCALE=1`): the multi-minute fleet and year-episode
/// combos the PR gate skips and a full-scale sitting runs.
pub fn full_scale_requested() -> bool {
    std::env::var("HARES_BENCH_FULL_SCALE").as_deref() == Ok("1")
}

pub fn write_schedule_csv(path: &PathBuf) {
    write_schedule_csv_pattern(path, 1, 0);
}

/// A full year of 15-minute rows at `variant`'s rotation: the annual fleet
/// benchmark's coverage. A 1-day file wraps cyclically past its span, and
/// the wrap's warning degrades every home, so an annual run needs a schedule
/// that spans the year.
pub fn write_annual_schedule_csv(path: &PathBuf, variant: usize) {
    write_schedule_csv_pattern(path, 365, variant);
}

/// A `days`-long 15-minute schedule at `variant`'s rotation, for the
/// resident-memory calibration matrix's daily and heterogeneous cells.
pub fn write_schedule_csv_days(path: &PathBuf, days: usize, variant: usize) {
    write_schedule_csv_pattern(path, days, variant);
}

fn write_schedule_csv_pattern(path: &PathBuf, days: usize, variant: usize) {
    // The canonical schedule column names the resolver's mapping table
    // reads: every event appliance the HPXML fixture declares needs its
    // own fraction column (the constant-window fallback for a missing
    // column is a construction error), and the file carries no setpoint
    // columns, so the HVAC setpoints come from the HPXML's own profiles.
    // The shipped defaults directory supplies the lighting and plug-load
    // profiles the file omits.
    //
    // One full day at 15 min covers the 24 h bench runs without a coverage
    // warning. Existing longer benchmarks keep their cyclic one-day fixture;
    // the annual fleet mode asks for 365 days so its fold does not degrade.
    const HEADER: &str = "Time,clothes_washer,clothes_dryer,dishwasher,cooking_range,\
         hot_water_clothes_washer,hot_water_dishwasher";
    const PATTERN: [&str; 4] = [
        "0.10,0.0,0.0,0.0,0.1,0.0",
        "0.20,0.5,0.0,0.0,0.2,0.0",
        "0.15,0.5,0.3,0.0,0.15,0.3",
        "0.12,0.0,0.0,0.6,0.12,0.0",
    ];
    let rotated: Vec<&str> = (0..PATTERN.len())
        .map(|row| PATTERN[(row + variant) % PATTERN.len()])
        .collect();
    let rows = day_schedule_csv::schedule_csv(days, HEADER, &rotated);
    fs::write(path, rows).expect("failed to write schedule fixture");
}

pub fn write_weather_epw(path: &PathBuf) {
    write_weather_epw_at(path, 19.0);
}

/// Write an EPW at a constant dry-bulb temperature, for benchmark fixtures
/// that need active heating or cooling rather than the neutral schedule
/// weather above.
pub fn write_weather_epw_at(path: &PathBuf, dry_bulb_c: f64) {
    use chrono::{Datelike, Duration as ChronoDuration, NaiveDate, Timelike};

    let mut lines = vec![
        "LOCATION,Benchmark,CZ4A,USA,TMY3,999999,39.74,-104.99,-7.0,1609.3".to_string(),
        "DESIGN CONDITIONS,0".to_string(),
        "GROUND TEMPERATURES,0".to_string(),
        "TYPICAL/EXTREME PERIODS,0".to_string(),
        "HOLIDAYS/DAYLIGHT SAVINGS,No,0,0,0".to_string(),
        "COMMENTS 1,synthetic benchmark weather".to_string(),
        "COMMENTS 2,synthetic benchmark weather".to_string(),
        "DATA PERIODS,1,1,Data,Sunday, 1/ 1,12/31".to_string(),
    ];

    let start_date = NaiveDate::from_ymd_opt(2021, 1, 1).expect("valid date");
    let start_time = start_date.and_hms_opt(0, 0, 0).expect("valid time");
    for i in 0..8760 {
        let timestamp = start_time + ChronoDuration::hours(i as i64);
        let year = timestamp.year();
        let month = timestamp.month();
        let day = timestamp.day();
        let hour = timestamp.hour() + 1;

        let row = [
            year.to_string(),
            month.to_string(),
            day.to_string(),
            hour.to_string(),
            "0".to_string(),
            "A0A0A0A0*0*0*0*0*0*0*0*0*0*0".to_string(),
            format!("{dry_bulb_c:.1}"),
            format!("{:.1}", (dry_bulb_c - 5.0).min(10.0)),
            "50".to_string(),
            "101325".to_string(),
            "0".to_string(),
            "0".to_string(),
            "300".to_string(),
            "100".to_string(),
            "200".to_string(),
            "50".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "180".to_string(),
            "3.5".to_string(),
            "4".to_string(),
            "4".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
        ];
        lines.push(row.join(","));
    }

    fs::write(path, lines.join("\n")).expect("failed to write weather fixture");
}

/// The cz4a parity fixture's one-day run at one-minute steps with a CSV
/// report at `output`: the diagnostics benchmark's config, shared with the
/// bench_construction smoke test. `diagnostics` is the two arms' only
/// difference, so the benchmark's delta is the diagnostics recording.
pub fn cz4a_config(diagnostics: bool, output: &Path, profile: PhysicsProfile) -> DwellingConfig {
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/parity/cz4a_ashp_hpwh");
    let start = FixedOffset::east_opt(-7 * 3600)
        .expect("offset")
        .with_ymd_and_hms(2023, 1, 1, 0, 0, 0)
        .single()
        .expect("start");
    DwellingConfig {
        hpxml: InputSource::Path(fixture.join("building.xml")),
        schedule: Some(InputSource::Path(fixture.join("schedule.csv"))),
        weather: WeatherInput::Path(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data/examples/USA_CO_Denver.epw"),
        ),
        defaults: DefaultsSource::directory(repo_defaults_path()),
        settings: DwellingSettings::new(
            bench_simulation_config(
                profile,
                start,
                Duration::hours(24),
                Duration::minutes(1),
                vec![hares_input::ReportSpec {
                    name: "file".to_string(),
                    selection: hares_input::Selection::Verbosity(2),
                    frequency: hares_input::Frequency::default(),
                    destination: hares_input::Destination::Csv {
                        path: output.to_path_buf(),
                        overwrite: true,
                    },
                }],
                diagnostics,
                false,
            ),
            None,
            1,
            None,
        ),
        zone_manifest: None,
    }
}

pub fn build_dwelling_config(
    dir: &Path,
    bldg_id: i64,
    schedule_path: PathBuf,
    weather_path: PathBuf,
    defaults_path: PathBuf,
    duration: Duration,
    profile: PhysicsProfile,
) -> DwellingConfig {
    DwellingConfig {
        hpxml: InputSource::Path(fixture_hpxml_path()),
        schedule: Some(InputSource::Path(schedule_path)),
        weather: WeatherInput::Path(weather_path),
        defaults: DefaultsSource::directory(defaults_path),
        settings: DwellingSettings::new(
            bench_simulation_config(
                profile,
                fixture_start::fixture_start(),
                duration,
                Duration::minutes(1),
                vec![hares_input::ReportSpec {
                    name: "file".to_string(),
                    selection: hares_input::Selection::Verbosity(0),
                    frequency: hares_input::Frequency::default(),
                    destination: hares_input::Destination::Csv {
                        path: numbered_path(dir, "hares-bench-output", "csv"),
                        overwrite: true,
                    },
                }],
                false,
                false,
            ),
            None,
            bldg_id,
            None,
        ),
        zone_manifest: None,
    }
}

/// The dynamic-duct benchmark fixture: a synthetic two-zone HPXML dwelling
/// with explicit duct geometry and leakage (so the dwelling reaches
/// `DuctDistributionState::Dynamic`) and cold winter weather that drives the
/// heat pump to step actively.
pub fn dynamic_duct_config(
    dir: &Path,
    duration: Duration,
    profile: PhysicsProfile,
) -> DwellingConfig {
    let geometry = ducted_hpxml::DuctGeometry::first();
    let hpxml = ducted_hpxml::synthetic_hpxml(&geometry, ducted_hpxml::cold_snap_heat_pump_plant());
    let hpxml_path = dir.join("hares-bench-dynamic-duct.xml");
    fs::write(&hpxml_path, hpxml).expect("failed to write dynamic duct HPXML fixture");
    let schedule_path = numbered_path(dir, "hares-bench-dynamic-schedule", "csv");
    fs::write(
        &schedule_path,
        day_schedule_csv::day_schedule_csv("Time,Dummy", &["0.0"]),
    )
    .expect("failed to write dynamic duct schedule");
    let weather_path = numbered_path(dir, "hares-bench-dynamic-weather", "epw");
    write_weather_epw_at(&weather_path, -5.0);

    DwellingConfig {
        hpxml: InputSource::Path(hpxml_path),
        schedule: Some(InputSource::Path(schedule_path)),
        weather: WeatherInput::Path(weather_path),
        defaults: DefaultsSource::directory(repo_defaults_path()),
        settings: DwellingSettings::new(
            bench_simulation_config(
                profile,
                fixture_start::fixture_start(),
                duration,
                Duration::seconds(900),
                Vec::new(),
                false,
                false,
            ),
            None,
            1,
            None,
        ),
        zone_manifest: None,
    }
}

/// Prove the dynamic-duct benchmark fixture reaches the live coupled duct
/// model rather than a static or unity tier: step until the heat pump
/// publishes a non-zero duct infiltration heat load.
pub fn assert_dynamic_ducts_active(config: &DwellingConfig, max_steps: usize) {
    let mut dwelling =
        Dwelling::from_config(config.clone()).expect("dynamic duct benchmark dwelling builds");
    for step in 0..max_steps {
        dwelling.step().unwrap_or_else(|err| {
            panic!("dynamic duct benchmark warm-up step {step} fails: {err}")
        });
        let observed = dwelling.equipment().iter().any(|equipment| {
            equipment
                .telemetry()
                .get(hares_types::telemetry_keys::DUCT_INFILTRATION_W)
                .is_some_and(|value| value.is_finite() && value.abs() > 1e-9)
        });
        if observed {
            return;
        }
    }
    panic!(
        "dynamic duct benchmark fixture never published live duct infiltration over {max_steps} steps"
    );
}

/// The synthetic TOML fixture with `physics_profile` written explicitly under
/// `[simulation]` from the typed profile: the TOML counterpart of
/// `bench_simulation_config`.
pub fn synthetic_toml(duration_s: i64, time_res_s: i64, profile: PhysicsProfile) -> String {
    synthetic_toml_with_start(duration_s, time_res_s, "2024-01-01T00:00:00Z", profile)
}

/// The same fixture at a caller's start: the year-episode witness's
/// non-leap case starts 2023-01-01, where the run year carries no Feb 29
/// for the typical-weather rule to skip.
pub fn synthetic_toml_with_start(
    duration_s: i64,
    time_res_s: i64,
    start: &str,
    profile: PhysicsProfile,
) -> String {
    format!(
        r#"building_id = 1

[simulation]
start_time = "{start}"
time_res = {time_res_s}
duration = {duration_s}
output_chunk_size = 1000
master_seed = 0
physics_profile = "{profile}"
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "Furnace"
fuel = "electricity"
heating_capacity_kbtu_h = 25.0

[weather]
outdoor_temp_c = 8.0
dew_point_c = 4.0
rel_humidity_pct = 55.0
pressure_kpa = 101.325

# The infiltration measurement the airflow assembly requires (OS-HPXML
# errors on a dwelling with neither a measurement nor a constant rate):
# 3 ACH, a conventional continuous rate for the leaky tier this
# synthetic single-zone dwelling models (R-2 walls, no controlled
# ventilation). The bench's workload is the stepping cost, unchanged
# from what the fixture intended before the assembly hardened.
[infiltration]
ach = 3.0

[schedule]
occupancy = 1.0
"#
    )
}

pub fn synthetic_toml_case(path: &PathBuf, duration_s: i64, profile: PhysicsProfile) {
    let toml = synthetic_toml(duration_s, 60, profile);
    fs::write(path, toml).expect("failed to write synthetic TOML fixture");
}

/// The checkpoint bench's small roster: the synthetic TOML dwelling (one
/// zone, one electric furnace, no event loads, no actors), the checkpoint
/// floor, the same fixture the rl_step bench builds. The run's 26-hour
/// duration covers the bench's 24-hour prefix and its continuation with
/// margin, so the assertion's steps never meet the run's end.
pub const CHECKPOINT_SMALL_PREFIX_STEPS: u64 = 1_440; // 24 h at 60 s
pub const CHECKPOINT_SMALL_CONTINUATION_STEPS: u64 = 60; // 1 h

/// The checkpoint bench's large roster: the HPXML base.xml fixture at the
/// fleet shape (900 s steps, no own reports), the eight-equipment roster
/// the fleet and single_building benches run (heating, cooling, water
/// heating, clothes washer, clothes dryer, dishwasher, cooking range,
/// refrigerator; four of them RNG-carrying event appliances). The run's
/// 48-hour duration covers the 24-hour prefix and the continuation with
/// margin.
pub const CHECKPOINT_LARGE_PREFIX_STEPS: u64 = 96; // 24 h at 900 s
pub const CHECKPOINT_LARGE_CONTINUATION_STEPS: u64 = 48; // 12 h

/// The rl_episode bench's year-episode shape, shared with the
/// bench_construction suite's year witnesses: 366 days at 3600 s steps.
/// The leap-year start's Feb 29 is skipped under the typical weather
/// rule, so the duration holds exactly 8,760 steps with the skip and
/// 8,784 without it (the non-leap start).
pub const YEAR_EPISODE_DURATION_S: i64 = 31_622_400;
pub const YEAR_EPISODE_TIME_RES_S: i64 = 3_600;
pub const YEAR_EPISODE_STEPS: usize = 8_760;

/// The checkpoint bench's small-roster dwelling: the shared synthetic
/// TOML through `from_toml_config_with_reports`, the bench's own
/// construction call, with no reports (the restore refuses non-memory
/// report destinations, and the bench measures the checkpoint, not the
/// report row streams).
pub fn checkpoint_small_dwelling(dir: &Path, profile: PhysicsProfile) -> Dwelling {
    let path = numbered_path(dir, "hares-bench-checkpoint-small", "toml");
    synthetic_toml_case(&path, 93_600, profile);
    Dwelling::from_toml_config_with_reports(&path, Some(Vec::new()))
        .expect("the checkpoint bench's small dwelling builds")
}

/// The checkpoint bench's large-roster dwelling config: the shared HPXML
/// fixture through `build_dwelling_config` at the fleet shape.
pub fn checkpoint_large_config(
    dir: &Path,
    bldg_id: i64,
    schedule_path: &Path,
    weather_path: &Path,
    profile: PhysicsProfile,
) -> DwellingConfig {
    let mut config = build_dwelling_config(
        dir,
        bldg_id,
        schedule_path.to_path_buf(),
        weather_path.to_path_buf(),
        repo_defaults_path(),
        Duration::hours(48),
        profile,
    );
    config.settings.sim_config.reports.clear();
    config.settings.sim_config.time_res = Duration::seconds(900);
    config
}

/// The checkpoint bench's large-roster dwelling: the config above through
/// `Dwelling::from_config`, the construction the restore target repeats.
pub fn checkpoint_large_dwelling(
    dir: &Path,
    bldg_id: i64,
    schedule_path: &Path,
    weather_path: &Path,
    profile: PhysicsProfile,
) -> Dwelling {
    let config = checkpoint_large_config(dir, bldg_id, schedule_path, weather_path, profile);
    Dwelling::from_config(config).expect("the checkpoint bench's large dwelling builds")
}

/// The invariant-cost bench's run lengths: the checkpoint bench's own
/// roster shapes (the synthetic TOML's 26 hours, the HPXML fleet shape's
/// 48 hours), each holding the marching arm's steps with margin.
pub const INVARIANT_COST_SMALL_DURATION_S: i64 = 93_600;
pub const INVARIANT_COST_LARGE_DURATION_S: i64 = 172_800;

/// The invariant-cost bench's march lengths per timed iteration: eight
/// simulated hours of the small roster's 60 s steps, one simulated day
/// of the large roster's 900 s steps.
pub const INVARIANT_COST_SMALL_ARM_STEPS: u64 = 480;
pub const INVARIANT_COST_LARGE_ARM_STEPS: u64 = 96;

/// The invariant-cost bench's small-roster fixture: the shared synthetic
/// TOML written once, outside every timed and setup region. The bench builds
/// one dwelling from the returned path and restores its step-0 checkpoint per
/// iteration.
pub fn invariant_cost_small_fixture(dir: &Path, profile: PhysicsProfile) -> PathBuf {
    let path = numbered_path(dir, "hares-bench-invariant-small", "toml");
    synthetic_toml_case(&path, INVARIANT_COST_SMALL_DURATION_S, profile);
    path
}

/// A small-roster dwelling from the prepared fixture path: the shared
/// synthetic TOML through `from_toml_config_with_reports`, no reports, at
/// the bench's 26-hour run length.
pub fn invariant_cost_small_dwelling_at(path: &Path) -> Dwelling {
    Dwelling::from_toml_config_with_reports(path, Some(Vec::new()))
        .expect("the invariant-cost bench's small dwelling builds")
}

/// The invariant-cost bench's small-roster dwelling: the fixture written
/// and one dwelling built from it, the witness and the bench_construction
/// suite's convenience.
pub fn invariant_cost_small_dwelling(dir: &Path, profile: PhysicsProfile) -> Dwelling {
    invariant_cost_small_dwelling_at(&invariant_cost_small_fixture(dir, profile))
}

/// The invariant-cost bench's large-roster dwelling config: the schedule
/// and weather fixtures written once, the shared HPXML fixture resolved
/// through `build_dwelling_config` at the fleet shape (no own reports,
/// 900 s steps) at the bench's 48-hour run length. The bench builds one
/// dwelling from this config and restores its step-0 checkpoint per
/// iteration, so no iteration pays a fixture write or input parse.
pub fn invariant_cost_large_config(
    dir: &Path,
    bldg_id: i64,
    profile: PhysicsProfile,
) -> DwellingConfig {
    let schedule_path = numbered_path(dir, "hares-bench-invariant-schedule", "csv");
    let weather_path = numbered_path(dir, "hares-bench-invariant-weather", "epw");
    write_schedule_csv(&schedule_path);
    write_weather_epw(&weather_path);
    let mut config = build_dwelling_config(
        dir,
        bldg_id,
        schedule_path,
        weather_path,
        repo_defaults_path(),
        Duration::seconds(INVARIANT_COST_LARGE_DURATION_S),
        profile,
    );
    config.settings.sim_config.reports.clear();
    config.settings.sim_config.time_res = Duration::seconds(900);
    config
}

/// The invariant-cost bench's large-roster dwelling: one dwelling from
/// the prepared config, the witness and the bench_construction suite's
/// convenience.
pub fn invariant_cost_large_dwelling(
    dir: &Path,
    bldg_id: i64,
    profile: PhysicsProfile,
) -> Dwelling {
    Dwelling::from_config(invariant_cost_large_config(dir, bldg_id, profile))
        .expect("the invariant-cost bench's large dwelling builds")
}

/// The validation bench's witness equipment: an electric
/// Independent-stage appliance that can break the per-equipment contract
/// the enforcement block checks, deposit a matching flow, fail its own
/// step, or any combination the witness needs.
/// `missing_declared_field` publishes no electric flow although the
/// descriptor declares the ELECTRIC capability (the core-output
/// contract's missing-field arm) and deposits nothing at its port, so no
/// downstream check sees a divergence the block itself does not name;
/// `reactive_divergent` deposits active power its core output matches
/// plus reactive power its core output does not report, so only the
/// port/core electrical consistency check's reactive arm fires;
/// `depositing` and `failing_after_deposit` carry the capture witness:
/// the first leaves a 1 kW contribution in the shared electrical bus, the
/// second deposits 500 W and returns an error, so the step's rollback
/// either restores the deposit (the enforced state) or swaps in the
/// snapshot the skipped capture never wrote (the off state), and the
/// step's always-on consistency check separates the two. The
/// dwelling's real rosters never violate the contract; this equipment
/// exists so the witness can prove which way the enforcement switch
/// points.
struct WitnessEquipment {
    descriptor: EquipmentDescriptor,
    telemetry: Telemetry,
    core_output: CoreOutput,
    deposited_active_w: f64,
    deposited_reactive_var: f64,
    step_error: Option<&'static str>,
    ports: Vec<PortDeclaration>,
}

impl WitnessEquipment {
    /// The missing-declared-field flavor: `validate_core_contract` fails
    /// the step because the declared `flows.electric_w` is absent. The
    /// port sees nothing, so the off state's step carries no divergence
    /// for any other check to catch.
    fn missing_declared_field(name: &str) -> Self {
        Self {
            descriptor: witness_descriptor(name),
            telemetry: Telemetry::default(),
            core_output: CoreOutput::default(),
            deposited_active_w: 0.0,
            deposited_reactive_var: 0.0,
            step_error: None,
            ports: vec![PortDeclaration::electrical()],
        }
    }

    /// The reactive-divergent flavor: the core output's active flow
    /// matches the 3 kW the step deposits, and the step deposits 500 VAR
    /// the core output does not report, so
    /// `validate_port_core_electrical_consistency` fails the step on the
    /// reactive divergence alone.
    fn reactive_divergent(name: &str) -> Self {
        let mut core_output = CoreOutput::default();
        core_output.flows.electric_w =
            Some(hares_types::ElectricPower::consumption(3_000.0).unwrap());
        Self {
            descriptor: witness_descriptor(name),
            telemetry: Telemetry::default(),
            core_output,
            deposited_active_w: 3_000.0,
            deposited_reactive_var: 500.0,
            step_error: None,
            ports: vec![PortDeclaration::electrical()],
        }
    }

    /// The capture witness's depositing step: 1 kW into the shared ports,
    /// reported in the core output so the enforced state's per-equipment
    /// checks pass it. Its contribution is what the next equipment's
    /// failed step either restores from the pre-step capture or loses.
    fn depositing(name: &str) -> Self {
        let mut core_output = CoreOutput::default();
        core_output.flows.electric_w =
            Some(hares_types::ElectricPower::consumption(1_000.0).unwrap());
        Self {
            descriptor: witness_descriptor(name),
            telemetry: Telemetry::default(),
            core_output,
            deposited_active_w: 1_000.0,
            deposited_reactive_var: 0.0,
            step_error: None,
            ports: vec![PortDeclaration::electrical()],
        }
    }

    /// The capture witness's failing step: 500 W deposited, then an error,
    /// so `record_equipment_step_failure` runs the rollback over the ports
    /// the capture did or did not save.
    fn failing_after_deposit(name: &str) -> Self {
        Self {
            descriptor: witness_descriptor(name),
            telemetry: Telemetry::default(),
            core_output: CoreOutput::default(),
            deposited_active_w: 500.0,
            deposited_reactive_var: 0.0,
            step_error: Some("the witness equipment's step fails"),
            ports: vec![PortDeclaration::electrical()],
        }
    }
}

/// The witness equipment's descriptor: a minimal unzoned electric
/// appliance in the Independent stage, no control surface, no telemetry
/// fields, the ELECTRIC core capability declared.
fn witness_descriptor(name: &str) -> EquipmentDescriptor {
    EquipmentDescriptor {
        id: EquipmentId(0),
        name: name.to_string(),
        end_use: EndUse::OTHER,
        equipment_type: std::borrow::Cow::Borrowed("WitnessEquipment"),
        zone: None,
        fuel: FuelType::Electric,
        stage: ExecutionStage::Independent,
        control_capabilities: hares_types::ControlCapabilities::empty(),
        core_capabilities: CoreCapabilities::ELECTRIC,
        telemetry_fields: vec![],
        zone_type: None,
    }
}

impl hares_equipment::Equipment for WitnessEquipment {
    fn descriptor(&self) -> &EquipmentDescriptor {
        &self.descriptor
    }

    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        Vec::new()
    }

    fn rename(&mut self, name: String) {
        self.descriptor.name = name;
    }

    fn set_equipment_id(
        &mut self,
        id: EquipmentId,
    ) -> std::result::Result<(), hares_types::HaresError> {
        hares_equipment::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
    }

    fn ports(&self) -> &[PortDeclaration] {
        &self.ports
    }

    fn init(
        &mut self,
        _config: &hares_equipment::EquipmentConfig,
        _env: &hares_types::EnvironmentState,
    ) -> std::result::Result<(), hares_types::HaresError> {
        self.telemetry
            .insert("power_kw", self.deposited_active_w / 1000.0);
        Ok(())
    }

    fn update_control(
        &mut self,
        _env: &hares_types::EnvironmentState,
    ) -> hares_types::OperatingMode {
        hares_types::OperatingMode::Off
    }

    fn step(
        &mut self,
        _env: &hares_types::EnvironmentState,
        _dt: std::time::Duration,
        ports: &mut hares_types::ports::PortSlots,
    ) -> std::result::Result<(), hares_types::HaresError> {
        ports.accumulate(&hares_types::ports::PortContribution::Electrical {
            active_power_w: self.deposited_active_w,
            reactive_power_var: self.deposited_reactive_var,
            bus_id: hares_types::BusId::MAIN,
            switchover_unserved_w: 0.0,
        })?;
        match self.step_error {
            Some(message) => Err(hares_types::HaresError::Equipment(message.to_string())),
            None => Ok(()),
        }
    }

    fn telemetry(&self) -> &Telemetry {
        &self.telemetry
    }

    fn core_output(&self) -> &CoreOutput {
        &self.core_output
    }

    fn save_state(&self) -> std::result::Result<Vec<u8>, hares_types::HaresError> {
        Ok(vec![])
    }

    fn load_state(&mut self, _state: &[u8]) -> std::result::Result<(), hares_types::HaresError> {
        Ok(())
    }

    fn apply_signal(
        &mut self,
        _signal: &hares_types::ControlSignal,
    ) -> std::result::Result<(), hares_types::HaresError> {
        Ok(())
    }
}

/// The validation bench's witness, run once before anything is timed and
/// again by the bench_construction suite at suite cost: for each
/// violation flavor a dwelling steps under each enforcement state, a
/// fresh dwelling per state (a state's failed step leaves the deposits
/// the abort did not roll back, so the states share no dwelling), and
/// the assertions pin the block's behavior. The default state and the
/// re-enabled state fail the step naming the violated check (the block
/// the timed on arm prices is the enforcement block itself); the off
/// state runs the same violation clean (the comparison arm really skips
/// the block, so the paired delta is its cost, not a no-op's). Both
/// violation flavors are witnessed: the core-output contract's
/// missing-field arm and the consistency check's reactive arm. The
/// block's third site, the pre-step rollback capture, has its own case:
/// a step that fails after its predecessor deposited 1 kW restores that
/// deposit in the enforced state and loses it in the off state, so a
/// switch that gated only the checks cannot pass this witness while the
/// timed off arm still pays for the capture.
pub fn assert_validation_witness(dir: &Path, profile: PhysicsProfile) {
    const MISSING: &str = "witness missing declared field";
    const DIVERGENT: &str = "witness reactive divergent";

    let mut dwelling = witness_dwelling(
        dir,
        WitnessEquipment::missing_declared_field(MISSING),
        profile,
    );
    let err = dwelling.step().expect_err(
        "the default state enforces the core-output contract: the missing \
                     declared field fails the step",
    );
    let msg = err.to_string();
    assert!(
        msg.contains("core_output contract violation") && msg.contains(MISSING),
        "the default state's step error must name the contract violation and the \
         equipment: {msg}"
    );

    let mut dwelling = witness_dwelling(
        dir,
        WitnessEquipment::missing_declared_field(MISSING),
        profile,
    );
    dwelling.set_step_validation_enabled(false);
    dwelling
        .step()
        .expect("the off state is the comparison arm: the same violation runs clean");

    let mut dwelling = witness_dwelling(
        dir,
        WitnessEquipment::missing_declared_field(MISSING),
        profile,
    );
    dwelling.set_step_validation_enabled(true);
    let err = dwelling.step().expect_err(
        "re-enabling restores the enforcement: the switch is a state, not \
                     a one-time latch",
    );
    assert!(
        err.to_string().contains("core_output contract violation"),
        "the re-enabled state's step error must name the contract violation: {err}"
    );

    let mut dwelling = witness_dwelling(
        dir,
        WitnessEquipment::reactive_divergent(DIVERGENT),
        profile,
    );
    let err = dwelling.step().expect_err(
        "the default state enforces the port/core electrical consistency: \
                     the unreported reactive power fails the step",
    );
    let msg = err.to_string();
    assert!(
        msg.contains("port/core electrical consistency violation") && msg.contains(DIVERGENT),
        "the default state's step error must name the consistency violation and the \
         equipment: {msg}"
    );

    let mut dwelling = witness_dwelling(
        dir,
        WitnessEquipment::reactive_divergent(DIVERGENT),
        profile,
    );
    dwelling.set_step_validation_enabled(false);
    dwelling
        .step()
        .expect("the off state is the comparison arm: the same divergence runs clean");

    let mut dwelling = witness_dwelling(
        dir,
        WitnessEquipment::reactive_divergent(DIVERGENT),
        profile,
    );
    dwelling.set_step_validation_enabled(true);
    let err = dwelling
        .step()
        .expect_err("re-enabling restores the consistency enforcement");
    assert!(
        err.to_string()
            .contains("port/core electrical consistency violation"),
        "the re-enabled state's step error must name the consistency violation: {err}"
    );

    // The capture's own case: the block's pre-step rollback capture is
    // the third site the switch gates. The depositor runs first in the
    // same step and leaves 1 kW in the shared electrical bus; the failing
    // equipment then deposits 500 W and returns an error, so the rollback
    // runs over the snapshot the capture did or did not save.
    let mut dwelling = capture_witness_dwelling(dir, profile);
    dwelling.step().expect(
        "the enforced state captures the bus before the failing equipment, so \
         the rollback restores the deposit and the step's always-on \
         electrical consistency check passes",
    );

    // The off state skipped the capture, so the rollback swaps in the
    // snapshot the skipped capture never wrote: the deposit is gone from
    // the bus while the depositor still reports it, and the step's
    // always-on electrical consistency check names the 1 kW divergence.
    // A switch that gated only the two checks would pass every case above
    // and this one, so the timed off arm would still pay for the capture
    // while the paired delta was read as the block's whole cost.
    let mut dwelling = capture_witness_dwelling(dir, profile);
    dwelling.set_step_validation_enabled(false);
    let err = dwelling.step().expect_err(
        "the off state's skipped capture leaves the failed step's bus \
         incoherent, and the always-on check refuses it",
    );
    let msg = err.to_string();
    assert!(
        msg.contains("telemetry electrical consistency"),
        "the off state's lost deposit must surface as the always-on \
         electrical consistency violation, not another error: {msg}"
    );
}

/// The witness's stepping dwelling: the synthetic single-equipment
/// fixture carrying one witness equipment.
fn witness_dwelling(dir: &Path, eq: WitnessEquipment, profile: PhysicsProfile) -> Dwelling {
    let mut dwelling = invariant_cost_small_dwelling(dir, profile);
    dwelling
        .add_equipment(Box::new(eq))
        .expect("the witness's equipment registers");
    dwelling
}

/// The capture witness's dwelling: the synthetic fixture with the
/// depositing equipment registered before the failing one, so the step's
/// execution order (insertion order within the Independent stage) leaves
/// the deposit in the ports before the failure's rollback runs.
fn capture_witness_dwelling(dir: &Path, profile: PhysicsProfile) -> Dwelling {
    let mut dwelling = invariant_cost_small_dwelling(dir, profile);
    for equipment in [
        WitnessEquipment::depositing("witness capture depositor"),
        WitnessEquipment::failing_after_deposit("witness capture failure"),
    ] {
        dwelling
            .add_equipment(Box::new(equipment))
            .expect("the capture witness's equipment registers");
    }
    dwelling
}

/// Steps `n` times, failing with `what` named: the bench's prefix and
/// continuation loops, and the same loops in the suite's copy.
pub fn step_n(dwelling: &mut Dwelling, n: u64, what: &str) {
    for _ in 0..n {
        dwelling
            .step()
            .unwrap_or_else(|err| panic!("{what}: the step fails: {err}"));
    }
}

/// Times `iters` iterations of `step`, running `reset` before every one
/// outside the timer so each iteration starts from the same state. Only
/// `step` is measured: the reset and the step's returned value's `Drop`
/// both land outside the timed region, so an owned result (a
/// `FleetResult`, a `Dwelling`) never contaminates the measurement and at
/// most one result is resident at a time. Setup and restore failures
/// panic with their own context rather than being timed as success.
pub fn measure_with_reset<T, R, S, O>(
    iters: u64,
    state: &mut T,
    mut reset: R,
    mut step: S,
) -> std::time::Duration
where
    R: FnMut(&mut T),
    S: FnMut(&mut T) -> O,
{
    let mut total = std::time::Duration::ZERO;
    for _ in 0..iters {
        reset(state);
        let start = Instant::now();
        let output = step(state);
        total += start.elapsed();
        // Drop the step's output only after the timer has stopped: an
        // owned result's drop is allocator work the measured routine must
        // not carry, and dropping here bounds retention to one result.
        drop(output);
    }
    total
}

/// Step-0 checkpoints for a roster, in roster order. A dwelling that
/// cannot snapshot fails the bench loudly rather than being silently
/// skipped.
pub fn save_checkpoints(dwellings: &[Dwelling]) -> Vec<hares_core::DwellingCheckpoint> {
    dwellings
        .iter()
        .enumerate()
        .map(|(idx, dwelling)| {
            dwelling.save_checkpoint().unwrap_or_else(|err| {
                panic!("the benchmark roster's dwelling {idx} step-0 checkpoint saves: {err}")
            })
        })
        .collect()
}

/// Restores each dwelling from its step-0 checkpoint, in roster order,
/// failing loudly on a length mismatch or a rejected checkpoint rather
/// than timing a partially restored roster.
pub fn restore_checkpoints(
    dwellings: &mut [Dwelling],
    checkpoints: &[hares_core::DwellingCheckpoint],
) {
    assert_eq!(
        dwellings.len(),
        checkpoints.len(),
        "the benchmark roster has {} dwellings but {} step-0 checkpoints",
        dwellings.len(),
        checkpoints.len()
    );
    for (idx, (dwelling, checkpoint)) in dwellings.iter_mut().zip(checkpoints).enumerate() {
        dwelling
            .load_checkpoint(checkpoint.clone())
            .unwrap_or_else(|err| {
                panic!("the benchmark roster's dwelling {idx} step-0 checkpoint restores: {err}")
            });
    }
}

/// A benchmark's state, built on the benchmark's first sample and reused for
/// the rest of the sitting. Building it from the benchmark's own closure
/// keeps the construction outside every timed region, lets a filtered run
/// skip a benchmark's construction entirely, and drops the state with its
/// owner rather than holding every roster for the whole process.
pub struct BenchState<T> {
    inner: RefCell<Option<T>>,
}

impl<T> BenchState<T> {
    pub fn new() -> Self {
        Self {
            inner: RefCell::new(None),
        }
    }

    /// Builds the state on first use, then runs `run` with it.
    pub fn with<R>(&self, build: impl FnOnce() -> T, run: impl FnOnce(&mut T) -> R) -> R {
        let mut guard = self.inner.borrow_mut();
        run(guard.get_or_insert_with(build))
    }
}

impl<T> Default for BenchState<T> {
    fn default() -> Self {
        Self::new()
    }
}

/// The checkpoint's canonical JSON bytes: the `serde_json::Value` form,
/// whose objects are BTreeMaps (serde_json without `preserve_order`), so
/// every map's keys render in sorted order whatever iteration order the
/// snapshot's own HashMap instances happened to hold. The canonical form
/// is the bench's bitwise witness: equal bytes pin equal structure and,
/// for finite values, equal float bits (the shortest round-trip form is
/// injective per value, minus-zero rendering apart from zero).
/// Non-finite values render as serde_json `null` and cannot be
/// distinguished in the bytes; the `PartialEq` leg catches the NaN cases
/// anyway (a NaN never compares equal).
pub fn canonical_checkpoint_bytes(checkpoint: &hares_core::DwellingCheckpoint) -> Vec<u8> {
    let value = serde_json::to_value(checkpoint).expect("the checkpoint converts to a JSON value");
    serde_json::to_vec(&value).expect("the canonical form serializes")
}

/// The checkpoint bench's setup assertions, run once per roster size
/// outside the timed regions (and by the bench_construction suite at
/// suite cost), failing loudly if either breaks: a bench that cannot
/// detect a deliberate regression in the path it times is a finding.
///
/// 1. State bit-identity after restore: the prefix-stepped state saves,
///    serializes, parses through the gated reader and restores into a
///    freshly built dwelling of the same fixture; the restored dwelling
///    re-saves a checkpoint equal to the saved one field for field (the
///    type derives `PartialEq`, the maps comparing order-independently)
///    and equal in canonical bytes (every finite float bit preserved;
///    the non-finite values render as `null` there, the `PartialEq` leg
///    catching the NaN cases).
/// 2. The restored run's continuation equivalence: the restored dwelling
///    and a fresh continuous dwelling step the same further steps; the
///    two end states are equal field for field and in canonical bytes,
///    the one named actor-facing divergence narrowed to its key (see the
///    compare's comment). The full output-surface acceptance stays with
///    the checkpoint_resume suite; this is the bench's own short witness.
pub fn assert_checkpoint_round_trip(
    dir: &Path,
    build: impl Fn() -> Dwelling,
    prefix_steps: u64,
    continuation_steps: u64,
    label: &str,
) {
    let mut source = build();
    step_n(&mut source, prefix_steps, &format!("{label}: the prefix"));
    let checkpoint = source
        .save_checkpoint()
        .unwrap_or_else(|err| panic!("{label}: the prefix state saves: {err}"));
    // The pinned file path: the serde_json serialization, the SHA-256
    // checksum and the atomic rename, then the checksum verify and the
    // gated parse back.
    let file = numbered_path(dir, "hares-bench-checkpoint-assert", "json");
    checkpoint
        .save(&file)
        .unwrap_or_else(|err| panic!("{label}: the checkpoint file writes: {err}"));
    let loaded = hares_core::DwellingCheckpoint::load(&file)
        .unwrap_or_else(|err| panic!("{label}: the checkpoint file loads: {err}"));

    // Bit-identity: the gated parse restores into a fresh dwelling of the
    // same fixture, and that dwelling re-saves the same state.
    let mut restored = build();
    restored
        .load_checkpoint(loaded.clone())
        .unwrap_or_else(|err| panic!("{label}: the checkpoint restores: {err}"));
    let re_saved = restored
        .save_checkpoint()
        .unwrap_or_else(|err| panic!("{label}: the restored state saves: {err}"));
    assert_eq!(
        loaded, checkpoint,
        "{label}: the file round trip changes the checkpoint"
    );
    assert_eq!(
        re_saved, loaded,
        "{label}: the restored dwelling re-saves a different checkpoint"
    );
    assert_eq!(
        canonical_checkpoint_bytes(&re_saved),
        canonical_checkpoint_bytes(&checkpoint),
        "{label}: the re-saved checkpoint's canonical bytes differ from the saved run's"
    );

    // Continuation equivalence: the restored run and the continuous run
    // step the same further steps and hold the same committed state. The
    // one named actor-facing divergence is narrowed to its exact key
    // instead of excluding the maps wholesale: the air conditioner's
    // `load_state` inserts the `shr` telemetry key at the restore (the
    // checkpoint's decoded value, air_conditioner.rs's load_state), and
    // the first post-restore step's snapshot copies it into the
    // actor-facing map; the continuous run's never-cooled air
    // conditioner's step never published the key, so the key exists in
    // the restored run's map only. Exactly that key is removed from the
    // restored side where the continuous side lacks it (at most one
    // registration: a second would be some other equipment's shr, not
    // the named divergence), and the two actor-facing maps otherwise
    // compare in full - any other key registered, any value differing,
    // fails, as does an equipment entry present on one side only. The
    // committed state the checkpoint carries (the equipment blobs, the
    // thermal, humidity and fluid state, the RNG, the electrical
    // summary, the health and warning records) compares in full.
    step_n(
        &mut restored,
        continuation_steps,
        &format!("{label}: the continuation"),
    );
    let mut continuous = build();
    step_n(
        &mut continuous,
        prefix_steps + continuation_steps,
        &format!("{label}: the continuous run"),
    );
    let continuous_end = continuous
        .save_checkpoint()
        .unwrap_or_else(|err| panic!("{label}: the continuous state saves: {err}"));
    let mut restored_end = restored
        .save_checkpoint()
        .unwrap_or_else(|err| panic!("{label}: the continued state saves: {err}"));
    let mut narrowed = 0usize;
    for (name, telemetry) in restored_end.env_equipment_telemetry.iter_mut() {
        let Some(continuous_telemetry) = continuous_end.env_equipment_telemetry.get(name) else {
            continue;
        };
        if telemetry.contains_key("shr") && !continuous_telemetry.contains_key("shr") {
            telemetry.unregister("shr");
            narrowed += 1;
        }
    }
    assert!(
        narrowed <= 1,
        "{label}: {narrowed} equipments' `shr` keys are restorations' own; \
         the named divergence is one registration"
    );
    assert_eq!(
        restored_end, continuous_end,
        "{label}: the resumed run's committed state after {continuation_steps} further \
         steps is not the continuous run's"
    );
    assert_eq!(
        canonical_checkpoint_bytes(&restored_end),
        canonical_checkpoint_bytes(&continuous_end),
        "{label}: the resumed run's committed state after {continuation_steps} further \
         steps is not the continuous run's, byte for byte"
    );
}

/// The steps each fleet snapshot arm runs before its timed capture, and the
/// worker threads the steppable fleet's step pool runs with: capture, decode,
/// prepare and commit parallelize over the pool.
pub const SNAPSHOT_STEPS: u64 = 8;
pub const SNAPSHOT_THREADS: usize = 4;

/// The one-shot roster size supplied by the operator, which must be positive.
pub fn parse_snapshot_home_count(value: &str) -> Result<NonZeroUsize, ParseIntError> {
    value.parse()
}

/// One home's config for the fleet snapshot bench: the shared HPXML fixture
/// at the fleet shape (900 s steps, one day), with either no reports or one
/// `Destination::Memory` report. A memory report is the only destination a
/// checkpoint restores, so the report arm exercises the rows the frame
/// carries.
pub fn snapshot_configs(
    dir: &Path,
    homes: usize,
    memory_report: bool,
    profile: PhysicsProfile,
) -> Vec<DwellingConfig> {
    let schedule_path = numbered_path(dir, "hares-bench-snapshot-schedule", "csv");
    let weather_path = numbered_path(dir, "hares-bench-snapshot-weather", "epw");
    write_schedule_csv(&schedule_path);
    write_weather_epw(&weather_path);
    (0..homes)
        .map(|idx| {
            let mut config = build_dwelling_config(
                dir,
                idx as i64 + 1,
                schedule_path.clone(),
                weather_path.clone(),
                repo_defaults_path(),
                Duration::days(1),
                profile,
            );
            config.settings.sim_config.time_res = Duration::seconds(900);
            config.settings.sim_config.reports = if memory_report {
                vec![ReportSpec {
                    name: "memory".to_string(),
                    selection: Selection::Verbosity(0),
                    frequency: Frequency::Timestep,
                    destination: Destination::Memory,
                }]
            } else {
                Vec::new()
            };
            config
        })
        .collect()
}

/// The steppable fleet the postcard and handle arms drive.
pub fn snapshot_fleet(
    dir: &Path,
    homes: usize,
    memory_report: bool,
    profile: PhysicsProfile,
) -> SteppableFleet {
    let (fleet, errors) = SteppableFleet::from_configs(
        snapshot_configs(dir, homes, memory_report, profile),
        SNAPSHOT_THREADS,
    )
    .unwrap_or_else(|err| panic!("the snapshot bench's {homes}-home fleet builds: {err}"));
    assert!(errors.is_empty(), "every snapshot bench home builds");
    fleet
}

/// The same homes as loose dwellings, the JSON arm's container: the
/// single-dwelling checkpoint path has no fleet-level form.
pub fn snapshot_dwellings(
    dir: &Path,
    homes: usize,
    memory_report: bool,
    profile: PhysicsProfile,
) -> Vec<Dwelling> {
    snapshot_configs(dir, homes, memory_report, profile)
        .into_iter()
        .map(|config| {
            Dwelling::from_config(config)
                .unwrap_or_else(|err| panic!("the snapshot bench's dwelling builds: {err}"))
        })
        .collect()
}

pub fn step_fleet(fleet: &mut SteppableFleet, steps: u64, label: &str) {
    for _ in 0..steps {
        fleet
            .step()
            .unwrap_or_else(|err| panic!("{label}: the fleet steps: {err}"));
    }
}

pub fn step_dwellings(dwellings: &mut [Dwelling], steps: u64, label: &str) {
    for _ in 0..steps {
        for dwelling in dwellings.iter_mut() {
            dwelling
                .step()
                .unwrap_or_else(|err| panic!("{label}: the dwelling steps: {err}"));
        }
    }
}

/// Each home's checkpoint as its JSON bytes, the JSON arm's encoded form.
pub fn json_snapshot(dwellings: &[Dwelling]) -> Vec<Vec<u8>> {
    dwellings
        .iter()
        .map(|dwelling| {
            dwelling
                .save_checkpoint()
                .expect("the snapshot bench's checkpoint saves")
                .to_json_bytes()
                .expect("the snapshot bench's checkpoint serializes")
        })
        .collect()
}

/// Each home's physics checkpoint, the JSON witness's order-independent
/// comparison key (the checkpoint derives `PartialEq`, so the maps compare
/// regardless of their iteration order).
pub fn json_checkpoints(dwellings: &[Dwelling]) -> Vec<DwellingCheckpoint> {
    dwellings
        .iter()
        .map(|dwelling| {
            dwelling
                .save_checkpoint()
                .expect("the snapshot bench's checkpoint saves")
        })
        .collect()
}

/// Parses each home's JSON bytes and restores them into its dwelling.
pub fn json_restore(dwellings: &mut [Dwelling], json: &[Vec<u8>]) {
    for (dwelling, bytes) in dwellings.iter_mut().zip(json) {
        let checkpoint =
            DwellingCheckpoint::deserialize_gated(bytes).expect("the snapshot bench's JSON parses");
        dwelling
            .load_checkpoint(checkpoint)
            .expect("the snapshot bench's checkpoint restores");
    }
}

/// The fleet snapshot bench's round-trip witness, run once before anything
/// is timed (and by the bench_construction suite at suite cost): the
/// `HARESFS\0` frame and the JSON bytes each restore the state they captured,
/// so the bench cannot time a path that no longer round-trips. The fixture
/// shape is size-independent, so the smallest roster witnesses it.
///
/// The JSON witness compares the decoded checkpoints, and the frame witness
/// compares the live fleet's metadata against the decoded frame: a postcard
/// payload's map iteration order is not stable across a restore, so the
/// frame's raw bytes are not a valid equality key (the fleet suite's own
/// snapshot tests own the bitwise physics comparison). Both report
/// configurations are witnessed for the frame and JSON, so a broken memory
/// report cannot rot silently between bench runs.
pub fn assert_fleet_snapshot_round_trip(dir: &Path, profile: PhysicsProfile) {
    for memory_report in [false, true] {
        assert_fleet_frame_round_trip(dir, memory_report, profile);
    }

    for memory_report in [false, true] {
        let mut dwellings = snapshot_dwellings(dir, 10, memory_report, profile);
        step_dwellings(&mut dwellings, SNAPSHOT_STEPS, "witness dwellings prefix");
        let json = json_snapshot(&dwellings);
        let before = json_checkpoints(&dwellings);
        step_dwellings(&mut dwellings, 2, "witness dwellings diverge");
        json_restore(&mut dwellings, &json);
        assert_eq!(
            json_checkpoints(&dwellings),
            before,
            "the JSON bytes must restore the state they captured"
        );
    }
}

/// One fleet configuration's frame round-trip: capture, diverge, restore, and
/// compare the live metadata against the decoded frame.
fn assert_fleet_frame_round_trip(dir: &Path, memory_report: bool, profile: PhysicsProfile) {
    let label = match (profile, memory_report) {
        (profile, true) => format!("{profile} witness report fleet"),
        (profile, false) => format!("{profile} witness fleet"),
    };
    let mut fleet = snapshot_fleet(dir, 10, memory_report, profile);
    step_fleet(&mut fleet, SNAPSHOT_STEPS, &label);
    let frame = fleet
        .snapshot_state(None)
        .expect("the witness fleet snapshots");
    step_fleet(&mut fleet, 2, &label);
    if memory_report {
        let later_frame = fleet
            .snapshot_state(None)
            .expect("the witness report fleet snapshots its later rows");
        assert!(
            later_frame.len() > frame.len(),
            "the memory-report frame must carry the rows recorded after the first capture"
        );
    }
    fleet
        .restore_state(&frame, None)
        .expect("the witness fleet restores");
    let captured = FleetSnapshot::from_bytes(&frame).expect("the witness frame decodes");
    assert_eq!(
        fleet.current_step(),
        captured.current_step(),
        "the restored fleet's step must match the frame"
    );
    assert_eq!(fleet.len(), captured.fleet_len());
    assert_eq!(fleet.total_steps(), captured.total_steps());
    assert_eq!(
        fleet.time_res_s().to_bits(),
        captured.time_res_s().to_bits()
    );
}
