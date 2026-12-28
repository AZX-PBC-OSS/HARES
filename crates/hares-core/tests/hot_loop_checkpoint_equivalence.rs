//! The assembled hot-loop equivalence proof: a real `Dwelling` whose
//! equipment exercises every hot-loop optimization class, checkpointed
//! mid-run and resumed, with a mid-run roster change on both sides, must
//! produce bit-identical step results and telemetry.
//!
//! The four optimization classes are compiled into every build and are
//! always active; the fixture is chosen so the run routes through all of
//! them rather than proving a class in isolation:
//!
//! - telemetry slot caches on every equipment step and every actor write,
//!   plus the roster-owned invariant-read caches rebuilt on a roster
//!   change (`ASHP Cooler`, water heater, PV, battery, EV, ventilation,
//!   loads, and the BMS/EV-driver actors);
//! - value-guarded power-factor sidecars on the same reactive-power rows
//!   (the ASHP fan and pump motors included);
//! - the AC coil wet-bulb reuse on the cooler's cooling step;
//! - the duct-leakage airflow cache key, the precomputed TARP
//!   `|cos(tilt)|`, the precomputed unavailable-period masks, the
//!   event-replay forward cursor, and the debug-gated BMS stale-PV scan.
//!
//! The comparison is on float bits, not `==`: a one-ULP divergence in a
//! cached telemetry slot or a stale slot read is exactly the regression
//! these caches could introduce, and `==` would hide a `-0.0`/`0.0` or
//! `NaN` divergence.

use std::fmt::Write as _;
use std::path::PathBuf;

use hares_core::telemetry::DwellingTelemetry;
use hares_core::{Dwelling, DwellingConfig, DwellingSettings, SimulationConfig, StepResult};
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use hares_types::{ControlSignal, EndUse, telemetry_keys as tk};
use serde_json::json;

#[path = "../../../tests/support/hvac_assembled.rs"]
mod hvac_assembled;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// A week of 900 s steps starting in summer: the ASHP cooler is commanded
/// during the hot afternoons, so the coil wet-bulb reuse path runs, and the
/// PV array produces while the BMS management actor is active.
fn sim_config() -> SimulationConfig {
    SimulationConfig::from_toml(
        r#"
start_time = "2023-07-01T00:00:00-07:00"
duration = 604800
time_res = 900
master_seed = 0
warmup = "disabled"
"#,
    )
    .expect("the assembled-run sim config parses")
}

/// The `cz6b_pv_battery_ev` parity fixture: an air-to-air heat pump
/// (heating and cooling), a resistance water heater, a ventilation fan,
/// scheduled and event-based appliance loads, PV, a battery, and an
/// electric vehicle. The `SelfConsumption` battery management mode seeds
/// the BMS actor, so both built-in telemetry-writing actors are present.
fn dwelling() -> Dwelling {
    let root = project_root();
    let home = root.join("tests/fixtures/parity/cz6b_pv_battery_ev");
    let config = DwellingConfig {
        hpxml: InputSource::Path(home.join("building.xml")),
        schedule: Some(InputSource::Path(home.join("schedule.csv"))),
        weather: WeatherInput::Path(root.join("data/examples/USA_CO_Denver.epw")),
        defaults: DefaultsSource::directory(root.join("python/hares/defaults")),
        settings: DwellingSettings::new(
            sim_config(),
            Some(json!({
                "Battery": {
                    "bms_mode": json!({"SelfConsumption": {
                        "min_soc": 0.1,
                        "max_soc": 0.95,
                        "solar_only_charging": false,
                    }})
                    .to_string()
                },
                // Zero fan shaft heat makes the entering dry-bulb bit-identical
                // to the zone temperature, so cooling exercises the wet-bulb
                // reuse hit rather than merely running the fallback solve.
                "ASHP Cooler": { "fan_power_w_per_cfm": 0.0 }
            })),
            1,
            None,
        ),
        zone_manifest: None,
    };
    Dwelling::from_config(config).expect("the cz6b_pv_battery_ev dwelling assembles")
}

/// The roster change under test: evict an equipment and re-register it.
/// The water heater is chosen because its tank-node caches are exactly
/// what the roster-owned invariant-read caches hold, so the change forces
/// them to be rebuilt and re-aligned to the new equipment vector; moving
/// it to the end of the vector also changes the electrical accumulation
/// order the bitwise comparison depends on. Applying the same change on
/// both sides keeps their equipment vectors identical.
fn apply_roster_change(dwelling: &mut Dwelling) {
    let removed = dwelling
        .remove_equipment("Electric Resistance Water Heater")
        .expect("the fixture carries a water heater to remove");
    dwelling
        .add_equipment(removed)
        .expect("the evicted water heater re-registers");
}

/// An f64 as its exact bit pattern: `to_bits` distinguishes `-0.0` from
/// `0.0` and every `NaN` payload, which `==` and `Debug` do not.
fn f64_hex(value: f64) -> String {
    format!("{:016x}", value.to_bits())
}

fn push_f64s(out: &mut String, values: &[f64]) {
    for value in values {
        let _ = write!(out, "{},", f64_hex(*value));
    }
    out.push(';');
}

/// The step result as its exact float bits and observable fields.
fn step_digest(result: &StepResult) -> String {
    let mut out = String::new();
    let _ = write!(out, "{};", result.timestamp);
    let _ = write!(out, "{};", f64_hex(result.net_electric_power_w));
    let _ = write!(out, "{};", f64_hex(result.hvac_heating_w));
    let _ = write!(out, "{};", f64_hex(result.hvac_cooling_w));
    let _ = write!(out, "{};", f64_hex(result.gas_power_w));
    for (zone, temperature_c) in &result.zone_temperatures_c {
        let _ = write!(out, "{}={};", zone.0, f64_hex(*temperature_c));
    }
    out
}

/// The telemetry snapshot as its exact float bits, including every actor
/// channel and the staged equipment channels: the telemetry caches are
/// exactly what this test exists to keep bit-faithful.
fn telemetry_digest(dwelling: &Dwelling, telemetry: &DwellingTelemetry) -> String {
    let mut out = String::new();
    let _ = write!(
        out,
        "step={};time={};init={};failed={};islanded={};row={:?};",
        telemetry.timestep_index,
        telemetry.current_time,
        telemetry.initialized,
        telemetry.dwelling_failed,
        telemetry.islanded,
        telemetry.schedule_row,
    );
    let _ = write!(out, "zones={:?};", telemetry.zone_names);
    push_f64s(&mut out, &telemetry.zone_temperatures_c);
    let _ = write!(out, "equip={:?};", telemetry.equipment_names);
    push_f64s(&mut out, &telemetry.equipment_modes);
    push_f64s(&mut out, &telemetry.equipment_soc);
    push_f64s(&mut out, &telemetry.equipment_power_w);
    push_f64s(&mut out, &telemetry.equipment_der1547_tripped);
    push_f64s(&mut out, &telemetry.setpoint_heat_c);
    push_f64s(&mut out, &telemetry.setpoint_cool_c);
    push_f64s(&mut out, &telemetry.energy_balance_residuals);
    push_f64s(
        &mut out,
        &[
            telemetry.total_power_w,
            telemetry.reactive_power_var,
            telemetry.grid_interchange_w,
            telemetry.bus_voltage_pu,
            telemetry.grid_frequency_hz,
            telemetry.nominal_frequency_hz,
            telemetry.island_unserved_w,
            telemetry.island_excess_w,
            telemetry.outdoor_temp_c,
            telemetry.outdoor_humidity_ratio,
            telemetry.occupants_present,
        ],
    );
    // BTreeMaps: iteration is in sorted key order on both sides.
    for (actor, channels) in &telemetry.actor_telemetry {
        let _ = write!(out, "{actor}:");
        for (name, value) in channels {
            let _ = write!(out, "{name}={},", f64_hex(*value));
        }
        out.push(';');
    }
    for equipment in dwelling.equipment() {
        let _ = write!(out, "staged={}:", equipment.descriptor().name);
        for key in [
            tk::SPEED_INDEX,
            tk::SPEED_FRAC,
            tk::PART_LOAD_RATIO,
            tk::PART_LOAD_FACTOR,
            tk::RUNTIME_FRACTION,
            tk::DUTY_CYCLE,
            tk::HP_CAPACITY_W,
            tk::ER_CAPACITY_W,
            tk::COMPRESSOR_KW,
            tk::FAN_KW,
        ] {
            if let Some(value) = equipment.telemetry().get(key) {
                let _ = write!(out, "{key}={},", f64_hex(value));
            }
        }
        out.push(';');
    }
    out
}

/// Steps `count` times and records each step's result and telemetry digest.
fn record(dwelling: &mut Dwelling, count: usize) -> Vec<(String, String)> {
    (0..count)
        .map(|_| {
            let result = dwelling.step().expect("the step completes");
            let telemetry = dwelling.telemetry().expect("telemetry is observable");
            (step_digest(&result), telemetry_digest(dwelling, &telemetry))
        })
        .collect()
}

/// Advances the dwelling `count` steps without recording them.
fn step_n(dwelling: &mut Dwelling, count: usize) {
    for _ in 0..count {
        dwelling.step().expect("the step completes");
    }
}

fn assert_tails_match(
    continuous: &[(String, String)],
    restored: &[(String, String)],
    checkpoint_step: usize,
) {
    assert_eq!(
        restored.len(),
        continuous.len(),
        "the two runs recorded the same number of tail steps"
    );
    for (index, (restored_step, continuous_step)) in
        restored.iter().zip(continuous.iter()).enumerate()
    {
        let step_index = checkpoint_step + index + 1;
        assert_eq!(
            restored_step.0, continuous_step.0,
            "the restored run's step result diverges from the continuous run at step {step_index}"
        );
        assert_eq!(
            restored_step.1, continuous_step.1,
            "the restored run's telemetry diverges from the continuous run at step {step_index}"
        );
    }
}

/// The assembled end-to-end proof: run, checkpoint, change the roster,
/// run on; then restore the checkpoint, apply the same roster change, and
/// run on. Every post-change step result and telemetry snapshot must match
/// the continuous run on bits.
#[test]
fn restored_run_matches_continuous_run_after_a_mid_run_roster_change() {
    const CHECKPOINT_STEP: usize = 96;
    const TAIL_STEPS: usize = 96;

    let mut continuous = dwelling();
    step_n(&mut continuous, CHECKPOINT_STEP);
    let checkpoint = continuous.save_checkpoint().expect("the checkpoint saves");
    assert_eq!(
        checkpoint.format_version,
        hares_core::CHECKPOINT_VERSION,
        "the assembled run checkpoints at the live schema version"
    );
    apply_roster_change(&mut continuous);
    let continuous_tail = record(&mut continuous, TAIL_STEPS);

    let mut restored = dwelling();
    restored
        .load_checkpoint(checkpoint)
        .expect("the checkpoint restores into a freshly assembled dwelling");
    apply_roster_change(&mut restored);
    let restored_tail = record(&mut restored, TAIL_STEPS);

    assert_tails_match(&continuous_tail, &restored_tail, CHECKPOINT_STEP);
}

/// The non-vacuity guard for the equivalence proof: the fixture must
/// actually assemble the equipment and actors whose hot loops the
/// equivalence test claims to cover. A fixture that silently loses the
/// cooler, a DER, the ventilation fan, or an actor would leave the
/// equivalence assertion passing over an empty path.
#[test]
fn assembled_fixture_exercises_every_hot_loop_class() {
    let mut dwelling = dwelling();
    let names: Vec<&str> = dwelling
        .equipment()
        .iter()
        .map(|equipment| equipment.descriptor().name.as_str())
        .collect();
    for required in [
        "ASHP Cooler",
        "ASHP Heater",
        "Electric Resistance Water Heater",
        "PV",
        "Battery",
        "Electric Vehicle",
        "Ventilation Fan",
        "Clothes Washer",
        "Dishwasher",
    ] {
        assert!(
            names.contains(&required),
            "the assembled fixture must include '{required}', found {names:?}"
        );
    }

    // Step across the summer window: the ASHP cooler is commanded on at
    // least one hot step (with the zero-fan-heat configuration above taking
    // the wet-bulb reuse hit), replayed appliance events draw power, the ZIP
    // sidecars publish reactive power, and both built-in actors publish.
    let dishwasher_index = names
        .iter()
        .position(|name| *name == "Dishwasher")
        .expect("the event-replay dishwasher has a telemetry slot");
    let mut cooling_peak_w = 0.0_f64;
    let mut replay_peak_w = 0.0_f64;
    let mut reactive_peak_var = 0.0_f64;
    for _ in 0..96 {
        let result = dwelling.step().expect("the step completes");
        cooling_peak_w = cooling_peak_w.max(result.hvac_cooling_w);
        let telemetry = dwelling.telemetry().expect("telemetry is observable");
        replay_peak_w = replay_peak_w.max(telemetry.equipment_power_w[dishwasher_index]);
        reactive_peak_var = reactive_peak_var.max(telemetry.reactive_power_var.abs());
    }
    assert!(
        cooling_peak_w > 0.0,
        "the summer window must command the ASHP cooler so the wet-bulb reuse path runs"
    );
    assert!(
        replay_peak_w > 0.0,
        "the schedule must drive a replayed dishwasher event through the real dwelling"
    );
    assert!(
        reactive_peak_var > 0.0,
        "the assembled loads must exercise reactive-power publication"
    );
    let actor_names: Vec<String> = dwelling
        .telemetry()
        .expect("telemetry is observable")
        .actor_telemetry
        .keys()
        .cloned()
        .collect();
    assert!(
        actor_names
            .iter()
            .any(|name| name.starts_with("BatteryManagementActor")),
        "the self-consuming battery must seed the BMS actor, found {actor_names:?}"
    );
    assert!(
        actor_names.iter().any(|name| name.starts_with("EvDriver")),
        "the fixture must seed the EV driver actor, found {actor_names:?}"
    );
}

/// Two electric baseboards on a minimal single-zone dwelling at a constant
/// heating load, stepping at 60 s.
fn two_baseboard_checkpoint_dwelling() -> (tempfile::TempDir, Dwelling) {
    hvac_assembled::build_at(
        &hvac_assembled::two_electric_baseboards(),
        -10.0,
        chrono::Duration::seconds(60),
    )
}

/// The baseboard hot-loop checkpoint proof: a mid-heating checkpoint restores
/// into a fresh dwelling and reproduces every following step result and
/// telemetry snapshot on bits, while the global format and the assembled
/// baseboard per-equipment version stay pinned.
#[test]
fn baseboard_checkpoint_resume_is_bit_identical_and_pins_its_version() {
    const CHECKPOINT_STEP: usize = 2;
    const TAIL_STEPS: usize = 4;
    const CHECKPOINT_VERSION_PIN: u32 = 44;
    const BASEBOARD_CHECKPOINT_VERSION_PIN: u32 = 4;

    let (_continuous_dir, mut continuous) = two_baseboard_checkpoint_dwelling();
    let _ = record(&mut continuous, CHECKPOINT_STEP);
    let delivering_w: f64 = continuous
        .equipment()
        .iter()
        .filter(|eq| eq.descriptor().equipment_type.as_ref() == "Electric Baseboard")
        .map(|eq| eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap_or(0.0))
        .sum();
    assert!(
        delivering_w > 0.0,
        "the checkpoint must sit on an active baseboard heating step"
    );
    let checkpoint = continuous.save_checkpoint().expect("the checkpoint saves");
    assert_eq!(
        checkpoint.format_version, CHECKPOINT_VERSION_PIN,
        "the checkpoint format version stays pinned"
    );
    assert_eq!(
        checkpoint.format_version,
        hares_core::CHECKPOINT_VERSION,
        "the checkpoint uses the live format version"
    );
    let baseboard_names: Vec<&str> = continuous
        .equipment()
        .iter()
        .filter(|eq| eq.descriptor().equipment_type.as_ref() == "Electric Baseboard")
        .map(|eq| eq.descriptor().name.as_str())
        .collect();
    assert!(
        !baseboard_names.is_empty(),
        "the fixture carries baseboards"
    );
    for name in baseboard_names {
        let state = checkpoint
            .equipment_states
            .iter()
            .find(|state| state.name == name)
            .unwrap_or_else(|| panic!("the checkpoint carries '{name}' state"));
        assert!(
            state.blob.len() >= 4,
            "{name} carries its four-byte version token"
        );
        let version = u32::from_le_bytes(
            state.blob[..4]
                .try_into()
                .expect("the version token is four bytes"),
        );
        assert_eq!(
            version, BASEBOARD_CHECKPOINT_VERSION_PIN,
            "{name} keeps its pinned equipment checkpoint version"
        );
    }

    let continuous_tail = record(&mut continuous, TAIL_STEPS);
    let (_restored_dir, mut restored) = two_baseboard_checkpoint_dwelling();
    restored
        .load_checkpoint(checkpoint)
        .expect("the checkpoint restores into a freshly assembled dwelling");
    let restored_tail = record(&mut restored, TAIL_STEPS);
    assert_tails_match(&restored_tail, &continuous_tail, CHECKPOINT_STEP);
}

/// A two-stage HPXML heat pump dwelling whose cooling load crosses the ideal
/// bracket at the 900 s step. The 5000 Btu/h unit keeps a daytime step inside
/// the low-to-high bracket under the exact interior-exchange physics.
fn two_stage_checkpoint_dwelling() -> (tempfile::TempDir, Dwelling) {
    hvac_assembled::build_at(
        &hvac_assembled::two_stage_air_source_heat_pump(5000.0),
        40.0,
        chrono::Duration::seconds(900),
    )
}

/// Checkpointing a two-stage ideal DX cooling bracket at `speed_index = 0`
/// with a fractional `speed_frac` near 0.5 and restoring it into a fresh
/// dwelling reproduces every following step result and telemetry snapshot on
/// bits, with the checkpoint format and both equipment state versions pinned.
#[test]
fn mid_bracket_two_stage_ideal_checkpoint_restores_bit_identically() {
    const CHECKPOINT_VERSION_PIN: u32 = 44;
    const AC_CHECKPOINT_VERSION_PIN: u32 = 10;
    const HEATER_CHECKPOINT_VERSION_PIN: u32 = 11;
    const TAIL_STEPS: usize = 4;

    let (_continuous_dir, mut continuous) = two_stage_checkpoint_dwelling();
    let total_steps = continuous.clock.total_steps() as usize;
    let mut checkpoint_step = 0usize;
    loop {
        continuous.step().expect("the continuous run steps");
        checkpoint_step += 1;
        let speed =
            hvac_assembled::hvac_telemetry(&continuous, &EndUse::HVAC_COOLING, tk::SPEED_INDEX)
                .unwrap_or(-1.0);
        let speed_frac =
            hvac_assembled::hvac_telemetry(&continuous, &EndUse::HVAC_COOLING, tk::SPEED_FRAC)
                .unwrap_or(-1.0);
        if speed == 0.0 && (speed_frac - 0.5).abs() <= 0.05 {
            break;
        }
        assert!(
            checkpoint_step < total_steps,
            "the run must reach a mid-bracket cooling step near speed_frac 0.5: \
             last speed={speed}, speed_frac={speed_frac}"
        );
    }
    let checkpoint_speed =
        hvac_assembled::hvac_telemetry(&continuous, &EndUse::HVAC_COOLING, tk::SPEED_INDEX)
            .unwrap_or(-1.0);
    let checkpoint_frac =
        hvac_assembled::hvac_telemetry(&continuous, &EndUse::HVAC_COOLING, tk::SPEED_FRAC)
            .unwrap_or(-1.0);
    assert_eq!(
        checkpoint_speed, 0.0,
        "the checkpoint must sit on the low stage of the discrete bracket"
    );
    assert!(
        0.0 < checkpoint_frac && checkpoint_frac < 1.0,
        "the checkpoint must land on a fractional mid-bracket speed weight"
    );

    let checkpoint = continuous.save_checkpoint().expect("the checkpoint saves");
    assert_eq!(
        checkpoint.format_version, CHECKPOINT_VERSION_PIN,
        "the checkpoint format version stays pinned"
    );
    assert_eq!(
        checkpoint.format_version,
        hares_core::CHECKPOINT_VERSION,
        "the checkpoint uses the live format version"
    );
    for (name, expected_version) in [
        ("ASHP Cooler", AC_CHECKPOINT_VERSION_PIN),
        ("ASHP Heater", HEATER_CHECKPOINT_VERSION_PIN),
    ] {
        let state = checkpoint
            .equipment_states
            .iter()
            .find(|state| state.name == name)
            .unwrap_or_else(|| panic!("the checkpoint carries '{name}' state"));
        assert!(
            state.blob.len() >= 4,
            "{name} carries its four-byte version token"
        );
        let version = u32::from_le_bytes(
            state.blob[..4]
                .try_into()
                .expect("the version token is four bytes"),
        );
        assert_eq!(
            version, expected_version,
            "{name} keeps its pinned equipment checkpoint version"
        );
    }

    let continuous_tail = record(&mut continuous, TAIL_STEPS);
    let (_restored_dir, mut restored) = two_stage_checkpoint_dwelling();
    restored
        .load_checkpoint(checkpoint)
        .expect("the checkpoint restores into a freshly assembled dwelling");
    let restored_tail = record(&mut restored, TAIL_STEPS);
    assert_tails_match(&continuous_tail, &restored_tail, checkpoint_step);
}

/// A cold-outdoor overlapping ASHP pair: the cooler is allowed to run below
/// the heater's 10 C crankcase threshold, so the companion interlock is
/// active on every forced-cooling step.
fn overlapping_checkpoint_dwelling() -> (tempfile::TempDir, Dwelling) {
    let hpxml = hvac_assembled::two_stage_air_source_heat_pump(24000.0);
    let overrides = json!({"ASHP Cooler": {"min_oat_cooling_c": 0.0}});
    hvac_assembled::build_with_overrides(&hpxml, 5.0, overrides)
}

/// Forcibly calls for cooling while keeping the paired heater's compressor
/// off, so the heater's standby crankcase draw reads the cooler's delivered
/// runtime fraction.
fn force_overlap_cooling(dwelling: &mut Dwelling) {
    dwelling
        .apply_control_validated(
            "ASHP Cooler",
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: None,
                cooling_setpoint_c: Some(10.0),
                deadband_c: None,
            },
            None,
        )
        .expect("the cooler accepts the cooling override");
    dwelling
        .apply_control_validated(
            "ASHP Heater",
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(5.0),
                cooling_setpoint_c: None,
                deadband_c: None,
            },
            None,
        )
        .expect("the heater accepts the off heating override");
}

fn record_overlapping_steps(dwelling: &mut Dwelling, count: usize) -> Vec<(String, String)> {
    (0..count)
        .map(|_| {
            force_overlap_cooling(dwelling);
            let result = dwelling.step().expect("the overlapping step completes");
            let telemetry = dwelling.telemetry().expect("telemetry is observable");
            (step_digest(&result), telemetry_digest(dwelling, &telemetry))
        })
        .collect()
}

/// Mid-run checkpoint resume on an overlapping companion-interlock roster is
/// bit-identical, and the restored transient crankcase draw, companion input,
/// and delivered cooler runtime fraction are reset rather than replayed.
#[test]
fn overlapping_interlock_checkpoint_resume_is_bit_identical_and_resets_transients() {
    const CHECKPOINT_STEP: usize = 2;
    const TAIL_STEPS: usize = 3;

    let (_continuous_dir, mut continuous) = overlapping_checkpoint_dwelling();
    let _warm: Vec<_> = record_overlapping_steps(&mut continuous, CHECKPOINT_STEP);
    let cooler_rtf = continuous
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "ASHP Cooler")
        .expect("the cooler is live")
        .last_compressor_rtf();
    let crankcase_w = continuous
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "ASHP Heater")
        .expect("the heater is live")
        .telemetry()
        .get(tk::CRANKCASE_KW)
        .unwrap_or(f64::NAN);
    assert!(
        cooler_rtf > 0.0 && crankcase_w < 50.0,
        "the checkpoint must sit on an active interlock step: rtf={cooler_rtf}, crankcase={crankcase_w}"
    );
    let checkpoint = continuous.save_checkpoint().expect("the checkpoint saves");
    let continuous_tail = record_overlapping_steps(&mut continuous, TAIL_STEPS);

    let (_restored_dir, mut restored) = overlapping_checkpoint_dwelling();
    restored
        .load_checkpoint(checkpoint)
        .expect("the overlapping checkpoint restores");
    let heater = restored
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "ASHP Heater")
        .expect("the raised heater is live");
    let cooler = restored
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "ASHP Cooler")
        .expect("the raised cooler is live");
    assert_eq!(
        heater.telemetry().get(tk::CRANKCASE_KW),
        Some(0.0),
        "restore resets the transient crankcase draw"
    );
    assert_eq!(
        cooler.last_compressor_rtf(),
        0.0,
        "restore resets the transient delivered cooler runtime fraction"
    );
    let restored_tail = record_overlapping_steps(&mut restored, TAIL_STEPS);
    assert_tails_match(&restored_tail, &continuous_tail, CHECKPOINT_STEP);
}

/// A 60 s assembled heat-pump dwelling checkpoints and resumes bitwise, keeps
/// the legacy `ThermalSnapshot::non_hvac_zone_input_w` round-trip intact at
/// schema 11, and rejects a corrupt snapshot without changing the next steps.
#[test]
fn sixty_second_checkpoint_round_trip_preserves_legacy_snapshot_and_bits() {
    const CHECKPOINT_STEP: usize = 2;
    const TAIL_STEPS: usize = 4;
    let hpxml = hvac_assembled::two_stage_air_source_heat_pump(12000.0);
    let overrides = json!({"ASHP Heater": {"er_lockout_temp_c": 100.0}});
    let build = || {
        hvac_assembled::build_with_overrides_at(
            &hpxml,
            -10.0,
            overrides.clone(),
            chrono::Duration::seconds(60),
        )
    };

    let (_continuous_dir, mut continuous) = build();
    let (_interrupted_dir, mut interrupted) = build();
    let _ = record(&mut continuous, CHECKPOINT_STEP);
    let _ = record(&mut interrupted, CHECKPOINT_STEP);
    let checkpoint = interrupted.save_checkpoint().expect("the checkpoint saves");
    assert_eq!(checkpoint.format_version, 44);
    assert_eq!(checkpoint.format_version, hares_core::CHECKPOINT_VERSION);
    assert_eq!(
        checkpoint.thermal.schema_version,
        hares_envelope::THERMAL_SNAPSHOT_SCHEMA_VERSION
    );
    assert_eq!(checkpoint.thermal.schema_version, 11);
    assert!(
        !checkpoint.thermal.non_hvac_zone_input_w.is_empty(),
        "the legacy ThermalSnapshot::non_hvac_zone_input_w must stay populated at schema 11"
    );
    let legacy_snapshot = checkpoint.thermal.non_hvac_zone_input_w.clone();
    for (zone, watts) in &legacy_snapshot {
        assert!(
            watts.is_finite() && *watts >= 0.0,
            "zone {:?} legacy non_hvac_zone_input_w must be finite and non-negative, got {watts}",
            zone
        );
    }

    let (_resumed_dir, mut resumed) = build();
    resumed
        .load_checkpoint(checkpoint)
        .expect("the 60 s checkpoint restores into a fresh dwelling");
    let resaved = resumed
        .save_checkpoint()
        .expect("the restored checkpoint saves");
    assert_eq!(
        resaved.thermal.non_hvac_zone_input_w.len(),
        legacy_snapshot.len(),
        "the legacy snapshot field must survive the restore round-trip"
    );
    for ((zone_before, watts_before), (zone_after, watts_after)) in legacy_snapshot
        .iter()
        .zip(&resaved.thermal.non_hvac_zone_input_w)
    {
        assert_eq!(zone_before, zone_after);
        assert_eq!(watts_before.to_bits(), watts_after.to_bits());
    }

    let continuous_tail = record(&mut continuous, TAIL_STEPS);
    let resumed_tail = record(&mut resumed, TAIL_STEPS);
    assert_tails_match(&continuous_tail, &resumed_tail, CHECKPOINT_STEP);

    let (_offered_dir, mut offered) = build();
    let (_untouched_dir, mut untouched) = build();
    let _ = record(&mut offered, CHECKPOINT_STEP);
    let _ = record(&mut untouched, CHECKPOINT_STEP);
    let mut rejected = offered.save_checkpoint().expect("the checkpoint saves");
    rejected.thermal.schema_version = hares_envelope::THERMAL_SNAPSHOT_SCHEMA_VERSION - 1;
    offered
        .load_checkpoint(rejected)
        .expect_err("a stale thermal snapshot schema version must be rejected");
    let offered_tail = record(&mut offered, TAIL_STEPS);
    let untouched_tail = record(&mut untouched, TAIL_STEPS);
    assert_tails_match(&offered_tail, &untouched_tail, CHECKPOINT_STEP);
}
