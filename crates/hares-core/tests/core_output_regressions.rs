use chrono::{Duration, FixedOffset, TimeZone};
use hares_core::DwellingSettings;
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use std::path::PathBuf;

use hares_core::actor::testing::TestEnvBuilder;
use hares_core::actors::{BatteryManagementActor, BmsParams};
use hares_core::{Actor, Dwelling, DwellingConfig, StepResult};
use hares_input::SimulationConfig;
use hares_types::{
    BmsMode, ControlSignal, CoreOutput, CoreState, ElectricalSummary, EndUse, EquipmentId,
    GridExportRule, Soc, telemetry_keys::FUEL_INPUT_W, telemetry_keys::LATENT_REMOVAL_W,
    validate_core_contract,
};

fn approx_eq(left: f64, right: f64, context: &str) {
    assert!(
        (left - right).abs() < 1e-9,
        "{context}: expected {right}, got {left} (diff {})",
        (left - right).abs()
    );
}

fn load_fixture(fixture_name: &str) -> Dwelling {
    let mut root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    root.push("../../tests/fixtures/parity");
    root.push(fixture_name);

    let config_path = root.join("config.toml");
    let config_contents =
        std::fs::read_to_string(&config_path).expect("fixture config.toml must be readable");
    let config_value: toml::Value =
        toml::from_str(&config_contents).expect("fixture config.toml must parse");
    let sim_table = config_value
        .get("simulation")
        .and_then(|value| value.as_table())
        .expect("fixture config.toml must contain [simulation]");
    let sim_toml = toml::to_string(sim_table).expect("simulation table must serialize");
    let sim_config = SimulationConfig::from_toml(&sim_toml).expect("simulation config must parse");
    let bldg_id = config_value
        .get("bldg_id")
        .and_then(|value| value.as_integer())
        .unwrap_or(1);

    // The fixture configs carry no output settings, so the parsed config
    // defaults to writing to a working-directory-relative path; these tests
    // read in-memory state, so the reports are dropped: nothing is
    // recorded.
    let mut sim_config = sim_config;
    sim_config.reports = Vec::new();

    // The fixture's `[overrides]` table, verbatim: the battery fixtures
    // declare their control here (`bms_mode = '"Manual"'`, the idle
    // battery the OCHRE reference models).
    let overrides = config_value
        .get("overrides")
        .map(|table| serde_json::to_value(table).expect("overrides table serializes"));

    let config = DwellingConfig {
        hpxml: InputSource::Path(root.join("building.xml")),
        schedule: Some(InputSource::Path(root.join("schedule.csv"))),
        weather: WeatherInput::Path(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data/examples/USA_CO_Denver.epw"),
        ),
        defaults: DefaultsSource::directory(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../python/hares/defaults"),
        ),
        settings: DwellingSettings::new(sim_config, overrides, bldg_id, None),
        zone_manifest: None,
    };

    Dwelling::from_config(config).expect("fixture dwelling must load")
}

#[test]
fn energy_balance_residual_has_entry_per_zone_and_becomes_nonzero() {
    let mut dwelling = load_fixture("cz2a_gas_furnace_ac_res_wh");
    let telemetry = dwelling.telemetry().unwrap();
    assert_eq!(
        telemetry.energy_balance_residuals.len(),
        telemetry.zone_names.len(),
        "energy_balance_residuals must have one entry per zone"
    );

    let mut saw_nonzero = false;
    for _ in 0..12 {
        dwelling.step().expect("fixture step must succeed");
        let tel = dwelling.telemetry().unwrap();
        assert_eq!(
            tel.energy_balance_residuals.len(),
            tel.zone_names.len(),
            "energy_balance_residuals length must stay consistent across steps"
        );
        if tel.energy_balance_residuals.iter().any(|&r| r > 0.0) {
            saw_nonzero = true;
            break;
        }
    }
    assert!(
        saw_nonzero,
        "energy balance residual must be nonzero in at least one zone after a few steps"
    );
}

fn battery_equipment(dwelling: &Dwelling) -> String {
    let battery = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().end_use == EndUse::BATTERY)
        .expect("fixture must contain battery equipment");
    battery.descriptor().name.clone()
}

fn sum_signed_electric_kw(dwelling: &Dwelling) -> f64 {
    dwelling
        .equipment()
        .iter()
        .map(|eq| {
            eq.core_output()
                .flows
                .electric_w
                .map_or(0.0, |power| power.signed_w())
        })
        .sum()
}

fn sum_fuel_consumption_w(dwelling: &Dwelling) -> f64 {
    dwelling
        .equipment()
        .iter()
        .map(|eq| {
            eq.core_output()
                .flows
                .fuel_w
                .map_or(0.0, |fuel| fuel.consumption_w)
        })
        .sum()
}

fn assert_snapshot_aligned(dwelling: &Dwelling, step: &StepResult) {
    let telemetry = dwelling.telemetry().unwrap();
    let equipment = dwelling.equipment();

    assert_eq!(
        telemetry.equipment_names.len(),
        equipment.len(),
        "telemetry equipment count must match equipment registry"
    );
    assert_eq!(
        telemetry.equipment_power_w.len(),
        equipment.len(),
        "telemetry power vector length must match equipment registry"
    );
    assert_eq!(
        telemetry.equipment_soc.len(),
        equipment.len(),
        "telemetry soc vector length must match equipment registry"
    );
    assert_eq!(
        telemetry.equipment_modes.len(),
        equipment.len(),
        "telemetry mode vector length must match equipment registry"
    );
    let mut core_electric_sum = 0.0;
    let mut core_fuel_sum = 0.0;

    for (idx, eq) in equipment.iter().enumerate() {
        let desc = eq.descriptor();
        assert_eq!(
            telemetry.equipment_names[idx], desc.name,
            "telemetry name ordering must remain stable"
        );

        let co = eq.core_output();
        let electric_w = co.flows.electric_w.map_or(0.0, |power| power.signed_w());
        let soc = co.state.soc.map_or(0.0, |s| s.get());
        let operating_mode = co.state.operating_mode.map_or(0.0, |mode| mode.as_code());
        let fuel_w = co.flows.fuel_w.map_or(0.0, |fuel| fuel.consumption_w);

        approx_eq(
            telemetry.equipment_power_w[idx],
            electric_w,
            "equipment power telemetry must mirror CoreOutput",
        );
        approx_eq(
            telemetry.equipment_soc[idx],
            soc,
            "equipment soc telemetry must mirror CoreOutput",
        );
        approx_eq(
            telemetry.equipment_modes[idx],
            operating_mode,
            "equipment mode telemetry must mirror CoreOutput",
        );

        core_electric_sum += electric_w;
        core_fuel_sum += fuel_w;
    }

    approx_eq(
        step.net_electric_power_w,
        core_electric_sum,
        "step net electric power must equal the sum of equipment CoreOutput electric power",
    );
    approx_eq(
        telemetry.total_power_w,
        core_electric_sum,
        "dwelling telemetry total_power_w must equal the sum of equipment CoreOutput electric power",
    );
    approx_eq(
        sum_signed_electric_kw(dwelling),
        core_electric_sum,
        "equipment CoreOutput electric sum must remain self-consistent",
    );
    approx_eq(
        sum_fuel_consumption_w(dwelling),
        core_fuel_sum,
        "equipment CoreOutput fuel sum must remain self-consistent",
    );
}

#[test]
fn battery_core_output_matches_dwelling_aggregation() {
    let mut dwelling = load_fixture("cz4a_battery_only");
    let battery_name = battery_equipment(&dwelling);

    let first_step = dwelling.step().expect("initial battery step must succeed");
    assert_snapshot_aligned(&dwelling, &first_step);

    dwelling
        .apply_control_validated(
            &battery_name,
            ControlSignal::PowerSetpoint {
                active_power_w: 3.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            None,
        )
        .expect("battery power setpoint must validate");

    let second_step = dwelling
        .step()
        .expect("controlled battery step must succeed");
    assert_snapshot_aligned(&dwelling, &second_step);
}

#[test]
fn gas_fuel_core_output_matches_dwelling_aggregation() {
    let mut dwelling = load_fixture("cz2a_gas_furnace_ac_res_wh");
    let mut saw_fuel = false;

    for _ in 0..12 {
        let step = dwelling.step().expect("gas fixture step must succeed");
        assert_snapshot_aligned(&dwelling, &step);

        let step_fuel_telemetry: f64 = dwelling
            .equipment()
            .iter()
            .map(|eq| eq.telemetry().get(FUEL_INPUT_W).unwrap_or(0.0))
            .sum();
        let step_fuel_core: f64 = dwelling
            .equipment()
            .iter()
            .map(|eq| {
                eq.core_output()
                    .flows
                    .fuel_w
                    .map_or(0.0, |fuel| fuel.consumption_w)
            })
            .sum();

        approx_eq(
            step_fuel_telemetry,
            step_fuel_core,
            "fuel telemetry must mirror CoreOutput",
        );

        if step_fuel_core > 0.0 {
            saw_fuel = true;
            break;
        }
    }

    assert!(
        saw_fuel,
        "gas fixture must produce nonzero fuel consumption"
    );
}

#[test]
fn actors_observe_previous_equipment_core_snapshot() {
    let mut actor = BatteryManagementActor::new(
        "Battery1",
        BmsParams {
            bms_mode: BmsMode::SelfConsumption {
                min_soc: 0.1,
                max_soc: 0.8,
                solar_only_charging: false,
                surplus_deadband_w: 0.0,
            },
            grid_export_rule: GridExportRule::Unrestricted,
            max_charge_w: 5.0,
            max_discharge_w: 5.0,
            price_schedule: None,
            steps_per_day: 24,
            min_dwell_steps: 0,
        },
    );
    let battery_id = EquipmentId(42);
    let mut id_map = std::collections::HashMap::new();
    id_map.insert("Battery1".to_string(), battery_id);
    actor.resolve_equipment_id(&id_map);

    let mut env = TestEnvBuilder::new()
        .with_electrical(ElectricalSummary {
            pv_generation_w: 5.0,
            base_load_w: 2.0,
            ..Default::default()
        })
        .build();
    env.equipment_core.insert(
        battery_id,
        CoreOutput {
            state: CoreState {
                soc: Some(Soc::try_from(0.2).expect("valid SOC")),
                ..Default::default()
            },
            ..Default::default()
        },
    );

    let mut out = Vec::new();
    actor.decide(&env, &mut out);
    assert!(
        out.iter().any(|req| matches!(
            req.signal,
            ControlSignal::SelfConsumption { enabled: true, .. }
        )),
        "actor must see the low-SOC snapshot and request charging"
    );

    env.equipment_core.insert(
        battery_id,
        CoreOutput {
            state: CoreState {
                soc: Some(Soc::try_from(0.95).expect("valid SOC")),
                ..Default::default()
            },
            ..Default::default()
        },
    );

    out.clear();
    actor.decide(&env, &mut out);
    assert!(
        out.is_empty(),
        "actor must react to the updated equipment_core snapshot rather than a stale one"
    );
}

/// A dehumidifier's latent removal reaches the real `Dwelling` assembled
/// from its HPXML sample as a strictly negative `CoreOutput.flows.
/// latent_cooling_w` matching the delivered latent removal, and the
/// checkpoint round trip republishes the restore-instant zero before the
/// next active step restores consistent telemetry.
#[test]
fn dehumidifier_latent_cooling_flows_through_dwelling_and_checkpoint() {
    let config = dehumidifier_dwelling_config();
    let mut dwelling =
        Dwelling::from_config(config.clone()).expect("the dehumidifier dwelling builds");

    // Force the humidistat well below the ambient so the unit is
    // unambiguously active regardless of the weather file's indoor humidity.
    let name = dehumidifier_name(&dwelling);
    dwelling
        .apply_control_validated(
            &name,
            ControlSignal::HumiditySetpoint {
                target_rh: 0.1,
                min_rh: Some(0.05),
                max_rh: Some(0.15),
            },
            None,
        )
        .expect("the dehumidifier accepts a humidity setpoint");

    dwelling.step().expect("the dwelling steps");

    let dehum_id = dehumidifier(&dwelling).descriptor().id;
    let latent_removal_w = dehumidifier(&dwelling)
        .telemetry()
        .get(LATENT_REMOVAL_W)
        .expect("the active dehumidifier reports its latent removal");
    assert!(
        latent_removal_w > 0.0,
        "the dehumidifier must actively remove latent heat, got {latent_removal_w}"
    );
    let latent_cooling_w = dehumidifier(&dwelling)
        .core_output()
        .flows
        .latent_cooling_w
        .expect("the active dehumidifier publishes its latent cooling");
    assert!(
        latent_cooling_w < 0.0,
        "an active dehumidifier's latent cooling must be negative, got {latent_cooling_w}"
    );
    approx_eq(
        latent_cooling_w,
        -latent_removal_w,
        "latent cooling matches the delivered latent removal",
    );
    let env_latent_cooling_w = dwelling
        .latest_env()
        .equipment_core
        .get(&dehum_id)
        .expect("the actor-facing environment snapshot includes the dehumidifier")
        .flows
        .latent_cooling_w
        .expect("the environment snapshot preserves the dehumidifier's latent cooling");
    assert_eq!(
        env_latent_cooling_w.to_bits(),
        latent_cooling_w.to_bits(),
        "dwelling.latest_env().equipment_core must carry the active latent cooling"
    );

    // The checkpoint validates and preserves the actor-facing snapshot, and
    // restoring it republishes the restore-instant zero latent flow on the
    // equipment before the next active step.
    let checkpoint = dwelling.save_checkpoint().expect("the checkpoint saves");
    checkpoint
        .validate_for_json()
        .expect("a live dehumidifier checkpoint is JSON-valid");
    let checkpoint_latent_cooling_w = checkpoint
        .env_equipment_core
        .get(&dehum_id)
        .expect("the checkpoint snapshot includes the dehumidifier")
        .flows
        .latent_cooling_w
        .expect("the checkpoint preserves the dehumidifier's latent cooling");
    assert_eq!(
        checkpoint_latent_cooling_w.to_bits(),
        latent_cooling_w.to_bits(),
        "checkpoint.env_equipment_core must preserve the active latent cooling"
    );

    let mut restored = Dwelling::from_config(config).expect("the restore dwelling builds");
    restored
        .load_checkpoint(checkpoint)
        .expect("the checkpoint restores");
    let restored_dehumidifier = dehumidifier(&restored);
    assert_eq!(
        restored_dehumidifier.core_output().flows.latent_cooling_w,
        Some(0.0),
        "the restore instant publishes the zero latent flow"
    );
    validate_core_contract(
        restored_dehumidifier.descriptor(),
        restored_dehumidifier.core_output(),
        &mut Vec::new(),
    )
    .expect("the restore instant must satisfy the core contract");

    restored.step().expect("the restored dwelling steps");
    let restored_removal_w = dehumidifier(&restored)
        .telemetry()
        .get(LATENT_REMOVAL_W)
        .expect("the restored dehumidifier reports its latent removal");
    let restored_cooling_w = dehumidifier(&restored)
        .core_output()
        .flows
        .latent_cooling_w
        .expect("the post-restore active step publishes its latent cooling");
    assert!(restored_cooling_w < 0.0);
    approx_eq(
        restored_cooling_w,
        -restored_removal_w,
        "post-restore latent cooling matches the delivered latent removal",
    );
    let post_restore_env_latent = restored
        .latest_env()
        .equipment_core
        .get(&dehum_id)
        .expect("the post-restore environment snapshot includes the dehumidifier")
        .flows
        .latent_cooling_w
        .expect("the post-restore environment snapshot preserves latent cooling");
    assert_eq!(
        post_restore_env_latent.to_bits(),
        restored_cooling_w.to_bits(),
        "post-restore dwelling.latest_env().equipment_core must carry the active latent cooling"
    );
}

fn dehumidifier(dwelling: &Dwelling) -> &dyn hares_equipment::Equipment {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().end_use == EndUse::DEHUMIDIFIER)
        .expect("the fixture dwelling holds a dehumidifier")
        .as_ref()
}

fn dehumidifier_name(dwelling: &Dwelling) -> String {
    dehumidifier(dwelling).descriptor().name.clone()
}

fn dehumidifier_dwelling_config() -> DwellingConfig {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    DwellingConfig {
        hpxml: InputSource::Path(
            root.join("tests/fixtures/hpxml/ochre_samples/base-appliances-dehumidifier.xml"),
        ),
        schedule: None,
        weather: WeatherInput::Path(
            root.join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(root.join("python/hares/defaults")),
        settings: DwellingSettings::new(dehumidifier_sim_config(), None, 1, None),
        zone_manifest: None,
    }
}

fn dehumidifier_sim_config() -> SimulationConfig {
    let tz_offset = FixedOffset::west_opt(7 * 3600).expect("UTC-7 offset is valid");
    let start_time = tz_offset
        .with_ymd_and_hms(2023, 7, 15, 10, 0, 0)
        .single()
        .expect("valid start time");
    SimulationConfig {
        metrics_min_hvac_runtime_fraction: hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
        metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        daylight_saving: hares_input::DaylightSavingMode::default(),
        grid: Default::default(),
        max_memory_rows: None,
        scenario_seed: None,
        schedule_diversity: Default::default(),
        start_time,
        duration: Duration::hours(6),
        time_res: Duration::seconds(300),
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
    }
}
