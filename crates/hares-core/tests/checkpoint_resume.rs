//! The checkpoint-resume acceptance tests: a run checkpointed mid-year and
//! resumed equals the continuous run bitwise in every output surface —
//! the frames, the metrics, the billing, the health and the warnings.
//!
//! Fixture: the HPXML, schedule and weather of
//! `tests/fixtures/parity/cz4a_ashp_hpwh/`, start
//! `2023-01-25T00:00:00-07:00`, 12 days (crossing the January to February
//! billing boundary), 900 s, `metrics = true`, with the time-of-use tariff
//! `tests/fixtures/urdb/pge_e_tou_c.json` in zone `America/Denver`. The
//! mid-billing checkpoint lands at `2023-01-28T16:30` local: inside the
//! January billing period and inside an afternoon price period, mid-hour.

mod common;

#[path = "../../../tests/support/latent_dynamic_furnace.rs"]
mod latent_dynamic_furnace_fixture;

use common::assert_step_bitwise;
use hares_core::DwellingSettings;
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use std::path::PathBuf;
use std::sync::Arc;

use arrow::array::{Array, Float64Array, TimestampMillisecondArray};
use arrow::record_batch::RecordBatch;
use chrono::{DateTime, Duration, FixedOffset, TimeZone};
use hares_core::{CheckpointCodec, Dwelling, DwellingConfig, RunResult};
use hares_equipment::{Equipment, StateTransferPolicy};
use hares_input::{
    Destination, Frequency, ReportSpec, Selection, SimulationConfig, SiteLocationOverride,
};
use hares_types::{
    ControlSignal, DuctDistributionMode, DuctSealingUpdate, EndUse, HvacControllerUpdate, ZoneId,
    telemetry_keys as tk,
};

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

const PGE_E_TOU_C: &str = include_str!("../../../tests/fixtures/urdb/pge_e_tou_c.json");

fn start() -> DateTime<FixedOffset> {
    FixedOffset::east_opt(-7 * 3600)
        .expect("offset")
        .with_ymd_and_hms(2023, 1, 25, 0, 0, 0)
        .single()
        .expect("start")
}

fn sim_config() -> SimulationConfig {
    let config = SimulationConfig {
        metrics_min_hvac_runtime_fraction: hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
        metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        daylight_saving: hares_input::DaylightSavingMode::default(),
        grid: Default::default(),
        max_memory_rows: None,
        scenario_seed: None,
        schedule_diversity: Default::default(),
        start_time: start(),
        duration: Duration::days(12),
        time_res: Duration::seconds(900),
        reports: vec![ReportSpec {
            name: "frame".to_string(),
            selection: Selection::Verbosity(2),
            frequency: Frequency::default(),
            destination: Destination::Memory,
        }],
        diagnostics: false,
        metrics: true,
        output_chunk_size: 10_000,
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
        physics_profile: hares_input::PhysicsProfile::default(),
    };
    config.validate().expect("config validates");
    config
}

fn dwelling() -> Dwelling {
    let root = project_root();
    let home = root.join("tests/fixtures/parity/cz4a_ashp_hpwh");
    let mut dwelling = Dwelling::from_config(DwellingConfig {
        hpxml: InputSource::Path(home.join("building.xml")),
        schedule: Some(InputSource::Path(home.join("schedule.csv"))),
        weather: WeatherInput::Path(root.join("data/examples/USA_CO_Denver.epw")),
        defaults: DefaultsSource::directory(root.join("python/hares/defaults")),
        settings: DwellingSettings::new(sim_config(), None, 1, None),
        zone_manifest: None,
    })
    .expect("cz4a dwelling builds");
    // The monthly cycle closes on the start's day anniversary, so a
    // January 25 start's first boundary is February 25, outside a 12-day
    // run. The seven-day cycle puts a boundary at February 1: the entry's
    // January to February crossing, with its checkpoint instants kept
    // exactly.
    let mut tariff = hares_tariff::parse_urdb(PGE_E_TOU_C).expect("parse the URDB tariff");
    tariff.billing_cycle = hares_types::BillingCycle::Custom(7);
    dwelling
        .set_tariff(tariff, chrono_tz::America::Denver)
        .expect("attach the tariff");
    dwelling
}

/// The gas-furnace-plus-air-conditioner parity home, with the same horizon
/// and settings as [`dwelling`].
fn furnace_and_ac_dwelling() -> Dwelling {
    let root = project_root();
    let home = root.join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh");
    Dwelling::from_config(DwellingConfig {
        hpxml: InputSource::Path(home.join("building.xml")),
        schedule: Some(InputSource::Path(home.join("schedule.csv"))),
        weather: WeatherInput::Path(root.join("data/examples/USA_CO_Denver.epw")),
        defaults: DefaultsSource::directory(root.join("python/hares/defaults")),
        settings: DwellingSettings::new(sim_config(), None, 1, None),
        zone_manifest: None,
    })
    .expect("cz2a dwelling builds")
}

/// Mutating every HVAC unit's controller, stepping, saving a checkpoint, and
/// restoring into a freshly built dwelling round-trips the controller state
/// and refreshes the resolved model; the resumed run then continues the
/// continuous run bitwise. Covered on two HVAC rosters: a furnace plus air
/// conditioner and an air-source heat pump's paired heater and cooler.
#[test]
fn mutated_controllers_survive_checkpoint_restore_across_hvac_classes() {
    for (label, build) in [
        (
            "furnace_and_ac",
            furnace_and_ac_dwelling as fn() -> Dwelling,
        ),
        ("ashp", dwelling as fn() -> Dwelling),
    ] {
        let mut continuous = build();
        let names: Vec<String> = continuous
            .equipment()
            .iter()
            .filter(|eq| eq.hvac_controller().is_some())
            .map(|eq| eq.descriptor().name.clone())
            .collect();
        assert!(
            names.len() >= 2,
            "{label}: the fixture carries multiple HVAC units, got {names:?}"
        );
        let update = HvacControllerUpdate {
            smart_thermostat: Some(true),
            line_voltage_controller: Some(true),
            remote_dr_addressable: Some(false),
            deadband_precision_c: Some(1.5),
        };
        assert_eq!(
            continuous
                .update_all_hvac_controllers(update)
                .expect("the fleet controller update applies"),
            names.len(),
            "{label}"
        );
        let mutated: Vec<_> = names
            .iter()
            .map(|name| {
                (
                    name.clone(),
                    continuous
                        .hvac_controller(name)
                        .expect("lookup succeeds")
                        .expect("the unit has a controller"),
                )
            })
            .collect();
        for _ in 0..2 {
            continuous.step().expect("a pre-save step runs");
        }
        let checkpoint = continuous.save_checkpoint().expect("the checkpoint saves");

        let mut restored = build();
        assert!(
            names.iter().any(|name| {
                restored.hvac_controller(name).expect("lookup succeeds")
                    != continuous.hvac_controller(name).expect("lookup succeeds")
            }),
            "{label}: the restore target must start with a different controller"
        );
        restored
            .load_checkpoint(checkpoint)
            .expect("the checkpoint restores");

        for (name, expected) in &mutated {
            assert_eq!(
                restored.hvac_controller(name).expect("lookup succeeds"),
                Some(*expected),
                "{label}: {name} controller restores"
            );
            let entry = restored
                .resolved_model()
                .equipment
                .iter()
                .find(|entry| entry.name == *name)
                .unwrap_or_else(|| panic!("{label}: {name} is in the resolved model"));
            assert_eq!(
                entry.hvac_controller,
                Some(*expected),
                "{label}: {name} resolved entry refreshes on restore"
            );
            let equipment = restored
                .equipment()
                .iter()
                .find(|eq| eq.descriptor().name == *name)
                .expect("the unit is on the roster");
            assert_eq!(entry.hvac_controller, equipment.hvac_controller());
        }

        for step in 0..3 {
            let expected = continuous.step().expect("continuous step runs");
            let actual = restored.step().expect("restored step runs");
            assert_step_bitwise(
                &actual,
                &expected,
                &format!("{label}: post-restore step {step}"),
            );
        }
    }
}

/// The steps whose interval end is `at`, local wall clock: the checkpoint
/// step counts steps of 900 s from the run's start.
fn steps_until(at: &str) -> u64 {
    let checkpoint = DateTime::parse_from_rfc3339(at).expect("checkpoint time");
    let secs = checkpoint.signed_duration_since(start()).num_seconds();
    debug_assert!(
        secs > 0 && secs % 900 == 0,
        "the checkpoint lands on a step end"
    );
    u64::try_from(secs / 900).expect("positive step count")
}

/// The mid-billing checkpoint instant: 2023-01-28T16:30 local, step 354.
const MID_BILLING_CHECKPOINT: &str = "2023-01-28T16:30:00-07:00";
/// The post-close checkpoint instant: 2023-02-03T12:00 local, step 912,
/// after the January billing period closed.
const AFTER_CLOSE_CHECKPOINT: &str = "2023-02-03T12:00:00-07:00";

/// The metrics as their float bits: the shortest round-trip Debug form is
/// injective on f64 bit patterns (every finite value prints its own
/// shortest form, -0.0 prints apart from 0.0), so equal renderings pin
/// equal bits.
fn metrics_digest(result: &RunResult) -> String {
    let Some(metrics) = result.metrics.as_ref() else {
        panic!("the run requested metrics");
    };
    format!("{metrics:?}")
}

/// The billing summaries as a bit-level digest: the bounds and every
/// charge's bits.
fn summaries_digest(dwelling: &Dwelling) -> String {
    let mut digest = String::new();
    for summary in dwelling.billing_summaries() {
        digest.push_str(&format!(
            "{}..{}|{:x}|{:x}|{:x}|{:x}|{:x}|{:x}|{:x}|{:x};",
            summary.period_start,
            summary.period_end,
            summary.energy_charge_usd.to_bits(),
            summary.demand_charge_usd.to_bits(),
            summary.fixed_charge_usd.to_bits(),
            summary.export_credit_usd.to_bits(),
            summary.net_bill_usd.to_bits(),
            summary.peak_demand_kw.to_bits(),
            summary.total_import_kwh.to_bits(),
            summary.total_export_kwh.to_bits(),
        ));
    }
    digest
}

/// The frames as bit-level digests: every batch's timestamp and value
/// column, row by row, on bits.
fn frames_digest(result: &RunResult) -> String {
    let mut digest = String::new();
    for report in &result.reports {
        digest.push_str(&report.name);
        digest.push('|');
        for batch in report.batches() {
            digest.push_str(&batch_digest(batch));
        }
    }
    digest
}

fn batch_digest(batch: &RecordBatch) -> String {
    let mut digest = format!("{}x{};", batch.num_rows(), batch.num_columns());
    let ts = batch
        .column(0)
        .as_any()
        .downcast_ref::<TimestampMillisecondArray>()
        .expect("timestamp column");
    for r in 0..batch.num_rows() {
        digest.push_str(&format!("{},", ts.value(r)));
    }
    digest.push(';');
    for (c, column) in batch.columns().iter().enumerate().skip(1) {
        let values = column
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap_or_else(|| panic!("column {c} is f64"));
        for r in 0..values.len() {
            digest.push_str(&format!("{:x},", values.value(r).to_bits()));
        }
        digest.push(';');
    }
    digest
}

/// The uninterrupted run, and the interrupted-and-resumed twin: the
/// interrupted run steps to `checkpoint_at`, checkpoints, and a freshly
/// built dwelling restores the checkpoint and runs to the end.
fn continuous_and_resumed(
    checkpoint_at: &str,
) -> (Arc<RunResult>, Dwelling, Arc<RunResult>, Dwelling) {
    let mut continuous = dwelling();
    let continuous_result = continuous.simulate().expect("the continuous run completes");

    let checkpoint_step = steps_until(checkpoint_at);
    let mut interrupted = dwelling();
    for _ in 0..checkpoint_step {
        interrupted.step().expect("the interrupted run steps");
    }
    let checkpoint = interrupted.save_checkpoint().expect("checkpoint saves");
    assert_eq!(
        checkpoint.format_version,
        hares_core::CHECKPOINT_VERSION,
        "checkpoint schema version"
    );
    let json_bytes = checkpoint
        .to_json_bytes()
        .expect("the original checkpoint serializes");
    assert_eq!(
        checkpoint
            .to_bytes_with_codec(CheckpointCodec::Json)
            .expect("the JSON codec serializes"),
        json_bytes,
        "the JSON codec emits the unchanged legacy JSON bytes"
    );
    let frame = checkpoint
        .to_bytes_with_codec(CheckpointCodec::Postcard)
        .expect("the binary frame encodes");
    assert_eq!(
        hares_core::DwellingCheckpoint::from_bytes_auto(&frame).expect("the binary frame decodes"),
        checkpoint,
        "the binary frame round-trips every checkpoint field"
    );
    let file = checkpoint_path("resume");
    checkpoint
        .save_with_codec(&file, CheckpointCodec::Postcard)
        .expect("checkpoint writes");

    let mut resumed = dwelling();
    let loaded = hares_core::DwellingCheckpoint::load(&file).expect("checkpoint loads");
    let original_json: serde_json::Value =
        serde_json::from_slice(&json_bytes).expect("the original checkpoint JSON parses");
    let reloaded_json: serde_json::Value = serde_json::from_slice(
        &loaded
            .to_json_bytes()
            .expect("the reloaded checkpoint serializes"),
    )
    .expect("the reloaded checkpoint JSON parses");
    assert_eq!(
        original_json, reloaded_json,
        "the checkpoint round trip preserves every JSON field and value"
    );
    resumed
        .load_checkpoint(loaded)
        .expect("the checkpoint restores");
    let resumed_result = resumed.simulate().expect("the resumed run completes");
    let _ = std::fs::remove_file(&file);
    (continuous_result, continuous, resumed_result, resumed)
}

fn checkpoint_path(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join("hares-r48-or10");
    std::fs::create_dir_all(&dir).expect("temp dir");
    // Nextest runs this binary's tests concurrently as separate processes,
    // and the coverage job's in-process cargo test runs them on shared
    // threads of one process: the pid plus a per-call sequence keeps a
    // parallel test's overwrite (or a half written file, or its remove) out
    // of another test's load.
    static CHECKPOINT_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = CHECKPOINT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    dir.join(format!("{name}-{}-{seq}.chkpt", std::process::id()))
}

/// A canonical JSON digest whose float spellings preserve every finite
/// value's bits, including the distinction between `0.0` and `-0.0`.
fn checkpoint_digest(dwelling: &Dwelling) -> String {
    let checkpoint = dwelling.save_checkpoint().expect("checkpoint saves");
    let value = serde_json::to_value(checkpoint).expect("checkpoint converts to JSON");
    serde_json::to_string(&value).expect("canonical JSON serializes")
}

/// A live panel upgrade applied mid-run survives both in-memory and
/// file-backed checkpoint restores: the restored dwelling holds the upgraded
/// service in its live field and resolved model, reads matching headroom
/// immediately, and continues the uninterrupted run bitwise.
#[test]
fn mid_run_panel_upgrade_survives_in_memory_and_file_checkpoint_restore() {
    let mut continuous = dwelling();
    for _ in 0..4 {
        continuous.step().expect("pre-upgrade step");
    }
    continuous
        .upgrade_panel(200, Some(225))
        .expect("panel upgrade applies");
    let upgraded = continuous.electrical_service();
    assert_eq!(upgraded.main_breaker_a, Some(200));
    assert_eq!(upgraded.busbar_rating_a, Some(225));
    for _ in 0..2 {
        continuous.step().expect("post-upgrade step");
    }
    let pre_save_telemetry = continuous.telemetry().expect("telemetry builds");
    let checkpoint = continuous.save_checkpoint().expect("checkpoint saves");

    let target_initial = dwelling().electrical_service();
    assert_ne!(
        target_initial, upgraded,
        "the restore target must start with a different service for the test to be non-vacuous"
    );

    let file = checkpoint_path("panel-upgrade");
    checkpoint.save(&file).expect("checkpoint writes");
    let file_loaded = hares_core::DwellingCheckpoint::load(&file).expect("checkpoint loads");
    let _ = std::fs::remove_file(&file);

    let mut restored_memory = dwelling();
    restored_memory
        .load_checkpoint(checkpoint)
        .expect("in-memory checkpoint restores");
    let mut restored_file = dwelling();
    restored_file
        .load_checkpoint(file_loaded)
        .expect("file-backed checkpoint restores");

    let mut expected_results = Vec::new();
    for _ in 0..3 {
        expected_results.push(continuous.step().expect("continuous run steps on"));
    }
    let expected_digest = checkpoint_digest(&continuous);

    for (label, mut restored) in [
        ("in-memory", restored_memory),
        ("file-backed", restored_file),
    ] {
        assert_eq!(
            restored.electrical_service(),
            upgraded,
            "{label}: the live electrical service is restored"
        );
        assert_eq!(
            restored.resolved_model().electrical_service,
            upgraded,
            "{label}: the resolved model's service is restored"
        );
        let restored_telemetry = restored.telemetry().expect("telemetry builds");
        assert_eq!(
            restored_telemetry.panel_headroom_w.to_bits(),
            pre_save_telemetry.panel_headroom_w.to_bits(),
            "{label}: headroom_w matches the saved run immediately after restore"
        );
        assert_eq!(
            restored_telemetry.panel_headroom_va.to_bits(),
            pre_save_telemetry.panel_headroom_va.to_bits(),
            "{label}: headroom_va matches the saved run immediately after restore"
        );
        for (step, expected_result) in expected_results.iter().enumerate() {
            let restored_result = restored.step().expect("restored run steps on");
            assert_step_bitwise(
                &restored_result,
                expected_result,
                &format!("{label}: post-restore step {step}"),
            );
        }
        assert_eq!(
            checkpoint_digest(&restored),
            expected_digest,
            "{label}: the restored run's final state is bitwise the continuous run's"
        );
    }
}

/// The cz4a dwelling's heat pump water heater round-trips its own v7 state
/// blob inside the current dwelling checkpoint: the saved blob carries the pinned
/// v7 version token, and a restored twin's next step is bitwise the
/// uninterrupted run's, tank temperature and element power included.
#[test]
fn heat_pump_water_heater_checkpoint_round_trips_at_v7() {
    use hares_types::telemetry_keys as tk;

    let checkpoint_step = steps_until(MID_BILLING_CHECKPOINT);
    let mut interrupted = dwelling();
    for _ in 0..checkpoint_step {
        interrupted.step().expect("the interrupted run steps");
    }
    let checkpoint = interrupted.save_checkpoint().expect("checkpoint saves");

    let hpwh = checkpoint
        .equipment_states
        .iter()
        .find(|state| state.name == "Heat Pump Water Heater")
        .expect("the checkpoint carries the heat pump water heater state");
    assert!(
        hpwh.blob.len() >= 4,
        "the versioned state blob carries its four-byte version token"
    );
    let version = u32::from_le_bytes(
        hpwh.blob[..4]
            .try_into()
            .expect("the version token is four bytes"),
    );
    assert_eq!(
        version, 7,
        "the heat pump water heater checkpoint version is pinned at 7"
    );

    let mut resumed = dwelling();
    resumed
        .load_checkpoint(checkpoint)
        .expect("the checkpoint restores");
    let continuous = interrupted.step().expect("the interrupted run steps on");
    let restored = resumed.step().expect("the restored run steps");
    assert_eq!(
        continuous.net_electric_power_w.to_bits(),
        restored.net_electric_power_w.to_bits(),
        "the restored twin's next step draws the uninterrupted run's power"
    );
    let tank_temp = |dwelling: &Dwelling| {
        dwelling
            .equipment()
            .iter()
            .find(|e| e.descriptor().equipment_type.as_ref() == "Heat Pump Water Heater")
            .expect("the dwelling has a heat pump water heater")
            .telemetry()
            .get(tk::TANK_AVG_TEMP_C)
            .expect("the unit reports its tank temperature")
    };
    assert_eq!(
        tank_temp(&interrupted).to_bits(),
        tank_temp(&resumed).to_bits(),
        "the restored twin's tank temperature is the uninterrupted run's"
    );
}

/// A run checkpointed mid-billing-period and resumed equals the
/// uninterrupted run bitwise in every output surface: the metrics, the
/// billing summaries, the health totals, the warning record and the
/// report frames.
#[test]
fn restore_mid_billing_period_then_finish_matches_uninterrupted_run() {
    let (continuous_result, continuous, resumed_result, resumed) =
        continuous_and_resumed(MID_BILLING_CHECKPOINT);

    // The fixture carries geometric overhangs, so the bitwise resume below
    // covers the shaded solar path rather than an unshaded twin.
    assert!(
        continuous
            .resolved_model()
            .windows
            .iter()
            .any(|window| window.overhang.is_some()),
        "the resumed fixture must shade at least one window, or the resume is vacuous"
    );

    assert_eq!(
        metrics_digest(&continuous_result),
        metrics_digest(&resumed_result),
        "the resumed run's metrics are bitwise the uninterrupted run's"
    );
    // The three setpoint-derived fields must be non-vacuous here: the
    // fixture carries an HVAC roster, so the digest above actually covers
    // the comfort, unmet-hour, and partial-setpoint accumulators rather
    // than two `None`s.
    let continuous_metrics = continuous_result
        .metrics
        .as_ref()
        .expect("the run requested metrics");
    let resumed_metrics = resumed_result
        .metrics
        .as_ref()
        .expect("the run requested metrics");
    for (name, value) in [
        ("comfort_hours", continuous_metrics.comfort_hours),
        ("unmet_load_hours", continuous_metrics.unmet_load_hours),
        (
            "rows_with_partial_setpoint_data_fraction",
            continuous_metrics.rows_with_partial_setpoint_data_fraction,
        ),
    ] {
        assert!(value.is_some(), "the fixture must exercise {name}");
    }
    // The seasonal efficiency digest must be non-vacuous too: the fixture's
    // January heat-pump season clears the default guards, so the digest
    // above covers the active-step counters, the runtime fractions, and the
    // guarded COP rather than two `None`s.
    for (name, value) in [
        (
            "hvac_heating_cop",
            continuous_metrics.efficiency.hvac_heating_cop,
        ),
        (
            "hvac_heating_runtime_fraction",
            continuous_metrics.efficiency.hvac_heating_runtime_fraction,
        ),
        (
            "hvac_cooling_runtime_fraction",
            continuous_metrics.efficiency.hvac_cooling_runtime_fraction,
        ),
    ] {
        assert!(value.is_some(), "the fixture must exercise {name}");
    }
    assert_eq!(
        continuous_metrics.comfort_hours, resumed_metrics.comfort_hours,
        "the resumed run's comfort hours are the uninterrupted run's"
    );
    assert_eq!(
        continuous_metrics.unmet_load_hours, resumed_metrics.unmet_load_hours,
        "the resumed run's unmet hours are the uninterrupted run's"
    );
    assert_eq!(
        continuous_metrics.rows_with_partial_setpoint_data_fraction,
        resumed_metrics.rows_with_partial_setpoint_data_fraction,
        "the resumed run's partial-setpoint fraction is the uninterrupted run's"
    );
    assert_eq!(
        summaries_digest(&continuous),
        summaries_digest(&resumed),
        "the resumed run's billing summaries are bitwise the uninterrupted run's"
    );
    assert_eq!(
        continuous_result.health, resumed_result.health,
        "the resumed run's health totals equal the uninterrupted run's"
    );
    assert_eq!(
        continuous_result.warnings, resumed_result.warnings,
        "the resumed run's warning record equals the uninterrupted run's"
    );
    assert_eq!(
        continuous_result.warnings_dropped, resumed_result.warnings_dropped,
        "the resumed run's dropped-warning count equals the uninterrupted run's"
    );
    assert_eq!(
        frames_digest(&continuous_result),
        frames_digest(&resumed_result),
        "the resumed run's frames are bitwise the uninterrupted run's"
    );
}

/// The same run checkpointed after the January period closed: the restored
/// run keeps the closed summary and finishes to the uninterrupted run's
/// billing summaries, the January one included.
#[test]
fn restore_after_a_closed_billing_period_keeps_its_summary() {
    let (_continuous_result, continuous, _resumed_result, resumed) =
        continuous_and_resumed(AFTER_CLOSE_CHECKPOINT);

    let continuous_summaries = summaries_digest(&continuous);
    let resumed_summaries = summaries_digest(&resumed);
    assert!(
        continuous_summaries.contains("2023-01-"),
        "the uninterrupted run holds the closed period's summary: {continuous_summaries}"
    );
    assert_eq!(
        continuous_summaries, resumed_summaries,
        "the resumed run's billing summaries, the closed January one included, \
         are bitwise the uninterrupted run's"
    );
}

/// The restored evaluator's price at the first post-restore step is the
/// uninterrupted run's price at that step: the price-index position
/// restored, not restarted.
#[test]
fn restore_resumes_tariff_price_index() {
    let price_of = |dwelling: &Dwelling| {
        dwelling
            .tariff_evaluator()
            .expect("a tariff is attached")
            .current_price()
    };
    let checkpoint_step = steps_until(MID_BILLING_CHECKPOINT);
    let mut continuous = dwelling();
    for _ in 0..checkpoint_step {
        continuous.step().expect("step");
    }
    let price_before = price_of(&continuous);

    let mut interrupted = dwelling();
    for _ in 0..checkpoint_step {
        interrupted.step().expect("step");
    }
    let checkpoint = interrupted.save_checkpoint().expect("checkpoint saves");
    let mut resumed = dwelling();
    resumed.load_checkpoint(checkpoint).expect("restore");
    assert_eq!(
        price_before.to_bits(),
        price_of(&resumed).to_bits(),
        "the first post-restore step's price is the uninterrupted run's"
    );

    // And the two run on: the next step's price still agrees.
    continuous.step().expect("step");
    resumed.step().expect("step");
    assert_eq!(
        price_of(&continuous).to_bits(),
        price_of(&resumed).to_bits(),
        "the second post-restore step's price is the uninterrupted run's"
    );
}

/// A run checkpointed mid-hour and resumed reduces to the uninterrupted
/// run's hourly rows: the checkpoint's open hour's partial steps are
/// carried, so the hour row at the checkpoint's period start
/// (2023-01-28T16:00) and every later one match on bits, step counts
/// included.
#[test]
fn restore_mid_hour_matches_uninterrupted_hourly_report() {
    use hares_output::reduce::{PeriodCalendar, PeriodReducer, TimeRule};
    use hares_types::Aggregation;

    let (continuous_result, _continuous, resumed_result, _resumed) =
        continuous_and_resumed(MID_BILLING_CHECKPOINT);

    let reduce_hourly = |result: &RunResult| {
        let report = &result.reports[0];
        let rules: Vec<TimeRule> = (0..report.batches()[0].num_columns() - 1)
            .map(|_| TimeRule {
                aggregation: Aggregation::Mean,
                enum_codes: None,
            })
            .collect();
        let mut reducer = PeriodReducer::new(Frequency::Hourly, PeriodCalendar::default(), rules)
            .expect("reducer");
        let mut rows: Vec<(i64, u32, Vec<u64>, Vec<u32>)> = Vec::new();
        for batch in report.batches() {
            let ts = batch
                .column(0)
                .as_any()
                .downcast_ref::<TimestampMillisecondArray>()
                .expect("timestamp column");
            let values: Vec<&Float64Array> = batch
                .columns()
                .iter()
                .skip(1)
                .map(|c| c.as_any().downcast_ref::<Float64Array>().expect("f64"))
                .collect();
            for r in 0..batch.num_rows() {
                let row: Vec<f64> = values.iter().map(|c| c.value(r)).collect();
                let valid: Vec<bool> = values.iter().map(|c| c.is_valid(r)).collect();
                reducer
                    .push_row(ts.value(r), &row, &valid, &mut |period| {
                        rows.push((
                            period.start_local_ms,
                            period.step_count,
                            period.values.iter().map(|v| v.to_bits()).collect(),
                            period.valid_steps.to_vec(),
                        ));
                    })
                    .expect("the batch reduces");
            }
        }
        reducer.finish(&mut |period| {
            rows.push((
                period.start_local_ms,
                period.step_count,
                period.values.iter().map(|v| v.to_bits()).collect(),
                period.valid_steps.to_vec(),
            ));
        });
        rows
    };

    let continuous_rows = reduce_hourly(&continuous_result);
    let resumed_rows = reduce_hourly(&resumed_result);
    assert_eq!(
        continuous_rows.len(),
        resumed_rows.len(),
        "the resumed run reduces to the uninterrupted run's hourly row count"
    );
    let checkpoint_hour = local_ms_of("2023-01-28T16:00:00-07:00");
    let mut mid_hour_checked = false;
    for (continuous_row, resumed_row) in continuous_rows.iter().zip(&resumed_rows) {
        assert_eq!(continuous_row, resumed_row, "an hourly row differs on bits");
        if continuous_row.0 == checkpoint_hour {
            mid_hour_checked = true;
            assert_eq!(
                continuous_row.1, 4,
                "the mid-hour period holds all four 900 s steps of the hour"
            );
        }
    }
    assert!(
        mid_hour_checked,
        "the checkpoint's own hour is among the compared rows"
    );
    // The rows at and after the checkpoint's hour exist on both runs; the
    // resumed run's reduction covers them bitwise.
    let after = |rows: &[(i64, u32, Vec<u64>, Vec<u32>)]| {
        rows.iter()
            .filter(|(start, _, _, _)| *start >= checkpoint_hour)
            .count()
    };
    assert_eq!(after(&continuous_rows), after(&resumed_rows));
    // The run is 12 days of 900 s steps: 288 hourly periods, 200 of them
    // from the checkpoint's hour to the horizon's end.
    assert_eq!(after(&continuous_rows), 200);
}

fn local_ms_of(at: &str) -> i64 {
    let t = DateTime::parse_from_rfc3339(at).expect("time");
    t.timestamp_millis() + i64::from(t.offset().local_minus_utc()) * 1000
}

/// A dwelling whose live roster was changed through the spec-backed pipeline
/// (a mid-run replacement and addition) checkpoints and restores bitwise onto
/// the same final roster, while a divergent spec-mutated roster fails closed.
#[test]
fn spec_backed_live_mutations_checkpoint_round_trip_and_refuse_divergent_roster() {
    let build = || {
        let mut dwelling = furnace_and_ac_dwelling();
        dwelling.step().expect("pre-mutation step");
        let target = dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == "Gas Furnace")
            .expect("fixture carries a gas furnace")
            .descriptor()
            .name
            .clone();
        dwelling
            .replace_equipment_spec(&target, common::live_matrix_spec("Gas Furnace", &target))
            .expect("spec-backed furnace replacement succeeds mid-run");
        dwelling
            .add_equipment_spec(common::live_matrix_spec(
                "Electric Baseboard",
                "Added Baseboard",
            ))
            .expect("spec-backed baseboard addition succeeds mid-run");
        dwelling.step().expect("post-mutation step");
        dwelling
    };

    let mut continuous = build();
    let checkpoint = continuous.save_checkpoint().expect("checkpoint saves");
    let mut restored = build();
    restored
        .load_checkpoint(checkpoint.clone())
        .expect("the checkpoint restores onto the matching spec-mutated roster");
    assert_eq!(
        restored
            .save_checkpoint()
            .expect("restored checkpoint saves"),
        checkpoint,
        "the spec-mutated roster checkpoint round-trips bitwise"
    );
    for step in 0..2 {
        let expected = continuous.step().expect("continuous post-restore step");
        let actual = restored.step().expect("restored post-restore step");
        assert_step_bitwise(
            &actual,
            &expected,
            &format!("spec-mutated roster post-restore step {step}"),
        );
    }

    let mut divergent = build();
    divergent
        .add_equipment_spec(common::live_matrix_spec(
            "Electric Baseboard",
            "Divergent Unit",
        ))
        .expect("the divergent spec add succeeds");
    let err = divergent
        .load_checkpoint(checkpoint)
        .expect_err("a divergent spec-mutated roster must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("equipment id mismatch") || message.contains("equipment count"),
        "the divergence refusal names the roster mismatch: {message}"
    );
}

/// A ducted base-home dwelling for combined HVAC continuity, live sealing,
/// and checkpoint verification.
fn ducted_hvac_dwelling() -> Dwelling {
    let root = project_root();
    let home = root.join("tests/fixtures/hpxml/ochre_samples");
    let mut config = sim_config();
    config.start_time = FixedOffset::east_opt(-7 * 3600)
        .expect("offset")
        .with_ymd_and_hms(2023, 1, 15, 10, 0, 0)
        .single()
        .expect("start");
    config.duration = Duration::hours(6);
    config.reports = Vec::new();
    let mut dwelling = Dwelling::from_config(DwellingConfig {
        hpxml: InputSource::Path(home.join("base.xml")),
        schedule: Some(InputSource::Path(
            root.join("data/examples/BEopt_example_schedule.csv"),
        )),
        weather: WeatherInput::Path(
            root.join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(root.join("python/hares/defaults")),
        settings: DwellingSettings::new(config, None, 1, None),
        zone_manifest: None,
    })
    .expect("the ducted base dwelling builds");
    dwelling
        .remove_equipment_by_end_use(&[EndUse::HVAC_COOLING])
        .expect("the fixture air conditioner leaves the roster");
    dwelling
}

/// A replacement electric furnace whose dynamic duct geometry is complete
/// except for the leakage fractions, so it starts on the static split and a
/// live sealing update activates the coupled model and its humidity ports.
fn latent_dynamic_furnace(
    dwelling: &Dwelling,
    name: &str,
    duct_zone: ZoneId,
) -> Box<dyn Equipment> {
    latent_dynamic_furnace_fixture::latent_dynamic_electric_furnace(
        name,
        ZoneId(1),
        duct_zone,
        50_000.0,
        19.0,
        dwelling.latest_env(),
    )
}

/// A base dwelling whose gas furnace was replaced mid-run under Preserve
/// after a runtime thermostat override, exposing the swapped unit and its
/// unconditioned duct zone.
fn swapped_furnace_dwelling() -> (Dwelling, String, ZoneId) {
    let mut dwelling = ducted_hvac_dwelling();
    let target = dwelling
        .equipment()
        .iter()
        .find(|eq| {
            eq.descriptor().end_use == EndUse::HVAC_HEATING
                && eq.descriptor().equipment_type.as_ref() == "Gas Furnace"
        })
        .expect("the fixture carries a gas furnace")
        .descriptor()
        .name
        .clone();
    let duct_zone = dwelling
        .latest_env()
        .zones
        .iter()
        .map(|zone| zone.id)
        .find(|zone| *zone != ZoneId(1))
        .expect("the fixture models an unconditioned duct zone");
    dwelling
        .apply_control_validated(
            &target,
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(21.5),
                cooling_setpoint_c: Some(25.0),
                deadband_c: Some(0.5),
            },
            None,
        )
        .expect("the thermostat override is valid");
    dwelling
        .step()
        .expect("the donor furnace steps before the swap");
    let donor_setpoints = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == target)
        .expect("the donor furnace is live")
        .thermostat_setpoint_state()
        .expect("the donor publishes its thermostat state");
    let replacement = latent_dynamic_furnace(&dwelling, &target, duct_zone);
    dwelling
        .replace_equipment_with_options(&target, replacement, StateTransferPolicy::Preserve)
        .expect("the HVAC Preserve swap succeeds");

    let replaced = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == target)
        .expect("the replacement furnace is live");
    assert_eq!(
        replaced.descriptor().equipment_type.as_ref(),
        "Electric Furnace"
    );
    assert_eq!(
        replaced.thermostat_setpoint_state(),
        Some(donor_setpoints),
        "the Preserve swap carries the donor's thermostat setpoints"
    );
    let setpoint = replaced
        .telemetry()
        .get(tk::RUNTIME_HEATING_SETPOINT_C)
        .expect("the replacement publishes its runtime heating setpoint");
    assert_eq!(setpoint.to_bits(), 21.5_f64.to_bits());
    (dwelling, target, duct_zone)
}

/// A state-preserving mid-run furnace swap followed by live duct sealing
/// activates the coupled duct model with the updated insulation conductance,
/// keeps the humidity port layout monotonic, and checkpoints and resumes
/// bit-identically into a fresh dwelling carrying only the swapped roster.
#[test]
fn preserved_furnace_swap_then_live_duct_sealing_checkpoints_and_resumes_bitwise() {
    let (mut continuous, target, duct_zone) = swapped_furnace_dwelling();
    let initial = continuous
        .duct_distribution(&target)
        .expect("duct read-back succeeds")
        .expect("the replacement furnace exposes a duct distribution");
    assert_eq!(
        initial.mode,
        DuctDistributionMode::Static,
        "the latent dynamic geometry starts on the static fallback until leakage is supplied"
    );
    let humidity_before: Vec<ZoneId> = continuous.ports.humidity.iter().map(|h| h.zone).collect();

    let activated_dse = continuous
        .update_duct_sealing(
            &target,
            DuctSealingUpdate {
                supply_leakage_frac: Some(0.05),
                return_leakage_frac: Some(0.03),
                ..DuctSealingUpdate::default()
            },
        )
        .expect("supplying the leakage fractions activates the dynamic duct model");
    assert_eq!(activated_dse, 1.0);
    let humidity_after: Vec<ZoneId> = continuous.ports.humidity.iter().map(|h| h.zone).collect();
    assert_eq!(
        &humidity_after[..humidity_before.len()],
        humidity_before.as_slice(),
        "activating the dynamic model keeps existing humidity slots in order"
    );
    assert!(
        humidity_after.contains(&duct_zone),
        "the live dynamic model declares a humidity slot for the duct zone"
    );
    let sealed_dse = continuous
        .update_duct_sealing(
            &target,
            DuctSealingUpdate {
                supply_r_m2_k_w: Some(4.0),
                return_r_m2_k_w: Some(2.0),
                ..DuctSealingUpdate::default()
            },
        )
        .expect("the insulation update recomputes dynamic duct conductance");
    assert_eq!(sealed_dse, 1.0);
    let sealed = continuous
        .duct_distribution(&target)
        .expect("duct read-back succeeds")
        .expect("the replacement furnace exposes a duct distribution");
    assert_eq!(sealed.mode, DuctDistributionMode::Dynamic);
    assert_eq!(sealed.supply_leakage_frac, 0.05);
    assert_eq!(sealed.return_leakage_frac, 0.03);
    assert!((sealed.supply_ua_w_k - 5.0).abs() < 1e-12);
    assert!((sealed.return_ua_w_k - 5.0).abs() < 1e-12);

    continuous
        .step()
        .expect("the sealed furnace takes a post-seal step");
    let checkpoint = continuous.save_checkpoint().expect("checkpoint saves");

    let (mut restored, restored_target, restored_duct_zone) = swapped_furnace_dwelling();
    assert_eq!(restored_target, target);
    assert_eq!(restored_duct_zone, duct_zone);
    restored
        .load_checkpoint(checkpoint.clone())
        .expect("the checkpoint restores onto the matching swapped roster");
    assert!(
        restored.ports.humidity.iter().any(|h| h.zone == duct_zone),
        "restore keeps the dynamic duct humidity port"
    );
    assert_eq!(
        restored
            .duct_distribution(&target)
            .expect("duct read-back succeeds"),
        Some(sealed),
        "restore reproduces the sealed duct distribution verbatim"
    );
    assert_eq!(
        restored
            .save_checkpoint()
            .expect("restored checkpoint saves"),
        checkpoint,
        "the swapped and sealed checkpoint round-trips bitwise"
    );

    for step in 0..3 {
        let expected = continuous.step().expect("continuous post-restore step");
        let actual = restored.step().expect("restored post-restore step");
        assert_step_bitwise(
            &actual,
            &expected,
            &format!("swapped and sealed HVAC post-restore step {step}"),
        );
    }
    assert_eq!(
        restored
            .save_checkpoint()
            .expect("final restored checkpoint"),
        continuous
            .save_checkpoint()
            .expect("final continuous checkpoint"),
        "the resumed run keeps every checkpoint field bit-identical to the continuous run"
    );
}

// -- Full-year Kiva foundation checkpoint continuity -------------------

/// Hourly full-year simulation config for the Kiva checkpoint continuity
/// proofs: 8,760 steps, no reports or metrics so the run isolates the
/// physics state.
fn full_year_kiva_sim_config() -> SimulationConfig {
    let config = SimulationConfig {
        metrics_min_hvac_runtime_fraction: hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
        metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        daylight_saving: hares_input::DaylightSavingMode::default(),
        grid: Default::default(),
        max_memory_rows: None,
        scenario_seed: None,
        schedule_diversity: Default::default(),
        start_time: chrono::DateTime::parse_from_rfc3339("2023-01-01T00:00:00-07:00")
            .expect("start timestamp"),
        duration: Duration::days(365),
        time_res: Duration::hours(1),
        reports: Vec::new(),
        diagnostics: false,
        metrics: false,
        output_chunk_size: 10_000,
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
        physics_profile: hares_input::PhysicsProfile::default(),
    };
    config.validate().expect("the full-year config validates");
    config
}

fn kiva_full_year_dwelling(kind: &str) -> Dwelling {
    let root = project_root();
    let defaults = DefaultsSource::directory(root.join("python/hares/defaults"));
    let (hpxml, schedule, weather) = match kind {
        "slab" => {
            let home = root.join("tests/fixtures/parity/cz4a_ashp_hpwh");
            (
                home.join("building.xml"),
                Some(home.join("schedule.csv")),
                root.join("data/examples/USA_CO_Denver.epw"),
            )
        }
        "conditioned_basement" => (
            root.join("tests/fixtures/hpxml/ochre_samples/base.xml"),
            Some(root.join("data/examples/BEopt_example_schedule.csv")),
            root.join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        other => panic!("unknown full-year Kiva fixture {other}"),
    };
    let dwelling = Dwelling::from_config(DwellingConfig {
        hpxml: InputSource::Path(hpxml),
        schedule: schedule.map(InputSource::Path),
        weather: WeatherInput::Path(weather),
        defaults,
        settings: DwellingSettings::new(full_year_kiva_sim_config(), None, 1, None),
        zone_manifest: None,
    })
    .expect("the full-year Kiva dwelling builds");
    let domains = &dwelling.thermal_solver().config().ground_domains;
    assert_eq!(domains.len(), 1, "{kind}: one connected foundation group");
    if kind == "slab" {
        assert_eq!(domains[0].domain.below_grade_depth_m, 0.0);
    } else {
        assert!(domains[0].domain.below_grade_depth_m > 0.0);
    }
    assert!(dwelling.thermal_solver().ground_domain(0).is_some());
    dwelling
}

/// A full-year hourly run resumed from a mid-year Kiva checkpoint matches
/// the uninterrupted run bitwise on every tail step and the final complete
/// state, for both a slab-on-grade and a conditioned-basement dwelling.
#[test]
fn full_year_kiva_foundation_checkpoint_resume_is_bitwise_continuous() {
    for kind in ["slab", "conditioned_basement"] {
        let mut continuous = kiva_full_year_dwelling(kind);
        let checkpoint_step = 4380_usize;
        for step in 0..checkpoint_step {
            continuous
                .step()
                .unwrap_or_else(|err| panic!("{kind}: pre-checkpoint step {step} failed: {err}"));
        }
        let checkpoint = continuous
            .save_checkpoint()
            .unwrap_or_else(|err| panic!("{kind}: checkpoint save failed: {err}"));
        assert_eq!(checkpoint.format_version, 45, "{kind}: checkpoint version");
        assert_eq!(
            checkpoint.thermal.schema_version, 11,
            "{kind}: snapshot schema"
        );
        assert_eq!(
            checkpoint.thermal.ground_domains.len(),
            1,
            "{kind}: the checkpoint carries the Kiva ground domain"
        );
        assert!(
            !checkpoint.thermal.ground_domains[0]
                .state
                .cell_temperatures_c
                .is_empty(),
            "{kind}: the checkpoint carries the soil cell temperatures"
        );
        if kind == "conditioned_basement" {
            assert_eq!(
                checkpoint.thermal.ground_domains[0].faces.len(),
                2,
                "the basement domain persists both floor and wall faces"
            );
        }

        let json = checkpoint
            .to_json_bytes()
            .unwrap_or_else(|err| panic!("{kind}: checkpoint JSON encode failed: {err}"));
        let decoded = hares_core::DwellingCheckpoint::deserialize_gated(&json)
            .unwrap_or_else(|err| panic!("{kind}: checkpoint JSON decode failed: {err}"));
        let frame = checkpoint
            .to_bytes_with_codec(CheckpointCodec::Postcard)
            .unwrap_or_else(|err| panic!("{kind}: checkpoint binary encode failed: {err}"));
        let binary_decoded = hares_core::DwellingCheckpoint::from_bytes_auto(&frame)
            .unwrap_or_else(|err| panic!("{kind}: checkpoint binary decode failed: {err}"));
        assert_eq!(
            binary_decoded, checkpoint,
            "{kind}: the binary frame round-trips the full Kiva checkpoint"
        );
        assert_eq!(
            decoded.thermal.ground_domains.len(),
            checkpoint.thermal.ground_domains.len(),
            "{kind}: ground domain count across the checkpoint JSON round trip"
        );
        for (expected, actual) in checkpoint
            .thermal
            .ground_domains
            .iter()
            .zip(&decoded.thermal.ground_domains)
        {
            assert_eq!(
                actual
                    .state
                    .cell_temperatures_c
                    .iter()
                    .map(|value| value.to_bits())
                    .collect::<Vec<_>>(),
                expected
                    .state
                    .cell_temperatures_c
                    .iter()
                    .map(|value| value.to_bits())
                    .collect::<Vec<_>>(),
                "{kind}: compact ground-domain cell temperatures must round-trip bitwise"
            );
            assert_eq!(
                actual
                    .state
                    .pending_interface_temperatures_c
                    .iter()
                    .map(|value| value.to_bits())
                    .collect::<Vec<_>>(),
                expected
                    .state
                    .pending_interface_temperatures_c
                    .iter()
                    .map(|value| value.to_bits())
                    .collect::<Vec<_>>(),
                "{kind}: compact ground-domain pending interface temperatures must round-trip bitwise"
            );
        }

        let mut resumed = kiva_full_year_dwelling(kind);
        resumed
            .load_checkpoint(binary_decoded)
            .unwrap_or_else(|err| panic!("{kind}: checkpoint restore failed: {err}"));

        for step in checkpoint_step..(365 * 24) {
            let expected = continuous
                .step()
                .unwrap_or_else(|err| panic!("{kind}: continuous step {step} failed: {err}"));
            let actual = resumed
                .step()
                .unwrap_or_else(|err| panic!("{kind}: resumed step {step} failed: {err}"));
            assert_step_bitwise(
                &actual,
                &expected,
                &format!("{kind}: post-resume step {step}"),
            );
        }
        assert_eq!(
            checkpoint_digest(&resumed),
            checkpoint_digest(&continuous),
            "{kind}: the resumed full-year final state is bitwise the continuous run's"
        );
    }
}

/// A v42 checkpoint carrying a v10 Kiva snapshot payload is rejected by the
/// version gate naming both versions, before any state mutation, both when
/// restored into a live dwelling and when decoded from JSON.
#[test]
fn kiva_full_year_rejects_a_v42_checkpoint_at_the_version_gate() {
    let mut dwelling = kiva_full_year_dwelling("conditioned_basement");
    for _ in 0..4 {
        dwelling.step().expect("pre-save step");
    }
    let mut stale = dwelling.save_checkpoint().expect("checkpoint saves");
    stale.format_version = 42;
    let before = checkpoint_digest(&dwelling);
    let err = dwelling
        .load_checkpoint(stale.clone())
        .expect_err("a v42 checkpoint must be rejected");
    let message = err.to_string();
    assert!(
        message.contains("version mismatch")
            && message.contains("file=42")
            && message.contains("expected=45"),
        "the refusal names both versions: {message}"
    );
    assert_eq!(
        checkpoint_digest(&dwelling),
        before,
        "the rejected restore leaves the live dwelling unchanged"
    );

    let mut body: serde_json::Value =
        serde_json::to_value(&stale).expect("the stale checkpoint serializes");
    body["format_version"] = serde_json::json!(42);
    let json_bytes = serde_json::to_vec(&body).expect("stale JSON serializes");
    let err = hares_core::DwellingCheckpoint::deserialize_gated(&json_bytes)
        .expect_err("the gated JSON decode rejects v42");
    let message = err.to_string();
    assert!(
        message.contains("version mismatch")
            && message.contains("file=42")
            && message.contains("expected=45"),
        "the JSON gate names both versions: {message}"
    );
}

/// A checkpoint taken after the public warm-up entry preserves its converged
/// health through the positional binary codec, including the empty
/// failing-zone list omitted from human-readable JSON.
#[test]
fn warmed_checkpoint_postcard_round_trip_preserves_warmup_health() {
    let mut dwelling = dwelling();
    dwelling
        .run_warmup_converged(&hares_input::WarmupConfig::default())
        .expect("the public warm-up entry converges");
    {
        let hares_core::WarmupOutcome::Ran {
            converged,
            residuals: Some(residuals),
            ..
        } = &dwelling.health().warmup
        else {
            panic!("expected converged warm-up residuals");
        };
        assert!(converged);
        assert!(residuals.failing_zones.is_empty());
    }

    let checkpoint = dwelling.save_checkpoint().expect("checkpoint saves");
    let bytes = checkpoint
        .to_postcard_payload()
        .expect("warmed checkpoint encodes");
    let decoded = hares_core::DwellingCheckpoint::from_postcard_payload(&bytes)
        .expect("warmed checkpoint decodes");

    assert_eq!(decoded, checkpoint);
}

/// A multi-zone open-doorway synthetic TOML with metrics and a memory report.
fn write_multi_zone_doorway_toml(dir: &std::path::Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(
        &path,
        r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
display_name = "Living"
floor_area_m2 = 24.0
volume_m3 = 64.8
heating_setpoint_c = 20.0
cooling_setpoint_c = 23.0

[[zones]]
key = "study"
kind = "indoor"
conditioning = "conditioned"
display_name = "Study"
floor_area_m2 = 16.0
volume_m3 = 43.2
heating_setpoint_c = 20.0
cooling_setpoint_c = 24.0

[[zones]]
key = "sunroom"
kind = "indoor"
conditioning = "unconditioned"
display_name = "Sunroom"
floor_area_m2 = 8.0
volume_m3 = 21.6

[[partitions]]
id = "living-sunroom-partition"
zone_a = "living"
zone_b = "sunroom"
area_m2 = 6.0
r_value_m2_k_w = 0.65

[[doorways]]
connection_id = "living-sunroom-door"
zone_a = "living"
zone_b = "sunroom"
width_m = 0.9
height_m = 2.1
open_fraction = 1.0

[[hvac_bindings]]
equipment = "Ideal HVAC"
zone_key = "living"

[[occupancy]]
zone_key = "living"
share = 0.5

[[occupancy]]
zone_key = "study"
share = 0.25

[[occupancy]]
zone_key = "sunroom"
share = 0.25

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 14400
output_chunk_size = 64
master_seed = 13
metrics = true
warmup = "disabled"

[[simulation.reports]]
name = "frame"
selection = { verbosity = 6 }
destination = "memory"

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "IdealHVAC"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0
deadband_c = 0.0

[setpoints]
heating_c = 20.0
cooling_c = 24.0

[weather]
outdoor_temp_c = 18.0
dew_point_c = 6.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.5

[schedule]
occupancy = 0.0
"#,
    )
    .expect("write multi-zone checkpoint TOML");
    path
}

#[test]
fn multi_zone_doorway_checkpoint_resume_is_bitwise_continuous() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = write_multi_zone_doorway_toml(dir.path(), "multi_zone.toml");
    let mut continuous = Dwelling::from_toml_config(&path).expect("continuous builds");
    for step in 0..2 {
        continuous
            .step()
            .unwrap_or_else(|err| panic!("continuous pre-checkpoint step {step}: {err}"));
    }
    let checkpoint = continuous.save_checkpoint().expect("checkpoint saves");
    assert_eq!(checkpoint.format_version, hares_core::CHECKPOINT_VERSION);
    assert_eq!(
        checkpoint.thermal.schema_version,
        hares_envelope::THERMAL_SNAPSHOT_SCHEMA_VERSION
    );
    assert_eq!(
        checkpoint.thermal.last_mixing.len(),
        1,
        "the saved snapshot carries the doorway mixing record"
    );
    assert!(checkpoint.thermal.last_mixing[0].h_mix_w_k >= 0.0);
    assert!(
        checkpoint.metrics.is_some(),
        "the metrics snapshot rides the checkpoint"
    );
    assert!(
        checkpoint
            .metrics
            .as_ref()
            .is_some_and(|metrics| !metrics.plan.zone_inputs.is_empty()
                && !metrics.accumulators.zone_accumulators.is_empty()),
        "the saved metrics snapshot carries per-zone plan and accumulators"
    );

    let json_decoded = hares_core::DwellingCheckpoint::deserialize_gated(
        &checkpoint
            .to_json_bytes()
            .expect("the saved checkpoint encodes as JSON"),
    )
    .expect("the JSON checkpoint decodes");
    let postcard_decoded = hares_core::DwellingCheckpoint::from_postcard_payload(
        &checkpoint
            .to_postcard_payload()
            .expect("the saved checkpoint encodes as postcard"),
    )
    .expect("the postcard checkpoint decodes");
    let binary_decoded = hares_core::DwellingCheckpoint::from_bytes_auto(
        &checkpoint
            .to_bytes_with_codec(CheckpointCodec::Postcard)
            .expect("the saved checkpoint encodes as a binary frame"),
    )
    .expect("the binary frame decodes");
    assert_eq!(
        json_decoded, checkpoint,
        "the JSON round-trip preserves every checkpoint section"
    );
    assert_eq!(
        postcard_decoded, checkpoint,
        "the postcard round-trip preserves every checkpoint section"
    );
    assert_eq!(
        binary_decoded, checkpoint,
        "the binary frame round-trip preserves every checkpoint section"
    );

    let mut restored_json =
        Dwelling::from_toml_config(&path).expect("the JSON-restored target builds");
    restored_json
        .load_checkpoint(json_decoded)
        .expect("the JSON checkpoint restores");
    let mut restored_postcard =
        Dwelling::from_toml_config(&path).expect("the postcard-restored target builds");
    restored_postcard
        .load_checkpoint(postcard_decoded)
        .expect("the postcard checkpoint restores");
    let mut restored_binary =
        Dwelling::from_toml_config(&path).expect("the binary-restored target builds");
    restored_binary
        .load_checkpoint(binary_decoded)
        .expect("the binary checkpoint restores");

    for step in 2..4 {
        let expected = continuous
            .step()
            .unwrap_or_else(|err| panic!("continuous step {step}: {err}"));
        let continuous_exchange = continuous
            .latest_env()
            .domains
            .thermal
            .get()
            .and_then(|update| update.interzone_exchanges.first())
            .expect("continuous publishes doorway exchange");
        for (label, restored) in [
            ("json", &mut restored_json),
            ("postcard", &mut restored_postcard),
            ("binary", &mut restored_binary),
        ] {
            let actual = restored
                .step()
                .unwrap_or_else(|err| panic!("{label} restored step {step}: {err}"));
            assert_step_bitwise(
                &actual,
                &expected,
                &format!("{label} post-restore step {step}"),
            );
            let restored_exchange = restored
                .latest_env()
                .domains
                .thermal
                .get()
                .and_then(|update| update.interzone_exchanges.first())
                .expect("restored publishes doorway exchange");
            assert_eq!(
                restored_exchange.volume_flow_m3_s.to_bits(),
                continuous_exchange.volume_flow_m3_s.to_bits()
            );
            assert_eq!(
                restored_exchange.mass_flow_kg_s.to_bits(),
                continuous_exchange.mass_flow_kg_s.to_bits()
            );
            assert_eq!(
                restored_exchange.sensible_w.to_bits(),
                continuous_exchange.sensible_w.to_bits()
            );
            for (a, b) in restored
                .latest_env()
                .zones
                .iter()
                .zip(&continuous.latest_env().zones)
            {
                assert_eq!(a.temperature_c.to_bits(), b.temperature_c.to_bits());
                assert_eq!(a.humidity_ratio.to_bits(), b.humidity_ratio.to_bits());
            }
        }
    }

    let continuous_result = continuous.finish().expect("continuous finishes");
    for (label, mut restored) in [
        ("json", restored_json),
        ("postcard", restored_postcard),
        ("binary", restored_binary),
    ] {
        let restored_result = restored.finish().expect("restored finishes");
        assert_eq!(
            metrics_digest(&restored_result),
            metrics_digest(&continuous_result),
            "{label} post-resume per-zone metrics must be bitwise continuous"
        );
        assert_eq!(
            restored_result
                .metrics
                .as_ref()
                .expect("metrics")
                .zone_metrics
                .len(),
            3
        );
    }
}
