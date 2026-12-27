//! Regression tests for checkpoint fidelity: the restored dwelling resumes
//! with the state the checkpointed one held.

use hares_core::DwellingSettings;
use hares_input::{
    AnnualClimateSummary, DefaultsSource, ExternalWeatherConfig, InputSource, SiteLocation,
    WeatherInput, WeatherTick,
};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use arrow::array::{Array, Float64Array, RecordBatch};
use arrow::compute::concat_batches;
use chrono::{DateTime, Duration, FixedOffset, TimeZone};
use hares_core::{Dwelling, DwellingCheckpoint, DwellingConfig, SimulationConfig};
use hares_equipment::EvConfig;
use hares_equipment::battery::Battery;
use hares_equipment::config::ConfigValue;
use hares_equipment::ev::Ev;
use hares_equipment::scheduled_load::ScheduledLoad;
use hares_equipment::{BatteryConfig, Equipment, EquipmentConfig};
use hares_types::{
    AmbientLocation, AmbientOtherSpaceTemps, BusId, EndUse, EquipmentId, IslandTransfer, ZoneState,
};

mod common;

/// Builds the dwelling from a TOML written into `dir`; the path is returned so
/// the test can build the restore target from the same definition.
fn build_dwelling_with_base_load(dir: &Path) -> (PathBuf, Dwelling) {
    let toml_path = dir.join("dwelling.toml");
    common::write_synthetic_dwelling_toml(&toml_path, 9001, 600, None);

    let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("build dwelling");

    // A 1.5 kW constant-power ScheduledLoad so the electrical solver and
    // prior_electrical_summary are exercised.
    common::add_scheduled_load(&mut dwelling, "BaseLoad", 1500.0, BusId::MAIN, "Lighting");

    (toml_path, dwelling)
}

fn dwelling_with_scheduled_space(dir: &Path) -> Dwelling {
    let (_toml, mut dwelling) = build_dwelling_with_base_load(dir);
    dwelling
        .environment
        .set_ambient_locations([AmbientLocation::OtherHousingUnit])
        .expect("the building has a conditioned zone");
    dwelling
}

/// If `prior_electrical_summary` is not checkpointed, the first post-restore
/// step sees an all-zeros ElectricalSummary and actors that read
/// `env.electrical` make decisions on stale data. This test saves a
/// checkpoint after several steps (when the summary is populated), restores
/// it into a fresh dwelling, and verifies the summary survives the round-trip.
#[test]
fn prior_electrical_summary_survives_checkpoint_restart() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (toml_path, mut dwelling_a) = build_dwelling_with_base_load(dir.path());

    // Run 3 steps to populate prior_electrical_summary.
    for _ in 0..3 {
        dwelling_a.step().expect("step in dwelling A");
    }
    let checkpoint = dwelling_a
        .save_checkpoint()
        .expect("save checkpoint from A");

    // The dwelling had a 1.5 kW base load for 3 steps — summary must be non-zero.
    assert!(
        checkpoint.prior_electrical_summary.base_load_w > 0.0,
        "after 3 steps with 1.5 kW base load, base_load_w must be >0; got {}",
        checkpoint.prior_electrical_summary.base_load_w,
    );

    // Restore into a fresh dwelling.
    let dwelling_b_raw = Dwelling::from_toml_config(&toml_path).expect("build dwelling B base");
    let env_b = dwelling_b_raw.latest_env().clone();
    let mut dwelling_b = dwelling_b_raw;
    // Re-add the same equipment so the equipment count matches.
    let mut raw: HashMap<String, ConfigValue> = HashMap::new();
    raw.insert("power_schedule_source".to_string(), "constant".into());
    raw.insert("power_constant_w".to_string(), 1500.0.into());
    raw.insert("sensible_gain_fraction".to_string(), 0.5.into());
    raw.insert("zone_id".to_string(), 1.0.into());
    let config_b = EquipmentConfig::raw("BaseLoad".to_string(), "ScheduledLoad".to_string(), raw);
    let mut eq_b = ScheduledLoad::new(config_b.clone(), EndUse::LIGHTING, "Lighting");
    eq_b.init(&config_b, &env_b).expect("init ScheduledLoad B");
    dwelling_b
        .add_equipment(Box::new(eq_b))
        .expect("add_equipment must succeed");

    dwelling_b
        .load_checkpoint(checkpoint.clone())
        .expect("load checkpoint into B");

    // Save a new checkpoint — the prior_electrical_summary should match.
    let checkpoint_b = dwelling_b
        .save_checkpoint()
        .expect("save checkpoint from B");
    assert_eq!(
        checkpoint_b.prior_electrical_summary, checkpoint.prior_electrical_summary,
        "prior_electrical_summary must survive checkpoint round-trip unchanged",
    );
}

/// Verifies that after `load_checkpoint`, `latest_env.equipment_core`
/// is populated for every equipment instance — not left empty as it
/// was before the fix.
#[test]
fn equipment_core_populated_after_checkpoint_restore() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (toml_path, mut dwelling_a) = build_dwelling_with_base_load(dir.path());

    for _ in 0..3 {
        dwelling_a.step().expect("step in dwelling A");
    }
    let checkpoint = dwelling_a
        .save_checkpoint()
        .expect("save checkpoint from A");

    let dwelling_b_raw = Dwelling::from_toml_config(&toml_path).expect("build dwelling B base");
    let env_b = dwelling_b_raw.latest_env().clone();
    let mut dwelling_b = dwelling_b_raw;
    let mut raw: HashMap<String, ConfigValue> = HashMap::new();
    raw.insert("power_schedule_source".to_string(), "constant".into());
    raw.insert("power_constant_w".to_string(), 1500.0.into());
    raw.insert("sensible_gain_fraction".to_string(), 0.5.into());
    raw.insert("zone_id".to_string(), 1.0.into());
    let config_b = EquipmentConfig::raw("BaseLoad".to_string(), "ScheduledLoad".to_string(), raw);
    let mut eq_b = ScheduledLoad::new(config_b.clone(), EndUse::LIGHTING, "Lighting");
    eq_b.init(&config_b, &env_b).expect("init ScheduledLoad B");
    dwelling_b
        .add_equipment(Box::new(eq_b))
        .expect("add_equipment must succeed");

    dwelling_b
        .load_checkpoint(checkpoint.clone())
        .expect("load checkpoint into B");

    let env = dwelling_b.latest_env();
    assert!(
        !env.equipment_core.is_empty(),
        "equipment_core must be non-empty after checkpoint restore"
    );

    // Each equipment_core entry must have non-default content (not
    // zeroed CoreOutput::default()).  This catches the bug where
    // load_state() resets core_output to default and
    // snapshot_equipment_state() takes a snapshot of the empty struct
    // before the next step() repopulates it.
    for (id, co) in &env.equipment_core {
        assert!(
            co.flows.electric_w.is_some(),
            "equipment_core entry for {:?} must have non-default electric_w after checkpoint restore; got flows={:?}",
            id,
            co.flows,
        );
    }

    // The ScheduledLoad must have an entry in equipment_core
    // and equipment_telemetry after checkpoint restore.
    let eq_name = "BaseLoad";
    assert!(
        env.equipment_telemetry.contains_key(eq_name),
        "equipment_telemetry must contain '{}' after checkpoint restore",
        eq_name
    );

    // equipment_core should have an entry for every registered equipment.
    let core_equipment_count = env.equipment_core.len();
    assert!(
        core_equipment_count > 0,
        "equipment_core must have at least one entry after checkpoint restore"
    );
}

/// Verifies that after `load_checkpoint`, the equipment_core keys
/// match those present at the time `save_checkpoint` was called.
#[test]
fn equipment_core_keys_match_after_checkpoint_restore() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (toml_path, mut dwelling_a) = build_dwelling_with_base_load(dir.path());

    // Add a second equipment so key matching is non-trivial.
    let env_a = dwelling_a.latest_env().clone();
    let mut raw2: HashMap<String, ConfigValue> = HashMap::new();
    raw2.insert("power_schedule_source".to_string(), "constant".into());
    raw2.insert("power_constant_w".to_string(), 500.0.into());
    raw2.insert("sensible_gain_fraction".to_string(), 0.3.into());
    raw2.insert("zone_id".to_string(), 1.0.into());
    let config2 = EquipmentConfig::raw("Plug".to_string(), "ScheduledLoad".to_string(), raw2);
    let mut eq2 = ScheduledLoad::new(config2.clone(), EndUse::PLUG_LOADS, "Plug");
    eq2.init(&config2, &env_a).expect("init Plug");
    dwelling_a
        .add_equipment(Box::new(eq2))
        .expect("add_equipment must succeed");

    for _ in 0..3 {
        dwelling_a.step().expect("step in dwelling A");
    }

    let pre_save_core_keys: std::collections::BTreeSet<_> = dwelling_a
        .latest_env()
        .equipment_core
        .keys()
        .copied()
        .collect();

    let checkpoint = dwelling_a
        .save_checkpoint()
        .expect("save checkpoint from A");

    let dwelling_b_raw = Dwelling::from_toml_config(&toml_path).expect("build dwelling B");
    let env_b = dwelling_b_raw.latest_env().clone();
    let mut dwelling_b = dwelling_b_raw;

    // Re-add both equipment pieces.
    let mut raw: HashMap<String, ConfigValue> = HashMap::new();
    raw.insert("power_schedule_source".to_string(), "constant".into());
    raw.insert("power_constant_w".to_string(), 1500.0.into());
    raw.insert("sensible_gain_fraction".to_string(), 0.5.into());
    raw.insert("zone_id".to_string(), 1.0.into());
    let config_b = EquipmentConfig::raw("BaseLoad".to_string(), "ScheduledLoad".to_string(), raw);
    let mut eq_b = ScheduledLoad::new(config_b.clone(), EndUse::LIGHTING, "Lighting");
    eq_b.init(&config_b, &env_b).expect("init Lighting");
    dwelling_b
        .add_equipment(Box::new(eq_b))
        .expect("add_equipment must succeed");

    let mut raw2_b: HashMap<String, ConfigValue> = HashMap::new();
    raw2_b.insert("power_schedule_source".to_string(), "constant".into());
    raw2_b.insert("power_constant_w".to_string(), 500.0.into());
    raw2_b.insert("sensible_gain_fraction".to_string(), 0.3.into());
    raw2_b.insert("zone_id".to_string(), 1.0.into());
    let config2_b = EquipmentConfig::raw("Plug".to_string(), "ScheduledLoad".to_string(), raw2_b);
    let mut eq2_b = ScheduledLoad::new(config2_b.clone(), EndUse::PLUG_LOADS, "Plug");
    eq2_b.init(&config2_b, &env_b).expect("init Plug");
    dwelling_b
        .add_equipment(Box::new(eq2_b))
        .expect("add_equipment must succeed");

    dwelling_b
        .load_checkpoint(checkpoint)
        .expect("load checkpoint into B");

    let post_restore_core_keys: std::collections::BTreeSet<_> = dwelling_b
        .latest_env()
        .equipment_core
        .keys()
        .copied()
        .collect();

    assert_eq!(
        pre_save_core_keys, post_restore_core_keys,
        "equipment_core keys must survive checkpoint round-trip unchanged"
    );
}

/// A checkpoint carrying foreign equipment entries must not leak them into
/// the restored dwelling's snapshot: `load_checkpoint` filters the restored
/// maps to the live roster, so no actor reads a foreign equipment's output
/// after a restore.
#[test]
fn load_checkpoint_evicts_foreign_equipment_snapshot_entries() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (_toml_path, mut dwelling_a) = build_dwelling_with_base_load(dir.path());
    for _ in 0..3 {
        dwelling_a.step().expect("step in dwelling A");
    }
    let mut checkpoint = dwelling_a
        .save_checkpoint()
        .expect("save checkpoint from A");

    // A foreign name and a foreign id, as a hand-edited or foreign-built
    // checkpoint could carry.
    checkpoint.env_equipment_telemetry.insert(
        "ForeignEquipment".to_string(),
        hares_types::Telemetry::new(),
    );
    let foreign_id = EquipmentId(u32::MAX);
    checkpoint
        .env_equipment_core
        .insert(foreign_id, hares_types::CoreOutput::default());

    let (_toml_path_b, mut dwelling_b) = build_dwelling_with_base_load(dir.path());
    dwelling_b
        .load_checkpoint(checkpoint)
        .expect("load checkpoint into B");

    let env = dwelling_b.latest_env();
    assert!(
        !env.equipment_telemetry.contains_key("ForeignEquipment"),
        "the checkpoint's foreign telemetry entry must be evicted on restore"
    );
    assert!(
        !env.equipment_core.contains_key(&foreign_id),
        "the checkpoint's foreign core entry must be evicted on restore"
    );
    // The live roster's own entries survive the filter.
    assert!(
        env.equipment_telemetry.contains_key("BaseLoad"),
        "the live equipment's telemetry entry must survive the restore filter"
    );
    assert!(
        !env.equipment_core.is_empty(),
        "the live equipment's core entries must survive the restore filter"
    );
}

/// Restoring an earlier checkpoint into the same dwelling must invalidate
/// humidity-alpha slots warmed by the later steps. The first restored step
/// registers and writes the same telemetry as an uninterrupted first step.
#[test]
fn checkpoint_restore_refreshes_warm_humidity_alpha_caches() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (_toml_path, mut restored) = build_dwelling_with_base_load(dir.path());
    let checkpoint = restored.save_checkpoint().expect("save initial state");
    for _ in 0..2 {
        restored.step().expect("warm the alpha caches");
    }

    restored
        .load_checkpoint(checkpoint)
        .expect("restore the initial state over warm caches");
    restored.step().expect("first restored step");

    let (_reference_toml, mut reference) = build_dwelling_with_base_load(dir.path());
    reference.step().expect("reference first step");
    let solver_key = hares_types::telemetry_keys::HUMIDITY_SOLVER_TELEMETRY_KEY;
    let restored_telemetry = &restored.latest_env().equipment_telemetry[solver_key];
    let reference_telemetry = &reference.latest_env().equipment_telemetry[solver_key];
    assert_eq!(
        restored_telemetry, reference_telemetry,
        "the warm pre-restore cache must not misaddress the restored alpha schema"
    );
}

/// Verifies that after checkpoint restore, stepping succeeds and produces
/// the same equipment_core state as a continuous run would — confirming that
/// the snapshot was complete and actors read correct equipment outputs.
#[test]
fn first_post_restore_step_produces_valid_equipment_output() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (toml_path, mut dwelling_a) = build_dwelling_with_base_load(dir.path());

    for _ in 0..3 {
        dwelling_a.step().expect("step in dwelling A");
    }
    let checkpoint = dwelling_a
        .save_checkpoint()
        .expect("save checkpoint from A");

    let dwelling_b_raw = Dwelling::from_toml_config(&toml_path).expect("build dwelling B base");
    let env_b = dwelling_b_raw.latest_env().clone();
    let mut dwelling_b = dwelling_b_raw;
    let mut raw: HashMap<String, ConfigValue> = HashMap::new();
    raw.insert("power_schedule_source".to_string(), "constant".into());
    raw.insert("power_constant_w".to_string(), 1500.0.into());
    raw.insert("sensible_gain_fraction".to_string(), 0.5.into());
    raw.insert("zone_id".to_string(), 1.0.into());
    let config_b = EquipmentConfig::raw("BaseLoad".to_string(), "ScheduledLoad".to_string(), raw);
    let mut eq_b = ScheduledLoad::new(config_b.clone(), EndUse::LIGHTING, "Lighting");
    eq_b.init(&config_b, &env_b).expect("init ScheduledLoad B");
    dwelling_b
        .add_equipment(Box::new(eq_b))
        .expect("add_equipment must succeed");

    dwelling_b
        .load_checkpoint(checkpoint.clone())
        .expect("load checkpoint into B");

    // Step after restore — the invariant check at step start verifies
    // equipment_core completeness.
    dwelling_b
        .step()
        .expect("first post-restore step should succeed");

    // The core output after the step should have actual power values
    // (not default-zero), confirming equipment was properly restored.
    let env = dwelling_b.latest_env();
    let has_power = env.equipment_core.iter().any(|(_, co)| {
        co.flows
            .electric_w
            .is_some_and(|e| e.net_consumption_w().abs() > 0.0)
    });
    assert!(
        has_power,
        "equipment_core must contain entries with non-zero power after first post-restore step"
    );
}

fn add_ev_to_dwelling(dwelling: &mut Dwelling) {
    let env = dwelling.latest_env().clone();
    let config = EquipmentConfig::from_typed(
        "EV1".to_string(),
        "EV".to_string(),
        EvConfig {
            equipment_id: None,
            capacity_j: 216000000.0,
            charging_level: Some("L2".to_string()),
            max_charging_power_w: 7200.0,
            charging_efficiency: None,
            l1_current_a: None,
            l1_voltage_v: None,
            soc_max: None,
            initial_soc: Some(0.65),
            battery_temp_c: None,
            min_charge_temp_c: None,
            full_power_temp_c: None,
            heater_power_w: None,
            heater_threshold_c: None,
            thermal_mass_j_per_k: None,
            ua_w_per_k: None,
            n_series: None,
            n_parallel: None,
            cell_resistance_ohm: None,
            v2l_enabled: None,
            v2l_soc_reserve: None,
            v2l_max_discharge_w: None,
            v2g_enabled: None,
            v2g_soc_reserve: None,
            v2g_max_discharge_w: None,
            chemistry: None,
            fuel_economy_j_per_m: None,
            ready_soc: None,
            charging_strategy: None,
            plug_in_policy: None,
            power_limit_w: None,
            initial_connection_state: None,
            driver_mode: None,
            power_factor: None,
            charger_capacity_va: None,
            cc_cv_transition_soc: None,
            charging_priority: None,
            discharge_respects_deadline: true,
            der_1547: None,
        },
    )
    .unwrap();
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &env).expect("init EV");
    dwelling
        .add_equipment(Box::new(ev))
        .expect("add_equipment must succeed");
}

/// Verifies that after `load_checkpoint`, EV equipment_core entries contain
/// correct SOC values (not None/default) so that actors reading
/// `env.equipment_core` for SOC-based decisions see the actual restored SOC
/// rather than falling back to estimated values.  This would have caught
/// the bug where load_state() resets core_output to CoreOutput::default()
/// before snapshot_equipment_state() captures it.
#[test]
fn equipment_core_restores_ev_soc_after_checkpoint() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (toml_path, mut dwelling_a) = build_dwelling_with_base_load(dir.path());
    add_ev_to_dwelling(&mut dwelling_a);

    // Run steps so the EV charges and SOC moves from initial 0.65.
    for _ in 0..3 {
        dwelling_a.step().expect("step in dwelling A");
    }

    // Collect SOC values from every equipment_core entry before save.
    let pre_save_soc_values: Vec<f64> = dwelling_a
        .latest_env()
        .equipment_core
        .values()
        .filter_map(|co| co.state.soc.map(|s| s.get()))
        .collect();
    assert!(
        !pre_save_soc_values.is_empty(),
        "equipment_core must have at least one SOC-bearing entry after steps"
    );

    let checkpoint = dwelling_a
        .save_checkpoint()
        .expect("save checkpoint from A");

    // Build dwelling B from same TOML, re-add the same equipment in the
    // same order so equipment array indices match the checkpoint.
    let dwelling_b_raw = Dwelling::from_toml_config(&toml_path).expect("build dwelling B");
    let mut dwelling_b = dwelling_b_raw;
    let env_b = dwelling_b.latest_env().clone();

    // Re-add BaseLoad (same as build_dwelling_with_base_load).
    let mut raw: HashMap<String, ConfigValue> = HashMap::new();
    raw.insert("power_schedule_source".to_string(), "constant".into());
    raw.insert("power_constant_w".to_string(), 1500.0.into());
    raw.insert("sensible_gain_fraction".to_string(), 0.5.into());
    raw.insert("zone_id".to_string(), 1.0.into());
    let config_b = EquipmentConfig::raw("BaseLoad".to_string(), "ScheduledLoad".to_string(), raw);
    let mut eq_b = ScheduledLoad::new(config_b.clone(), EndUse::LIGHTING, "Lighting");
    eq_b.init(&config_b, &env_b).expect("init ScheduledLoad B");
    dwelling_b
        .add_equipment(Box::new(eq_b))
        .expect("add_equipment must succeed");

    // Re-add EV (same order as dwelling A).
    add_ev_to_dwelling(&mut dwelling_b);

    dwelling_b
        .load_checkpoint(checkpoint)
        .expect("load checkpoint into B");

    let post_restore_soc_values: Vec<f64> = dwelling_b
        .latest_env()
        .equipment_core
        .values()
        .filter_map(|co| co.state.soc.map(|s| s.get()))
        .collect();

    assert_eq!(
        post_restore_soc_values.len(),
        pre_save_soc_values.len(),
        "SOC-bearing entry count must survive checkpoint: before={}, after={}",
        pre_save_soc_values.len(),
        post_restore_soc_values.len(),
    );

    // Verify each SOC value matches within float tolerance — not just
    // that entries exist. A count-only assertion cannot distinguish
    // "value correctly preserved at 0.66" from "value degraded to 0.01".
    for (i, (&pre, &post)) in pre_save_soc_values
        .iter()
        .zip(post_restore_soc_values.iter())
        .enumerate()
    {
        let delta = (pre - post).abs();
        assert!(
            delta <= 1e-9,
            "SOC value at index {i} diverged after checkpoint round-trip: pre={pre}, post={post}, delta={delta}",
        );
    }
}

const RESUME_TOTAL_STEPS: usize = 96;

/// One resume scenario: a building, its weather and start day, and the step
/// at which the run is checkpointed.
struct ResumeCase {
    hpxml_path: PathBuf,
    weather_file: &'static str,
    utc_offset_west_h: i32,
    month: u32,
    day: u32,
    checkpoint_step: usize,
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn resume_home_dir() -> PathBuf {
    repo_root().join("tests/fixtures/resstock/2025.1/bldg0176227")
}

fn resumable_dwelling_config(case: &ResumeCase) -> DwellingConfig {
    resume_dwelling_config(
        case.hpxml_path.clone(),
        repo_root()
            .join("tests/fixtures/resstock/2025.1/weather")
            .join(case.weather_file),
        case.utc_offset_west_h,
        case.month,
        case.day,
        None,
    )
}

/// The resume config every case builds on: the given inputs and override
/// layer under the shared 96-step, 15-minute, memory-report settings.
fn resume_dwelling_config(
    hpxml_path: PathBuf,
    weather_path: PathBuf,
    utc_offset_west_h: i32,
    month: u32,
    day: u32,
    overrides: Option<serde_json::Value>,
) -> DwellingConfig {
    let root = repo_root();
    let settings = DwellingSettings::new(
        SimulationConfig {
            metrics_min_hvac_runtime_fraction:
                hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
            metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
            daylight_saving: hares_input::DaylightSavingMode::default(),
            grid: Default::default(),
            max_memory_rows: None,
            scenario_seed: None,
            schedule_diversity: Default::default(),
            start_time: FixedOffset::west_opt(utc_offset_west_h * 3600)
                .expect("valid offset")
                .with_ymd_and_hms(2018, month, day, 0, 0, 0)
                .single()
                .expect("valid start time"),
            duration: Duration::minutes(15 * RESUME_TOTAL_STEPS as i64),
            time_res: Duration::minutes(15),
            reports: vec![hares_input::ReportSpec {
                name: "frame".to_string(),
                selection: hares_input::Selection::Verbosity(8),
                frequency: hares_input::Frequency::default(),
                destination: hares_input::Destination::Memory,
            }],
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
        },
        overrides,
        176_227,
        None,
    );
    DwellingConfig {
        hpxml: InputSource::Path(hpxml_path),
        schedule: Some(InputSource::Path(
            resume_home_dir().join("in.schedules.csv"),
        )),
        weather: WeatherInput::Path(weather_path),
        defaults: DefaultsSource::directory(root.join("python/hares/defaults")),
        settings,
        zone_manifest: None,
    }
}

fn recorded_frame(dwelling: &Dwelling) -> RecordBatch {
    let batches = dwelling.flushed_batches();
    let schema = batches.first().expect("the run recorded rows").schema();
    concat_batches(&schema, batches).expect("batches of one run share a schema")
}

/// Asserts every column of `actual` equals `expected` bitwise; `Float64`
/// columns compare bit patterns so a `-0.0`/`0.0` or NaN-payload change is a
/// difference, not an equality.
fn assert_frames_bitwise_equal(expected: &RecordBatch, actual: &RecordBatch) {
    assert_eq!(expected.schema(), actual.schema(), "column sets differ");
    assert_eq!(expected.num_rows(), actual.num_rows(), "row counts differ");
    for (field, (want, got)) in expected
        .schema()
        .fields()
        .iter()
        .zip(expected.columns().iter().zip(actual.columns()))
    {
        let name = field.name();
        match (
            want.as_any().downcast_ref::<Float64Array>(),
            got.as_any().downcast_ref::<Float64Array>(),
        ) {
            (Some(want), Some(got)) => {
                assert_eq!(
                    want.nulls(),
                    got.nulls(),
                    "column '{name}': null masks differ"
                );
                for (row, (w, g)) in want.values().iter().zip(got.values()).enumerate() {
                    assert_eq!(
                        w.to_bits(),
                        g.to_bits(),
                        "column '{name}' row {row}: continuous {w} vs resumed {g}"
                    );
                }
            }
            _ => assert_eq!(want.to_data(), got.to_data(), "column '{name}' differs"),
        }
    }
}

/// A run checkpointed at step k and resumed in a freshly built dwelling
/// produces the same rows for steps k..N as the continuous run, bitwise in
/// every output column. The building is multi-zone (conditioned space,
/// attic, vented crawlspace) with couplings active and its HVAC sized by the
/// ideal-capacity solve, so every piece of thermal solver state a step reads
/// must travel through the checkpoint.
///
/// A dwelling step rebuilds the couplings before any ideal-capacity solve
/// reads them: `Dwelling::step` runs `ThermalSolver::prepare_inputs`, whose
/// `prepare_inputs_inner` rebuilds `last_coupling`, before
/// `SolverFeedbackActor::collect_and_solve` runs the solves. This test
/// therefore pins resume equality of the whole dwelling; the restore of the
/// coupling state itself, which a solve called directly after
/// `restore_state` reads, is pinned by the solver unit test
/// `restore_state_restores_coupling_state`.
#[test]
fn resumed_run_equals_continuous_run() {
    let case = ResumeCase {
        hpxml_path: resume_home_dir().join("home.xml"),
        weather_file: "G0600770_2018.csv",
        utc_offset_west_h: 8,
        month: 1,
        day: 15,
        checkpoint_step: 37,
    };
    assert_resume_equals_continuous(&case, |dwelling, checkpoint| {
        assert!(
            dwelling.latest_env().zones.len() > 1,
            "the fixture must model more than one zone"
        );
        assert!(
            !checkpoint.thermal.last_coupling.is_empty(),
            "couplings must be active at the checkpoint"
        );
    });
}

/// A dwelling with an occupied scheduled space restores its zones and the
/// next step's scheduled-space air bitwise. The free-floating conditioned
/// zone drifts from its construction value as the base load heats it, so the
/// first post-restore step must blend the scheduled-space air from the
/// restored state, never from the construction-time zones the manager's
/// internal buffer still holds once the step pipeline stops feeding it.
#[test]
fn restored_zones_drive_the_next_step_scheduled_space_air() {
    let dir = tempfile::tempdir().expect("temp dir");
    let k = 5;

    let initial_zones = dwelling_with_scheduled_space(dir.path())
        .latest_env()
        .zones
        .clone();

    // The uninterrupted run through the first post-checkpoint step.
    let mut continuous = dwelling_with_scheduled_space(dir.path());
    for _ in 0..=k {
        continuous.step().expect("continuous step");
    }
    let continuous_zones = continuous.latest_env().zones.clone();
    let continuous_air = continuous.latest_env().ambient_other_space_c;
    assert_ne!(
        continuous_zones, initial_zones,
        "the conditioned zone must drift from its construction value, or the comparison is vacuous"
    );

    // The interrupted run: k steps, checkpoint, restore into a fresh
    // dwelling, one more step.
    let mut interrupted = dwelling_with_scheduled_space(dir.path());
    for _ in 0..k {
        interrupted.step().expect("interrupted step");
    }
    let checkpoint = interrupted.save_checkpoint().expect("save checkpoint");
    let mut resumed = dwelling_with_scheduled_space(dir.path());
    resumed
        .load_checkpoint(checkpoint)
        .expect("restore checkpoint");

    // The restored snapshot is immediately available to equipment joining
    // before the next step. Its scheduled-space air must agree with the
    // restored conditioned zone, not the fresh restore target's old zone.
    let restored_zone = resumed
        .latest_env()
        .zones
        .iter()
        .find(|zone| zone.id.0 == 1)
        .expect("the conditioned zone restored");
    let restored_air = resumed
        .latest_env()
        .ambient_other_space_c
        .other_housing_unit
        .expect("the occupied placement has air immediately after restore");
    assert_eq!(
        restored_air.dry_bulb_c.to_bits(),
        restored_zone.temperature_c.to_bits(),
        "the restored snapshot mixes zones from the checkpoint with air from the restore target"
    );
    let expected_wet_bulb = hares_physics::psychrometrics::wet_bulb_from_humidity_ratio(
        restored_zone.temperature_c,
        restored_zone.humidity_ratio,
        resumed.latest_env().weather.pressure_pa(),
    );
    assert_eq!(
        restored_air.wet_bulb_c.to_bits(),
        expected_wet_bulb.to_bits(),
        "the restored snapshot's air must use the checkpoint's humidity as well as temperature"
    );

    resumed.step().expect("post-restore step");

    assert_zones_bitwise_equal(
        &resumed.latest_env().zones,
        &continuous_zones,
        "the restored run's zones at the first post-restore step are the continuous run's",
    );
    assert_ambient_air_bitwise_equal(&resumed.latest_env().ambient_other_space_c, &continuous_air);
}

/// A checkpoint taken before the first step restores the initial environment
/// even when the target has already run: equipment joining immediately after
/// the load must not see the target's later clock, weather, or space air.
#[test]
fn run_start_checkpoint_restores_the_initial_environment() {
    let dir = tempfile::tempdir().expect("temp dir");
    let donor = dwelling_with_scheduled_space(dir.path());
    let checkpoint = donor.save_checkpoint().expect("save run-start checkpoint");
    let mut restored = dwelling_with_scheduled_space(dir.path());
    for _ in 0..5 {
        restored.step().expect("target step before restore");
    }

    restored
        .load_checkpoint(checkpoint)
        .expect("restore run-start checkpoint");

    let zone = restored
        .latest_env()
        .zones
        .iter()
        .find(|zone| zone.id.0 == 1)
        .expect("the conditioned zone restored");
    let air = restored
        .latest_env()
        .ambient_other_space_c
        .other_housing_unit
        .expect("the occupied placement has air immediately after restore");
    assert_eq!(
        air.dry_bulb_c.to_bits(),
        zone.temperature_c.to_bits(),
        "the run-start snapshot mixes initial zones with the target's later air"
    );
    assert_eq!(
        restored.latest_env().current_time,
        donor.latest_env().current_time,
        "the run-start checkpoint must restore the initial environment timestamp"
    );
    assert_eq!(
        format!("{:?}", restored.latest_env().weather),
        format!("{:?}", donor.latest_env().weather),
        "the run-start checkpoint must restore the initial weather"
    );
}

/// Without warm-up, a run-start checkpoint restores step 0 rather than the
/// final replay day's environment. The target has already advanced and uses a
/// different seed, so the case covers the donor's randomized conditioned start
/// as well as its deterministic unconditioned-zone defaults and later weather.
#[test]
fn run_start_checkpoint_without_warmup_restores_step_zero_environment() {
    let case = ResumeCase {
        hpxml_path: resume_home_dir().join("home.xml"),
        weather_file: "G0600770_2018.csv",
        utc_offset_west_h: 8,
        month: 1,
        day: 15,
        checkpoint_step: 0,
    };
    let config = resumable_dwelling_config(&case);
    assert_eq!(
        config.settings.sim_config.warmup,
        hares_input::Warmup::Disabled
    );

    let mut donor = Dwelling::from_config(config.clone()).expect("build donor dwelling");
    let checkpoint = donor.save_checkpoint().expect("save run-start checkpoint");
    let mut target_config = config;
    target_config.settings.sim_config.master_seed = 1;
    let mut restored = Dwelling::from_config(target_config).expect("build restore target");
    assert_ne!(
        restored.latest_env().zones,
        donor.latest_env().zones,
        "the target's different seed must make its initial conditioned zone differ"
    );
    for _ in 0..5 {
        restored.step().expect("target step before restore");
    }

    restored
        .load_checkpoint(checkpoint)
        .expect("restore run-start checkpoint");

    assert_eq!(
        restored.latest_env().current_time,
        donor.latest_env().current_time,
        "the no-warm-up run-start checkpoint must restore step 0's timestamp"
    );
    assert_eq!(
        format!("{:?}", restored.latest_env().weather),
        format!("{:?}", donor.latest_env().weather),
        "the no-warm-up run-start checkpoint must restore step 0's weather"
    );
    assert_zones_bitwise_equal(
        &restored.latest_env().zones,
        &donor.latest_env().zones,
        "the no-warm-up run-start checkpoint must restore the published initial zones",
    );

    let expected = donor.step().expect("continuous first step");
    let actual = restored.step().expect("restored first step");
    assert_eq!(
        actual, expected,
        "the no-warm-up restored run's first observable step must match the continuous run"
    );
    assert_zones_bitwise_equal(
        &restored.latest_env().zones,
        &donor.latest_env().zones,
        "the no-warm-up restored run's first step must match the continuous run",
    );
    assert_eq!(
        format!("{:?}", restored.latest_env().weather),
        format!("{:?}", donor.latest_env().weather),
        "the no-warm-up restored run's first-step weather must match the continuous run"
    );
}

/// A prior-segment restore publishes one coherent snapshot to the segment's
/// post-build equipment initialization: scheduled-space air is recomputed
/// from the transferred zones before that callback can add equipment.
#[test]
fn building_state_restore_refreshes_scheduled_space_air() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut donor = dwelling_with_scheduled_space(dir.path());
    for _ in 0..5 {
        donor.step().expect("donor step");
    }
    let checkpoint = donor.save_checkpoint().expect("save checkpoint");
    let mut restored = dwelling_with_scheduled_space(dir.path());
    assert_ne!(
        restored.latest_env().zones,
        donor.latest_env().zones,
        "the donor zones must drift from the fresh segment's initial state"
    );

    restored
        .restore_building_state(&checkpoint)
        .expect("restore building state");

    let zone = restored
        .latest_env()
        .zones
        .iter()
        .find(|zone| zone.id.0 == 1)
        .expect("the conditioned zone restored");
    let air = restored
        .latest_env()
        .ambient_other_space_c
        .other_housing_unit
        .expect("the occupied placement has air immediately after restore");
    assert_eq!(
        air.dry_bulb_c.to_bits(),
        zone.temperature_c.to_bits(),
        "the restored snapshot mixes transferred zones with the fresh target's air"
    );
    let expected_wet_bulb = hares_physics::psychrometrics::wet_bulb_from_humidity_ratio(
        zone.temperature_c,
        zone.humidity_ratio,
        restored.latest_env().weather.pressure_pa(),
    );
    assert_eq!(
        air.wet_bulb_c.to_bits(),
        expected_wet_bulb.to_bits(),
        "the restored snapshot's air must use the transferred humidity as well as temperature"
    );
}

/// Asserts two zone-state slices are bit-identical, distinguishing `-0.0`
/// from `0.0` and NaN payloads.
fn assert_zones_bitwise_equal(actual: &[ZoneState], expected: &[ZoneState], context: &str) {
    assert_eq!(
        actual.len(),
        expected.len(),
        "{context}: zone counts differ"
    );
    for (actual, expected) in actual.iter().zip(expected) {
        assert_eq!(actual.id, expected.id, "{context}: zone ids differ");
        assert_eq!(
            actual.temperature_c.to_bits(),
            expected.temperature_c.to_bits(),
            "{context}: zone {} temperature bits differ",
            actual.id.0
        );
        assert_eq!(
            actual.humidity_ratio.to_bits(),
            expected.humidity_ratio.to_bits(),
            "{context}: zone {} humidity bits differ",
            actual.id.0
        );
        assert_eq!(
            actual.volume_m3.to_bits(),
            expected.volume_m3.to_bits(),
            "{context}: zone {} volume bits differ",
            actual.id.0
        );
    }
}

/// Asserts two scheduled-space air results are bit-identical, distinguishing
/// `-0.0` from `0.0` and requiring the same placements to be present.
fn assert_ambient_air_bitwise_equal(
    actual: &AmbientOtherSpaceTemps,
    expected: &AmbientOtherSpaceTemps,
) {
    let slots = [
        (
            "other_heated_space",
            actual.other_heated_space,
            expected.other_heated_space,
        ),
        (
            "other_multifamily_buffer_space",
            actual.other_multifamily_buffer_space,
            expected.other_multifamily_buffer_space,
        ),
        (
            "other_non_freezing_space",
            actual.other_non_freezing_space,
            expected.other_non_freezing_space,
        ),
        (
            "other_housing_unit",
            actual.other_housing_unit,
            expected.other_housing_unit,
        ),
    ];
    for (name, actual, expected) in slots {
        match (actual, expected) {
            (Some(actual), Some(expected)) => {
                assert_eq!(
                    actual.dry_bulb_c.to_bits(),
                    expected.dry_bulb_c.to_bits(),
                    "{name} dry bulb bits differ"
                );
                assert_eq!(
                    actual.wet_bulb_c.to_bits(),
                    expected.wet_bulb_c.to_bits(),
                    "{name} wet bulb bits differ"
                );
            }
            (None, None) => {}
            _ => panic!("{name} presence differs between the two runs"),
        }
    }
}

/// The resume equality of `resumed_run_equals_continuous_run` on the same
/// building with a whole-building heat recovery ventilator, in cold weather
/// where defrost derates the ventilator's recovery effectiveness. A step
/// reads the effectiveness the ventilator reported on the previous step, so
/// the checkpoint must carry the derated value, not the rated one a freshly
/// built dwelling starts from.
#[test]
fn resumed_hrv_run_equals_continuous_run() {
    let output_dir = tempfile::tempdir().expect("temp dir");
    let case = ResumeCase {
        hpxml_path: write_hrv_variant(output_dir.path()),
        weather_file: "G0900090_2018.csv",
        utc_offset_west_h: 5,
        month: 1,
        day: 2,
        checkpoint_step: 36,
    };
    assert_resume_equals_continuous(&case, |dwelling, _| {
        let recovery = dwelling
            .thermal_solver()
            .config()
            .ventilation
            .sensible_recovery_efficiency;
        assert!(
            recovery < HRV_SENSIBLE_RECOVERY,
            "the ventilator must be derated at the checkpoint (recovery {recovery}, \
             rated {HRV_SENSIBLE_RECOVERY})"
        );
    });
}

/// The bypass band the resume test configures on the fan through the
/// dwelling-level override layer: 12..26 C outdoor air, a 5 C indoor
/// comfort floor no zone state can cross.
fn bypass_band_overrides() -> serde_json::Value {
    serde_json::json!({
        "Ventilation Fan": {
            "bypass_temp_min_c": 12.0,
            "bypass_temp_max_c": 26.0,
            "bypass_indoor_min_temp_c": 5.0,
        }
    })
}

/// A shoulder-season weather year whose dry bulb steps between 19 C (inside
/// the bypass band, cooler than the zone the daytime heating setpoint
/// holds) and 10 C (below the band's floor), so a configured bypass
/// actuates and releases across the run. Everything else (wind, humidity,
/// sun) stays inert so the damper's state is the weather step's alone.
fn write_bypass_band_weather(dir: &Path) -> PathBuf {
    let header = "date_time,Dry Bulb Temperature [\u{b0}C],Relative Humidity [%],\
Wind Speed [m/s],Wind Direction [Deg],Global Horizontal Radiation [W/m2],\
Direct Normal Radiation [W/m2],Diffuse Horizontal Radiation [W/m2]";
    let mut rows = vec![header.to_string()];
    let start = chrono::NaiveDate::from_ymd_opt(2018, 1, 1).expect("valid date");
    for day_index in 0..365 {
        let date = start + chrono::Duration::days(day_index);
        for hour in 0..24 {
            // ResStock rows are end-of-interval stamped, so the 09:00 row is
            // the first whose air warms the 08:00 to 09:00 step.
            let dry_bulb = if (9..=18).contains(&hour) { 19.0 } else { 10.0 };
            rows.push(format!(
                "{} {hour:02}:00:00,{dry_bulb},50,2.0,180.0,0.0,0.0,0.0",
                date.format("%Y-%m-%d"),
            ));
        }
    }
    let path = dir.join("bypass_band_weather.csv");
    fs::write(&path, rows.join("\n")).expect("write weather");
    path
}

/// The ventilation fan's last published bypass state.
fn fan_bypass_state(dwelling: &Dwelling) -> f64 {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Ventilation Fan")
        .expect("the HRV variant's fan joins the roster")
        .telemetry()
        .get(hares_types::telemetry_keys::BYPASS_ACTIVE)
        .expect("the fan publishes its bypass state every step")
}

/// A shoulder-season HRV dwelling with a configured bypass, running across
/// active bypass transitions, resumes bitwise: a checkpoint taken mid-bypass
/// and resumed in a freshly built dwelling produces the continuous run's
/// frames and zone state exactly. The checkpoint lands while the damper is
/// open, so the bypass-zeroed recovery effectiveness the solver holds is
/// state the checkpoint must carry, not the rated value a fresh build
/// starts from.
#[test]
fn a_bypass_configured_hrv_resumes_bitwise_across_active_transitions() {
    let output_dir = tempfile::tempdir().expect("temp dir");
    let hpxml_path = write_hrv_variant(output_dir.path());
    let weather_path = write_bypass_band_weather(output_dir.path());
    let config = || {
        resume_dwelling_config(
            hpxml_path.clone(),
            weather_path.clone(),
            5,
            1,
            2,
            Some(bypass_band_overrides()),
        )
    };
    // The checkpoint step 40 (10:00 local) sits inside the 19 C band's
    // morning window: one damper opening behind it and one release ahead.
    let checkpoint_step = 40;

    let mut continuous = Dwelling::from_config(config()).expect("build continuous dwelling");
    let mut bypass_by_step = Vec::new();
    for _ in 0..continuous.clock.total_steps() {
        continuous.step().expect("continuous run");
        bypass_by_step.push(fan_bypass_state(&continuous));
    }
    continuous.finish().expect("continuous run finishes");
    let continuous_frame = recorded_frame(&continuous);

    // The scenario is non-vacuous: the damper opens before the checkpoint
    // and releases after it, and each side contains both damper states, so
    // the resume parity below covers active bypass transitions.
    for (label, steps) in [
        ("pre-checkpoint", &bypass_by_step[..checkpoint_step]),
        ("post-checkpoint", &bypass_by_step[checkpoint_step..]),
    ] {
        assert!(
            steps.contains(&1.0) && steps.contains(&0.0),
            "the {label} steps must cross a bypass transition, got {steps:?}"
        );
    }

    let mut interrupted = Dwelling::from_config(config()).expect("build interrupted dwelling");
    for _ in 0..checkpoint_step {
        interrupted.step().expect("step before checkpoint");
    }
    let checkpoint = interrupted.save_checkpoint().expect("save checkpoint");
    assert_eq!(
        fan_bypass_state(&interrupted),
        1.0,
        "the checkpoint must land mid-bypass"
    );
    assert_eq!(
        interrupted
            .thermal_solver()
            .config()
            .ventilation
            .sensible_recovery_efficiency,
        0.0,
        "the checkpoint's solver must hold the bypass-zeroed recovery"
    );

    let mut resumed = Dwelling::from_config(config()).expect("build resumed dwelling");
    resumed
        .load_checkpoint(checkpoint)
        .expect("load checkpoint");
    resumed.simulate().expect("resumed run");

    // The checkpoint carries the memory rows, so the resumed run's frame is
    // the continuous run's whole frame: the bitwise comparison runs over all
    // of them.
    assert_frames_bitwise_equal(&continuous_frame, &recorded_frame(&resumed));
    assert_zones_bitwise_equal(
        &resumed.latest_env().zones,
        &continuous.latest_env().zones,
        "resumed zone state",
    );
}

const HRV_SENSIBLE_RECOVERY: f64 = 0.72;

/// A checkpoint with an invalid thermal snapshot is rejected, by both
/// `load_checkpoint` and `restore_building_state`, before any part of the
/// dwelling changes: the dwelling that rejected it holds the same state as
/// an identical dwelling never offered it, and runs on bitwise like it.
#[test]
fn rejected_checkpoint_leaves_the_dwelling_unchanged() {
    let case = ResumeCase {
        hpxml_path: resume_home_dir().join("home.xml"),
        weather_file: "G0600770_2018.csv",
        utc_offset_west_h: 8,
        month: 1,
        day: 15,
        checkpoint_step: 5,
    };
    let mut donor =
        Dwelling::from_config(resumable_dwelling_config(&case)).expect("build donor dwelling");
    for _ in 0..case.checkpoint_step {
        donor.step().expect("donor step");
    }
    let mut bad = donor.save_checkpoint().expect("save checkpoint");
    bad.thermal.x[0] = f64::NAN;

    let mut offered =
        Dwelling::from_config(resumable_dwelling_config(&case)).expect("build offered dwelling");
    let mut untouched =
        Dwelling::from_config(resumable_dwelling_config(&case)).expect("build untouched dwelling");
    offered.step().expect("offered step");
    untouched.step().expect("untouched step");

    offered
        .load_checkpoint(bad.clone())
        .expect_err("a NaN thermal state must be rejected");
    offered
        .restore_building_state(&bad)
        .expect_err("a NaN thermal state must be rejected");
    assert_eq!(
        offered.save_checkpoint().expect("save offered"),
        untouched.save_checkpoint().expect("save untouched"),
        "a rejected checkpoint changed the dwelling"
    );

    offered.simulate().expect("offered run");
    untouched.simulate().expect("untouched run");
    assert_frames_bitwise_equal(&recorded_frame(&untouched), &recorded_frame(&offered));
}

/// Malformed report rows are rejected by the run-surface validation, before
/// any equipment or building state changes. The over-full tail deliberately
/// preserves the batch count, so only the tail-shape check can reject it.
#[test]
fn invalid_report_rows_are_rejected_before_restoring_state() {
    let case = ResumeCase {
        hpxml_path: resume_home_dir().join("home.xml"),
        weather_file: "G0600770_2018.csv",
        utc_offset_west_h: 8,
        month: 1,
        day: 15,
        checkpoint_step: 5,
    };
    let mut config = resumable_dwelling_config(&case);
    config.settings.sim_config.output_chunk_size = 2;

    let mut donor = Dwelling::from_config(config.clone()).expect("build donor dwelling");
    for _ in 0..case.checkpoint_step {
        donor.step().expect("donor step");
    }
    let valid = donor.save_checkpoint().expect("save checkpoint");
    assert_eq!(valid.reports[0].rows.buffered_rows, 1);
    assert_eq!(valid.reports[0].rows.batches_built, 2);

    let mut overfull = valid.clone();
    overfull.reports[0].rows.buffered_rows = 2;
    assert_eq!(
        overfull.reports[0].rows.batches_built,
        overfull.reports[0].rows.expected_batches(2),
        "the bad tail must pass the independent batch-count check"
    );
    let mut wrong_validity = valid.clone();
    assert!(wrong_validity.reports[0].rows.valid.pop().is_some());

    let non_nullable_column = donor
        .flushed_batches()
        .first()
        .expect("the checkpoint has a flushed batch")
        .schema()
        .fields()
        .iter()
        .skip(1)
        .position(|field| !field.is_nullable())
        .expect("the report has a non-nullable value column");
    let mut null_in_required = valid;
    null_in_required.reports[0].rows.valid[non_nullable_column] = false;

    let mut offered = Dwelling::from_config(config.clone()).expect("build offered dwelling");
    let mut untouched = Dwelling::from_config(config).expect("build untouched dwelling");
    offered.step().expect("offered step");
    untouched.step().expect("untouched step");
    let expected = untouched.save_checkpoint().expect("save untouched");

    for (bad, expected_error) in [
        (overfull, "not smaller than the chunk size"),
        (wrong_validity, "validity entries"),
        (null_in_required, "non-nullable"),
    ] {
        let err = offered
            .load_checkpoint(bad)
            .expect_err("malformed report rows must be rejected");
        assert!(
            err.to_string().contains(expected_error),
            "the error names the malformed report shape: {err}"
        );
        assert_eq!(
            offered.save_checkpoint().expect("save offered"),
            expected,
            "a rejected report section changed the dwelling"
        );
    }
}

/// Writes the resume building with its local exhaust fans replaced by one
/// whole-building heat recovery ventilator and returns the HPXML path.
fn write_hrv_variant(dir: &Path) -> PathBuf {
    let xml = fs::read_to_string(resume_home_dir().join("home.xml")).expect("read HPXML");
    let start = xml
        .find("<VentilationFans>")
        .expect("HPXML has ventilation fans");
    let end_tag = "</VentilationFans>";
    let end = xml
        .find(end_tag)
        .expect("HPXML closes its ventilation fans")
        + end_tag.len();
    let hrv = format!(
        "<VentilationFans><VentilationFan>\
         <SystemIdentifier id='VentilationFan1'/>\
         <FanType>heat recovery ventilator</FanType>\
         <RatedFlowRate>110.0</RatedFlowRate>\
         <HoursInOperation>24.0</HoursInOperation>\
         <UsedForWholeBuildingVentilation>true</UsedForWholeBuildingVentilation>\
         <SensibleRecoveryEfficiency>{HRV_SENSIBLE_RECOVERY}</SensibleRecoveryEfficiency>\
         <FanPower>60.0</FanPower>\
         </VentilationFan></VentilationFans>"
    );
    let path = dir.join("home_hrv.xml");
    fs::write(&path, format!("{}{hrv}{}", &xml[..start], &xml[end..])).expect("write HPXML");
    path
}

/// Runs `case` continuously and, separately, to its checkpoint step,
/// checkpointed and resumed in a freshly built dwelling, then asserts every
/// output column of the resumed rows equals the continuous run's bitwise.
/// `at_checkpoint` asserts the scenario's preconditions on the interrupted
/// dwelling and its checkpoint.
fn assert_resume_equals_continuous(
    case: &ResumeCase,
    at_checkpoint: impl FnOnce(&Dwelling, &DwellingCheckpoint),
) {
    let k = case.checkpoint_step;
    let mut continuous =
        Dwelling::from_config(resumable_dwelling_config(case)).expect("build continuous dwelling");
    // The step history is gone: the horizon's step results are what the
    // stepping loop itself collects, and finish() is the finalisation the
    // flush (the tail batch) rides.
    let mut continuous_steps = Vec::new();
    for _ in 0..continuous.clock.total_steps() {
        continuous_steps.push(continuous.step().expect("continuous run"));
    }
    continuous.finish().expect("continuous run finishes");
    assert!(
        continuous_steps[k..]
            .iter()
            .any(|step| step.hvac_heating_w > 0.0),
        "the HVAC must run after the checkpoint for the resumed solves to be compared"
    );
    let continuous_frame = recorded_frame(&continuous);
    assert_eq!(continuous_frame.num_rows(), RESUME_TOTAL_STEPS);

    let mut interrupted =
        Dwelling::from_config(resumable_dwelling_config(case)).expect("build interrupted dwelling");
    for _ in 0..k {
        interrupted.step().expect("step before checkpoint");
    }
    let checkpoint = interrupted.save_checkpoint().expect("save checkpoint");
    at_checkpoint(&interrupted, &checkpoint);

    let mut resumed =
        Dwelling::from_config(resumable_dwelling_config(case)).expect("build resumed dwelling");
    resumed
        .load_checkpoint(checkpoint)
        .expect("load checkpoint");
    resumed.simulate().expect("resumed run");
    let resumed_frame = recorded_frame(&resumed);

    // The checkpoint carries the memory rows, so the resumed run's frame
    // is the continuous run's whole frame: the pre-checkpoint rows
    // continue, and the bitwise comparison runs over all of them.
    assert_frames_bitwise_equal(&continuous_frame, &resumed_frame);
}

/// The gas boiler's fluid-domain first-publish marker survives a checkpoint
/// restore, so the absent-payload escape stays bounded after a resume.
///
/// The scenario: a boiler home runs past the fluid domain's first publish
/// (the boiler reads the published payload from the next step on), then
/// checkpoints. A restored dwelling's fluid slot has no checkpoint payload to
/// publish, whether its target was fresh or had already stepped, so the resumed
/// run's first step reads an absent payload: the restored marker must make that
/// absence a warned, counted degradation, not a silent one. Restoring `false`
/// in place of the decoded marker fails this test: the resumed run would treat
/// every absence as a pre-publish one and stay silent forever.
#[test]
fn the_boiler_fluid_publish_marker_survives_a_checkpoint_restore() {
    let bldg_dir = repo_root().join("tests/fixtures/resstock/2025.1/bldg0000002");
    let config = DwellingConfig {
        hpxml: InputSource::Path(bldg_dir.join("home.xml")),
        schedule: Some(InputSource::Path(bldg_dir.join("in.schedules.csv"))),
        weather: WeatherInput::Path(
            repo_root().join("tests/fixtures/resstock/2025.1/weather/G0900090_2018.csv"),
        ),
        defaults: DefaultsSource::directory(repo_root().join("python/hares/defaults")),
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
                    .expect("valid offset")
                    .with_ymd_and_hms(2018, 1, 1, 0, 0, 0)
                    .single()
                    .expect("valid start time"),
                duration: Duration::hours(6),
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
                warmup: hares_input::Warmup::Disabled,
                strict_envelope_lut: false,
            },
            None,
            2,
            None,
        ),
        zone_manifest: None,
    };

    // Run past the fluid domain's first publish: the solver publishes at the
    // end of step 0 and the boiler reads that payload from step 1 on, so by
    // the checkpoint the marker is true.
    let mut dwelling_a = Dwelling::from_config(config.clone()).expect("build dwelling A");
    for _ in 0..3 {
        dwelling_a.step().expect("step in dwelling A");
    }
    assert!(
        dwelling_a.take_warnings().is_empty(),
        "the pre-publish first step stays silent and the published payload \
         follows, so the interrupted run raises no absence warning"
    );
    assert_eq!(
        dwelling_a.health().fluid_payload_absences,
        0,
        "no absence is counted while the payload is present at every read"
    );
    assert!(
        dwelling_a
            .latest_env()
            .domains
            .fluid
            .get()
            .and_then(|update| update.custom_payload.as_ref())
            .is_some(),
        "the fluid domain must have published by the checkpoint; if this \
         fails the publish/read ordering changed and the marker below may \
         no longer be true"
    );
    let checkpoint = dwelling_a.save_checkpoint().expect("save checkpoint");

    for target_steps in [0, 3] {
        let mut resumed = Dwelling::from_config(config.clone()).expect("build resumed dwelling");
        for _ in 0..target_steps {
            resumed.step().expect("step restore target");
        }
        resumed
            .load_checkpoint(checkpoint.clone())
            .expect("load checkpoint");
        assert!(
            resumed.latest_env().domains.fluid.get().is_none(),
            "a target that ran {target_steps} steps must not retain its later fluid payload"
        );

        // The first post-restore step: the restored marker is true, so the
        // absent fluid payload warns and counts.
        resumed.step().expect("first post-restore step");

        let warnings = resumed.take_warnings();
        assert!(
            warnings.len() == 1
                && warnings[0]
                    .message
                    .contains("the fluid domain published no payload"),
            "the resumed run must warn on the starved payload exactly once: {warnings:?}"
        );
        assert_eq!(
            resumed.health().fluid_payload_absences,
            1,
            "the resumed run must count the starved payload in the run's health"
        );
    }
}

/// The hybrid battery override with Kimber soiling enabled and a non-default
/// initial SOC, so the v5 checkpoint's `dc_pv_soiling_state` and SOC both
/// evolve before the checkpoint.
fn hybrid_checkpoint_override() -> serde_json::Value {
    serde_json::json!({
        "Battery": {
            "bms_mode": {
                "SelfConsumption": {
                    "min_soc": 0.1,
                    "max_soc": 0.95,
                    "solar_only_charging": false
                }
            },
            "dc_pv": {
                "capacity_w": 6000.0,
                "tilt_deg": 20.0,
                "azimuth_deg": 180.0,
                "soiling": {
                    "rain_accum_period_s": 86400.0,
                    "cleaning_threshold_m": 0.006,
                    "soiling_loss_rate_per_s": 1.736e-8,
                    // Zero grace so the two-day run accumulates soiling: the
                    // Kimber default is two weeks, longer than this run.
                    "grace_period_s": 0.0,
                    "max_soiling": 0.3,
                    "initial_soiling": 0.0
                }
            },
            "inverter_ac_limit_w": 5000.0,
            "initial_soc": 0.3
        }
    })
}

/// A hybrid-only dwelling whose DC array carries soiling, built identically
/// for the interrupted and the resumed runs.
fn hybrid_checkpoint_dwelling() -> Dwelling {
    let root = repo_root();
    Dwelling::from_config(DwellingConfig {
        hpxml: InputSource::Path(root.join("tests/fixtures/hpxml/ochre_samples/base-battery.xml")),
        schedule: Some(InputSource::Path(
            root.join("data/examples/BEopt_example_schedule.csv"),
        )),
        weather: WeatherInput::Path(root.join("tests/fixtures/weather/test_location.epw")),
        defaults: DefaultsSource::directory(root.join("python/hares/defaults")),
        settings: DwellingSettings::new(
            SimulationConfig::from_toml(
                "start_time = \"2023-01-01T00:00:00-07:00\"\n\
                 duration = 172800\n\
                 time_res = 3600\n\
                 warmup = \"disabled\"\n\
                 output_chunk_size = 64\n",
            )
            .expect("the hybrid checkpoint run's config parses"),
            Some(hybrid_checkpoint_override()),
            100,
            None,
        ),
        zone_manifest: None,
    })
    .expect("build the hybrid dwelling")
}

/// The hybrid battery's v5 state (soiling and SOC included) round-trips
/// inside the current `DwellingCheckpoint` format bit-identically, and the resumed run
/// continues bit-for-bit with the interrupted one.
#[test]
fn hybrid_battery_checkpoint_round_trips_bit_identically() {
    let mut interrupted = hybrid_checkpoint_dwelling();
    for _ in 0..12 {
        interrupted.step().expect("the interrupted run steps");
    }
    // The scenario must have evolved the hybrid's own state, not just the
    // envelope: the checkpoint is only meaningful if the array ran.
    let battery_state = |dwelling: &Dwelling| {
        let battery = dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == "Battery")
            .expect("the hybrid dwelling carries its battery");
        (
            battery.telemetry().get("soc"),
            battery.telemetry().get("soiling_ratio"),
        )
    };
    let (_, soiling) = battery_state(&interrupted);
    assert!(
        soiling.is_some_and(|s| s < 1.0),
        "the array must have soiled before the checkpoint, got {soiling:?}"
    );

    let checkpoint = interrupted
        .save_checkpoint()
        .expect("save the hybrid checkpoint");

    let mut resumed = hybrid_checkpoint_dwelling();
    resumed
        .load_checkpoint(checkpoint)
        .expect("load the hybrid checkpoint");
    // The restored battery's live telemetry is refreshed by its first step;
    // the stepping comparison below is the behavioural round-trip proof.

    // The resumed run continues bit-for-bit: each post-restore step's net
    // electric power, SOC and soiling ratio match the uninterrupted run's.
    for step in 0..4 {
        let a = interrupted.step().expect("the interrupted run continues");
        let b = resumed.step().expect("the resumed run continues");
        assert_eq!(
            a.net_electric_power_w.to_bits(),
            b.net_electric_power_w.to_bits(),
            "post-restore step {step}: net electric power bits differ"
        );
        let (a_soc, a_soiling) = battery_state(&interrupted);
        let (b_soc, b_soiling) = battery_state(&resumed);
        assert_eq!(a_soc, b_soc, "post-restore step {step}: SOC differs");
        assert_eq!(
            a_soiling, b_soiling,
            "post-restore step {step}: soiling ratio differs"
        );
    }
}

/// A multi-bus dwelling: a main-bus load, a sub-bus load, and an inline
/// battery backing the sub-bus with the given island transfer.
fn build_multi_bus_dwelling(dir: &Path, island_transfer: IslandTransfer) -> Dwelling {
    let (_toml, mut dwelling) = build_dwelling_with_base_load(dir);
    common::add_scheduled_load(&mut dwelling, "SubLoad", 1500.0, BusId(1), "ScheduledLoad");

    let config = BatteryConfig {
        backed_buses: Some(vec![BusId(1)]),
        island_transfer,
        ..common::default_test_battery_config()
    };
    let mut config =
        EquipmentConfig::from_typed("SubBattery".to_string(), "Battery".to_string(), config)
            .expect("battery config");
    config.electrical_bus_id = BusId(1);
    let env = dwelling.latest_env().clone();
    let mut bat = Battery::new(config.clone());
    bat.init(&config, &env).expect("init Battery");
    dwelling
        .add_equipment(Box::new(bat))
        .expect("add_equipment must succeed");
    dwelling
}

/// A building-only restore keeps the new segment's freshly built equipment,
/// so the prior segment's electrical topology is not a compatibility gate.
#[test]
fn building_state_restore_keeps_the_new_segments_electrical_topology() {
    let dir = tempfile::tempdir().expect("temp dir");
    let transfer = IslandTransfer::immediate(20.0).expect("valid transfer");
    let mut donor = build_multi_bus_dwelling(dir.path(), transfer);
    donor.step().expect("donor step");
    let checkpoint = donor.save_checkpoint().expect("save checkpoint");

    let (_toml, mut restored) = build_dwelling_with_base_load(dir.path());
    restored
        .restore_building_state(&checkpoint)
        .expect("the building state restores without adopting the old electrical roster");
    assert_eq!(
        restored
            .equipment()
            .iter()
            .map(|equipment| equipment.descriptor().name.as_str())
            .collect::<Vec<_>>(),
        vec!["BaseLoad"],
        "the new segment keeps its own single-bus equipment"
    );
    assert_eq!(
        restored
            .save_checkpoint()
            .expect("save the restored segment")
            .electrical
            .buses
            .iter()
            .map(|bus| bus.bus_id)
            .collect::<Vec<_>>(),
        vec![BusId::MAIN],
        "the restored segment still checkpoints its own topology"
    );
}

/// Saves and resumes a multi-bus UPS + `Immediate` switchover dwelling mid
/// outage: the restored dwelling's per-bus switchover state and aggregate
/// imbalance equal the written run's, and the next step continues on bits.
#[test]
fn multi_bus_checkpoint_restores_per_bus_switchover_state() {
    let dir = tempfile::tempdir().expect("temp dir");
    let transfer = IslandTransfer::immediate(20.0).expect("valid transfer");
    let mut donor = build_multi_bus_dwelling(dir.path(), transfer);
    donor.step().expect("utility-up step");
    donor.set_grid_voltage(0.0).expect("outage");
    donor.step().expect("outage transfer step");

    let donor_telem = donor.telemetry().expect("telemetry");
    assert!(
        donor_telem.switchover_unserved_energy_j > 0.0,
        "fixture: the transfer step books switchover energy"
    );
    let checkpoint = donor.save_checkpoint().expect("save checkpoint");
    assert_eq!(
        checkpoint.electrical.buses.first().map(|bus| bus.bus_id),
        Some(BusId::MAIN),
        "the per-bus checkpoint carries the main bus first"
    );
    assert!(
        checkpoint
            .electrical
            .buses
            .iter()
            .any(|bus| bus.bus_id == BusId(1)),
        "the per-bus checkpoint carries the sub-bus"
    );
    assert!(
        checkpoint.electrical.switchover_unserved_energy_j > 0.0,
        "the checkpoint carries the transfer's switchover energy"
    );
    assert!(
        !checkpoint.electrical.island_components.is_empty(),
        "the checkpoint carries the per-component imbalance"
    );

    let mut restored = build_multi_bus_dwelling(dir.path(), transfer);
    // The grid input is run configuration, not checkpoint state: the
    // scenario re-applies the outage before restoring, so the resumed run's
    // first step reads the same grid it is restored into.
    restored.set_grid_voltage(0.0).expect("outage");
    let expected_electrical = checkpoint.electrical.clone();
    restored.load_checkpoint(checkpoint).expect("restore");
    let restored_telem = restored.telemetry().expect("telemetry");
    assert_eq!(
        restored_telem.switchover_unserved_energy_j, donor_telem.switchover_unserved_energy_j,
        "the aggregate switchover energy restores on bits"
    );
    assert_eq!(
        restored_telem.island_unserved_w, donor_telem.island_unserved_w,
        "the island imbalance restores"
    );
    for bus in [BusId::MAIN, BusId(1)] {
        let donor_bus = donor_telem
            .bus_telemetry
            .iter()
            .find(|entry| entry.bus_id == bus)
            .expect("the donor reports the bus");
        let restored_bus = restored_telem
            .bus_telemetry
            .iter()
            .find(|entry| entry.bus_id == bus)
            .expect("the restored dwelling reports the bus");
        assert_eq!(
            restored_bus.switchover_unserved_energy_j, donor_bus.switchover_unserved_energy_j,
            "bus {bus} switchover energy restores on bits"
        );
    }

    // The between-steps environment grid view is the written run's: a bus
    // read before the first post-restore step sees the donor's resolved
    // energization, not the rebuild's override defaults.
    assert_eq!(
        restored.latest_env().grid,
        donor.latest_env().grid,
        "the restored grid view matches the written run's before any step"
    );

    // The restored per-bus and per-component state is the written run's: a
    // save taken immediately after the restore reproduces the donor's
    // checkpoint section field for field.
    assert_eq!(
        restored.save_checkpoint().expect("re-save").electrical,
        expected_electrical,
        "the restored electrical section round-trips"
    );

    // The next step continues the donor's on bits: the restored grid state
    // (the outage) and the per-bus solver state drive the same island
    // formation the uninterrupted run reached.
    donor.step().expect("donor island step");
    restored.step().expect("restored island step");
    assert_eq!(
        restored.telemetry().expect("telemetry"),
        donor.telemetry().expect("telemetry"),
        "the first post-restore step matches the uninterrupted run"
    );
}

/// The runtime sidecar's published sub-bus coupling must agree with the
/// checkpoint's resolved grid. A foreign isolation flag changes the public
/// bus voltage and energization view even when every other field matches.
#[test]
fn prepare_restore_rejects_published_sub_bus_isolation_mismatch() {
    let dir = tempfile::tempdir().expect("temp dir");
    let transfer = IslandTransfer::immediate(20.0).expect("valid transfer");
    let mut donor = build_multi_bus_dwelling(dir.path(), transfer);
    donor.step().expect("utility-up step");
    let checkpoint = donor.save_checkpoint().expect("save checkpoint");
    let mut runtime = donor.save_runtime_state();
    let sub = runtime
        .published_grid
        .sub_buses
        .first_mut()
        .expect("the multi-bus fixture publishes its sub-bus");
    sub.isolated_from_main = !sub.isolated_from_main;

    let mut restored = build_multi_bus_dwelling(dir.path(), transfer);
    let checkpoint_before = restored.save_checkpoint().expect("save before restore");
    let runtime_before = restored.save_runtime_state();
    let err = restored
        .prepare_checkpoint_restore(&checkpoint, &runtime, None)
        .map(|_| ())
        .expect_err("the inconsistent published grid refuses the restore");
    assert!(
        err.to_string().contains("published grid"),
        "the refusal names the inconsistent view: {err}"
    );
    assert_eq!(
        restored.save_checkpoint().expect("save after refusal"),
        checkpoint_before
    );
    assert_eq!(restored.save_runtime_state(), runtime_before);
}

/// Resuming a mid-outage multi-bus checkpoint when `set_grid_voltage(0.0)`
/// is applied *after* `load_checkpoint` must match the uninterrupted run on
/// bits rather than replaying the immediate-transfer leading edge.
#[test]
fn multi_bus_checkpoint_resume_matches_when_outage_applied_after_restore() {
    let dir = tempfile::tempdir().expect("temp dir");
    let transfer = IslandTransfer::immediate(20.0).expect("valid transfer");
    let mut donor = build_multi_bus_dwelling(dir.path(), transfer);
    donor.step().expect("utility-up step");
    donor.set_grid_voltage(0.0).expect("outage");
    donor.step().expect("outage transfer step");

    let checkpoint = donor.save_checkpoint().expect("save checkpoint");

    let mut restored = build_multi_bus_dwelling(dir.path(), transfer);
    restored.load_checkpoint(checkpoint).expect("restore");
    restored
        .set_grid_voltage(0.0)
        .expect("outage after restore");

    donor.step().expect("donor island step");
    restored.step().expect("restored island step");
    assert_eq!(
        restored.telemetry().expect("telemetry"),
        donor.telemetry().expect("telemetry"),
        "applying the outage after load_checkpoint must continue the formed island on bits"
    );
}

/// A mid-outage checkpoint restored into a dwelling whose current run input
/// is utility-up must keep the checkpointed outage view between steps, then
/// collapse the island on the next step without another transfer edge.
#[test]
fn mid_outage_checkpoint_resume_with_utility_up_input_reconnects_cleanly() {
    let dir = tempfile::tempdir().expect("temp dir");
    let transfer = IslandTransfer::immediate(20.0).expect("valid transfer");
    let mut donor = build_multi_bus_dwelling(dir.path(), transfer);
    donor.step().expect("utility-up step");
    donor.set_grid_voltage(0.0).expect("outage");
    donor.step().expect("outage transfer step");

    let checkpoint = donor.save_checkpoint().expect("save checkpoint");

    let mut restored = build_multi_bus_dwelling(dir.path(), transfer);
    restored.load_checkpoint(checkpoint).expect("restore");
    assert!(restored.latest_env().grid.grid_outage());
    assert!(restored.latest_env().grid.bus_islanded(BusId(1)));

    donor.set_grid_voltage(1.0).expect("utility restoration");
    donor.step().expect("donor restoration step");
    restored.step().expect("restored utility-up step");
    assert!(!restored.latest_env().grid.grid_outage());
    assert!(!restored.latest_env().grid.any_bus_islanded());
    assert_eq!(
        restored.telemetry().expect("telemetry"),
        donor.telemetry().expect("telemetry"),
        "the current utility-up run input must reconnect the restored dwelling on bits"
    );
}

/// A StepLag checkpoint taken on the outage's initial dead-bus step has no
/// island voltage, so restore must infer the prior outage from the dead main
/// fraction. Applying the same outage after restore must form the island on
/// the next step rather than repeating the dead-bus leading edge.
#[test]
fn step_lag_checkpoint_resume_with_outage_applied_after_restore_forms_on_schedule() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut donor = build_multi_bus_dwelling(dir.path(), IslandTransfer::StepLag);
    donor.step().expect("utility-up step");
    donor.set_grid_voltage(0.0).expect("outage");
    donor.step().expect("initial dead-bus step");
    assert!(!donor.latest_env().grid.bus_energized(BusId::MAIN));

    let checkpoint = donor.save_checkpoint().expect("save checkpoint");

    let mut restored = build_multi_bus_dwelling(dir.path(), IslandTransfer::StepLag);
    restored.load_checkpoint(checkpoint).expect("restore");
    restored
        .set_grid_voltage(0.0)
        .expect("outage after restore");

    donor.step().expect("donor island-forming step");
    restored.step().expect("restored island-forming step");
    assert!(
        restored.latest_env().grid.bus_islanded(BusId(1)),
        "the sub-bus island must form on this step; restored grid: {:?}; donor grid: {:?}",
        restored.latest_env().grid,
        donor.latest_env().grid
    );
    assert_eq!(
        restored.telemetry().expect("telemetry"),
        donor.telemetry().expect("telemetry"),
        "a restored initial dead-bus step must continue into island formation on bits"
    );
}

/// The symmetric reverse ordering: a utility-up checkpoint loaded onto a
/// dwelling that already carries an outage override must restore the
/// utility-up between-steps view and then enter the outage on the following
/// step exactly as the uninterrupted run would.
#[test]
fn utility_up_checkpoint_restored_after_outage_override_enters_outage_cleanly() {
    let dir = tempfile::tempdir().expect("temp dir");
    let transfer = IslandTransfer::immediate(20.0).expect("valid transfer");
    let mut donor = build_multi_bus_dwelling(dir.path(), transfer);
    donor.step().expect("utility-up step");

    let checkpoint = donor.save_checkpoint().expect("save checkpoint");

    let mut restored = build_multi_bus_dwelling(dir.path(), transfer);
    restored
        .set_grid_voltage(0.0)
        .expect("outage before restore");
    restored.load_checkpoint(checkpoint).expect("restore");

    assert!(
        !restored.latest_env().grid.grid_outage(),
        "a utility-up checkpoint must restore a utility-up between-steps view"
    );
    assert!(
        !restored.latest_env().grid.bus_islanded(BusId(1)),
        "no island is formed before the outage begins"
    );
    assert!(
        !restored.telemetry().expect("telemetry").islanded,
        "the restored utility-up step is not islanded"
    );

    // The outage then takes effect on the next step, exactly as it would
    // have on the donor.
    donor.set_grid_voltage(0.0).expect("outage");
    donor.step().expect("donor outage step");
    restored.step().expect("restored outage step");
    assert_eq!(
        restored.telemetry().expect("telemetry"),
        donor.telemetry().expect("telemetry"),
        "a utility-up checkpoint restored after an outage override must enter \
         the outage on the same bits as the uninterrupted run"
    );
}

/// A checkpoint taken after a roster change that removes a sub-bus carries
/// the current topology's electrical state and restores before the next
/// step, just as a checkpoint taken after an ordinary equipment removal
/// does on a single-bus dwelling.
#[test]
fn checkpoint_after_removing_a_sub_bus_restores_into_the_current_topology() {
    for outage in [false, true] {
        let dir = tempfile::tempdir().expect("temp dir");
        let transfer = IslandTransfer::immediate(20.0).expect("valid transfer");
        let mut written = build_multi_bus_dwelling(dir.path(), transfer);
        let mut restored = build_multi_bus_dwelling(dir.path(), transfer);
        written.step().expect("written utility-up step");
        restored.step().expect("restored utility-up step");
        if outage {
            written.set_grid_voltage(0.0).expect("written outage");
            restored.set_grid_voltage(0.0).expect("restored outage");
            written.step().expect("written transfer step");
            restored.step().expect("restored transfer step");
        }

        for dwelling in [&mut written, &mut restored] {
            dwelling
                .remove_equipment("SubLoad")
                .expect("remove the only sub-bus load");
            dwelling
                .remove_equipment("SubBattery")
                .expect("remove the only sub-bus source");
        }

        let checkpoint = written.save_checkpoint().expect("save after removal");
        assert_eq!(
            checkpoint
                .electrical
                .buses
                .iter()
                .map(|bus| bus.bus_id)
                .collect::<Vec<_>>(),
            vec![BusId::MAIN],
            "the removed sub-bus is absent from the current topology (outage={outage})"
        );
        restored
            .load_checkpoint(checkpoint)
            .expect("a checkpoint saved after the removal restores into that same roster");
        let restored_telemetry = restored.telemetry().expect("restored telemetry");
        let written_telemetry = written.telemetry().expect("written telemetry");
        assert_eq!(
            restored_telemetry.total_power_w, written_telemetry.total_power_w,
            "restore preserves the reconciled between-steps net power on bits (outage={outage})"
        );
        assert_eq!(
            restored_telemetry.reactive_power_var, written_telemetry.reactive_power_var,
            "restore preserves the reconciled reactive power on bits (outage={outage})"
        );
        assert_eq!(
            restored_telemetry.switchover_unserved_energy_j,
            written_telemetry.switchover_unserved_energy_j,
            "restore preserves the reconciled switchover energy on bits (outage={outage})"
        );
        assert_eq!(
            restored_telemetry.bus_telemetry, written_telemetry.bus_telemetry,
            "restore preserves the current topology's per-bus telemetry (outage={outage})"
        );

        written.step().expect("written post-removal step");
        restored.step().expect("restored post-removal step");
        assert_eq!(
            restored.telemetry().expect("restored telemetry"),
            written.telemetry().expect("written telemetry"),
            "the resumed run continues the current single-bus roster on bits (outage={outage})"
        );
    }
}

/// A corrupted electrical checkpoint (wrong or reordered bus ids, a
/// non-finite or out-of-range value, an out-of-bounds component index, or
/// an aggregate that does not match its per-bus sum) is rejected before
/// anything mutates: the dwelling that rejected it holds the same state as
/// one never offered it.
#[test]
fn corrupted_electrical_checkpoint_is_rejected_without_mutating_the_dwelling() {
    let dir = tempfile::tempdir().expect("temp dir");
    let transfer = IslandTransfer::immediate(20.0).expect("valid transfer");
    let mut donor = build_multi_bus_dwelling(dir.path(), transfer);
    donor.step().expect("utility-up step");
    donor.set_grid_voltage(0.0).expect("outage");
    donor.step().expect("outage transfer step");
    let valid = donor.save_checkpoint().expect("save checkpoint");

    let mut wrong_bus = valid.clone();
    wrong_bus.electrical.buses[1].bus_id = BusId(7);
    let mut out_of_order = valid.clone();
    out_of_order.electrical.buses.swap(0, 1);
    let mut non_finite = valid.clone();
    non_finite.electrical.buses[1].switchover_unserved_energy_j = f64::NAN;
    let mut bad_component = valid.clone();
    bad_component.electrical.buses[1].component_idx = Some(usize::MAX);
    let mut aggregate_mismatch = valid.clone();
    aggregate_mismatch.electrical.net_active_w += 1000.0;
    let mut wrong_grid_sub_bus = valid.clone();
    wrong_grid_sub_bus.electrical.grid.sub_buses[0].bus_id = BusId(7);
    let mut non_finite_grid = valid.clone();
    non_finite_grid.electrical.grid.main_energized_fraction = f64::NAN;
    let mut excessive_grid_fraction = valid.clone();
    excessive_grid_fraction
        .electrical
        .grid
        .main_energized_fraction = 1.5;
    let mut negative_sub_bus_fraction = valid.clone();
    negative_sub_bus_fraction.electrical.grid.sub_buses[0].energized_fraction = -0.25;

    for (bad, expected) in [
        (wrong_bus, "bus 1 mismatch"),
        (out_of_order, "bus 0 mismatch"),
        (non_finite, "non-finite"),
        (bad_component, "out of bounds"),
        (aggregate_mismatch, "aggregate mismatch"),
        (wrong_grid_sub_bus, "grid sub-bus mismatch"),
        (non_finite_grid, "non-finite"),
        (excessive_grid_fraction, "outside [0, 1]"),
        (negative_sub_bus_fraction, "outside [0, 1]"),
    ] {
        let mut offered = build_multi_bus_dwelling(dir.path(), transfer);
        let mut untouched = build_multi_bus_dwelling(dir.path(), transfer);
        offered.step().expect("offered step");
        untouched.step().expect("untouched step");
        let err = offered
            .load_checkpoint(bad)
            .expect_err("a corrupted electrical checkpoint must be rejected");
        assert!(
            err.to_string().contains(expected),
            "the error names the corruption ('{expected}'): {err}"
        );
        assert_eq!(
            offered.save_checkpoint().expect("save offered"),
            untouched.save_checkpoint().expect("save untouched"),
            "a rejected electrical checkpoint changed the dwelling"
        );
    }
}

/// A host equipment that records the electrical service handed to it, so a
/// checkpoint restore can be checked through the real installed-equipment
/// service propagation path.
struct ServiceRecorder {
    descriptor: hares_types::EquipmentDescriptor,
    telemetry: hares_types::Telemetry,
    core_output: hares_types::CoreOutput,
    observed: Arc<Mutex<Option<hares_types::ElectricalService>>>,
    initialized: bool,
    /// When restored from a checkpoint, the service voltage this recorder
    /// requires: `validate_electrical_service` rejects any candidate whose
    /// line-to-neutral voltage differs, so a restore proves validation reads
    /// restored component state rather than pre-load state.
    required_line_to_neutral_v: Option<f64>,
    /// A warning `validate_electrical_service` returns for an accepted
    /// service, proving restores discard staged warnings.
    validation_warning: Option<String>,
}

impl ServiceRecorder {
    fn new(name: &str, observed: Arc<Mutex<Option<hares_types::ElectricalService>>>) -> Self {
        Self {
            descriptor: hares_types::EquipmentDescriptor {
                id: EquipmentId(0),
                name: name.to_string(),
                end_use: EndUse::OTHER,
                equipment_type: std::borrow::Cow::Borrowed("ServiceRecorder"),
                zone: None,
                fuel: hares_types::FuelType::Electric,
                stage: hares_types::ExecutionStage::Independent,
                control_capabilities: hares_types::ControlCapabilities::empty(),
                core_capabilities: hares_types::CoreCapabilities::empty(),
                telemetry_fields: Vec::new(),
                zone_type: None,
            },
            telemetry: hares_types::Telemetry::new(),
            core_output: hares_types::CoreOutput::default(),
            observed,
            initialized: false,
            required_line_to_neutral_v: None,
            validation_warning: None,
        }
    }

    fn requiring_line_to_neutral_v(mut self, voltage_v: f64) -> Self {
        self.required_line_to_neutral_v = Some(voltage_v);
        self
    }

    fn warning_on_validation(mut self, message: &str) -> Self {
        self.validation_warning = Some(message.to_string());
        self
    }
}

impl Equipment for ServiceRecorder {
    fn descriptor(&self) -> &hares_types::EquipmentDescriptor {
        &self.descriptor
    }

    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        Vec::new()
    }

    fn rename(&mut self, name: String) {
        self.descriptor.name = name;
    }

    fn set_equipment_id(&mut self, id: EquipmentId) -> Result<(), hares_types::HaresError> {
        hares_equipment::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
    }

    fn ports(&self) -> &[hares_types::PortDeclaration] {
        &[]
    }

    fn set_electrical_service(&mut self, service: hares_types::ElectricalService) {
        *self.observed.lock().expect("recorder observation lock") = Some(service);
    }

    fn validate_electrical_service(
        &self,
        service: hares_types::ElectricalService,
    ) -> Result<Vec<hares_equipment::ElectricalServiceWarning>, hares_types::HaresError> {
        if let Some(required) = self.required_line_to_neutral_v
            && service.line_to_neutral_v != required
        {
            return Err(hares_types::HaresError::Equipment(format!(
                "ServiceRecorder requires {required} V, got {} V",
                service.line_to_neutral_v
            )));
        }
        Ok(self
            .validation_warning
            .iter()
            .map(|message| {
                hares_equipment::ElectricalServiceWarning::new(hares_types::Warning::new(
                    self.descriptor.name.as_str(),
                    message.clone(),
                ))
            })
            .collect())
    }

    fn init(
        &mut self,
        _config: &EquipmentConfig,
        _env: &hares_types::EnvironmentState,
    ) -> Result<(), hares_types::HaresError> {
        Ok(())
    }

    fn apply_signal(
        &mut self,
        _signal: &hares_types::ControlSignal,
    ) -> Result<(), hares_types::HaresError> {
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
        _ports: &mut hares_types::PortSlots,
    ) -> Result<(), hares_types::HaresError> {
        Ok(())
    }

    fn telemetry(&self) -> &hares_types::Telemetry {
        &self.telemetry
    }

    fn core_output(&self) -> &hares_types::CoreOutput {
        &self.core_output
    }

    fn save_state(&self) -> Result<Vec<u8>, hares_types::HaresError> {
        Ok(self
            .required_line_to_neutral_v
            .map(|voltage| voltage.to_bits().to_le_bytes().to_vec())
            .unwrap_or_default())
    }

    fn load_state(&mut self, state: &[u8]) -> Result<(), hares_types::HaresError> {
        if state.is_empty() {
            self.required_line_to_neutral_v = None;
            return Ok(());
        }
        let bytes: [u8; 8] = state.try_into().map_err(|_| {
            hares_types::HaresError::Equipment(
                "ServiceRecorder state must be empty or 8 bytes".to_string(),
            )
        })?;
        self.required_line_to_neutral_v = Some(f64::from_bits(u64::from_le_bytes(bytes)));
        Ok(())
    }

    fn is_initialized(&self) -> bool {
        self.initialized
    }

    fn mark_initialized(&mut self) {
        self.initialized = true;
    }

    fn unmark_initialized(&mut self) {
        self.initialized = false;
    }
}

/// Malformed or inconsistent `ElectricalServiceCheckpoint` payloads are
/// rejected by `prepare_checkpoint_restore` before any live state changes.
#[test]
fn malformed_electrical_service_checkpoint_is_rejected_without_mutating_the_dwelling() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (_toml, mut donor) = build_dwelling_with_base_load(dir.path());
    donor.upgrade_panel(200, Some(225)).expect("donor upgrade");
    donor.step().expect("donor step");
    let valid = donor.save_checkpoint().expect("save donor checkpoint");

    let mut zero_breaker = valid.clone();
    zero_breaker.electrical.service.main_breaker_a = Some(0);
    let mut busbar_below_main = valid.clone();
    busbar_below_main.electrical.service.busbar_rating_a = Some(100);
    let mut single_phase_with_line_to_line = valid.clone();
    single_phase_with_line_to_line.electrical.service.phase =
        hares_types::ServicePhase::SinglePhase;
    single_phase_with_line_to_line
        .electrical
        .service
        .line_to_line_v = Some(240.0);

    for (label, bad, expected) in [
        ("zero main breaker", zero_breaker, "main_breaker_a"),
        (
            "busbar below main breaker",
            busbar_below_main,
            "busbar_rating_a",
        ),
        (
            "single phase carrying line-to-line voltage",
            single_phase_with_line_to_line,
            "line_to_line_v",
        ),
    ] {
        let (_target_toml, mut offered) = build_dwelling_with_base_load(dir.path());
        let observed = Arc::new(Mutex::new(None));
        offered
            .add_uninitialized_equipment(Box::new(ServiceRecorder::new(
                "Service Recorder",
                Arc::clone(&observed),
            )))
            .expect("recorder joins offered dwelling");
        offered
            .upgrade_panel(150, Some(150))
            .expect("offered upgrade");
        offered.step().expect("offered step");
        let before = offered.save_checkpoint().expect("save offered");
        let before_service = offered.electrical_service();
        let err = offered
            .load_checkpoint(bad.clone())
            .expect_err("a malformed service checkpoint must fail closed");
        assert!(
            err.to_string().contains(expected),
            "{label}: the error names '{expected}': {err}"
        );
        let err = offered
            .restore_building_state(&bad)
            .expect_err("building-state restore also validates the service");
        assert!(
            err.to_string().contains(expected),
            "{label}: building-state restore names '{expected}': {err}"
        );
        assert_eq!(
            offered.electrical_service(),
            before_service,
            "{label}: the live service must be unchanged"
        );
        assert_eq!(
            offered.resolved_model().electrical_service,
            before_service,
            "{label}: the resolved service must be unchanged"
        );
        assert_eq!(
            *observed.lock().expect("offered observation"),
            Some(before_service),
            "{label}: installed equipment service state must be unchanged"
        );
        assert_eq!(
            offered.save_checkpoint().expect("save after rejection"),
            before,
            "{label}: the rejected checkpoint must not mutate live state"
        );
    }
}

/// A restore applies the checkpointed electrical service to every installed
/// equipment through the same funnel as a live mutation.
#[test]
fn checkpoint_restore_applies_the_persisted_service_to_installed_equipment() {
    let dir = tempfile::tempdir().expect("temp dir");
    let toml_path = dir.path().join("service-recorder.toml");
    common::write_synthetic_dwelling_toml(&toml_path, 4321, 600, None);

    let mut source = Dwelling::from_toml_config(&toml_path).expect("build source");
    let source_observed = Arc::new(Mutex::new(None));
    source
        .add_uninitialized_equipment(Box::new(ServiceRecorder::new(
            "Service Recorder",
            Arc::clone(&source_observed),
        )))
        .expect("recorder joins source");
    let initial = source.electrical_service();
    assert_eq!(
        *source_observed.lock().expect("source observation"),
        Some(initial)
    );
    source.step().expect("source step");
    let candidate = hares_types::ElectricalService {
        phase: hares_types::ServicePhase::ThreePhaseWye,
        line_to_neutral_v: 230.0,
        line_to_line_v: Some(400.0),
        standard: hares_types::ElectricalStandard::Iec,
        busbar_rule: hares_types::BusbarRule::IecLoadSideSummation,
        main_breaker_a: Some(200),
        busbar_rating_a: Some(225),
    };
    assert_ne!(candidate, initial);
    source
        .set_electrical_service(candidate)
        .expect("whole-service replacement applies");
    let checkpoint = source.save_checkpoint().expect("save checkpoint");

    let mut target = Dwelling::from_toml_config(&toml_path).expect("build target");
    let target_observed = Arc::new(Mutex::new(None));
    target
        .add_uninitialized_equipment(Box::new(ServiceRecorder::new(
            "Service Recorder",
            Arc::clone(&target_observed),
        )))
        .expect("recorder joins target");
    target.step().expect("target step");
    assert_eq!(
        *target_observed.lock().expect("target observation"),
        Some(initial)
    );

    target
        .load_checkpoint(checkpoint)
        .expect("restore checkpoint");
    assert_eq!(target.electrical_service(), candidate);
    assert_eq!(target.resolved_model().electrical_service, candidate);
    assert_eq!(
        *target_observed.lock().expect("target observation"),
        Some(candidate),
        "installed equipment receives the restored electrical service"
    );
}

/// `restore_building_state` keeps the restoring dwelling's live electrical
/// service; the checkpoint's service is validated but never applied there.
#[test]
fn restore_building_state_preserves_the_restoring_dwellings_electrical_service() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (_toml, mut donor) = build_dwelling_with_base_load(dir.path());
    donor.upgrade_panel(200, Some(225)).expect("donor upgrade");
    donor.step().expect("donor step");
    let checkpoint = donor.save_checkpoint().expect("save donor checkpoint");

    let (_target_toml, mut restored) = build_dwelling_with_base_load(dir.path());
    restored
        .upgrade_panel(150, Some(175))
        .expect("target upgrade");
    let target_service = restored.electrical_service();
    assert_ne!(target_service, donor.electrical_service());

    restored
        .restore_building_state(&checkpoint)
        .expect("building state restores");
    assert_eq!(
        restored.electrical_service(),
        target_service,
        "restore_building_state must not overwrite the live electrical service"
    );
    assert_eq!(
        restored.resolved_model().electrical_service,
        target_service,
        "the resolved model keeps the restoring dwelling's service"
    );
}

/// A checkpoint whose electrical service conflicts with restored equipment
/// state is rejected after the component blobs load, and the dwelling is
/// rolled back bit-for-bit. The target starts with no voltage requirement, so
/// the rejection is only possible if validation reads the restored state.
#[test]
fn checkpoint_restore_rejects_service_conflicting_with_restored_equipment_state() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (_toml, mut donor) = build_dwelling_with_base_load(dir.path());
    let donor_observed = Arc::new(Mutex::new(None));
    donor
        .add_uninitialized_equipment(Box::new(
            ServiceRecorder::new("Service Gate", Arc::clone(&donor_observed))
                .requiring_line_to_neutral_v(230.0),
        ))
        .expect("gate joins donor");
    donor
        .set_electrical_service(hares_types::ElectricalService::iec_single_phase_230v())
        .expect("donor moves to the 230 V service its gate requires");
    donor.step().expect("donor step");
    let mut conflicting = donor.save_checkpoint().expect("save donor checkpoint");
    conflicting.electrical.service =
        hares_types::ElectricalService::north_america_split_phase().into();

    let (_target_toml, mut target) = build_dwelling_with_base_load(dir.path());
    let target_observed = Arc::new(Mutex::new(None));
    target
        .add_uninitialized_equipment(Box::new(ServiceRecorder::new(
            "Service Gate",
            Arc::clone(&target_observed),
        )))
        .expect("gate joins target");
    target
        .set_electrical_service(hares_types::ElectricalService::iec_three_phase_400v())
        .expect("target moves to a distinct service");
    target.step().expect("target step");
    let before = target.save_checkpoint().expect("save target baseline");
    let before_service = target.electrical_service();

    let err = target
        .load_checkpoint(conflicting)
        .expect_err("restored 230 V requirement rejects the 120 V service");
    let msg = err.to_string();
    assert!(
        msg.contains("Service Gate"),
        "the rejection identifies the refusing equipment by name: {msg}"
    );
    assert!(
        msg.contains("requires 230 V"),
        "the rejection carries the equipment's restored-state cause: {msg}"
    );
    assert_eq!(target.electrical_service(), before_service);
    assert_eq!(target.resolved_model().electrical_service, before_service);
    assert_eq!(
        *target_observed.lock().expect("target observation"),
        Some(before_service),
        "the rejected restore leaves installed equipment on its live service"
    );
    assert_eq!(
        target.save_checkpoint().expect("save after rejection"),
        before,
        "the rejected restore rolls equipment and actors back bit-for-bit"
    );
}

/// A restore's pre-flight validation discards staged warnings so the restored
/// warning log is the checkpoint's saved log, with no duplicated adequacy
/// warning on resume.
#[test]
fn checkpoint_restore_discards_staged_validation_warnings() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (_toml, mut donor) = build_dwelling_with_base_load(dir.path());
    let _ = donor.take_warnings();
    let donor_observed = Arc::new(Mutex::new(None));
    donor
        .add_uninitialized_equipment(Box::new(
            ServiceRecorder::new("Service Warden", Arc::clone(&donor_observed))
                .warning_on_validation("branch adequacy warning"),
        ))
        .expect("warden joins donor");
    donor
        .upgrade_panel(150, Some(200))
        .expect("donor upgrade surfaces the adequacy warning");
    let checkpoint = donor.save_checkpoint().expect("save donor checkpoint");
    assert_eq!(
        checkpoint.warnings.pending.len(),
        1,
        "the live mutation staged one warning into the donor log"
    );

    let (_target_toml, mut target) = build_dwelling_with_base_load(dir.path());
    let _ = target.take_warnings();
    let target_observed = Arc::new(Mutex::new(None));
    target
        .add_uninitialized_equipment(Box::new(
            ServiceRecorder::new("Service Warden", Arc::clone(&target_observed))
                .warning_on_validation("staged restore warning must be discarded"),
        ))
        .expect("warden joins target");
    target.step().expect("target step");

    target
        .load_checkpoint(checkpoint.clone())
        .expect("the warning-only validator accepts the restore");
    assert_eq!(
        target.save_checkpoint().expect("save restored").warnings,
        checkpoint.warnings,
        "restored warning log matches the checkpoint snapshot exactly"
    );
    let warnings = target.take_warnings();
    assert_eq!(
        warnings.len(),
        1,
        "the restore surfaces the saved warning once, not the staged validation warning again"
    );
    assert!(
        warnings[0].message.contains("branch adequacy warning"),
        "the saved warning is the one retained: {:?}",
        warnings[0].message
    );
}

/// When a dwelling carries multiple equipment units and a checkpoint restore's
/// electrical service conflicts with one unit, the restore error names the
/// refusing equipment descriptor and leaves the dwelling unchanged.
#[test]
fn multi_unit_checkpoint_restore_rejection_names_the_refusing_equipment() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (_toml, mut donor) = build_dwelling_with_base_load(dir.path());
    let first_donor_obs = Arc::new(Mutex::new(None));
    let second_donor_obs = Arc::new(Mutex::new(None));
    donor
        .add_uninitialized_equipment(Box::new(ServiceRecorder::new(
            "Primary Service Unit",
            Arc::clone(&first_donor_obs),
        )))
        .expect("primary unit joins donor");
    donor
        .add_uninitialized_equipment(Box::new(
            ServiceRecorder::new("Secondary Service Unit", Arc::clone(&second_donor_obs))
                .requiring_line_to_neutral_v(230.0),
        ))
        .expect("secondary unit joins donor");
    donor
        .set_electrical_service(hares_types::ElectricalService::iec_single_phase_230v())
        .expect("donor moves to 230 V service");
    donor.step().expect("donor step");
    let mut conflicting = donor.save_checkpoint().expect("save donor checkpoint");
    conflicting.electrical.service =
        hares_types::ElectricalService::north_america_split_phase().into();

    let (_target_toml, mut target) = build_dwelling_with_base_load(dir.path());
    let first_target_obs = Arc::new(Mutex::new(None));
    let second_target_obs = Arc::new(Mutex::new(None));
    target
        .add_uninitialized_equipment(Box::new(ServiceRecorder::new(
            "Primary Service Unit",
            Arc::clone(&first_target_obs),
        )))
        .expect("primary unit joins target");
    target
        .add_uninitialized_equipment(Box::new(ServiceRecorder::new(
            "Secondary Service Unit",
            Arc::clone(&second_target_obs),
        )))
        .expect("secondary unit joins target");
    target.step().expect("target step");
    let before = target.save_checkpoint().expect("save target baseline");

    let err = target
        .load_checkpoint(conflicting)
        .expect_err("secondary unit rejects the 120 V checkpoint service");
    let msg = err.to_string();
    assert!(
        matches!(err, hares_types::HaresError::Equipment(_)),
        "equipment validation refusal keeps HaresError::Equipment: {err:?}"
    );
    assert!(
        msg.contains("Secondary Service Unit"),
        "restore rejection must name the refusing equipment: {msg}"
    );
    assert!(
        !msg.contains("Primary Service Unit"),
        "restore rejection must not name an accepting unit: {msg}"
    );
    assert_eq!(
        target.save_checkpoint().expect("save after rejection"),
        before,
        "rejected restore rolls back bit-for-bit"
    );
}

/// An actor whose `load_state` fails unconditionally, driving both the
/// incoming checkpoint load and the rollback reload to fail so
/// `Dwelling::load_checkpoint` returns `HaresError::DwellingCorrupted`.
struct UnrecoverableLoadActor;

impl hares_core::Actor for UnrecoverableLoadActor {
    fn name(&self) -> &str {
        "unrecoverable_load_actor"
    }

    fn output_variables(&self) -> &[hares_types::TelemetryField] {
        &[]
    }

    fn decide(
        &mut self,
        _env: &hares_types::EnvironmentState,
        _out: &mut Vec<hares_control::DispatchRequest>,
    ) {
    }

    fn save_state(&self) -> Result<Vec<u8>, hares_types::HaresError> {
        Ok(vec![1])
    }

    fn load_state(&mut self, _data: &[u8]) -> Result<(), hares_types::HaresError> {
        Err(hares_types::HaresError::Control(
            "actor refuses every load".to_string(),
        ))
    }
}

/// An actor that rejects corrupted incoming bytes but accepts its own saved
/// blob during rollback, modelling an ordinary recoverable restore failure.
struct ValidatingLoadActor {
    state: u8,
}

impl hares_core::Actor for ValidatingLoadActor {
    fn name(&self) -> &str {
        "validating_load_actor"
    }

    fn output_variables(&self) -> &[hares_types::TelemetryField] {
        &[]
    }

    fn decide(
        &mut self,
        _env: &hares_types::EnvironmentState,
        _out: &mut Vec<hares_control::DispatchRequest>,
    ) {
        self.state = self.state.wrapping_add(1);
    }

    fn save_state(&self) -> Result<Vec<u8>, hares_types::HaresError> {
        Ok(vec![self.state])
    }

    fn load_state(&mut self, data: &[u8]) -> Result<(), hares_types::HaresError> {
        if data.len() != 1 {
            return Err(hares_types::HaresError::Control(
                "validating_load_actor expects a single byte".to_string(),
            ));
        }
        self.state = data[0];
        Ok(())
    }
}

/// When `Dwelling::load_checkpoint` fails component rollback and returns
/// `HaresError::DwellingCorrupted`, the dwelling latches its terminal and
/// failed state so subsequent `step()`, `save_checkpoint()`, `finish()`, and
/// `load_checkpoint()` calls all fail closed.
#[test]
fn load_checkpoint_corrupted_rollback_latches_terminal_and_fails_closed() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (_toml, mut dwelling) = build_dwelling_with_base_load(dir.path());
    dwelling
        .add_actor(Box::new(UnrecoverableLoadActor))
        .expect("register actor");

    dwelling.step().expect("initial step");
    let valid_checkpoint = dwelling.save_checkpoint().expect("save checkpoint");

    let err = dwelling
        .load_checkpoint(valid_checkpoint.clone())
        .expect_err("rollback failure must return DwellingCorrupted");
    assert!(
        matches!(err, hares_types::HaresError::DwellingCorrupted(_)),
        "expected DwellingCorrupted, got: {err:?}"
    );
    assert!(
        dwelling.has_terminal_error(),
        "DwellingCorrupted must latch terminal_error"
    );
    assert!(dwelling.failed, "DwellingCorrupted must latch failed");

    let step_err = dwelling
        .step()
        .expect_err("corrupted dwelling must refuse step()");
    assert!(
        matches!(step_err, hares_types::HaresError::Simulation(_)),
        "step() on corrupted dwelling must fail closed, got: {step_err:?}"
    );

    let save_err = dwelling
        .save_checkpoint()
        .expect_err("corrupted dwelling must refuse save_checkpoint()");
    assert!(
        matches!(save_err, hares_types::HaresError::Simulation(_)),
        "save_checkpoint() on corrupted dwelling must fail closed, got: {save_err:?}"
    );

    let finish_err = dwelling
        .finish()
        .expect_err("corrupted dwelling must refuse finish()");
    assert!(
        matches!(finish_err, hares_types::HaresError::DwellingCorrupted(_)),
        "finish() on corrupted dwelling must return DwellingCorrupted, got: {finish_err:?}"
    );

    let reload_err = dwelling
        .load_checkpoint(valid_checkpoint)
        .expect_err("corrupted dwelling must refuse subsequent load_checkpoint()");
    assert!(
        matches!(reload_err, hares_types::HaresError::DwellingCorrupted(_)),
        "subsequent load_checkpoint() must stay DwellingCorrupted, got: {reload_err:?}"
    );
}

/// Even when `finish()` has already cached a `RunResult`, or when corruption
/// occurs at step 0 before any step has executed, a subsequent `finish()` on a
/// corrupted dwelling must fail closed with `HaresError::DwellingCorrupted`.
#[test]
fn load_checkpoint_corrupted_fails_finish_closed_after_prior_finish_and_at_step_zero() {
    // 1. Previously finished dwelling (cached `run_result` must be cleared).
    let dir_finished = tempfile::tempdir().expect("temp dir");
    let (_toml, mut finished_dwelling) = build_dwelling_with_base_load(dir_finished.path());
    finished_dwelling
        .add_actor(Box::new(UnrecoverableLoadActor))
        .expect("register actor");

    finished_dwelling.step().expect("initial step");
    let cp = finished_dwelling
        .save_checkpoint()
        .expect("save checkpoint");
    let _cached = finished_dwelling
        .finish()
        .expect("finish before corruption");

    let err = finished_dwelling
        .load_checkpoint(cp)
        .expect_err("rollback failure after finish must return DwellingCorrupted");
    assert!(
        matches!(err, hares_types::HaresError::DwellingCorrupted(_)),
        "expected DwellingCorrupted, got: {err:?}"
    );

    let finish_err = finished_dwelling
        .finish()
        .expect_err("finish() must fail closed after corruption even if run_result was cached");
    assert!(
        matches!(finish_err, hares_types::HaresError::DwellingCorrupted(_)),
        "expected DwellingCorrupted from finish(), got: {finish_err:?}"
    );

    // 2. Step-0 dwelling (must return DwellingCorrupted, not step-0 Simulation error).
    let dir_step_zero = tempfile::tempdir().expect("temp dir");
    let (_toml, mut step_zero_dwelling) = build_dwelling_with_base_load(dir_step_zero.path());
    step_zero_dwelling
        .add_actor(Box::new(UnrecoverableLoadActor))
        .expect("register actor");

    let step_zero_cp = step_zero_dwelling
        .save_checkpoint()
        .expect("save step-0 checkpoint");
    let err = step_zero_dwelling
        .load_checkpoint(step_zero_cp)
        .expect_err("rollback failure at step 0 must return DwellingCorrupted");
    assert!(
        matches!(err, hares_types::HaresError::DwellingCorrupted(_)),
        "expected DwellingCorrupted at step 0, got: {err:?}"
    );

    let finish_err = step_zero_dwelling
        .finish()
        .expect_err("finish() at step 0 must fail closed with DwellingCorrupted");
    assert!(
        matches!(finish_err, hares_types::HaresError::DwellingCorrupted(_)),
        "expected DwellingCorrupted from step-0 finish(), got: {finish_err:?}"
    );
}

/// An ordinary typed restore failure whose rollback succeeds must NOT latch
/// terminal or failed state: the dwelling stays unchanged and continues to
/// step and checkpoint normally.
#[test]
fn load_checkpoint_ordinary_typed_failure_stays_recoverable() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (_toml, mut dwelling) = build_dwelling_with_base_load(dir.path());
    dwelling
        .add_actor(Box::new(ValidatingLoadActor { state: 7 }))
        .expect("register actor");

    dwelling.step().expect("initial step");
    let before = dwelling.save_checkpoint().expect("save checkpoint");

    let mut bad = before.clone();
    bad.actor_states
        .iter_mut()
        .find(|state| state.name == "validating_load_actor")
        .expect("validating_load_actor checkpoint entry")
        .blob = vec![1, 2, 3];

    let err = dwelling
        .load_checkpoint(bad)
        .expect_err("bad actor blob must be rejected");
    assert!(
        !matches!(err, hares_types::HaresError::DwellingCorrupted(_)),
        "successful rollback must not return DwellingCorrupted, got: {err:?}"
    );
    assert!(
        !dwelling.has_terminal_error(),
        "ordinary restore failure must not latch terminal_error"
    );
    assert!(
        !dwelling.failed,
        "ordinary restore failure must not latch failed"
    );

    assert_eq!(
        dwelling
            .save_checkpoint()
            .expect("dwelling remains checkpointable"),
        before,
        "dwelling state must be unchanged after rolled-back restore failure"
    );
    dwelling
        .step()
        .expect("dwelling remains steppable after rolled-back restore failure");
}

// ---------------------------------------------------------------------------
// External weather and one-shot tick checkpoint continuity
// ---------------------------------------------------------------------------

fn case_start_time(case: &ResumeCase) -> DateTime<FixedOffset> {
    FixedOffset::west_opt(case.utc_offset_west_h * 3600)
        .expect("valid offset")
        .with_ymd_and_hms(2018, case.month, case.day, 0, 0, 0)
        .single()
        .expect("valid start time")
}

fn resumable_external_config(
    case: &ResumeCase,
    initial_weather: Option<WeatherTick>,
) -> DwellingConfig {
    let weather_path = repo_root()
        .join("tests/fixtures/resstock/2025.1/weather")
        .join(case.weather_file);
    let building = hares_input::parse_hpxml(&case.hpxml_path).expect("the HPXML parses");
    let weather = hares_input::parse_weather(&weather_path).expect("the weather parses");
    let site: SiteLocation = hares_input::resolve_site_location(
        &building.site,
        &weather.meta,
        &hares_input::SiteLocationOverride::default(),
    );
    let climate = AnnualClimateSummary::new(10.0, 12.0, 3.0).with_ashrae_622_wsf(0.35);
    let mut external = ExternalWeatherConfig::new(site, climate);
    if let Some(tick) = initial_weather {
        external = external.with_initial_weather(tick);
    }
    let mut config = resumable_dwelling_config(case);
    config.weather = WeatherInput::External(external);
    config
}

fn external_tick(timestamp_unix_s: i64, step: usize) -> WeatherTick {
    let phase = step as f64;
    WeatherTick::new(
        timestamp_unix_s,
        -4.0 + 1.25 * phase,
        0.55,
        80.0 + 5.0 * phase,
        60.0 + 4.0 * phase,
        20.0 + 1.0 * phase,
        2.5 + 0.1 * phase,
    )
    .with_pressure_kpa(95.0 + 0.1 * phase)
    .with_dew_point_c(-8.0 + 0.5 * phase)
    .with_sky_temp_c(-20.0 + 0.5 * phase)
    .with_opaque_sky_cover(2.0 + (step % 5) as f64)
}

fn assert_weather_bitwise_equal(
    file_weather: &hares_types::WeatherState,
    ext_weather: &hares_types::WeatherState,
    context: &str,
) {
    for (name, file_bits, ext_bits) in [
        (
            "dry bulb",
            file_weather.outdoor_temp_c.to_bits(),
            ext_weather.outdoor_temp_c.to_bits(),
        ),
        (
            "humidity ratio",
            file_weather.outdoor_humidity_ratio.to_bits(),
            ext_weather.outdoor_humidity_ratio.to_bits(),
        ),
        (
            "wet bulb",
            file_weather.outdoor_wet_bulb_c.to_bits(),
            ext_weather.outdoor_wet_bulb_c.to_bits(),
        ),
        (
            "enthalpy",
            file_weather.outdoor_enthalpy_j_kg.to_bits(),
            ext_weather.outdoor_enthalpy_j_kg.to_bits(),
        ),
        (
            "wind speed",
            file_weather.wind_speed_m_s.to_bits(),
            ext_weather.wind_speed_m_s.to_bits(),
        ),
        (
            "wind direction",
            file_weather.wind_dir_deg.to_bits(),
            ext_weather.wind_dir_deg.to_bits(),
        ),
        (
            "ground temperature",
            file_weather.ground_temp_c.to_bits(),
            ext_weather.ground_temp_c.to_bits(),
        ),
        (
            "sky temperature",
            file_weather.sky_temp_c.to_bits(),
            ext_weather.sky_temp_c.to_bits(),
        ),
        (
            "pressure",
            file_weather.pressure_kpa.to_bits(),
            ext_weather.pressure_kpa.to_bits(),
        ),
        (
            "ghi",
            file_weather.ghi_w_m2.to_bits(),
            ext_weather.ghi_w_m2.to_bits(),
        ),
        (
            "dni",
            file_weather.dni_w_m2.to_bits(),
            ext_weather.dni_w_m2.to_bits(),
        ),
        (
            "dhi",
            file_weather.dhi_w_m2.to_bits(),
            ext_weather.dhi_w_m2.to_bits(),
        ),
        (
            "solar altitude",
            file_weather.solar_altitude_deg.to_bits(),
            ext_weather.solar_altitude_deg.to_bits(),
        ),
        (
            "solar azimuth",
            file_weather.solar_azimuth_deg.to_bits(),
            ext_weather.solar_azimuth_deg.to_bits(),
        ),
        (
            "mains",
            file_weather.mains_temp_c.to_bits(),
            ext_weather.mains_temp_c.to_bits(),
        ),
        (
            "day of year",
            file_weather.day_of_year.to_bits(),
            ext_weather.day_of_year.to_bits(),
        ),
        (
            "rainfall",
            file_weather.rainfall_m.to_bits(),
            ext_weather.rainfall_m.to_bits(),
        ),
        (
            "ground albedo",
            file_weather.ground_albedo.to_bits(),
            ext_weather.ground_albedo.to_bits(),
        ),
    ] {
        assert_eq!(file_bits, ext_bits, "{context}: {name}");
    }
    assert_eq!(
        file_weather.solar_irradiance.len(),
        ext_weather.solar_irradiance.len(),
        "{context}: surface count"
    );
    for (file_surface, ext_surface) in file_weather
        .solar_irradiance
        .iter()
        .zip(&ext_weather.solar_irradiance)
    {
        assert_eq!(
            file_surface.surface_id, ext_surface.surface_id,
            "{context}: surface id"
        );
        assert_eq!(
            file_surface.direct_w_m2.to_bits(),
            ext_surface.direct_w_m2.to_bits(),
            "{context}: surface direct"
        );
        assert_eq!(
            file_surface.diffuse_w_m2.to_bits(),
            ext_surface.diffuse_w_m2.to_bits(),
            "{context}: surface diffuse"
        );
        assert_eq!(
            file_surface.reflected_w_m2.to_bits(),
            ext_surface.reflected_w_m2.to_bits(),
            "{context}: surface reflected"
        );
        assert_eq!(
            file_surface.angle_of_incidence_rad.to_bits(),
            ext_surface.angle_of_incidence_rad.to_bits(),
            "{context}: surface angle of incidence"
        );
    }
}

/// A tick-driven external-weather checkpoint restores `latest_env` at the
/// preceding step bitwise, continues bitwise against the uninterrupted run,
/// and still refuses to step until a fresh tick matches the current epoch.
#[test]
fn external_weather_checkpoint_resumes_bitwise_and_requires_a_fresh_tick() {
    let case = ResumeCase {
        hpxml_path: resume_home_dir().join("home.xml"),
        weather_file: "G0600770_2018.csv",
        utc_offset_west_h: 8,
        month: 1,
        day: 15,
        checkpoint_step: 3,
    };
    let start_ts = case_start_time(&case).timestamp();
    let initial = WeatherTick::new(start_ts, -9.0, 0.4, 0.0, 0.0, 0.0, 1.5).with_dew_point_c(-15.0);
    let config = resumable_external_config(&case, Some(initial));
    let mut continuous = Dwelling::from_config(config.clone()).expect("build external dwelling");

    let start_checkpoint = continuous
        .save_checkpoint()
        .expect("save run-start checkpoint");
    assert!(
        start_checkpoint.last_external_weather.is_none(),
        "a run-start checkpoint carries no committed tick"
    );
    let mut start_target = Dwelling::from_config(config.clone()).expect("build run-start target");
    start_target
        .step_with_weather(Some(external_tick(start_ts, 0)))
        .expect("target step before run-start restore");
    start_target
        .load_checkpoint(start_checkpoint)
        .expect("restore the external run-start checkpoint");
    assert_weather_bitwise_equal(
        &continuous.latest_env().weather,
        &start_target.latest_env().weather,
        "external run-start restore uses the assembly initial weather",
    );
    assert_eq!(start_target.current_timestamp_unix_s(), start_ts);

    for step in 0..case.checkpoint_step {
        let ts = continuous.current_timestamp_unix_s();
        continuous
            .step_with_weather(Some(external_tick(ts, step)))
            .expect("continuous external step");
    }
    let checkpoint = continuous
        .save_checkpoint()
        .expect("save external checkpoint");
    let last_tick = external_tick(start_ts + 900 * 2, 2);
    assert_eq!(
        checkpoint.last_external_weather,
        Some(last_tick),
        "the checkpoint carries the last committed tick verbatim"
    );

    let mut restored = Dwelling::from_config(config.clone()).expect("build restore target");
    restored
        .load_checkpoint(checkpoint.clone())
        .expect("restore the external checkpoint");
    assert_weather_bitwise_equal(
        &continuous.latest_env().weather,
        &restored.latest_env().weather,
        "restored external latest_env",
    );
    assert_zones_bitwise_equal(
        &continuous.latest_env().zones,
        &restored.latest_env().zones,
        "restored external zones",
    );

    let before_refused = restored
        .save_checkpoint()
        .expect("save before refused steps");
    assert_eq!(
        before_refused.last_external_weather, checkpoint.last_external_weather,
        "a restored dwelling preserves the historical tick in its next checkpoint"
    );
    for (label, result) in [
        ("step()", restored.step().map(|_| ())),
        (
            "step_with_weather(None)",
            restored.step_with_weather(None).map(|_| ()),
        ),
    ] {
        let err = result.expect_err("external restore requires a fresh tick");
        assert!(err.to_string().contains("WeatherTick"), "{label}: {err}");
    }
    assert_eq!(
        restored
            .save_checkpoint()
            .expect("save after refused steps"),
        before_refused,
        "refused external steps leave the restored dwelling unchanged"
    );

    for step in case.checkpoint_step..case.checkpoint_step + 3 {
        let ts = continuous.current_timestamp_unix_s();
        assert_eq!(restored.current_timestamp_unix_s(), ts);
        let tick = external_tick(ts, step);
        let expected = continuous
            .step_with_weather(Some(tick))
            .expect("continuous post-checkpoint step");
        let actual = restored
            .step_with_weather(Some(tick))
            .expect("restored post-checkpoint step");
        common::assert_step_bitwise(&actual, &expected, &format!("external step {step}"));
        assert_weather_bitwise_equal(
            &continuous.latest_env().weather,
            &restored.latest_env().weather,
            &format!("external step {step} weather"),
        );
        assert_zones_bitwise_equal(
            &continuous.latest_env().zones,
            &restored.latest_env().zones,
            &format!("external step {step} zones"),
        );
    }

    // restore_building_state resets the segment to the step-0 baseline and
    // clears the historical tick.
    let mut segment = Dwelling::from_config(config.clone()).expect("build segment target");
    segment
        .step_with_weather(Some(external_tick(start_ts, 0)))
        .expect("segment target step");
    segment
        .restore_building_state(&checkpoint)
        .expect("restore building state from an external checkpoint");
    assert!(
        segment
            .save_checkpoint()
            .expect("save segment")
            .last_external_weather
            .is_none(),
        "restore_building_state clears last_external_weather"
    );
    let baseline = Dwelling::from_config(config).expect("build step-0 baseline");
    assert_eq!(segment.current_timestamp_unix_s(), start_ts);
    assert_weather_bitwise_equal(
        &baseline.latest_env().weather,
        &segment.latest_env().weather,
        "restore_building_state resets external weather to the step-0 baseline",
    );
}

/// A file-backed tick override checkpoint restores the overridden step
/// bitwise, a following file step clears the recorded tick, and
/// restore_building_state resets to the step-0 baseline.
#[test]
fn file_backed_tick_override_checkpoint_resumes_and_clears_on_a_file_step() {
    let case = ResumeCase {
        hpxml_path: resume_home_dir().join("home.xml"),
        weather_file: "G0600770_2018.csv",
        utc_offset_west_h: 8,
        month: 1,
        day: 15,
        checkpoint_step: 4,
    };
    let config = resumable_dwelling_config(&case);
    let mut continuous = Dwelling::from_config(config.clone()).expect("build file dwelling");
    continuous.step().expect("file step 0");
    continuous.step().expect("file step 1");

    let ts = continuous.current_timestamp_unix_s();
    let override_tick = WeatherTick::new(ts, 8.25, 0.42, 180.0, 120.0, 35.0, 4.5)
        .with_pressure_kpa(96.0)
        .with_dew_point_c(-1.0)
        .with_sky_temp_c(-12.0)
        .with_opaque_sky_cover(4.0);
    continuous
        .step_with_weather(Some(override_tick))
        .expect("file-backed override step");
    let checkpoint = continuous
        .save_checkpoint()
        .expect("save override checkpoint");
    assert_eq!(
        checkpoint.last_external_weather,
        Some(override_tick),
        "the checkpoint stores the tick verbatim including optional authoritative fields"
    );

    let mut restored = Dwelling::from_config(config.clone()).expect("build restore target");
    restored.step().expect("target step before restore");
    restored
        .load_checkpoint(checkpoint.clone())
        .expect("restore the override checkpoint");
    assert_weather_bitwise_equal(
        &continuous.latest_env().weather,
        &restored.latest_env().weather,
        "restored file-backed override latest_env",
    );
    assert_zones_bitwise_equal(
        &continuous.latest_env().zones,
        &restored.latest_env().zones,
        "restored file-backed override zones",
    );

    let expected_next = continuous
        .step()
        .expect("continuous file step after override");
    let actual_next = restored.step().expect("restored file step after override");
    common::assert_step_bitwise(&actual_next, &expected_next, "file step after override");
    assert_weather_bitwise_equal(
        &continuous.latest_env().weather,
        &restored.latest_env().weather,
        "file step after override weather",
    );
    let after_file_checkpoint = continuous.save_checkpoint().expect("save after file step");
    assert!(
        after_file_checkpoint.last_external_weather.is_none(),
        "a following file-driven step clears last_external_weather"
    );
    let mut after_file_restored =
        Dwelling::from_config(config.clone()).expect("build post-file restore target");
    after_file_restored
        .load_checkpoint(after_file_checkpoint)
        .expect("restore the file-step checkpoint");
    assert_weather_bitwise_equal(
        &continuous.latest_env().weather,
        &after_file_restored.latest_env().weather,
        "restored file-step latest_env",
    );

    let mut segment = Dwelling::from_config(config.clone()).expect("build segment target");
    segment.step().expect("segment target step");
    segment
        .restore_building_state(&checkpoint)
        .expect("restore building state from an override checkpoint");
    assert!(
        segment
            .save_checkpoint()
            .expect("save segment")
            .last_external_weather
            .is_none(),
        "restore_building_state clears last_external_weather"
    );
    let baseline = Dwelling::from_config(config).expect("build step-0 baseline");
    assert_eq!(
        segment.current_timestamp_unix_s(),
        baseline.current_timestamp_unix_s()
    );
    assert_weather_bitwise_equal(
        &baseline.latest_env().weather,
        &segment.latest_env().weather,
        "restore_building_state resets file-backed weather to the step-0 baseline",
    );
}

/// A building-only restore into a later segment discards the donor's tick
/// history rather than checking its timestamp against the new segment clock.
#[test]
fn building_state_restore_discards_prior_segment_tick_history() {
    let donor_case = ResumeCase {
        hpxml_path: resume_home_dir().join("home.xml"),
        weather_file: "G0600770_2018.csv",
        utc_offset_west_h: 8,
        month: 1,
        day: 15,
        checkpoint_step: 2,
    };
    let donor_config = resumable_dwelling_config(&donor_case);
    let mut donor = Dwelling::from_config(donor_config).expect("build donor");
    donor.step().expect("donor file step");
    let tick = WeatherTick::new(
        donor.current_timestamp_unix_s(),
        8.25,
        0.42,
        180.0,
        120.0,
        35.0,
        4.5,
    )
    .with_dew_point_c(-1.0);
    donor
        .step_with_weather(Some(tick))
        .expect("donor override step");
    let checkpoint = donor.save_checkpoint().expect("save donor checkpoint");

    let next_segment_case = ResumeCase {
        day: donor_case.day + 1,
        ..donor_case
    };
    let next_segment_config = resumable_dwelling_config(&next_segment_case);
    let mut next_segment =
        Dwelling::from_config(next_segment_config.clone()).expect("build next segment");
    next_segment
        .restore_building_state(&checkpoint)
        .expect("the later segment ignores the donor's historical tick");

    assert_eq!(
        next_segment.current_timestamp_unix_s(),
        case_start_time(&next_segment_case).timestamp()
    );
    assert!(
        next_segment
            .save_checkpoint()
            .expect("save next segment")
            .last_external_weather
            .is_none(),
        "the new segment starts without historical tick state"
    );
    let baseline = Dwelling::from_config(next_segment_config).expect("build segment baseline");
    assert_weather_bitwise_equal(
        &baseline.latest_env().weather,
        &next_segment.latest_env().weather,
        "the later segment restores its own step-0 weather",
    );
}

/// Corrupted or inconsistent `last_external_weather` checkpoints fail a full
/// restore before mutating the target. Physical corruption and a v41 version
/// also fail building-state restore; its discarded history needs no clock or
/// source-presence checks.
#[test]
fn invalid_recorded_weather_ticks_are_rejected_without_mutation() {
    let case = ResumeCase {
        hpxml_path: resume_home_dir().join("home.xml"),
        weather_file: "G0600770_2018.csv",
        utc_offset_west_h: 8,
        month: 1,
        day: 15,
        checkpoint_step: 2,
    };
    let start_ts = case_start_time(&case).timestamp();
    let config = resumable_external_config(&case, None);
    let mut donor = Dwelling::from_config(config.clone()).expect("build donor external dwelling");
    for step in 0..2 {
        let ts = donor.current_timestamp_unix_s();
        donor
            .step_with_weather(Some(external_tick(ts, step)))
            .expect("donor external step");
    }
    let valid = donor
        .save_checkpoint()
        .expect("save valid external checkpoint");

    let mut target = Dwelling::from_config(config.clone()).expect("build target external dwelling");
    target
        .step_with_weather(Some(external_tick(start_ts, 0)))
        .expect("target step");
    let before = target.save_checkpoint().expect("save target baseline");

    let mut mismatched_timestamp = valid.clone();
    mismatched_timestamp.last_external_weather = Some(external_tick(start_ts + 901, 1));
    let mut non_finite = valid.clone();
    non_finite.last_external_weather = Some(WeatherTick::new(
        start_ts + 900,
        f64::NAN,
        0.55,
        80.0,
        60.0,
        20.0,
        2.5,
    ));
    let mut invalid_dew_point = valid.clone();
    invalid_dew_point.last_external_weather =
        Some(external_tick(start_ts + 900, 1).with_dew_point_c(40.0));
    let mut missing = valid.clone();
    missing.last_external_weather = None;
    let run_start_with_tick = Dwelling::from_config(config.clone()).expect("build run-start donor");
    let mut run_start_with_tick = run_start_with_tick
        .save_checkpoint()
        .expect("save run start");
    run_start_with_tick.last_external_weather = Some(external_tick(start_ts, 0));
    let mut stale_version = valid.clone();
    stale_version.format_version = 41;

    for (label, bad, expected, resume_only) in [
        (
            "mismatched timestamp",
            mismatched_timestamp,
            "timestamp",
            true,
        ),
        (
            "non-finite tick",
            non_finite,
            "last_external_weather",
            false,
        ),
        (
            "invalid dew point",
            invalid_dew_point,
            "last_external_weather",
            false,
        ),
        ("missing tick", missing, "last_external_weather", true),
        (
            "run-start tick",
            run_start_with_tick,
            "last_external_weather",
            true,
        ),
        ("v41 checkpoint", stale_version, "version mismatch", false),
    ] {
        let err = target
            .load_checkpoint(bad.clone())
            .expect_err("the invalid checkpoint must be rejected");
        assert!(
            err.to_string().contains(expected),
            "{label}: expected '{expected}' in {err}"
        );
        if !resume_only {
            let err = target
                .restore_building_state(&bad)
                .expect_err("building-state restore rejects physical or version corruption");
            assert!(
                err.to_string().contains(expected),
                "{label}: building-state restore expected '{expected}' in {err}"
            );
        }
        assert_eq!(
            target.save_checkpoint().expect("save after rejection"),
            before,
            "{label}: the rejected checkpoint must not mutate the dwelling"
        );
    }
}
