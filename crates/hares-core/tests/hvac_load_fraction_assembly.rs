//! HPXML load-fraction assembly: a dwelling built from an HPXML document
//! whose systems declare a partial `FractionHeatLoadServed` /
//! `FractionCoolLoadServed` runs those systems at the declared fraction,
//! and a document whose fraction is outside the HPXML domain fails the
//! build before any simulation starts.
//!
//! The fraction travels the real path: `hvac_values` parses it into the
//! system, `resolve_hvac` writes it into the typed payload, and
//! `Dwelling::from_config` merges and initializes the equipment. The
//! assertions read the equipment's own published flows after a step, not
//! an internal config field.
//!
//! The declared fraction no longer scales the served surface: it is validated
//! into the roster-frozen sequential-allocation plan, which asks each real
//! system for its share of the load and covers the unserved remainder with the
//! virtual `ResidualIdealHvac`. The served thermal and moisture delivery still
//! balances the metered electric input at the unit's own part-load COP, so the
//! delivered output per metered watt is not inflated by `1 / sf`. The
//! end-to-end tests below drive the assembled dwellings through the production
//! step pipeline, which validates every successful HVAC step with
//! `verify_equipment_thermal_consistency`.
//!
//! The same module owns the transient control-signal `LoadFraction`: a Step 2
//! actor or a pre-step `Dwelling::apply_control` scales the equipment for one
//! step and the next step returns to full load, compared against an
//! uncontrolled twin and an explicitly released reference.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{Duration, FixedOffset, TimeZone};
use hares_control::{DispatchRequest, DispatchTarget, PriorityTier};
use hares_core::actor::Actor;
use hares_core::{Dwelling, DwellingBlueprintBuilder, DwellingConfig, DwellingSettings};
use hares_envelope::humidity_solver::HumiditySolverConfig;
use hares_equipment::{
    ElectricBaseboardConfig, EquipmentConfig, EquipmentRegistry, HvacSetpointConfig,
    IdealHvacConfig, RoomAcConfig,
};
use hares_input::{
    DefaultsSource, InputSource, SimulationConfig, SiteLocationOverride, WeatherInput,
};
use hares_physics::air_properties::moist_air_density_kg_m3;
use hares_physics::constants::{
    CP_DRY_AIR_KJ_KG_K, CP_WATER_VAPOUR_KJ_KG_K, KJ_TO_J, LATENT_HEAT_VAPORISATION_0C_J_KG,
};
use hares_physics::psychrometrics::humidity_ratio_from_tdp;
use hares_types::telemetry_keys as tk;
use hares_types::{
    ControlSignal, CoreOutput, EndUse, EnvironmentState, HaresError, TelemetryField, ZoneId,
    ZoneState,
};

mod common;
#[path = "../../../tests/support/denver_offset.rs"]
mod denver_offset;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fixture(name: &str) -> PathBuf {
    project_root()
        .join("tests/fixtures/hpxml/ochre_samples")
        .join(name)
}

/// [`config`] with an overridden timestep, so a fine-timestep test exercises
/// the sequential-allocation ideal-capacity mode the coarse timestep reaches
/// automatically.
fn config_at_res(
    hpxml: &Path,
    month: u32,
    day: u32,
    hour: u32,
    duration_hours: i64,
    overrides: Option<serde_json::Value>,
    time_res_seconds: i64,
) -> DwellingConfig {
    let mut cfg = config(hpxml, month, day, hour, duration_hours, overrides);
    cfg.settings.sim_config.time_res = Duration::seconds(time_res_seconds);
    cfg
}

/// Heating-window fixtures use the pre-dawn or evening hours (0, 5, 20)
/// where January heating demand stays live under the exact interior-exchange
/// physics; the mid-morning hour's solar gain can satisfy the zone alone.
fn config(
    hpxml: &Path,
    month: u32,
    day: u32,
    hour: u32,
    duration_hours: i64,
    overrides: Option<serde_json::Value>,
) -> DwellingConfig {
    let start_time = denver_offset::denver_offset()
        .with_ymd_and_hms(2023, month, day, hour, 0, 0)
        .single()
        .expect("valid start time");
    DwellingConfig {
        hpxml: InputSource::Path(hpxml.to_path_buf()),
        schedule: None,
        weather: WeatherInput::Path(
            project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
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
                start_time,
                duration: Duration::hours(duration_hours),
                time_res: Duration::seconds(3600),
                reports: Vec::new(),
                diagnostics: false,
                metrics: false,
                output_chunk_size: 1024,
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
            },
            overrides,
            1,
            None,
        ),
        zone_manifest: None,
    }
}

/// Two programmatic baseboards in stable insertion order on one heating
/// axis. The high primary and secondary targets are independent so the same
/// fixture covers both capacity spillover and staged-setpoint solves.
fn two_baseboard_dwelling(
    primary_capacity_w: f64,
    secondary_capacity_w: f64,
    primary_target_c: f64,
    secondary_target_c: f64,
) -> Dwelling {
    two_baseboard_dwelling_with_fractions(
        primary_capacity_w,
        secondary_capacity_w,
        primary_target_c,
        secondary_target_c,
        0.6,
        0.4,
    )
}

fn two_baseboard_dwelling_with_fractions(
    primary_capacity_w: f64,
    secondary_capacity_w: f64,
    primary_target_c: f64,
    secondary_target_c: f64,
    primary_fraction: f64,
    secondary_fraction: f64,
) -> Dwelling {
    let (_dir, path) = home_with_heating_fraction("0.0");
    let mut dwelling = Dwelling::from_config(config(&path, 1, 15, 5, 1, None))
        .expect("the January dwelling builds");
    let registry = EquipmentRegistry::new();
    for (name, fraction, capacity_w, target_c) in [
        (
            "Primary Baseboard",
            primary_fraction,
            primary_capacity_w,
            primary_target_c,
        ),
        (
            "Secondary Baseboard",
            secondary_fraction,
            secondary_capacity_w,
            secondary_target_c,
        ),
    ] {
        let config = EquipmentConfig::from_typed(
            name.to_string(),
            "Electric Baseboard".to_string(),
            ElectricBaseboardConfig {
                zone_id: Some(1),
                capacity_w,
                eir: 1.0,
                fraction_load_served: Some(fraction),
                setpoint: HvacSetpointConfig {
                    heating_setpoint_c: Some(target_c),
                    cooling_setpoint_c: Some(35.0),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("the baseboard config builds");
        let mut equipment = registry
            .create("Electric Baseboard", config.clone())
            .expect("the baseboard creates");
        equipment
            .init(&config, dwelling.latest_env())
            .expect("the baseboard initializes");
        dwelling
            .add_equipment(equipment)
            .expect("the baseboard joins the roster");
    }
    dwelling
}

/// The heating fraction of `base.xml` replaced with `value`, written to a
/// fresh temporary home. The anchor is the one `FractionHeatLoadServed`
/// element the fixture carries.
fn home_with_heating_fraction(value: &str) -> (tempfile::TempDir, PathBuf) {
    let base = std::fs::read_to_string(fixture("base.xml")).expect("base.xml reads");
    assert_eq!(
        base.matches("<FractionHeatLoadServed>1.0</FractionHeatLoadServed>")
            .count(),
        1,
        "the heating-fraction anchor must be unique in the fixture"
    );
    let edited = base.replacen(
        "<FractionHeatLoadServed>1.0</FractionHeatLoadServed>",
        &format!("<FractionHeatLoadServed>{value}</FractionHeatLoadServed>"),
        1,
    );
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("home.xml");
    std::fs::write(&path, edited).expect("the edited HPXML writes");
    (dir, path)
}

/// The `base.xml` sample home with both its heating and its cooling served
/// fraction set to `value`, written to a fresh temporary home. A unit that
/// serves both axes (the ideal fallback) is a candidate of both axes, so a
/// composition carrying one needs the host to leave room on both.
fn home_with_both_fractions(value: &str) -> (tempfile::TempDir, PathBuf) {
    let base = std::fs::read_to_string(fixture("base.xml")).expect("base.xml reads");
    let edited = base
        .replacen(
            "<FractionHeatLoadServed>1.0</FractionHeatLoadServed>",
            &format!("<FractionHeatLoadServed>{value}</FractionHeatLoadServed>"),
            1,
        )
        .replacen(
            "<FractionCoolLoadServed>1.0</FractionCoolLoadServed>",
            &format!("<FractionCoolLoadServed>{value}</FractionCoolLoadServed>"),
            1,
        );
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("home.xml");
    std::fs::write(&path, edited).expect("the edited HPXML writes");
    (dir, path)
}

/// The cooling fraction of the ResStock sample home replaced with `value`,
/// written to a fresh temporary home. The anchor is the single
/// `FractionCoolLoadServed` element the fixture carries (shipped at 0.4, the
/// partial fraction the same home runs at in the golden fleet).
fn resstock_home_with_cooling_fraction(value: &str) -> (tempfile::TempDir, PathBuf) {
    let source = project_root().join("tests/fixtures/resstock/2025.1/bldg0000002/home.xml");
    let base = std::fs::read_to_string(&source).expect("the ResStock home reads");
    assert_eq!(
        base.matches("<FractionCoolLoadServed>0.4</FractionCoolLoadServed>")
            .count(),
        1,
        "the cooling-fraction anchor must be unique in the ResStock home"
    );
    let edited = base.replacen(
        "<FractionCoolLoadServed>0.4</FractionCoolLoadServed>",
        &format!("<FractionCoolLoadServed>{value}</FractionCoolLoadServed>"),
        1,
    );
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("home.xml");
    std::fs::write(&path, edited).expect("the edited HPXML writes");
    (dir, path)
}

/// The published flows of the dwelling's equipment named `name`.
fn core_output<'a>(dwelling: &'a Dwelling, name: &str) -> &'a CoreOutput {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == name)
        .unwrap_or_else(|| panic!("the dwelling carries '{name}'"))
        .core_output()
}

fn thermal_output_w(dwelling: &Dwelling, name: &str) -> f64 {
    core_output(dwelling, name)
        .flows
        .thermal_output_w
        .unwrap_or_else(|| panic!("'{name}' publishes thermal output"))
}

fn electric_w(dwelling: &Dwelling, name: &str) -> f64 {
    core_output(dwelling, name)
        .flows
        .electric_w
        .unwrap_or_else(|| panic!("'{name}' publishes electric power"))
        .net_consumption_w()
}

/// A deterministic Step 2 actor that dispatches a transient `LoadFraction`
/// to `ASHP Heater` on exactly one step, through the same
/// `ControlSignal`/`DispatchRequest` boundary a demand-response actor uses.
struct EmitLoadFractionActor {
    name: String,
    step: u64,
    idx: u64,
    fraction: f64,
}

impl EmitLoadFractionActor {
    fn new(name: &str, step: u64, fraction: f64) -> Self {
        Self {
            name: name.to_string(),
            step,
            idx: 0,
            fraction,
        }
    }
}

impl Actor for EmitLoadFractionActor {
    fn name(&self) -> &str {
        &self.name
    }

    fn output_variables(&self) -> &[TelemetryField] {
        &[]
    }

    fn decide(&mut self, _env: &EnvironmentState, out: &mut Vec<DispatchRequest>) {
        if self.idx == self.step {
            out.push(DispatchRequest {
                target: DispatchTarget::ByName(Arc::from("ASHP Heater")),
                signal: ControlSignal::LoadFraction {
                    fraction: self.fraction,
                },
                priority: PriorityTier::UserOverride,
            });
        }
        self.idx += 1;
    }
}

/// Assert that `partial` is `fraction` of `full` on an extensive served
/// surface, both read from the same step of two dwellings that started from
/// the same state. `full` must be non-zero so a surface that never ran fails
/// loudly instead of passing vacuously.
fn assert_scales_by(partial: f64, full: f64, fraction: f64, surface: &str) {
    assert!(
        full.abs() > 0.0,
        "the full-fraction run must exercise '{surface}' so the ratio is meaningful"
    );
    let ratio = partial / full;
    assert!(
        (ratio - fraction).abs() < 1e-9,
        "the {fraction} load fraction must scale '{surface}': \
         full={full}, partial={partial}, ratio={ratio}"
    );
}

/// Supply-air temperature of the virtual residual ideal cooling coil [C].
const RESIDUAL_IDEAL_SUPPLY_TEMP_C: f64 = 10.0;

/// Expected latent power [W] of a residual ideal cooling request condensing
/// against a `10 C` supply air, derived independently from the psychrometric
/// constants the moisture solver uses.
fn expected_residual_latent_w(
    q_residual_sens_w: f64,
    zone_temp_c: f64,
    zone_humidity_ratio: f64,
    pressure_pa: f64,
) -> f64 {
    assert!(
        q_residual_sens_w < 0.0,
        "residual cooling request must be negative: {q_residual_sens_w}"
    );
    let delta_t_c = zone_temp_c - RESIDUAL_IDEAL_SUPPLY_TEMP_C;
    let w_sat_supply = humidity_ratio_from_tdp(RESIDUAL_IDEAL_SUPPLY_TEMP_C, pressure_pa);
    assert!(
        delta_t_c > 0.0 && zone_humidity_ratio > w_sat_supply,
        "the cooling residual must condense: T={zone_temp_c}, W={zone_humidity_ratio}, \
         W_sat={w_sat_supply}"
    );
    let cp_moist_j_kg_k =
        (CP_DRY_AIR_KJ_KG_K + zone_humidity_ratio * CP_WATER_VAPOUR_KJ_KG_K) * KJ_TO_J;
    let supply_mass_flow_kg_s = (-q_residual_sens_w) / (cp_moist_j_kg_k * delta_t_c);
    -supply_mass_flow_kg_s * (zone_humidity_ratio - w_sat_supply) * LATENT_HEAT_VAPORISATION_0C_J_KG
}

/// The thermal domain's moisture coupling payload for `zone`:
/// `(latent_w, m_dot_inf_kg_s, w_outdoor)`. The five-float record layout is
/// `[zone_id, latent_w, m_dot_inf_kg_s, w_outdoor, energy_balance_residual_w]`.
fn thermal_moisture_coupling(dwelling: &Dwelling, zone: ZoneId) -> (f64, f64, f64) {
    let update = dwelling
        .latest_env()
        .domains
        .thermal
        .get()
        .expect("the thermal domain update is present after a step");
    let payload = update
        .custom_payload
        .as_ref()
        .expect("the thermal domain carries its moisture coupling payload");
    payload
        .as_chunks::<5>()
        .0
        .iter()
        .find_map(|record| {
            (record[0] == f64::from(zone.0)).then_some((record[1], record[2], record[3]))
        })
        .unwrap_or_else(|| panic!("the thermal payload carries zone {}", zone.0))
}

/// The humidity ratio the explicit or semi-implicit moisture solver commits
/// for a step with the given total thermal latent input.
fn expected_zone_humidity_after_step(
    pre_zone: &ZoneState,
    post_temp_c: f64,
    pressure_pa: f64,
    dt_s: f64,
    total_latent_w: f64,
    m_dot_inf_kg_s: f64,
    w_outdoor: f64,
) -> f64 {
    let w_old = pre_zone.humidity_ratio;
    let config = HumiditySolverConfig::default();
    let rho_air = moist_air_density_kg_m3(pressure_pa, post_temp_c, w_old);
    let m_eff = rho_air * pre_zone.volume_m3 * config.moisture_buffering_multiplier;
    let c_eff = config.h_fg_j_kg * m_eff;
    if m_dot_inf_kg_s > 0.0 {
        let alpha = m_dot_inf_kg_s * dt_s / m_eff;
        let q_inf_latent_w = m_dot_inf_kg_s * config.h_fg_j_kg * (w_outdoor - w_old);
        let q_other_w = total_latent_w - q_inf_latent_w;
        (w_old + alpha * w_outdoor + dt_s / c_eff * q_other_w) / (1.0 + alpha)
    } else {
        w_old + total_latent_w * dt_s / c_eff
    }
}

/// A synthetic single-zone dwelling with one partial-fraction Room AC and a
/// controlled infiltration rate, so the first cooling step's moisture balance
/// exercises either the explicit (`ach = 0`) or semi-implicit (`ach > 0`)
/// moisture solver branch without other latent sources.
fn synthetic_partial_room_ac_dwelling(infiltration_ach: f64) -> (tempfile::TempDir, Dwelling) {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("home.toml");
    let toml = common::synthetic_dwelling_toml(0, 3600, None)
        .replace("outdoor_temp_c = 20.0", "outdoor_temp_c = 24.0")
        .replace("dew_point_c = 10.0", "dew_point_c = 16.0")
        .replace(
            "[infiltration]\nach = 0.0",
            &format!("[infiltration]\nach = {infiltration_ach}"),
        );
    std::fs::write(&path, toml).expect("the synthetic home writes");
    let mut dwelling = Dwelling::from_toml_config(&path).expect("the synthetic home builds");
    let room_ac: RoomAcConfig = serde_json::from_value(serde_json::json!({
        "zone_id": 1,
        "capacity_w": 8_000.0,
        "eir": 0.33,
        "fraction_load_served": 0.4,
        "setpoint": {"heating_setpoint_c": 15.0, "cooling_setpoint_c": 22.0}
    }))
    .expect("the Room AC typed config deserializes");
    let config = EquipmentConfig::from_typed("Room AC".to_string(), "Room AC".to_string(), room_ac)
        .expect("the Room AC config builds");
    let mut equipment = EquipmentRegistry::new()
        .create("Room AC", config.clone())
        .expect("the Room AC creates");
    equipment
        .init(&config, dwelling.latest_env())
        .expect("the Room AC initializes");
    dwelling
        .add_equipment(equipment)
        .expect("the Room AC joins the roster");
    (dir, dwelling)
}

/// One ResStock 2025.1 Room AC home whose HPXML declares the partial cooling
/// load fraction `fraction`. The path fields point at the HPXML document, its
/// optional schedule CSV, and its weather file.
struct ResStockRoomAcHome<'a> {
    label: &'a str,
    hpxml: PathBuf,
    schedule: Option<PathBuf>,
    weather: PathBuf,
    utc_offset_hours: i32,
    fraction: f64,
}

/// Per-home result of the assembled partial-fraction Room AC run.
struct RoomAcHomeObservation {
    active_steps: usize,
    condensing_residual_steps: usize,
    closure_steps: usize,
    total_sensible_cooling_w: f64,
    total_cooling_w: f64,
    max_without_residual_humidity_delta: f64,
}

impl RoomAcHomeObservation {
    fn weighted_shr(&self) -> f64 {
        assert!(
            self.total_cooling_w > 0.0,
            "a cooling run must deliver cooling before SHR is weighted"
        );
        self.total_sensible_cooling_w / self.total_cooling_w
    }
}

/// The ResStock home's 900 s configuration for a two-day July window in 2018,
/// the year the committed schedules and weather series cover.
fn room_ac_900s_config(home: &ResStockRoomAcHome<'_>, hpxml: PathBuf) -> DwellingConfig {
    let mut config = config(&hpxml, 7, 15, 0, 48, None);
    config.schedule = home.schedule.clone().map(InputSource::Path);
    config.weather = WeatherInput::Path(home.weather.clone());
    config.settings.sim_config.time_res = Duration::seconds(900);
    config.settings.sim_config.start_time = FixedOffset::west_opt(home.utc_offset_hours * 3600)
        .expect("the fixture UTC offset is valid")
        .with_ymd_and_hms(2018, 7, 15, 0, 0, 0)
        .single()
        .expect("the July window start time is valid");
    config
}

/// A temporary copy of `home` whose declared cooling load fraction is raised
/// to `1.0`, the full-fraction twin used to isolate the non-HVAC latent
/// sources on a step.
fn full_fraction_twin(home: &ResStockRoomAcHome<'_>) -> (tempfile::TempDir, PathBuf) {
    let xml = std::fs::read_to_string(&home.hpxml).expect("the ResStock HPXML reads");
    let anchor = format!(
        "<FractionCoolLoadServed>{}</FractionCoolLoadServed>",
        home.fraction
    );
    assert_eq!(
        xml.matches(&anchor).count(),
        1,
        "{}: the cooling fraction anchor must be unique in the HPXML",
        home.label
    );
    let dir = tempfile::tempdir().expect("the twin home directory creates");
    let path = dir.path().join("home.xml");
    std::fs::write(
        &path,
        xml.replacen(
            &anchor,
            "<FractionCoolLoadServed>1.0</FractionCoolLoadServed>",
            1,
        ),
    )
    .expect("the full-fraction twin HPXML writes");
    (dir, path)
}

fn zone_state_by_id(dwelling: &Dwelling, zone: ZoneId) -> &ZoneState {
    dwelling
        .latest_env()
        .zones
        .iter()
        .find(|state| state.id == zone)
        .unwrap_or_else(|| panic!("the environment carries zone {}", zone.0))
}

fn cooling_equipment<'a>(
    dwelling: &'a Dwelling,
    label: &str,
) -> &'a dyn hares_equipment::Equipment {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().end_use == EndUse::HVAC_COOLING)
        .map(AsRef::as_ref)
        .unwrap_or_else(|| panic!("{label}: the dwelling carries its cooling equipment"))
}

/// The total latent power the humidity solver received on a step, recovered
/// from the committed humidity transition for either moisture-solver branch.
fn total_latent_w_from_humidity_change(
    pre_zone: &ZoneState,
    post_zone: &ZoneState,
    pressure_pa: f64,
    dt_s: f64,
    m_dot_inf_kg_s: f64,
    w_outdoor: f64,
) -> f64 {
    let w_old = pre_zone.humidity_ratio;
    let config = HumiditySolverConfig::default();
    let rho_air = moist_air_density_kg_m3(pressure_pa, post_zone.temperature_c, w_old);
    let m_eff = rho_air * pre_zone.volume_m3 * config.moisture_buffering_multiplier;
    let c_eff = config.h_fg_j_kg * m_eff;
    if m_dot_inf_kg_s > 0.0 {
        let alpha = m_dot_inf_kg_s * dt_s / m_eff;
        let q_inf_latent_w = m_dot_inf_kg_s * config.h_fg_j_kg * (w_outdoor - w_old);
        ((post_zone.humidity_ratio * (1.0 + alpha) - w_old - alpha * w_outdoor) * c_eff / dt_s)
            + q_inf_latent_w
    } else {
        (post_zone.humidity_ratio - w_old) * c_eff / dt_s
    }
}

/// Run one partial-fraction ResStock Room AC home and its full-fraction twin
/// through the real `Dwelling` entry point at 900 s for a July window, and
/// assert the assembled Room AC and residual behaviour on every active
/// cooling step.
fn run_resstock_room_ac_home(home: &ResStockRoomAcHome<'_>) -> RoomAcHomeObservation {
    let partial_config = room_ac_900s_config(home, home.hpxml.clone());
    let (_twin_dir, twin_hpxml) = full_fraction_twin(home);
    let twin_config = room_ac_900s_config(home, twin_hpxml);
    let mut partial =
        Dwelling::from_config(partial_config).expect("the partial-fraction dwelling builds");
    let mut full = Dwelling::from_config(twin_config).expect("the full-fraction twin builds");

    let zone = cooling_equipment(&partial, home.label)
        .descriptor()
        .zone
        .unwrap_or_else(|| panic!("{}: the Room AC declares its served zone", home.label));

    let mut stats = RoomAcHomeObservation {
        active_steps: 0,
        condensing_residual_steps: 0,
        closure_steps: 0,
        total_sensible_cooling_w: 0.0,
        total_cooling_w: 0.0,
        max_without_residual_humidity_delta: 0.0,
    };

    for step in 0..192 {
        let pre_partial_zone = zone_state_by_id(&partial, zone).clone();
        let pre_full_zone = zone_state_by_id(&full, zone).clone();
        partial.step().expect("the partial-fraction dwelling steps");
        full.step().expect("the full-fraction twin steps");

        let ac = cooling_equipment(&partial, home.label);
        let ac_output = ac.core_output();
        let sensible_w = ac_output.flows.sensible_cooling_w.unwrap_or(0.0);
        if sensible_w >= 0.0 {
            continue;
        }
        stats.active_steps += 1;

        let latent_w = ac_output.flows.latent_cooling_w.unwrap_or(0.0);
        assert!(
            latent_w <= 0.0,
            "{} step {step}: Room AC latent cooling must not be a heat gain: {latent_w}",
            home.label
        );
        assert_eq!(
            ac.telemetry().get(tk::FAN_KW),
            Some(0.0),
            "{} step {step}: Room AC must carry zero separate blower power",
            home.label
        );
        assert_eq!(
            ac.telemetry().get(tk::FAN_HEAT_W),
            Some(0.0),
            "{} step {step}: Room AC must add zero separate blower heat",
            home.label
        );

        let delivered_sensible_w = -sensible_w;
        let delivered_cooling_w = -(sensible_w + latent_w);
        assert!(
            delivered_cooling_w > 0.0,
            "{} step {step}: an active cooling step must deliver positive coil cooling",
            home.label
        );
        stats.total_sensible_cooling_w += delivered_sensible_w;
        stats.total_cooling_w += delivered_cooling_w;

        let residual_sensible_w = partial
            .thermal_solver()
            .component_gains()
            .residual_ideal_hvac_w;
        assert!(
            residual_sensible_w < 0.0,
            "{} step {step}: the unserved share must deliver sensible cooling: residual={residual_sensible_w}",
            home.label
        );
        let expected_served_sensible_w =
            -residual_sensible_w * home.fraction / (1.0 - home.fraction);
        let closure_tolerance = 1e-6 * expected_served_sensible_w.max(1.0);
        assert!(
            delivered_sensible_w <= expected_served_sensible_w + closure_tolerance,
            "{} step {step}: the Room AC must not deliver more sensible cooling than its served-fraction request: delivered={delivered_sensible_w}, expected={expected_served_sensible_w}",
            home.label
        );
        if (delivered_sensible_w - expected_served_sensible_w).abs() <= closure_tolerance {
            stats.closure_steps += 1;
        }

        let pressure_pa = partial.latest_env().weather.pressure_pa();
        let w_sat_supply = humidity_ratio_from_tdp(RESIDUAL_IDEAL_SUPPLY_TEMP_C, pressure_pa);
        let residual_latent_w = if pre_partial_zone.humidity_ratio > w_sat_supply {
            let latent = expected_residual_latent_w(
                residual_sensible_w,
                pre_partial_zone.temperature_c,
                pre_partial_zone.humidity_ratio,
                pressure_pa,
            );
            assert!(
                latent < 0.0,
                "{} step {step}: the residual must condense moisture at the 10 C supply air: latent={latent}",
                home.label
            );
            stats.condensing_residual_steps += 1;
            latent
        } else {
            0.0
        };

        let full_ac_latent_w = cooling_equipment(&full, home.label)
            .core_output()
            .flows
            .latent_cooling_w
            .unwrap_or(0.0);
        let dt_s = partial.latest_env().time_step_secs();
        let (full_payload_latent_w, full_m_dot_inf, full_w_outdoor) =
            thermal_moisture_coupling(&full, zone);
        let full_total_latent_w = total_latent_w_from_humidity_change(
            &pre_full_zone,
            zone_state_by_id(&full, zone),
            pressure_pa,
            dt_s,
            full_m_dot_inf,
            full_w_outdoor,
        );
        let common_non_hvac_latent_w =
            full_total_latent_w - full_ac_latent_w - full_payload_latent_w;

        let (payload_latent_w, m_dot_inf_kg_s, w_outdoor) =
            thermal_moisture_coupling(&partial, zone);
        let total_latent_w =
            latent_w + residual_latent_w + payload_latent_w + common_non_hvac_latent_w;
        let post_partial_zone = zone_state_by_id(&partial, zone);
        let expected_humidity_ratio = expected_zone_humidity_after_step(
            &pre_partial_zone,
            post_partial_zone.temperature_c,
            pressure_pa,
            dt_s,
            total_latent_w,
            m_dot_inf_kg_s,
            w_outdoor,
        );
        let humidity_error = (post_partial_zone.humidity_ratio - expected_humidity_ratio).abs();
        assert!(
            humidity_error < 1e-11,
            "{} step {step}: the zone moisture change must conserve the served and residual latent removal: actual={}, expected={expected_humidity_ratio}, residual_latent={residual_latent_w}, error={humidity_error}",
            home.label,
            post_partial_zone.humidity_ratio,
        );
        let without_residual_ratio = expected_zone_humidity_after_step(
            &pre_partial_zone,
            post_partial_zone.temperature_c,
            pressure_pa,
            dt_s,
            total_latent_w - residual_latent_w,
            m_dot_inf_kg_s,
            w_outdoor,
        );
        stats.max_without_residual_humidity_delta = stats
            .max_without_residual_humidity_delta
            .max((expected_humidity_ratio - without_residual_ratio).abs());
    }

    assert!(
        stats.active_steps > 0,
        "{}: the July window must run the Room AC",
        home.label
    );
    assert!(
        stats.condensing_residual_steps > 0,
        "{}: the July window must produce active 10 C residual condensation",
        home.label
    );
    assert!(
        stats.closure_steps > 0,
        "{}: the Room AC must close its served-fraction net-sensible request on at least one unsaturated step without SHR or fan collapse",
        home.label
    );
    assert!(
        stats.max_without_residual_humidity_delta > 1e-6,
        "{}: omitting the residual latent must materially change zone humidity on some step, got max delta {}",
        home.label,
        stats.max_without_residual_humidity_delta
    );
    stats
}

/// The four committed partial-fraction ResStock 2025.1 Room AC fixtures run
/// through the real `Dwelling` entry point at 900 s. Each home restores a
/// realistic Room AC SHR, delivers its served fraction of net sensible
/// cooling without fan power or SHR collapse, condenses the unserved residual
/// at the 10 C supply air, and conserves zone moisture exactly.
#[test]
fn committed_resstock_2025_partial_fraction_room_ac_homes_restore_shr_sensible_and_moisture() {
    let fixture_dir = project_root().join("tests/fixtures/resstock/2025.1");
    let weather_dir = fixture_dir.join("weather");
    let specs = [
        (
            "bldg0000002",
            "G0900090_2018.csv",
            Some("in.schedules.csv"),
            -5,
            0.4,
        ),
        (
            "bldg0000003",
            "G2500170_2018.csv",
            Some("in.schedules.csv"),
            -5,
            0.6,
        ),
        (
            "bldg0000017",
            "G0900010_2018.csv",
            Some("in.schedules.csv"),
            -5,
            0.4,
        ),
        ("bldg0527060", "G5300330_2018.csv", None, -8, 0.4),
    ];
    for (label, weather, schedule, utc_offset_hours, fraction) in specs {
        let dir = fixture_dir.join(label);
        let home = ResStockRoomAcHome {
            label,
            hpxml: dir.join("home.xml"),
            schedule: schedule.map(|name| dir.join(name)),
            weather: weather_dir.join(weather),
            utc_offset_hours,
            fraction,
        };
        let stats = run_resstock_room_ac_home(&home);
        let shr = stats.weighted_shr();
        assert!(
            (0.60..=0.72).contains(&shr),
            "{label}: energy-weighted Room AC SHR must sit in the physical band around the 0.65 nameplate rating, got {shr}"
        );
    }
}

fn cache_root() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg);
    }
    let home = std::env::var_os("HOME").unwrap_or_else(|| {
        panic!("XDG_CACHE_HOME and HOME are both unset; cannot locate the hares cache")
    });
    PathBuf::from(home).join(".cache")
}

fn required_cache_file(path: PathBuf) -> PathBuf {
    assert!(
        path.is_file(),
        "required cached ResStock input is missing: {}",
        path.display()
    );
    path
}

/// The four cached ResStock 2025.1 Room AC homes run through the real
/// `Dwelling` entry point at 900 s when the local hares ResStock and weather
/// caches are present. A missing cache file panics with its path; nothing is
/// silently skipped.
#[test]
#[ignore = "requires local hares ResStock and weather caches; run via --run-ignored ignored-only"]
fn cached_resstock_2025_room_ac_four_homes_900s() {
    let cache = cache_root().join("hares");
    let resstock_dir = cache.join("resstock/2025.1");
    let weather_dir = cache.join("weather/BuildStock_TMY3_FIPS");
    let specs = [
        ("bldg0000709", "G4802010.epw", -6, 0.2),
        ("bldg0011620", "G2400050.epw", -5, 0.4),
        ("bldg0012564", "G5300530.epw", -8, 0.4),
        ("bldg0013532", "G5300530.epw", -8, 0.2),
    ];
    let mut total_sensible_cooling_w = 0.0;
    let mut total_cooling_w = 0.0;
    for (label, epw, utc_offset_hours, fraction) in specs {
        let dir = resstock_dir.join(label);
        let home = ResStockRoomAcHome {
            label,
            hpxml: required_cache_file(dir.join("home.xml")),
            schedule: Some(required_cache_file(dir.join("in.schedules.csv"))),
            weather: required_cache_file(weather_dir.join(epw)),
            utc_offset_hours,
            fraction,
        };
        let stats = run_resstock_room_ac_home(&home);
        let shr = stats.weighted_shr();
        assert!(
            (0.55..=0.72).contains(&shr),
            "{label}: energy-weighted Room AC SHR must sit in the physical band around the 0.65 nameplate rating, got {shr}"
        );
        total_sensible_cooling_w += stats.total_sensible_cooling_w;
        total_cooling_w += stats.total_cooling_w;
    }
    let aggregate_shr = total_sensible_cooling_w / total_cooling_w;
    assert!(
        (0.62..=0.68).contains(&aggregate_shr),
        "the four cached Room AC homes must restore an energy-weighted SHR in the 0.62..0.68 physical band, got {aggregate_shr}"
    );
}

/// A January step built from a partial `FractionHeatLoadServed` delivers
/// the fraction of the heating the same step delivers at 1.0: the HPXML
/// fraction reaches the assembled furnace's sequential-allocation request.
/// The two dwellings start from the same state, so the delivered output ratio
/// is the fraction, and the virtual residual makes up the rest.
#[test]
fn partial_hpxml_heating_fraction_scales_the_assembled_heater() {
    let (_full_dir, full_path) = home_with_heating_fraction("1.0");
    let (_partial_dir, partial_path) = home_with_heating_fraction("0.4");

    let mut full = Dwelling::from_config(config(&full_path, 1, 15, 5, 1, None))
        .expect("the full-fraction dwelling builds");
    let mut partial = Dwelling::from_config(config(&partial_path, 1, 15, 5, 1, None))
        .expect("the partial-fraction dwelling builds");
    full.step().expect("the full-fraction dwelling steps");
    partial.step().expect("the partial-fraction dwelling steps");

    let full_thermal = thermal_output_w(&full, "Gas Furnace");
    let partial_thermal = thermal_output_w(&partial, "Gas Furnace");
    assert!(
        full_thermal > 0.0,
        "the full-fraction furnace must deliver heat in the January window"
    );
    let ratio = partial_thermal / full_thermal;
    assert!(
        (ratio - 0.4).abs() < 1e-6,
        "the 0.4 HPXML heating fraction must scale the assembled furnace's output: \
         full={full_thermal}, partial={partial_thermal}, ratio={ratio}"
    );
    let electric_ratio = electric_w(&partial, "Gas Furnace") / electric_w(&full, "Gas Furnace");
    assert!(
        (electric_ratio - 0.4).abs() < 1e-6,
        "the HPXML fraction must scale the assembled furnace's metered input too: ratio={electric_ratio}"
    );

    // The virtual residual serves the unserved 0.6 share, so the partial
    // dwelling reaches the same zone temperature as the full-fraction one up
    // to the residual-versus-duct interaction: the residual is a virtual ideal
    // injection with no duct path, while the real furnace's share carries its
    // duct DSE, so the partial zone can land marginally warmer.
    assert!(
        partial
            .thermal_solver()
            .component_gains()
            .residual_ideal_hvac_w
            > 0.0,
        "the unserved heating share must reach the dedicated residual category"
    );
    let full_temp = full.latest_env().zones[0].temperature_c;
    let partial_temp = partial.latest_env().zones[0].temperature_c;
    assert!(
        (full_temp - partial_temp).abs() < 0.2,
        "the residual must make up the unserved heating share: \
         full={full_temp}, partial={partial_temp}"
    );
}

/// The virtual residual belongs to the phase's zone balance, not to the next
/// real equipment's observed contribution. The idle air conditioner steps
/// immediately after the furnace with identical inputs in the full- and
/// partial-fraction twins, so its observed thermal contribution must match.
#[cfg(feature = "observe")]
#[test]
fn residual_is_not_attributed_to_the_next_equipment_observation() {
    let build = |fraction: &str| {
        let (_dir, path) = home_with_heating_fraction(fraction);
        let mut dwelling = Dwelling::from_config(config(&path, 1, 15, 5, 1, None))
            .expect("the observed dwelling builds");
        dwelling.enable_observer(1);
        dwelling.step().expect("the observed dwelling steps");
        let residual = dwelling
            .thermal_solver()
            .component_gains()
            .residual_ideal_hvac_w;
        let snapshots = dwelling.drain_observations();
        let thermal = snapshots[0]
            .phases
            .post_thermal_equipment
            .as_ref()
            .expect("the thermal phase is captured")
            .equipment
            .iter()
            .find(|observation| observation.name == "Air Conditioner")
            .expect("the air conditioner is observed after the heating group")
            .contribution
            .thermal
            .clone();
        (thermal, residual)
    };

    let (full_thermal, full_residual) = build("1.0");
    let (partial_thermal, partial_residual) = build("0.4");
    assert_eq!(full_residual, 0.0);
    assert!(partial_residual > 0.0);
    assert_eq!(
        partial_thermal, full_thermal,
        "the residual must not leak into the air conditioner's own port contribution"
    );
}

/// A nonzero real share below the window interlock's 1 W delivery threshold
/// still represents an active partial-fraction system. Its virtual remainder
/// must serve the rest of the zone load rather than being suppressed with it.
#[test]
fn tiny_real_heating_share_does_not_suppress_the_residual() {
    let (_dir, path) = home_with_heating_fraction("0.00001");
    let mut dwelling = Dwelling::from_config(config(&path, 1, 15, 5, 1, None))
        .expect("the tiny-fraction dwelling builds");

    dwelling.step().expect("the tiny-fraction dwelling steps");

    let real_heat = thermal_output_w(&dwelling, "Gas Furnace");
    assert!(
        real_heat > 0.0 && real_heat <= 1.0,
        "the fixture must isolate the sub-threshold real-delivery boundary: {real_heat}"
    );
    assert!(
        dwelling
            .thermal_solver()
            .component_gains()
            .residual_ideal_hvac_w
            > 0.0,
        "an active tiny real share must still activate its virtual remainder"
    );
}

/// A `(zone, axis)` aggregate declared fraction above the 1.01 ceiling fails
/// the dwelling build at roster freeze, naming the axis and the participating
/// systems. The multi-system fixture serves heating at 1.0, so raising one
/// heater to 1.0 over-serves the axis and must be refused.
#[test]
fn roster_freeze_rejects_an_over_served_axis() {
    let hpxml = fixture("base-hvac-multiple.xml");
    let err = Dwelling::from_config(config(
        &hpxml,
        1,
        15,
        10,
        1,
        Some(serde_json::json!({"ASHP Heater": {"fraction_heating_load_served": 1.0}})),
    ))
    .err()
    .expect("an over-served heating axis must fail the build");
    let message = err.to_string();
    assert!(
        message.contains("aggregate declared load fraction") && message.contains("heating"),
        "the rejection must name the aggregate and the axis: {message}"
    );
    assert!(
        message.contains("ASHP Heater"),
        "the rejection must name a participating system: {message}"
    );
}

/// A separate heat-pump backup is not another non-backup claimant on the
/// zone's heating load. The HPXML resolver accepts a full-fraction heat pump
/// beside its full-fraction separate backup; roster freezing must preserve
/// that valid composition rather than adding the backup's fraction again.
#[test]
fn separate_heat_pump_backup_does_not_overserve_the_heating_axis() {
    let base = std::fs::read_to_string(fixture("base.xml")).expect("base.xml reads");
    let heat_pump = r#"<HeatPump>
        <SystemIdentifier id="HeatPump1"/>
        <HeatPumpType>air-to-air</HeatPumpType>
        <HeatPumpFuel>electricity</HeatPumpFuel>
        <HeatingCapacity>18000</HeatingCapacity>
        <CoolingCapacity>18000</CoolingCapacity>
        <BackupType>separate</BackupType>
        <BackupSystem idref="HeatingSystem1"/>
        <FractionHeatLoadServed>1.0</FractionHeatLoadServed>
        <FractionCoolLoadServed>0.0</FractionCoolLoadServed>
        <AnnualCoolingEfficiency><Units>SEER2</Units><Value>15.0</Value></AnnualCoolingEfficiency>
        <AnnualHeatingEfficiency><Units>HSPF2</Units><Value>8.5</Value></AnnualHeatingEfficiency>
    </HeatPump>"#;
    let edited = base.replace("</HVACPlant>", &format!("{heat_pump}</HVACPlant>"));
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("home.xml");
    std::fs::write(&path, edited).expect("the edited HPXML writes");

    let mut dwelling = Dwelling::from_config(config(&path, 1, 15, 5, 1, None))
        .expect("a heat pump and its separate backup form a valid dwelling");
    assert!(
        dwelling
            .equipment()
            .iter()
            .any(|eq| eq.descriptor().name == "ASHP Heater"),
        "the assembled dwelling carries the heat pump's heating side"
    );

    // The backup does not count toward the aggregate, so it is held at a zero
    // sequential share: the primary serves the January heating call and the
    // furnace never runs alongside it.
    dwelling.step().expect("the dwelling steps");
    assert!(
        thermal_output_w(&dwelling, "ASHP Heater") > 0.0,
        "the heat pump must serve the heating call"
    );
    assert_eq!(
        thermal_output_w(&dwelling, "Gas Furnace"),
        0.0,
        "the separate backup must not over-serve the heating axis"
    );
}

/// A grid outage suppresses the sequential residual together with the real
/// delivery: the partial-fraction dwelling under a blackout reaches the same
/// zone temperature as the full-fraction one, because neither receives the
/// virtual share.
#[test]
fn an_outage_suppresses_the_sequential_residual() {
    let (_partial_dir, partial_path) = home_with_heating_fraction("0.4");
    let (_full_dir, full_path) = home_with_heating_fraction("1.0");
    let mut partial = Dwelling::from_config(config(&partial_path, 1, 15, 5, 1, None))
        .expect("the partial-fraction dwelling builds");
    let mut full = Dwelling::from_config(config(&full_path, 1, 15, 5, 1, None))
        .expect("the full-fraction dwelling builds");
    partial
        .set_grid_voltage(0.0)
        .expect("the partial outage applies");
    full.set_grid_voltage(0.0).expect("the full outage applies");
    partial.step().expect("the partial dwelling steps");
    full.step().expect("the full dwelling steps");

    assert_eq!(
        thermal_output_w(&partial, "Gas Furnace"),
        0.0,
        "the furnace delivers nothing under a blackout"
    );
    assert_eq!(
        thermal_output_w(&full, "Gas Furnace"),
        0.0,
        "the full-fraction furnace delivers nothing under a blackout"
    );
    assert_eq!(
        partial
            .thermal_solver()
            .component_gains()
            .residual_ideal_hvac_w,
        0.0,
        "a blackout must leave the residual category at zero"
    );
    let partial_temp = partial.latest_env().zones[0].temperature_c;
    let full_temp = full.latest_env().zones[0].temperature_c;
    assert!(
        (partial_temp - full_temp).abs() < 1e-9,
        "the residual must be suppressed with the real delivery under a blackout: \
         partial={partial_temp}, full={full_temp}"
    );
}

/// A battery-backed island keeps the real heater available but cannot supply
/// the grid-connected virtual remainder. The islanded real unit still runs;
/// only the residual is suppressed.
#[test]
fn an_island_suppresses_only_the_sequential_residual() {
    let (_dir, path) = home_with_heating_fraction("0.4");
    let (_full_dir, full_path) = home_with_heating_fraction("1.0");
    let build = |hpxml: &Path| {
        // The midnight January start keeps a heating load on every step of
        // the three-hour island comparison; by mid-morning the fixture's
        // internal gains can satisfy the zone and zero the real heater.
        let mut dwelling = Dwelling::from_config(config(hpxml, 1, 15, 0, 3, None))
            .expect("the partial-fraction dwelling builds");
        let battery_config = EquipmentConfig::from_typed(
            "Battery".to_string(),
            "Battery".to_string(),
            common::default_test_battery_config(),
        )
        .expect("the battery config builds");
        let mut battery = EquipmentRegistry::new()
            .create("Battery", battery_config.clone())
            .expect("the battery creates");
        battery
            .init(&battery_config, dwelling.latest_env())
            .expect("the battery initializes");
        dwelling
            .add_equipment(battery)
            .expect("the battery joins the roster");
        dwelling
    };
    let mut islanded = build(&path);

    islanded.step().expect("the grid-connected step succeeds");
    assert!(
        islanded
            .thermal_solver()
            .component_gains()
            .residual_ideal_hvac_w
            > 0.0
    );
    islanded.set_grid_voltage(0.0).expect("the outage applies");
    islanded.step().expect("the outage transfer step succeeds");
    let checkpoint = islanded.save_checkpoint().expect("the checkpoint saves");
    let mut grid_connected = build(&full_path);
    grid_connected
        .load_checkpoint(checkpoint)
        .expect("the checkpoint restores");
    grid_connected
        .set_grid_voltage(1.0)
        .expect("grid service applies");

    islanded.step().expect("the islanded step succeeds");
    grid_connected
        .step()
        .expect("the grid-connected reference step succeeds");

    assert!(islanded.latest_env().grid.islanded());
    let islanded_heat = thermal_output_w(&islanded, "Gas Furnace");
    let grid_connected_heat = thermal_output_w(&grid_connected, "Gas Furnace");
    assert!(
        islanded_heat > 0.0,
        "the island source must keep the real heater available"
    );
    assert!(grid_connected_heat > 0.0);
    assert!(
        (islanded_heat / grid_connected_heat - 0.4).abs() < 1e-9,
        "the islanded real unit must stay capped at its declared real share: \
         islanded={islanded_heat}, grid_connected={grid_connected_heat}"
    );
    assert_eq!(
        islanded
            .thermal_solver()
            .component_gains()
            .residual_ideal_hvac_w,
        0.0,
        "the virtual grid-connected share must stay off during the island"
    );
}

/// An unavailable heating period suppresses the virtual remainder with the
/// real heater instead of letting the residual serve the zone alone.
#[test]
fn unavailable_heating_suppresses_the_sequential_residual() {
    let (_dir, path) = home_with_heating_fraction("0.4");
    let xml = std::fs::read_to_string(&path).expect("the partial HPXML reads");
    let period = r#"<UnavailablePeriods>
        <UnavailablePeriod>
          <ColumnName>No Space Heating</ColumnName>
          <BeginMonth>1</BeginMonth>
          <BeginDayOfMonth>15</BeginDayOfMonth>
          <BeginHourOfDay>5</BeginHourOfDay>
          <EndMonth>1</EndMonth>
          <EndDayOfMonth>15</EndDayOfMonth>
          <EndHourOfDay>6</EndHourOfDay>
        </UnavailablePeriod>
      </UnavailablePeriods>"#;
    let edited = xml.replacen("</extension>", &format!("{period}</extension>"), 1);
    std::fs::write(&path, edited).expect("the unavailable-period HPXML writes");
    let mut dwelling = Dwelling::from_config(config(&path, 1, 15, 5, 1, None))
        .expect("the unavailable-period dwelling builds");

    dwelling
        .step()
        .expect("the unavailable heating step succeeds");

    assert_eq!(thermal_output_w(&dwelling, "Gas Furnace"), 0.0);
    assert_eq!(
        dwelling
            .thermal_solver()
            .component_gains()
            .residual_ideal_hvac_w,
        0.0
    );
}

/// The HPXML per-axis source-sequence rank the resolver computed reaches the
/// assembled equipment through the config sidecar in the exact
/// `get_hpxml_hvac_systems` order: the standalone cooling systems first (with
/// the central furnace sharing their distribution attached to the lead cooling
/// system), then the remaining non-backup heating systems, then the heat pumps
/// sorted by their separate backup reference. The sequential planner orders a
/// multi-system group by these ranks, so a resolver that ordered by HPXML
/// declaration or by `<PrimarySystems>` would move them.
#[test]
fn assembled_hvac_sequence_follows_the_hpxml_source_order() {
    let hpxml = fixture("base-hvac-multiple.xml");
    let dwelling =
        Dwelling::from_config(config(&hpxml, 1, 15, 5, 1, None)).expect("the dwelling builds");
    let rank = |name: &str| {
        dwelling
            .equipment()
            .iter()
            .find(|e| e.descriptor().name == name)
            .unwrap_or_else(|| {
                panic!(
                    "the dwelling carries '{name}'; available: {:?}",
                    dwelling
                        .equipment()
                        .iter()
                        .map(|e| e.descriptor().name.as_str())
                        .collect::<Vec<_>>()
                )
            })
            .hvac_sequence_rank()
            .unwrap_or_else(|| panic!("'{name}' carries a source rank"))
    };
    // `HeatingSystem2` is the central furnace paired with `CoolingSystem1` on
    // `HVACDistribution2`, so it leads the heating axis ahead of the unpaired
    // heating systems. `HeatPump3` is the declared primary but ranks last
    // among the heat pumps, after `HeatPump1` and `HeatPump2`.
    for (name, expected) in [
        ("Gas Furnace #1", 0),
        ("Electric Furnace", 1),
        ("Electric Boiler", 2),
        ("Gas Boiler", 3),
        ("Electric Baseboard", 4),
        ("Gas Furnace #2", 5),
        ("Gas Furnace #3", 6),
        ("ASHP Heater", 7),
        ("GSHP Heater", 8),
        ("MSHP Heater", 9),
    ] {
        assert_eq!(rank(name), expected, "heating source rank for '{name}'");
    }
    for (name, expected) in [
        ("Air Conditioner", 0),
        ("Room AC #1", 1),
        ("Room AC #2", 2),
        ("ASHP Cooler", 3),
        ("GSHP Cooler", 4),
        ("MSHP Cooler", 5),
    ] {
        assert_eq!(rank(name), expected, "cooling source rank for '{name}'");
    }
}

/// The `base.xml` sample home whose single furnace is replaced by three gas
/// furnaces sharing its distribution, with the given heating fractions. This
/// reproduces the `base-hvac-furnace-x3-dse.xml` composition (three furnaces
/// at `0.33`, `0.33`, `0.35`) without reading the untracked submodule file.
fn three_furnace_home(fractions: [&str; 3]) -> (tempfile::TempDir, PathBuf) {
    let base = std::fs::read_to_string(fixture("base.xml")).expect("base.xml reads");
    assert_eq!(
        base.matches("</HeatingSystem>").count(),
        1,
        "the single-furnace close anchor must be unique in the fixture"
    );
    let furnace = |id: &str, fraction: &str| {
        format!(
            "<HeatingSystem>\n              <SystemIdentifier id='{id}'/>\n              <DistributionSystem idref='HVACDistribution1'/>\n              <HeatingSystemType>\n                <Furnace/>\n              </HeatingSystemType>\n              <HeatingSystemFuel>natural gas</HeatingSystemFuel>\n              <HeatingCapacity>12000.0</HeatingCapacity>\n              <AnnualHeatingEfficiency>\n                <Units>AFUE</Units>\n                <Value>0.92</Value>\n              </AnnualHeatingEfficiency>\n              <FractionHeatLoadServed>{fraction}</FractionHeatLoadServed>\n            </HeatingSystem>"
        )
    };
    let edited = base
        .replacen(
            "<FractionHeatLoadServed>1.0</FractionHeatLoadServed>",
            &format!(
                "<FractionHeatLoadServed>{}</FractionHeatLoadServed>",
                fractions[0]
            ),
            1,
        )
        .replacen(
            "</HeatingSystem>",
            &format!(
                "</HeatingSystem>\n            {}\n            {}",
                furnace("HeatingSystem2", fractions[1]),
                furnace("HeatingSystem3", fractions[2]),
            ),
            1,
        );
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("home.xml");
    std::fs::write(&path, edited).expect("the edited HPXML writes");
    (dir, path)
}

/// The `base-hvac-furnace-x3-dse.xml` aggregate is `1.01`: three furnaces
/// whose declared fractions sum a hair above one must build without clamping,
/// and the sequential planner must order them by their HPXML source rank.
#[test]
fn a_1_01_heating_aggregate_is_accepted_without_clamping() {
    let (_dir, path) = three_furnace_home(["0.33", "0.33", "0.35"]);
    let dwelling = Dwelling::from_config(config(&path, 1, 15, 5, 1, None))
        .expect("a 1.01 heating aggregate must build");
    for (name, expected) in [
        ("Gas Furnace #1", 0),
        ("Gas Furnace #2", 1),
        ("Gas Furnace #3", 2),
    ] {
        let rank = dwelling
            .equipment()
            .iter()
            .find(|e| e.descriptor().name == name)
            .unwrap_or_else(|| panic!("the dwelling carries '{name}'"))
            .hvac_sequence_rank()
            .unwrap_or_else(|| panic!("'{name}' carries a source rank"));
        assert_eq!(rank, expected, "source rank for '{name}'");
    }
}

/// One hundredth above the maximum still fails closed, so the `1.01` boundary
/// is the accepted ceiling and not an open-ended tolerance.
#[test]
fn a_heating_aggregate_above_1_01_fails_the_build() {
    let (_dir, path) = three_furnace_home(["0.33", "0.33", "0.36"]);
    let err = Dwelling::from_config(config(&path, 1, 15, 5, 1, None))
        .err()
        .expect("a 1.02 heating aggregate must fail the build");
    let message = err.to_string();
    assert!(
        message.contains("sum to")
            && message.contains("above the maximum")
            && message.contains("FractionHeatLoadServed"),
        "the rejection must name the aggregate and the field: {message}"
    );
}

/// A sequential group's transient ideal-capacity mode is re-applied after a
/// checkpoint restore, so a resumed multi-system dwelling steps exactly as the
/// continuous run does. The mode is never serialized; the restore re-applies
/// it from the roster-frozen plan.
#[test]
fn sequential_group_checkpoint_round_trip_matches_the_continuous_run() {
    let hpxml = fixture("base-hvac-multiple.xml");
    // A fine timestep: at 3600 s the auto-ideal path would mask a lost
    // sequential mode, so the restore's re-application must be exercised at a
    // timestep where the mode is load-bearing.
    let mut continuous = Dwelling::from_config(config_at_res(&hpxml, 1, 15, 5, 3, None, 60))
        .expect("the dwelling builds");
    let mut resumed = Dwelling::from_config(config_at_res(&hpxml, 1, 15, 5, 3, None, 60))
        .expect("the dwelling builds");

    continuous.step().expect("the continuous run steps");
    let checkpoint = continuous.save_checkpoint().expect("checkpoint saves");
    resumed
        .load_checkpoint(checkpoint)
        .expect("checkpoint restores");

    for _ in 0..2 {
        continuous.step().expect("the continuous run steps on");
        resumed.step().expect("the resumed run steps");
    }

    let name = "ASHP Heater";
    assert_eq!(
        thermal_output_w(&continuous, name).to_bits(),
        thermal_output_w(&resumed, name).to_bits(),
        "the resumed sequential group must match the continuous run for '{name}'"
    );
    assert_eq!(
        electric_w(&continuous, name).to_bits(),
        electric_w(&resumed, name).to_bits(),
        "the resumed sequential group's metered draw must match for '{name}'"
    );
}

/// Rejecting an equipment blob rolls the old state back without discarding
/// the roster-derived sequential mode. The next fine-timestep step must match
/// an identical dwelling that was never offered the corrupt checkpoint.
#[test]
fn rejected_checkpoint_restore_preserves_sequential_mode() {
    let hpxml = fixture("base-hvac-multiple.xml");
    let mut offered = Dwelling::from_config(config_at_res(&hpxml, 1, 15, 5, 2, None, 60))
        .expect("the offered dwelling builds");
    let mut untouched = Dwelling::from_config(config_at_res(&hpxml, 1, 15, 5, 2, None, 60))
        .expect("the untouched dwelling builds");
    offered.step().expect("the offered dwelling steps");
    untouched.step().expect("the untouched dwelling steps");

    let mut rejected = offered.save_checkpoint().expect("the checkpoint saves");
    let state = rejected
        .equipment_states
        .iter_mut()
        .find(|state| state.name == "ASHP Heater")
        .expect("the checkpoint carries the sequential heat pump");
    state.blob[..4].copy_from_slice(&0u32.to_le_bytes());
    offered
        .load_checkpoint(rejected)
        .expect_err("the corrupt equipment version must be rejected");

    offered.step().expect("the offered dwelling steps on");
    untouched.step().expect("the untouched dwelling steps on");
    assert_eq!(
        thermal_output_w(&offered, "ASHP Heater").to_bits(),
        thermal_output_w(&untouched, "ASHP Heater").to_bits(),
        "a rejected restore must preserve the sequential delivery contract"
    );
    assert_eq!(
        electric_w(&offered, "ASHP Heater").to_bits(),
        electric_w(&untouched, "ASHP Heater").to_bits(),
        "a rejected restore must preserve the sequential metering contract"
    );
}

/// A partial-fraction `IdealHvac` in `Auto` mode at 60 s is load-bearing for
/// sequential restoration: Auto alone would be non-ideal below the 300 s
/// threshold, but the roster-frozen sequential mode forces ideal capacity
/// control, and a checkpoint restore must re-apply it.
#[test]
fn auto_ideal_hvac_sequential_mode_restores_bitwise_at_60s() {
    use hares_equipment::hvac::heating_config::IdealCapacityModeConfig;

    fn build(mode: IdealCapacityModeConfig) -> Dwelling {
        let (_dir, path) = home_with_both_fractions("0.0");
        let mut dwelling = Dwelling::from_config(config_at_res(&path, 1, 15, 5, 2, None, 60))
            .expect("the host dwelling builds");
        let config = EquipmentConfig::from_typed(
            "Ideal Heater".to_string(),
            "Ideal HVAC".to_string(),
            IdealHvacConfig {
                zone_id: Some(1),
                heating_capacity_w: Some(50_000.0),
                cooling_capacity_w: Some(50_000.0),
                fraction_heating_load_served: Some(0.4),
                fraction_cooling_load_served: Some(0.4),
                ideal_capacity_mode: Some(mode),
                setpoint: HvacSetpointConfig {
                    heating_setpoint_c: Some(30.0),
                    cooling_setpoint_c: Some(35.0),
                    ..HvacSetpointConfig::default()
                },
                ..Default::default()
            },
        )
        .expect("the ideal config builds");
        let mut equipment = EquipmentRegistry::new()
            .create("Ideal HVAC", config.clone())
            .expect("the ideal unit creates");
        equipment
            .init(&config, dwelling.latest_env())
            .expect("the ideal unit initializes");
        dwelling
            .add_equipment(equipment)
            .expect("the ideal unit joins the roster");
        dwelling
    }

    let mut continuous = build(IdealCapacityModeConfig::Auto);
    let mut explicit_on = build(IdealCapacityModeConfig::On);
    continuous.step().expect("the Auto dwelling steps");
    explicit_on.step().expect("the On dwelling steps");
    let auto_heat = thermal_output_w(&continuous, "Ideal Heater");
    assert!(auto_heat > 0.0, "the ideal unit must call for heat");
    assert_eq!(
        auto_heat.to_bits(),
        thermal_output_w(&explicit_on, "Ideal Heater").to_bits(),
        "Auto at 60 s must run ideal capacity through the sequential mode, matching On"
    );

    let checkpoint = continuous.save_checkpoint().expect("the checkpoint saves");
    let mut resumed = build(IdealCapacityModeConfig::Auto);
    resumed
        .load_checkpoint(checkpoint)
        .expect("the checkpoint restores into a fresh Auto dwelling");
    for _ in 0..2 {
        continuous.step().expect("the continuous step");
        resumed.step().expect("the resumed step");
        assert_eq!(
            thermal_output_w(&continuous, "Ideal Heater").to_bits(),
            thermal_output_w(&resumed, "Ideal Heater").to_bits(),
            "the restored Auto sequential unit must match the continuous thermal output"
        );
        assert_eq!(
            electric_w(&continuous, "Ideal Heater").to_bits(),
            electric_w(&resumed, "Ideal Heater").to_bits(),
            "the restored Auto sequential unit must match the continuous metering"
        );
    }

    let mut offered = build(IdealCapacityModeConfig::Auto);
    let mut untouched = build(IdealCapacityModeConfig::Auto);
    offered.step().expect("the offered dwelling steps");
    untouched.step().expect("the untouched dwelling steps");
    let mut rejected = offered.save_checkpoint().expect("the checkpoint saves");
    let state = rejected
        .equipment_states
        .iter_mut()
        .find(|state| state.name == "Ideal Heater")
        .expect("the checkpoint carries the ideal unit");
    state.blob[..4].copy_from_slice(&0u32.to_le_bytes());
    offered
        .load_checkpoint(rejected)
        .expect_err("the corrupt ideal equipment version must be rejected");
    offered.step().expect("the offered dwelling steps on");
    untouched.step().expect("the untouched dwelling steps on");
    assert_eq!(
        thermal_output_w(&offered, "Ideal Heater").to_bits(),
        thermal_output_w(&untouched, "Ideal Heater").to_bits(),
        "a rejected restore must preserve the Auto sequential delivery contract"
    );
    assert_eq!(
        electric_w(&offered, "Ideal Heater").to_bits(),
        electric_w(&untouched, "Ideal Heater").to_bits(),
        "a rejected restore must preserve the Auto sequential metering contract"
    );
}

/// The coordinated site pipeline executes the same sequential cascade and
/// residual injection as the legacy equipment pipeline.
#[test]
fn sequential_partial_fraction_matches_the_coordinated_pipeline() {
    let (_dir, path) = home_with_heating_fraction("0.4");
    let mut legacy = Dwelling::from_config(config(&path, 1, 15, 5, 1, None))
        .expect("the legacy dwelling builds");
    let mut coordinated_config = config(&path, 1, 15, 5, 1, None);
    coordinated_config
        .settings
        .sim_config
        .grid
        .site_export_limit_w = Some(0.0);
    let mut coordinated =
        Dwelling::from_config(coordinated_config).expect("the coordinated dwelling builds");

    legacy.step().expect("the legacy pipeline steps");
    coordinated.step().expect("the coordinated pipeline steps");

    assert_eq!(
        thermal_output_w(&legacy, "Gas Furnace").to_bits(),
        thermal_output_w(&coordinated, "Gas Furnace").to_bits(),
        "both pipelines must give the real heater the same sequential request"
    );
    assert_eq!(
        legacy
            .thermal_solver()
            .component_gains()
            .residual_ideal_hvac_w
            .to_bits(),
        coordinated
            .thermal_solver()
            .component_gains()
            .residual_ideal_hvac_w
            .to_bits(),
        "both pipelines must inject the same virtual remainder"
    );
}

/// The sequential cascade is timestep-invariant. The same multi-system
/// partial group runs at 60, 300, and 900 seconds: the primary delivers
/// through the sustained morning call without dropping out, and the partial
/// group's residual serves the unserved share, at every resolution. A control
/// regression that made the sequential mode or a member's share depend on the
/// timestep would show as the primary flapping (a single-step off between two
/// delivering steps) or the residual disappearing at one resolution but not
/// another.
#[test]
fn sequential_delivery_is_stable_across_fine_timesteps() {
    // The multi-system fixture ships every heating system at 0.1 (aggregate
    // 1.0, no residual); halving them leaves a partial group (aggregate 0.5)
    // whose 0.5 residual is live, so both the real and the virtual share are
    // exercised at every resolution.
    let base = std::fs::read_to_string(fixture("base-hvac-multiple.xml"))
        .expect("base-hvac-multiple.xml reads");
    let edited = base.replace(
        "<FractionHeatLoadServed>0.1</FractionHeatLoadServed>",
        "<FractionHeatLoadServed>0.05</FractionHeatLoadServed>",
    );
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("home.xml");
    std::fs::write(&path, edited).expect("the edited HPXML writes");

    for res in [60i64, 300, 900] {
        let mut dwelling = Dwelling::from_config(config_at_res(&path, 1, 15, 5, 3, None, res))
            .expect("the multi-system dwelling builds");
        let ramp_steps = (3600 / res) as usize;
        let mut delivered_every_step = true;
        let mut residual_seen = false;
        for _ in 0..ramp_steps {
            dwelling.step().expect("the dwelling steps");
            delivered_every_step &= thermal_output_w(&dwelling, "ASHP Heater") > 1.0;
            residual_seen |= dwelling
                .thermal_solver()
                .component_gains()
                .residual_ideal_hvac_w
                > 1.0;
        }
        assert!(
            delivered_every_step,
            "at {res} s the primary must not drop out of the sustained call"
        );
        assert!(
            residual_seen,
            "at {res} s the partial group's residual must serve the unserved share"
        );
    }
}

/// A same-step forced-off override suppresses both the real heater and its
/// virtual remainder. The residual must not become an unconditional ideal
/// system that keeps conditioning after demand response shuts the group off.
#[test]
fn forced_off_suppresses_the_sequential_residual() {
    let (_dir, path) = home_with_heating_fraction("0.4");
    let mut dwelling = Dwelling::from_config(config(&path, 1, 15, 5, 1, None))
        .expect("the partial-fraction dwelling builds");
    dwelling.apply_control(
        "Gas Furnace",
        ControlSignal::ModeOverride {
            mode: hares_types::OperatingMode::Off,
        },
    );

    dwelling.step().expect("the forced-off dwelling steps");

    assert_eq!(thermal_output_w(&dwelling, "Gas Furnace"), 0.0);
    assert_eq!(
        dwelling
            .thermal_solver()
            .component_gains()
            .residual_ideal_hvac_w,
        0.0
    );
}

/// A capacity-limited lead unit passes its unmet real load to the next
/// programmatic member. Removing the lead unit's capacity must not remove the
/// secondary's allocation: the cascade is driven by actual delivery, not by
/// clipping each member independently to its initial request.
#[test]
fn capacity_limited_primary_spills_remaining_load_to_secondary() {
    let mut cascade = two_baseboard_dwelling(3_000.0, 5_000.0, 30.0, 30.0);
    let mut locked_out = two_baseboard_dwelling(0.0, 5_000.0, 30.0, 30.0);
    cascade.step().expect("the capacity-limited cascade steps");
    locked_out.step().expect("the locked-out cascade steps");

    assert_eq!(thermal_output_w(&cascade, "Primary Baseboard"), 3_000.0);
    assert_eq!(
        thermal_output_w(&cascade, "Secondary Baseboard"),
        5_000.0,
        "the secondary must receive and saturate against the remaining load"
    );
    assert_eq!(thermal_output_w(&locked_out, "Primary Baseboard"), 0.0);
    assert_eq!(
        thermal_output_w(&locked_out, "Secondary Baseboard"),
        5_000.0,
        "a zero-capacity primary must spill the full real load to the secondary"
    );
}

/// Distinct member targets trigger a fresh shared-prefix solve. With identical
/// 21 C primaries and non-limiting capacities, a 19 C secondary must receive
/// less load than a 21 C secondary rather than inheriting the primary's solve.
#[test]
fn staged_setpoints_do_not_reuse_the_primary_load_for_the_secondary() {
    let mut staged = two_baseboard_dwelling(50_000.0, 50_000.0, 21.0, 19.0);
    let mut shared = two_baseboard_dwelling(50_000.0, 50_000.0, 21.0, 21.0);
    staged.step().expect("the staged-setpoint group steps");
    shared.step().expect("the shared-setpoint group steps");

    let staged_primary = thermal_output_w(&staged, "Primary Baseboard");
    assert!(staged_primary > 0.0, "the 21 C primary must call");
    assert_eq!(
        staged_primary.to_bits(),
        thermal_output_w(&shared, "Primary Baseboard").to_bits(),
        "the secondary target must not change the lead unit's solve"
    );
    let staged_secondary = thermal_output_w(&staged, "Secondary Baseboard");
    let shared_secondary = thermal_output_w(&shared, "Secondary Baseboard");
    assert!(
        staged_secondary < shared_secondary,
        "the 19 C secondary must use its own target solve: \
         staged={staged_secondary}, shared={shared_secondary}"
    );
}

/// A partial staged group whose lead unit is below its heating target still
/// covers the unserved share when its higher-target secondary calls. The
/// residual must follow the active solve, not the lead unit's wrong-sign load.
#[test]
fn staged_partial_group_activates_the_residual_from_the_calling_member() {
    let mut dwelling =
        two_baseboard_dwelling_with_fractions(50_000.0, 50_000.0, 18.0, 21.0, 0.3, 0.3);
    let initial_zone_c = dwelling.latest_env().zones[0].temperature_c;

    dwelling.step().expect("the staged partial group steps");

    assert_eq!(
        thermal_output_w(&dwelling, "Primary Baseboard"),
        0.0,
        "the lead unit's target is below the initial zone temperature {initial_zone_c}"
    );
    let secondary_heat = thermal_output_w(&dwelling, "Secondary Baseboard");
    assert!(
        secondary_heat > 0.0,
        "the secondary's higher target must call for heat"
    );
    let residual = dwelling
        .thermal_solver()
        .component_gains()
        .residual_ideal_hvac_w;
    let expected = secondary_heat * (0.4 / 0.6);
    assert!(
        (residual - expected).abs() < 1e-6 * expected.abs().max(1.0),
        "the 0.4 residual share must use the active secondary's solve: \
         secondary={secondary_heat}, residual={residual}, expected={expected}"
    );
}

/// A zero-share lead member must not consume the shared-target solve before
/// the active member can size the residual.
#[test]
fn zero_share_lead_with_the_same_target_does_not_suppress_the_residual() {
    let mut dwelling =
        two_baseboard_dwelling_with_fractions(50_000.0, 50_000.0, 21.0, 21.0, 0.0, 0.6);

    dwelling.step().expect("the partial group steps");

    assert_eq!(thermal_output_w(&dwelling, "Primary Baseboard"), 0.0);
    let secondary_heat = thermal_output_w(&dwelling, "Secondary Baseboard");
    assert!(secondary_heat > 0.0, "the secondary must call for heat");
    let residual = dwelling
        .thermal_solver()
        .component_gains()
        .residual_ideal_hvac_w;
    let expected = secondary_heat * (0.4 / 0.6);
    assert!(
        (residual - expected).abs() < 1e-6 * expected.abs().max(1.0),
        "the active member's cached solve must still size the residual: \
         secondary={secondary_heat}, residual={residual}, expected={expected}"
    );
}

/// The multi-system fixture declares a 0.9999 cooling aggregate. Its 0.0001
/// virtual remainder is small but physically meaningful and must not be
/// suppressed by a minimum-fraction threshold, nor inflated into a full
/// allocation: whenever the real cooling systems deliver, the residual is
/// present and stays a tiny share of the real zone sensible delivery.
#[test]
fn small_cooling_residual_is_not_suppressed() {
    let base = std::fs::read_to_string(fixture("base-hvac-multiple.xml"))
        .expect("base-hvac-multiple.xml reads");
    let edited = base
        .replace(
            "<SetpointTempHeatingSeason>68.0</SetpointTempHeatingSeason>",
            "<SetpointTempHeatingSeason>50.0</SetpointTempHeatingSeason>",
        )
        .replace(
            "<SetpointTempCoolingSeason>78.0</SetpointTempCoolingSeason>",
            "<SetpointTempCoolingSeason>60.0</SetpointTempCoolingSeason>",
        );
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("home.xml");
    std::fs::write(&path, edited).expect("the edited HPXML writes");
    let mut dwelling = Dwelling::from_config(config(&path, 7, 20, 0, 24, None))
        .expect("the multi-system dwelling builds");

    let mut active_steps = 0usize;
    for _ in 0..24 {
        dwelling.step().expect("the multi-system dwelling steps");
        let gains = dwelling.thermal_solver().component_gains();
        let real_cooling_w = gains.hvac_cooling_w;
        if real_cooling_w < 0.0 {
            active_steps += 1;
            let residual = gains.residual_ideal_hvac_w;
            assert!(
                residual < 0.0,
                "active real cooling must be accompanied by the 0.0001 residual share"
            );
            assert!(
                residual.abs() < 1e-3 * real_cooling_w.abs(),
                "the residual must stay the tiny 0.0001 share of the solved load, \
                 not a full allocation: real={real_cooling_w}, residual={residual}"
            );
        }
    }
    assert!(
        active_steps > 0,
        "the multi-system fixture must call for cooling over the July day; zone={:?}",
        dwelling.latest_env().zones[0].temperature_c
    );
}

/// A partial-fraction ideal unit is real roster equipment too: its static
/// fraction must reach the sequential request and virtual remainder rather
/// than being dropped because the same equipment serves both axes.
#[test]
fn partial_ideal_hvac_receives_its_sequential_share_and_residual() {
    let build = |fraction: f64| {
        // Both host fractions are zero: the ideal unit serves both axes, so a
        // non-zero host fraction on either would over-declare that axis.
        let (_dir, path) = home_with_both_fractions("0.0");
        let mut dwelling = Dwelling::from_config(config(&path, 1, 15, 5, 1, None))
            .expect("the host dwelling builds");
        let config = EquipmentConfig::from_typed(
            "Ideal Heater".to_string(),
            "Ideal HVAC".to_string(),
            IdealHvacConfig {
                zone_id: Some(1),
                heating_capacity_w: Some(50_000.0),
                cooling_capacity_w: Some(50_000.0),
                fraction_heating_load_served: Some(fraction),
                fraction_cooling_load_served: Some(fraction),
                ideal_capacity_mode: Some(
                    hares_equipment::hvac::heating_config::IdealCapacityModeConfig::On,
                ),
                setpoint: HvacSetpointConfig {
                    heating_setpoint_c: Some(30.0),
                    cooling_setpoint_c: Some(35.0),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("the ideal config builds");
        let mut equipment = EquipmentRegistry::new()
            .create("Ideal HVAC", config.clone())
            .expect("the ideal unit creates");
        equipment
            .init(&config, dwelling.latest_env())
            .expect("the ideal unit initializes");
        dwelling
            .add_equipment(equipment)
            .expect("the ideal unit joins the roster");
        dwelling
    };
    let mut partial = build(0.4);
    let mut full = build(1.0);
    partial.step().expect("the partial ideal dwelling steps");
    full.step().expect("the full ideal dwelling steps");

    let full_heat = thermal_output_w(&full, "Ideal Heater");
    assert!(full_heat > 0.0, "the ideal fixture must call for heat");
    assert_scales_by(
        thermal_output_w(&partial, "Ideal Heater"),
        full_heat,
        0.4,
        "ideal sequential heating",
    );
    assert!(
        partial
            .thermal_solver()
            .component_gains()
            .residual_ideal_hvac_w
            > 0.0,
        "the partial ideal unit must activate its virtual remainder"
    );
}

/// A both-axis unit whose cooling axis uses the single-system fast path must
/// still cool when its heating axis belongs to a sequential group.
#[test]
fn dual_axis_unit_with_one_bypassed_axis_still_serves_that_axis() {
    let (_dir, path) = home_with_heating_fraction("0.0");
    let mut dwelling =
        Dwelling::from_config(config(&path, 7, 20, 0, 24, None)).expect("the host dwelling builds");
    dwelling
        .remove_equipment("Air Conditioner")
        .expect("the host cooling system leaves the ideal unit alone on cooling");
    let config = EquipmentConfig::from_typed(
        "Ideal Heater".to_string(),
        "Ideal HVAC".to_string(),
        IdealHvacConfig {
            zone_id: Some(1),
            heating_capacity_w: Some(50_000.0),
            cooling_capacity_w: Some(50_000.0),
            fraction_heating_load_served: Some(1.0),
            fraction_cooling_load_served: Some(1.0),
            ideal_capacity_mode: Some(
                hares_equipment::hvac::heating_config::IdealCapacityModeConfig::On,
            ),
            setpoint: HvacSetpointConfig {
                heating_setpoint_c: Some(15.0),
                cooling_setpoint_c: Some(20.0),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .expect("the ideal config builds");
    let mut equipment = EquipmentRegistry::new()
        .create("Ideal HVAC", config.clone())
        .expect("the ideal unit creates");
    equipment
        .init(&config, dwelling.latest_env())
        .expect("the ideal unit initializes");
    dwelling
        .add_equipment(equipment)
        .expect("the ideal unit joins the roster");

    let mut cooled = false;
    for _ in 0..24 {
        dwelling.step().expect("the mixed-plan dwelling steps");
        cooled |= thermal_output_w(&dwelling, "Ideal Heater") < 0.0;
    }
    assert!(
        cooled,
        "the heating group must not consume the ideal unit's bypassed cooling call"
    );
}

/// A `fraction_load_served` override supplied through the dwelling's
/// override channel reaches the assembled furnace: the run draws the
/// fraction of the input the same run draws with no override. This is the
/// override end of the same path the HPXML document drives.
#[test]
fn fraction_load_served_override_scales_the_assembled_heater() {
    let mut baseline = Dwelling::from_config(config(&fixture("base.xml"), 1, 15, 5, 1, None))
        .expect("the baseline dwelling builds");
    let mut overridden = Dwelling::from_config(config(
        &fixture("base.xml"),
        1,
        15,
        5,
        1,
        Some(serde_json::json!({"Gas Furnace": {"fraction_load_served": 0.4}})),
    ))
    .expect("the overridden dwelling builds");
    baseline.step().expect("the baseline dwelling steps");
    overridden.step().expect("the overridden dwelling steps");

    let baseline_thermal = thermal_output_w(&baseline, "Gas Furnace");
    let overridden_thermal = thermal_output_w(&overridden, "Gas Furnace");
    assert!(
        baseline_thermal > 0.0,
        "the baseline furnace must deliver heat in the January window"
    );
    let ratio = overridden_thermal / baseline_thermal;
    assert!(
        (ratio - 0.4).abs() < 1e-6,
        "the 0.4 fraction_load_served override must scale the assembled furnace's output: \
         baseline={baseline_thermal}, overridden={overridden_thermal}, ratio={ratio}"
    );
}

/// A partial `FractionCoolLoadServed` Room AC assembled from the real
/// ResStock home conserves the First Law at its first cooling step: served
/// sensible cooling, latent (moisture) cooling, and delivered thermal output
/// scale by the declared fraction. Metered electricity remains the unit's own
/// part-load draw rather than an artificially divided full-load draw. The two
/// dwellings start from the same state, so the thermal ratios isolate the
/// fraction.
///
/// The step runs through the production pipeline, which validates each
/// successful HVAC step with `verify_equipment_thermal_consistency`: a
/// served thermal port that disagreed with the equipment's own
/// `CoreOutput.flows.thermal_output_w` would fail the step. Neither coil COP
/// nor delivered cooling per metered watt may be inflated by `1 / sf`.
#[test]
fn partial_fraction_room_ac_conserves_served_cooling_and_moisture() {
    let (_full_dir, full_path) = resstock_home_with_cooling_fraction("1.0");
    let (_partial_dir, partial_path) = resstock_home_with_cooling_fraction("0.4");

    let mut full = Dwelling::from_config(config(&full_path, 7, 20, 0, 24, None))
        .expect("the full-fraction dwelling builds");
    let mut partial = Dwelling::from_config(config(&partial_path, 7, 20, 0, 24, None))
        .expect("the partial-fraction dwelling builds");

    for _ in 0..24 {
        let pre_full = full.latest_env().zones[0].clone();
        let pre_partial = partial.latest_env().zones[0].clone();
        full.step().expect("the full-fraction dwelling steps");
        partial.step().expect("the partial-fraction dwelling steps");
        let full_electric = electric_w(&full, "Room AC");
        if full_electric == 0.0 {
            continue;
        }

        assert_eq!(
            pre_full, pre_partial,
            "the twin dwellings must enter their first active cooling step from the same state"
        );
        let full_flows = core_output(&full, "Room AC");
        let partial_flows = core_output(&partial, "Room AC");
        let full_thermal = full_flows
            .flows
            .thermal_output_w
            .expect("the Room AC publishes thermal output");
        let full_sensible = full_flows
            .flows
            .sensible_cooling_w
            .expect("the Room AC publishes sensible cooling");
        let full_latent = full_flows
            .flows
            .latent_cooling_w
            .expect("the Room AC publishes latent cooling");
        assert!(
            full_thermal < 0.0 && full_latent < 0.0,
            "the full-fraction Room AC must deliver cooling and condense moisture at its first \
             cooling step: thermal={full_thermal}, latent={full_latent}"
        );

        assert_scales_by(
            partial_flows.flows.thermal_output_w.unwrap(),
            full_thermal,
            0.4,
            "delivered thermal output",
        );
        assert_scales_by(
            partial_flows.flows.sensible_cooling_w.unwrap(),
            full_sensible,
            0.4,
            "served sensible cooling",
        );
        assert_scales_by(
            partial_flows.flows.latent_cooling_w.unwrap(),
            full_latent,
            0.4,
            "served latent cooling",
        );
        // The metered electricity is not scaled by `1 / sf`: the partial
        // unit's draw is its own part-load draw, at or above the proportional
        // floor (part-load degradation can only raise the input per delivered
        // watt) and below the full-fraction draw.
        let partial_electric = electric_w(&partial, "Room AC");
        assert!(
            partial_electric < full_electric,
            "the partial Room AC must draw less than the full-fraction one: \
             full={full_electric}, partial={partial_electric}"
        );
        assert!(
            partial_electric >= 0.4 * full_electric - 1e-9,
            "the partial Room AC must not draw below its served share: \
             full={full_electric}, partial={partial_electric}"
        );

        let full_cop = full_flows
            .performance
            .cop
            .expect("the Room AC publishes a COP while cooling");
        let partial_cop = partial_flows
            .performance
            .cop
            .expect("the partial Room AC publishes a COP while cooling");
        // The delivered cooling per metered watt must not be inflated by
        // `1 / sf`: the partial's delivered COP stays at or below the full's.
        let full_delivered_cop = -full_thermal / full_electric;
        let partial_delivered_cop =
            -partial_flows.flows.thermal_output_w.unwrap() / partial_electric;
        assert!(
            partial_delivered_cop <= full_delivered_cop + 1e-9,
            "the partial Room AC's delivered COP must not be inflated: \
             full={full_delivered_cop}, partial={partial_delivered_cop}"
        );
        assert!(
            partial_cop <= full_cop + 1e-9,
            "the partial Room AC's coil COP must not be inflated: \
             full={full_cop}, partial={partial_cop}"
        );

        // The unserved 0.6 share condenses against the 10 C ideal supply air:
        // its sensible share is the unserved fraction of the full solved
        // net-sensible load, and its latent share removes exactly the moisture
        // the moisture solver attributes to it, without double counting the
        // served coil.
        let residual_sensible_w = partial
            .thermal_solver()
            .component_gains()
            .residual_ideal_hvac_w;
        assert!(
            residual_sensible_w < 0.0,
            "the partial cooling residual must deliver sensible cooling: \
             residual={residual_sensible_w}"
        );
        let expected_residual_sensible_w = 0.6 * full_sensible;
        assert!(
            (residual_sensible_w - expected_residual_sensible_w).abs()
                <= 1e-9 * expected_residual_sensible_w.abs(),
            "the residual sensible share must be the unserved 0.6 of the solved net-sensible load: \
             residual={residual_sensible_w}, expected={expected_residual_sensible_w}, \
             full_sensible={full_sensible}, full_latent={full_latent}, full_thermal={full_thermal}"
        );
        let pressure_pa = partial.latest_env().weather.pressure_pa();
        let residual_latent_w = expected_residual_latent_w(
            residual_sensible_w,
            pre_partial.temperature_c,
            pre_partial.humidity_ratio,
            pressure_pa,
        );
        assert!(
            residual_latent_w < 0.0,
            "the residual sensible cooling must condense moisture: \
             latent={residual_latent_w}"
        );

        // Derive the non-HVAC latent power (occupants, appliances, and the
        // thermal domain's infiltration coupling) from the full-fraction
        // twin's own moisture balance, then predict the partial twin's
        // committed humidity ratio from its served coil latent plus the
        // residual condensation. Both twins share the same non-HVAC sources
        // on this step, so a missing residual latent would break the match.
        let dt_s = partial.latest_env().time_step_secs();
        let (full_payload_latent_w, full_m_dot_inf, full_w_outdoor) =
            thermal_moisture_coupling(&full, ZoneId(1));
        let (partial_payload_latent_w, partial_m_dot_inf, partial_w_outdoor) =
            thermal_moisture_coupling(&partial, ZoneId(1));
        assert!(
            partial_m_dot_inf > 0.0,
            "the ResStock home must exercise the semi-implicit moisture branch"
        );
        let full_zone_after = &full.latest_env().zones[0];
        let full_total_latent_w = total_latent_w_from_humidity_change(
            &pre_full,
            full_zone_after,
            pressure_pa,
            dt_s,
            full_m_dot_inf,
            full_w_outdoor,
        );
        let common_non_hvac_latent_w = full_total_latent_w - full_latent - full_payload_latent_w;

        let partial_zone_after = &partial.latest_env().zones[0];
        let partial_served_latent_w = partial_flows
            .flows
            .latent_cooling_w
            .expect("the partial Room AC publishes latent cooling");
        let total_latent_with_residual_w = partial_served_latent_w
            + residual_latent_w
            + partial_payload_latent_w
            + common_non_hvac_latent_w;
        let predicted_humidity_ratio = expected_zone_humidity_after_step(
            &pre_partial,
            partial_zone_after.temperature_c,
            pressure_pa,
            dt_s,
            total_latent_with_residual_w,
            partial_m_dot_inf,
            partial_w_outdoor,
        );
        assert!(
            (partial_zone_after.humidity_ratio - predicted_humidity_ratio).abs() < 1e-10,
            "the partial cooling step must conserve the residual's moisture removal: \
             actual={}, predicted={}, residual_latent={residual_latent_w}",
            partial_zone_after.humidity_ratio,
            predicted_humidity_ratio
        );
        let predicted_without_residual_ratio = expected_zone_humidity_after_step(
            &pre_partial,
            partial_zone_after.temperature_c,
            pressure_pa,
            dt_s,
            total_latent_with_residual_w - residual_latent_w,
            partial_m_dot_inf,
            partial_w_outdoor,
        );
        assert!(
            (partial_zone_after.humidity_ratio - predicted_without_residual_ratio).abs() > 1e-6,
            "omitting the residual latent share must visibly break the moisture balance: \
             actual={}, without_residual={predicted_without_residual_ratio}",
            partial_zone_after.humidity_ratio
        );
        return;
    }
    panic!("the full-fraction Room AC must draw power over the July day");
}

/// The cooling residual is a phase-level virtual contribution, not part of
/// the next thermal equipment's observed step. The idle baseboard steps after
/// the Room AC, so its observed thermal contribution must be empty rather than
/// carrying the residual's sensible and latent heat.
#[cfg(feature = "observe")]
#[test]
fn cooling_residual_is_not_attributed_to_the_next_equipment_observation() {
    let (_dir, mut dwelling) = synthetic_partial_room_ac_dwelling(0.0);
    let config = EquipmentConfig::from_typed(
        "Idle Baseboard".to_string(),
        "Electric Baseboard".to_string(),
        ElectricBaseboardConfig {
            zone_id: Some(1),
            capacity_w: 5_000.0,
            eir: 1.0,
            setpoint: HvacSetpointConfig {
                heating_setpoint_c: Some(5.0),
                cooling_setpoint_c: Some(35.0),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .expect("the idle baseboard config builds");
    let mut baseboard = EquipmentRegistry::new()
        .create("Electric Baseboard", config.clone())
        .expect("the idle baseboard creates");
    baseboard
        .init(&config, dwelling.latest_env())
        .expect("the idle baseboard initializes");
    dwelling
        .add_equipment(baseboard)
        .expect("the idle baseboard joins the roster");

    dwelling.enable_observer(1);
    dwelling
        .step()
        .expect("the observed partial cooling step runs");
    let residual_sensible_w = dwelling
        .thermal_solver()
        .component_gains()
        .residual_ideal_hvac_w;
    assert!(
        residual_sensible_w < 0.0,
        "the observed step must inject a sensible cooling residual: {residual_sensible_w}"
    );
    let snapshots = dwelling.drain_observations();
    let equipment = &snapshots[0]
        .phases
        .post_thermal_equipment
        .as_ref()
        .expect("the thermal phase is captured")
        .equipment;
    let baseboard_observation = equipment
        .iter()
        .find(|observation| observation.name == "Idle Baseboard")
        .expect("the idle baseboard is observed after the Room AC");
    assert!(
        baseboard_observation.contribution.thermal.is_empty(),
        "the cooling residual leaked into the next equipment observation: {:?}",
        baseboard_observation.contribution.thermal
    );
}

/// Both `HumiditySolver` branches - the explicit no-infiltration branch and
/// the semi-implicit infiltration-coupled branch - conserve the residual
/// cooling latent exactly: the zone moisture change matches the served coil's
/// latent plus the `10 C` residual condensation with no double counting, and
/// omitting the residual share would materially change the result.
#[test]
fn partial_cooling_residual_conserves_moisture_in_both_humidity_solver_branches() {
    for (infiltration_ach, expects_semi_implicit) in [(0.0, false), (0.5, true)] {
        let (_dir, mut dwelling) = synthetic_partial_room_ac_dwelling(infiltration_ach);
        let pre_zone = dwelling.latest_env().zones[0].clone();
        let pressure_pa = dwelling.latest_env().weather.pressure_pa();
        let dt_s = dwelling.latest_env().time_step_secs();

        dwelling.step().expect("the partial cooling dwelling steps");

        let ac_latent_w = core_output(&dwelling, "Room AC")
            .flows
            .latent_cooling_w
            .expect("the Room AC publishes latent cooling");
        assert!(
            ac_latent_w < 0.0,
            "the served Room AC must condense moisture: latent={ac_latent_w}"
        );
        let residual_sensible_w = dwelling
            .thermal_solver()
            .component_gains()
            .residual_ideal_hvac_w;
        assert!(
            residual_sensible_w < 0.0,
            "the partial cooling residual must deliver sensible cooling: \
             residual={residual_sensible_w}"
        );
        let residual_latent_w = expected_residual_latent_w(
            residual_sensible_w,
            pre_zone.temperature_c,
            pre_zone.humidity_ratio,
            pressure_pa,
        );
        assert!(
            residual_latent_w < 0.0,
            "the residual sensible cooling must condense moisture: \
             latent={residual_latent_w}"
        );

        let (payload_latent_w, m_dot_inf_kg_s, w_outdoor) =
            thermal_moisture_coupling(&dwelling, ZoneId(1));
        assert_eq!(
            m_dot_inf_kg_s > 0.0,
            expects_semi_implicit,
            "infiltration {infiltration_ach} ACH must select the expected moisture branch: \
             m_dot_inf={m_dot_inf_kg_s}"
        );
        let post_zone = &dwelling.latest_env().zones[0];
        let total_latent_w = ac_latent_w + residual_latent_w + payload_latent_w;
        let expected_humidity_ratio = expected_zone_humidity_after_step(
            &pre_zone,
            post_zone.temperature_c,
            pressure_pa,
            dt_s,
            total_latent_w,
            m_dot_inf_kg_s,
            w_outdoor,
        );
        let w_sat = humidity_ratio_from_tdp(post_zone.temperature_c, pressure_pa);
        assert!(
            expected_humidity_ratio > 0.0 && expected_humidity_ratio < w_sat,
            "the expected moisture state must sit inside the physical clamp range"
        );
        assert!(
            (post_zone.humidity_ratio - expected_humidity_ratio).abs() < 1e-11,
            "infiltration {infiltration_ach} ACH must conserve the residual latent: \
             actual={}, expected={expected_humidity_ratio}, residual_latent={residual_latent_w}",
            post_zone.humidity_ratio
        );
        let without_residual = expected_zone_humidity_after_step(
            &pre_zone,
            post_zone.temperature_c,
            pressure_pa,
            dt_s,
            total_latent_w - residual_latent_w,
            m_dot_inf_kg_s,
            w_outdoor,
        );
        assert!(
            (post_zone.humidity_ratio - without_residual).abs() > 1e-6,
            "infiltration {infiltration_ach} ACH: omitting the residual latent must change \
             the zone moisture materially: actual={}, without_residual={without_residual}",
            post_zone.humidity_ratio
        );
    }
}

/// The residual reads psychrometric state and writes moisture by `ZoneId`,
/// not by positional coincidence between the environment and port vectors.
/// An attic-sited water heater puts Zone 2 before the conditioned zone in the
/// thermal port table, while the environment keeps its canonical zone order.
#[test]
fn cooling_residual_uses_served_zone_state_across_port_and_environment_ordering() {
    let base = std::fs::read_to_string(fixture("base.xml")).expect("base.xml reads");
    let edited = base
        .replace(
            "<FractionCoolLoadServed>1.0</FractionCoolLoadServed>",
            "<FractionCoolLoadServed>0.4</FractionCoolLoadServed>",
        )
        .replace(
            "<SetpointTempCoolingSeason>78.0</SetpointTempCoolingSeason>",
            "<SetpointTempCoolingSeason>60.0</SetpointTempCoolingSeason>",
        )
        .replace(
            "<AirLeakage>3.0</AirLeakage>",
            "<AirLeakage>0.0</AirLeakage>",
        );
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("home.xml");
    std::fs::write(&path, edited).expect("the partial-cooling HPXML writes");
    let config = config(
        &path,
        7,
        20,
        0,
        24,
        Some(serde_json::json!({
            "Air Conditioner": {"duct": {"dse_cool": 1.0, "duct_zone_id": null}}
        })),
    );
    let mut baseline = Dwelling::from_config(config.clone()).expect("the baseline dwelling builds");
    let mut builder =
        DwellingBlueprintBuilder::from_config(config).expect("the reordered blueprint builds");

    let names = builder
        .equipment_names()
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let specs = names
        .into_iter()
        .map(|name| {
            builder
                .remove_equipment(&name)
                .expect("the original equipment leaves the blueprint")
        })
        .collect::<Vec<_>>();
    let water_heater = specs
        .iter()
        .position(|spec| spec.name == "Electric Resistance Water Heater")
        .expect("the water heater is present");
    let mut attic = specs[water_heater].clone();
    attic.system_id = None;
    attic.instance_name = Some("Attic Water Heater".to_string());
    attic.parameters.clear();
    attic.typed_overrides.clear();
    attic.zip_params = None;
    attic.distribution_system_idref = None;
    attic.primary_role = None;
    attic.hvac_sequence_rank = None;
    attic.zone_key = None;
    let mut wh_config = attic
        .typed_config
        .as_ref()
        .expect("the water heater carries a typed config")
        .typed::<hares_equipment::ElectricResistanceWaterHeaterConfig>()
        .expect("the water heater typed config reads");
    wh_config.zone_id = Some(2);
    // Keep the ordering probe thermally neutral: a tiny positive jacket UA is
    // accepted by init and contributes no meaningful heat to Zone 2.
    wh_config.ua_w_per_k = Some(1.0e-12);
    attic.typed_config = Some(
        EquipmentConfig::from_typed(
            "Attic Water Heater".to_string(),
            "Electric Resistance Water Heater".to_string(),
            wh_config,
        )
        .expect("the attic water heater config builds"),
    );

    // Zone 2 is declared first and has no humidity port. Zone 1 therefore has
    // thermal slot 1 but humidity slot 0, while remaining environment zone 0.
    builder
        .add_equipment_spec(attic)
        .expect("the attic-only thermal declaration leads the roster");
    for spec in specs {
        builder
            .add_equipment_spec(spec)
            .expect("the remaining equipment rejoins in its original order");
    }
    let mut reordered = builder.build().expect("the reordered dwelling builds");
    assert_eq!(
        reordered
            .latest_env()
            .zones
            .iter()
            .take(2)
            .map(|zone| zone.id)
            .collect::<Vec<_>>(),
        [ZoneId(1), ZoneId(2)]
    );
    let mut thermal_order = Vec::new();
    let mut humidity_order = Vec::new();
    for declaration in reordered
        .equipment()
        .iter()
        .flat_map(|equipment| equipment.ports())
    {
        let order = match declaration.port_type {
            hares_types::PortType::Thermal => &mut thermal_order,
            hares_types::PortType::Humidity => &mut humidity_order,
            _ => continue,
        };
        let zone = declaration.zone.expect("zone ports name a zone");
        if !order.contains(&zone) {
            order.push(zone);
        }
    }
    assert_eq!(thermal_order, [ZoneId(2), ZoneId(1)]);
    assert_eq!(
        humidity_order,
        [ZoneId(1)],
        "Zone 1 must be the only humidity accumulator so thermal slot 1 cannot index it"
    );

    for _ in 0..24 {
        let pre_zone = baseline.latest_env().zones[0].clone();
        let pressure_pa = baseline.latest_env().weather.pressure_pa();
        baseline.step().expect("the baseline dwelling steps");
        reordered.step().expect("the reordered dwelling steps");

        let baseline_latent_w = core_output(&baseline, "Air Conditioner")
            .flows
            .latent_cooling_w
            .unwrap_or(0.0);
        assert_eq!(
            core_output(&reordered, "Air Conditioner")
                .flows
                .latent_cooling_w
                .unwrap_or(0.0)
                .to_bits(),
            baseline_latent_w.to_bits(),
            "port ordering must not change the real coil's latent delivery"
        );
        let baseline_residual_w = baseline
            .thermal_solver()
            .component_gains()
            .residual_ideal_hvac_w;
        assert_eq!(
            reordered
                .thermal_solver()
                .component_gains()
                .residual_ideal_hvac_w
                .to_bits(),
            baseline_residual_w.to_bits(),
            "port ordering must not change residual sensible delivery"
        );
        for (reordered_zone, baseline_zone) in reordered
            .latest_env()
            .zones
            .iter()
            .zip(&baseline.latest_env().zones)
        {
            assert_eq!(reordered_zone.id, baseline_zone.id);
            let humidity_delta =
                (reordered_zone.humidity_ratio - baseline_zone.humidity_ratio).abs();
            assert!(
                humidity_delta < 1e-11,
                "port ordering must not change zone {:?}'s committed moisture: \
                 reordered={}, baseline={}, delta={humidity_delta}",
                reordered_zone.id,
                reordered_zone.humidity_ratio,
                baseline_zone.humidity_ratio,
            );
        }

        if baseline_latent_w < 0.0
            && baseline_residual_w < 0.0
            && pre_zone.temperature_c > 10.0 + 1e-5
            && pre_zone.humidity_ratio > humidity_ratio_from_tdp(10.0, pressure_pa)
        {
            let (_, m_dot_inf_kg_s, _) = thermal_moisture_coupling(&reordered, ZoneId(1));
            assert_eq!(
                m_dot_inf_kg_s, 0.0,
                "the comparison must exercise the explicit moisture branch"
            );
            return;
        }
    }
    panic!("the July day must produce an active condensing residual");
}

/// A partial `FractionHeatLoadServed` air-source heat pump assembled from the
/// multi-system HPXML document serves its declared share of the heating load:
/// at half the declared fraction it delivers half the heat, and the delivered
/// heat per metered watt is not inflated by `1 / sf`.
///
/// The air-source heater is isolated as the only heating contributor (the
/// other heaters declare a zero fraction) so the ratio isolates its declared
/// fraction while the `(zone, axis)` aggregate stays valid. Both fractions are
/// kept below the unit's capacity so the comparison is not capacity-limited.
/// The step runs through the production pipeline, so
/// `verify_equipment_thermal_consistency` validates the served thermal port
/// against the equipment's own `CoreOutput`.
#[test]
fn partial_fraction_heat_pump_heating_conserves_served_heat() {
    let hpxml = fixture("base-hvac-multiple.xml");
    let mut low = Dwelling::from_config(config(&hpxml, 1, 15, 20, 1, asph_only_overrides(0.2)))
        .expect("the low-fraction dwelling builds");
    let mut high = Dwelling::from_config(config(&hpxml, 1, 15, 20, 1, asph_only_overrides(0.4)))
        .expect("the high-fraction dwelling builds");
    low.step().expect("the low-fraction dwelling steps");
    high.step().expect("the high-fraction dwelling steps");

    let high_flows = core_output(&high, "ASHP Heater");
    let low_flows = core_output(&low, "ASHP Heater");
    let high_thermal = high_flows
        .flows
        .thermal_output_w
        .expect("the ASHP heater publishes thermal output");
    assert!(
        high_thermal > 0.0,
        "the higher-fraction ASHP heater must deliver heat in the January window"
    );

    assert_scales_by(
        low_flows.flows.thermal_output_w.unwrap(),
        high_thermal,
        0.5,
        "delivered thermal output",
    );

    // The metered electricity is not inflated by `1 / sf`: the lower draw is
    // at or above the proportional floor and below the higher draw.
    let high_electric = electric_w(&high, "ASHP Heater");
    let low_electric = electric_w(&low, "ASHP Heater");
    assert!(
        low_electric < high_electric,
        "the lower-fraction ASHP must draw less: high={high_electric}, low={low_electric}"
    );
    assert!(
        low_electric >= 0.5 * high_electric - 1e-9,
        "the lower-fraction ASHP must not draw below its served share: \
         high={high_electric}, low={low_electric}"
    );

    let high_cop = high_flows
        .performance
        .cop
        .expect("the ASHP heater publishes a COP while heating");
    let low_cop = low_flows
        .performance
        .cop
        .expect("the partial ASHP heater publishes a COP while heating");
    let high_delivered_cop = high_thermal / high_electric;
    let low_delivered_cop = low_flows.flows.thermal_output_w.unwrap() / low_electric;
    assert!(
        low_delivered_cop <= high_delivered_cop + 1e-9,
        "the lower-fraction ASHP's delivered COP must not be inflated: \
         high={high_delivered_cop}, low={low_delivered_cop}"
    );
    assert!(
        low_cop <= high_cop + 1e-9,
        "the lower-fraction ASHP's coil COP must not be inflated: \
         high={high_cop}, low={low_cop}"
    );
}

/// The multi-system HPXML document's simple (non-heat-pump) heaters, whose
/// typed configs carry the generic `fraction_load_served` field.
const SIMPLE_HEATERS: [&str; 7] = [
    "Electric Furnace",
    "Gas Furnace #1",
    "Electric Boiler",
    "Gas Boiler",
    "Electric Baseboard",
    "Gas Furnace #2",
    "Gas Furnace #3",
];

/// The multi-system HPXML document's heat-pump heaters other than the
/// air-source unit, whose typed configs carry `fraction_heating_load_served`.
const OTHER_HEAT_PUMPS: [&str; 2] = ["GSHP Heater", "MSHP Heater"];

/// Overrides isolating the air-source heater at `asph_fraction`: the other
/// heaters serve a zero declared fraction and the ASHP's backup element is
/// disabled, so the ASHP is the only heating contributor.
fn asph_only_overrides(asph_fraction: f64) -> Option<serde_json::Value> {
    let mut map = serde_json::Map::new();
    map.insert(
        "ASHP Heater".to_string(),
        serde_json::json!({
            "fraction_heating_load_served": asph_fraction,
            "backup_capacity_w": 0.0,
            // The standby crankcase draw is outside the load-fraction
            // scaling this fixture isolates; the dedicated crankcase
            // interlock tests exercise the default-enabled path.
            "crankcase_heater_w": 0.0,
        }),
    );
    for name in SIMPLE_HEATERS {
        map.insert(
            name.to_string(),
            serde_json::json!({"fraction_load_served": 0.0}),
        );
    }
    for name in OTHER_HEAT_PUMPS {
        map.insert(
            name.to_string(),
            serde_json::json!({"fraction_heating_load_served": 0.0}),
        );
    }
    Some(serde_json::Value::Object(map))
}

/// The multi-system HPXML document with the air-source heater raised to serve
/// the full heating load and its backup element disabled, so a transient
/// `LoadFraction` scales the served heat and the metered electricity exactly.
fn compressor_only_ashp_overrides() -> Option<serde_json::Value> {
    asph_only_overrides(1.0)
}

/// A Step 2 actor's transient `LoadFraction` reaches the assembled air-source
/// heat pump on the step it is dispatched, and the next step automatically
/// returns to full load without a second signal.
///
/// `LoadFraction` scales the compressor and fan, so the ASHP's backup element
/// is disabled to make the served heat and the metered electricity scale
/// exactly. The controlled dwelling and its twin start from the same state, so
/// the first-step output ratio is the dispatched fraction. At the second step
/// the controlled dwelling receives no new signal: its output matches a
/// reference dwelling that was explicitly released to full load on the same
/// step, proving the transient reset rather than a sticky signal. Both the
/// controlled and reference dwellings carry the first step's curtailed state,
/// so the comparison is not confounded by the colder zone the first step left.
/// The midnight January start keeps a heating load on the recovery step: an
/// exact-Schur slab delivers more of the internal radiant gain directly to the
/// zone air, and by mid-morning the fixture's gains can satisfy the zone,
/// leaving a zero recovery load that would make the comparison vacuous.
#[test]
fn actor_load_fraction_scales_the_assembled_heat_pump_and_recovers_next_step() {
    let hpxml = fixture("base-hvac-multiple.xml");

    let mut controlled = Dwelling::from_config(config(
        &hpxml,
        1,
        15,
        0,
        2,
        compressor_only_ashp_overrides(),
    ))
    .expect("the controlled dwelling builds");
    let mut released = Dwelling::from_config(config(
        &hpxml,
        1,
        15,
        0,
        2,
        compressor_only_ashp_overrides(),
    ))
    .expect("the released dwelling builds");
    let mut twin = Dwelling::from_config(config(
        &hpxml,
        1,
        15,
        0,
        2,
        compressor_only_ashp_overrides(),
    ))
    .expect("the twin dwelling builds");
    controlled
        .add_actor(Box::new(EmitLoadFractionActor::new(
            "load_fraction_curtail",
            0,
            0.5,
        )))
        .expect("the curtailing actor registers");
    released
        .add_actor(Box::new(EmitLoadFractionActor::new(
            "load_fraction_curtail",
            0,
            0.5,
        )))
        .expect("the reference actor registers");
    // The reference is explicitly released to full load on step 1, the
    // automatic reset the controlled dwelling must reproduce without a signal.
    released
        .add_actor(Box::new(EmitLoadFractionActor::new(
            "load_fraction_release",
            1,
            1.0,
        )))
        .expect("the release actor registers");

    controlled.step().expect("the controlled dwelling steps");
    released.step().expect("the released dwelling steps");
    twin.step().expect("the twin dwelling steps");

    let twin_thermal = thermal_output_w(&twin, "ASHP Heater");
    let twin_electric = electric_w(&twin, "ASHP Heater");
    assert!(
        twin_thermal > 0.0 && twin_electric > 0.0,
        "the twin heat pump must run in the January window"
    );
    assert_scales_by(
        thermal_output_w(&controlled, "ASHP Heater"),
        twin_thermal,
        0.5,
        "heat-pump thermal output",
    );
    assert_scales_by(
        electric_w(&controlled, "ASHP Heater"),
        twin_electric,
        0.5,
        "heat-pump metered electricity",
    );

    controlled
        .step()
        .expect("the controlled dwelling steps without a second signal");
    released.step().expect("the released dwelling steps");
    twin.step().expect("the twin dwelling steps");

    let controlled_thermal = thermal_output_w(&controlled, "ASHP Heater");
    let released_thermal = thermal_output_w(&released, "ASHP Heater");
    assert!(
        released_thermal > 0.0,
        "the explicitly released reference heat pump must run on the recovery step"
    );
    assert!(
        (controlled_thermal - released_thermal).abs() <= 1e-9_f64.max(released_thermal * 1e-9),
        "the next step must recover to full load without a second signal: \
         controlled={controlled_thermal}, explicitly released={released_thermal}"
    );
    let controlled_electric = electric_w(&controlled, "ASHP Heater");
    let released_electric = electric_w(&released, "ASHP Heater");
    assert!(
        (controlled_electric - released_electric).abs() <= 1e-9_f64.max(released_electric * 1e-9),
        "the next step's metered electricity must recover without a second signal: \
         controlled={controlled_electric}, explicitly released={released_electric}"
    );
}

/// A `LoadFraction(0.0)` dispatched by a Step 2 actor holds the assembled heat
/// pump off for that step and the next step runs again without a second signal:
/// the zero fraction is transient, not a latch.
#[test]
fn actor_zero_load_fraction_holds_the_heat_pump_off_for_one_step() {
    let hpxml = fixture("base-hvac-multiple.xml");

    // Midnight in January: the corrected ideal-capacity netting includes the
    // radiant air share, and at the sunny 10:00 window the fixture's internal
    // and solar gains exceed the zone's losses, leaving the signed ideal
    // demand on the cooling side. Starting at midnight keeps a real heating
    // demand on the second step so the transient-curtailment assertion tests
    // the actor contract rather than the schedule hour.
    let mut controlled = Dwelling::from_config(config(
        &hpxml,
        1,
        15,
        0,
        2,
        compressor_only_ashp_overrides(),
    ))
    .expect("the controlled dwelling builds");
    let mut released = Dwelling::from_config(config(
        &hpxml,
        1,
        15,
        0,
        2,
        compressor_only_ashp_overrides(),
    ))
    .expect("the released dwelling builds");
    let mut twin = Dwelling::from_config(config(
        &hpxml,
        1,
        15,
        0,
        2,
        compressor_only_ashp_overrides(),
    ))
    .expect("the twin dwelling builds");
    controlled
        .add_actor(Box::new(EmitLoadFractionActor::new(
            "load_fraction_curtail",
            0,
            0.0,
        )))
        .expect("the curtailing actor registers");
    released
        .add_actor(Box::new(EmitLoadFractionActor::new(
            "load_fraction_curtail",
            0,
            0.0,
        )))
        .expect("the reference actor registers");
    released
        .add_actor(Box::new(EmitLoadFractionActor::new(
            "load_fraction_release",
            1,
            1.0,
        )))
        .expect("the release actor registers");

    controlled.step().expect("the controlled dwelling steps");
    released.step().expect("the released dwelling steps");
    twin.step().expect("the twin dwelling steps");
    assert!(
        thermal_output_w(&twin, "ASHP Heater") > 0.0,
        "the twin heat pump must run in the January window"
    );
    assert_eq!(
        thermal_output_w(&controlled, "ASHP Heater"),
        0.0,
        "a zero load fraction must hold the compressor-only heat pump off"
    );
    assert_eq!(
        electric_w(&controlled, "ASHP Heater"),
        0.0,
        "a zero load fraction must hold the compressor-only heat pump's draw off"
    );

    controlled.step().expect("the controlled dwelling steps");
    released.step().expect("the released dwelling steps");
    let controlled_thermal = thermal_output_w(&controlled, "ASHP Heater");
    let released_thermal = thermal_output_w(&released, "ASHP Heater");
    assert!(
        controlled_thermal > 0.0,
        "the next step must run the heat pump again without a second signal"
    );
    assert!(
        (controlled_thermal - released_thermal).abs() <= 1e-9_f64.max(released_thermal * 1e-9),
        "the next step must recover to full load without a second signal: \
         controlled={controlled_thermal}, explicitly released={released_thermal}"
    );
}

/// A `LoadFraction` queued on the dwelling before the step (the external-input
/// channel, not an actor) reaches the assembled heat pump the same way.
#[test]
fn pre_step_load_fraction_scales_the_assembled_heat_pump() {
    let hpxml = fixture("base-hvac-multiple.xml");

    let mut controlled = Dwelling::from_config(config(
        &hpxml,
        1,
        15,
        20,
        1,
        compressor_only_ashp_overrides(),
    ))
    .expect("the controlled dwelling builds");
    let mut twin = Dwelling::from_config(config(
        &hpxml,
        1,
        15,
        20,
        1,
        compressor_only_ashp_overrides(),
    ))
    .expect("the twin dwelling builds");
    controlled.apply_control("ASHP Heater", ControlSignal::LoadFraction { fraction: 0.5 });

    controlled.step().expect("the controlled dwelling steps");
    twin.step().expect("the twin dwelling steps");

    let twin_thermal = thermal_output_w(&twin, "ASHP Heater");
    assert!(
        twin_thermal > 0.0,
        "the twin heat pump must run in the January window"
    );
    assert_scales_by(
        thermal_output_w(&controlled, "ASHP Heater"),
        twin_thermal,
        0.5,
        "pre-step heat-pump thermal output",
    );
}

/// An HPXML heating fraction outside `[0.0, 1.0]` (or non-finite) fails the
/// dwelling build, naming the element and the system, before any step runs.
#[test]
fn out_of_range_hpxml_heating_fraction_fails_the_build() {
    for bad in ["1.5", "-0.1", "NaN", "inf"] {
        let (_dir, path) = home_with_heating_fraction(bad);
        let err = Dwelling::from_config(config(&path, 1, 15, 5, 1, None))
            .err()
            .unwrap_or_else(|| panic!("the fraction {bad} must fail the build"));
        assert!(
            matches!(err, HaresError::Io(_)),
            "the fraction {bad} must fail at the HPXML parse boundary, got {err:?}"
        );
        let message = err.to_string();
        assert!(
            message.contains("FractionHeatLoadServed") && message.contains("HeatingSystem1"),
            "the rejection must name the element and the system: {message}"
        );
    }
}

/// A zero-share tiny-fraction heat pump behind a full-fraction lead in the
/// accepted `(1.0, 1.01]` aggregate rounding band must deliver nothing even
/// when the zero-capacity lead cannot hold the zone.
#[test]
fn zero_share_tiny_fraction_heat_pump_delivers_nothing_behind_full_fraction_lead() {
    let hpxml = fixture("base-hvac-multiple.xml");
    let mut map = serde_json::Map::new();
    map.insert(
        "Electric Baseboard".to_string(),
        serde_json::json!({
            "fraction_load_served": 1.0,
            "capacity_w": 0.0,
        }),
    );
    map.insert(
        "GSHP Heater".to_string(),
        serde_json::json!({"fraction_heating_load_served": 0.005}),
    );
    for name in SIMPLE_HEATERS {
        if name == "Electric Baseboard" {
            continue;
        }
        map.insert(
            name.to_string(),
            serde_json::json!({"fraction_load_served": 0.0}),
        );
    }
    map.insert(
        "ASHP Heater".to_string(),
        serde_json::json!({"fraction_heating_load_served": 0.0}),
    );
    map.insert(
        "MSHP Heater".to_string(),
        serde_json::json!({"fraction_heating_load_served": 0.0}),
    );

    let mut cfg = config(&hpxml, 1, 15, 5, 24, Some(serde_json::Value::Object(map)));
    cfg.settings.sim_config.setpoint_deadband_c = Some(2.0);
    let mut dwelling = Dwelling::from_config(cfg).expect("dwelling builds");
    let mut max_gshp = 0.0_f64;
    for _ in 0..12 {
        dwelling.step().expect("step");
        max_gshp = max_gshp.max(thermal_output_w(&dwelling, "GSHP Heater"));
    }
    assert_eq!(
        max_gshp, 0.0,
        "a zero-share tiny-fraction GSHP member must deliver nothing; it delivered {max_gshp} W"
    );
}

/// A zero-fraction heat pump alongside a full-fraction primary furnace must
/// deliver nothing even when its thermostat starts calling and the sequential
/// leg refreshes staging with a zero request.
#[test]
fn zero_fraction_heat_pump_delivers_nothing_alongside_primary_furnace() {
    let hpxml = fixture("base-hvac-multiple.xml");
    let mut map = serde_json::Map::new();
    map.insert(
        "ASHP Heater".to_string(),
        serde_json::json!({
            "fraction_heating_load_served": 0.0,
            "backup_capacity_w": 0.0,
            "hysteresis_c": 0.2,
        }),
    );
    map.insert(
        "Gas Furnace #1".to_string(),
        serde_json::json!({"fraction_load_served": 1.0}),
    );
    for name in SIMPLE_HEATERS {
        if name == "Gas Furnace #1" {
            continue;
        }
        map.insert(
            name.to_string(),
            serde_json::json!({"fraction_load_served": 0.0}),
        );
    }
    for name in OTHER_HEAT_PUMPS {
        map.insert(
            name.to_string(),
            serde_json::json!({"fraction_heating_load_served": 0.0}),
        );
    }

    let mut cfg = config(&hpxml, 1, 15, 5, 24, Some(serde_json::Value::Object(map)));
    cfg.settings.sim_config.setpoint_deadband_c = Some(2.0);
    let mut dwelling = Dwelling::from_config(cfg).expect("dwelling builds");
    let mut max_ashp = 0.0_f64;
    for _ in 0..6 {
        dwelling.step().expect("step");
        max_ashp = max_ashp.max(thermal_output_w(&dwelling, "ASHP Heater"));
    }
    assert_eq!(
        max_ashp, 0.0,
        "a zero-fraction heat-pump member must deliver nothing alongside Gas Furnace #1; \
         it delivered {max_ashp} W"
    );
}

/// A zero-share tiny-fraction cooler behind a full-fraction lead in the
/// accepted `(1.0, 1.01]` aggregate rounding band must deliver no cooling
/// across a July cooling day.
#[test]
fn zero_share_tiny_fraction_cooler_delivers_nothing_behind_full_fraction_lead() {
    let hpxml = fixture("base-hvac-multiple.xml");
    let mut map = serde_json::Map::new();
    map.insert(
        "Air Conditioner".to_string(),
        serde_json::json!({"fraction_load_served": 1.0}),
    );
    map.insert(
        "Room AC #1".to_string(),
        serde_json::json!({"fraction_load_served": 0.005}),
    );
    map.insert(
        "Room AC #2".to_string(),
        serde_json::json!({"fraction_load_served": 0.0}),
    );
    for name in ["ASHP Cooler", "GSHP Cooler", "MSHP Cooler"] {
        map.insert(
            name.to_string(),
            serde_json::json!({"fraction_cooling_load_served": 0.0}),
        );
    }

    let mut dwelling = Dwelling::from_config(config(
        &hpxml,
        7,
        15,
        10,
        24,
        Some(serde_json::Value::Object(map)),
    ))
    .expect("July dwelling builds");
    let mut saw_lead_cooling = false;
    let mut min_room_ac = 0.0_f64;
    for _ in 0..12 {
        dwelling.step().expect("step");
        if thermal_output_w(&dwelling, "Air Conditioner") < 0.0 {
            saw_lead_cooling = true;
        }
        min_room_ac = min_room_ac.min(thermal_output_w(&dwelling, "Room AC #1"));
    }
    assert!(
        saw_lead_cooling,
        "the lead Air Conditioner must cool in the July window"
    );
    assert_eq!(
        min_room_ac, 0.0,
        "a zero-share tiny-fraction Room AC #1 must deliver no cooling; \
         it delivered {min_room_ac} W"
    );
}

/// A mixed HPXML cooling group with a heating-system-backed partial
/// `Ideal HVAC` declared before a capacity-limited standalone `CoolingSystem`
/// must dispatch the standalone cooler first and spill its shortfall into
/// `Ideal HVAC`, rather than letting `Ideal HVAC` lead on its heating rank.
#[test]
fn standalone_cooling_system_leads_heating_backed_ideal_hvac_in_cooling_cascade() {
    let base = std::fs::read_to_string(fixture("base.xml")).expect("base.xml reads");
    let heating_start = base
        .find("<HeatingSystem>")
        .expect("base.xml has HeatingSystem");
    let heating_end = base
        .find("</HeatingSystem>")
        .expect("base.xml closes HeatingSystem")
        + "</HeatingSystem>".len();
    let ideal_heating = r#"<HeatingSystem>
              <SystemIdentifier id='HeatingSystem1'/>
              <HeatingSystemType>
                <IdealHVAC/>
              </HeatingSystemType>
              <HeatingSystemFuel>electricity</HeatingSystemFuel>
              <HeatingCapacity>60000.0</HeatingCapacity>
              <CoolingCapacity>60000.0</CoolingCapacity>
              <FractionHeatLoadServed>0.4</FractionHeatLoadServed>
            </HeatingSystem>"#;
    let mut edited = String::with_capacity(base.len());
    edited.push_str(&base[..heating_start]);
    edited.push_str(ideal_heating);
    edited.push_str(&base[heating_end..]);
    let edited = edited
        .replacen(
            "<CoolingCapacity>24000.0</CoolingCapacity>",
            "<CoolingCapacity>3000.0</CoolingCapacity>",
            1,
        )
        .replacen(
            "<FractionCoolLoadServed>1.0</FractionCoolLoadServed>",
            "<FractionCoolLoadServed>0.6</FractionCoolLoadServed>",
            1,
        )
        .replacen(
            "<SetpointTempCoolingSeason>78.0</SetpointTempCoolingSeason>",
            "<SetpointTempCoolingSeason>72.0</SetpointTempCoolingSeason>",
            1,
        );
    let dir = tempfile::tempdir().expect("temp dir");
    let hpxml = dir.path().join("mixed_ideal_ac.xml");
    std::fs::write(&hpxml, &edited).expect("mixed HPXML writes");

    // Build a full-capacity single-Ideal-HVAC reference on the exact same
    // building and setpoint to measure the step's total cooling demand.
    let cooling_start = edited
        .find("<CoolingSystem>")
        .expect("mixed HPXML has CoolingSystem");
    let cooling_end = edited
        .find("</CoolingSystem>")
        .expect("mixed HPXML closes CoolingSystem")
        + "</CoolingSystem>".len();
    let mut ref_xml = String::with_capacity(edited.len());
    ref_xml.push_str(&edited[..cooling_start]);
    ref_xml.push_str(&edited[cooling_end..]);
    let ref_xml = ref_xml
        .replacen("<PrimaryCoolingSystem idref='CoolingSystem1'/>", "", 1)
        .replacen(
            "<FractionHeatLoadServed>0.4</FractionHeatLoadServed>",
            "<FractionHeatLoadServed>1.0</FractionHeatLoadServed>",
            1,
        );
    let ref_hpxml = dir.path().join("full_ideal_ref.xml");
    std::fs::write(&ref_hpxml, ref_xml).expect("reference HPXML writes");

    let mut dwelling =
        Dwelling::from_config(config(&hpxml, 7, 15, 14, 4, None)).expect("mixed dwelling builds");
    let mut reference = Dwelling::from_config(config(&ref_hpxml, 7, 15, 14, 4, None))
        .expect("reference dwelling builds");

    let ac_rank = dwelling
        .equipment()
        .iter()
        .find(|e| e.descriptor().name == "Air Conditioner")
        .expect("Air Conditioner present")
        .hvac_sequence_rank_for(hares_types::ThermostatAxis::Cooling);
    let ideal_eq = dwelling
        .equipment()
        .iter()
        .find(|e| e.descriptor().name == "Ideal HVAC")
        .expect("Ideal HVAC present");
    assert_eq!(
        ideal_eq.hvac_sequence_rank_for(hares_types::ThermostatAxis::Heating),
        Some(0),
        "Ideal HVAC takes heating rank 0"
    );
    assert_eq!(
        ac_rank,
        Some(0),
        "standalone Air Conditioner takes cooling rank 0"
    );
    assert_eq!(
        ideal_eq.hvac_sequence_rank_for(hares_types::ThermostatAxis::Cooling),
        Some(1),
        "heating-backed Ideal HVAC ranks behind standalone cooling on the cooling axis"
    );

    let mut saw_capacity_limited_cascade = false;
    for _ in 0..4 {
        // Lower the cooling setpoint below the afternoon zone temperature so
        // the standalone AC leaves its hysteresis deadband and calls cooling
        // alongside the trailing Ideal HVAC.
        let cooling_call = ControlSignal::ThermalSetpoint {
            heating_setpoint_c: None,
            cooling_setpoint_c: Some(21.0),
            deadband_c: None,
        };
        for name in ["Air Conditioner", "Ideal HVAC"] {
            dwelling.apply_control(name, cooling_call.clone());
        }
        reference.apply_control("Ideal HVAC", cooling_call);
        dwelling.step().expect("cooling step runs");
        reference.step().expect("reference cooling step runs");
        let ac_sensible = core_output(&dwelling, "Air Conditioner")
            .flows
            .sensible_cooling_w
            .unwrap_or(0.0);
        let ideal_sensible = thermal_output_w(&dwelling, "Ideal HVAC");
        let ref_cooling = thermal_output_w(&reference, "Ideal HVAC");
        if ac_sensible < -50.0 && ideal_sensible < -100.0 && ref_cooling < -500.0 {
            let total = ac_sensible + ideal_sensible;
            // With standalone AC (f = 0.6, capacity-limited) leading and
            // Ideal HVAC (f = 0.4, ample capacity) trailing, AC saturates
            // below 0.6 * Q and spills the unmet remainder into Ideal HVAC, so
            // Ideal HVAC delivers well above its 0.4 nominal share and the
            // pair covers the full cooling demand. Under the reversed order
            // (Ideal HVAC leading on heating rank 0), Ideal HVAC would cap at
            // 0.4 * Q and leave the small AC unable to meet the remaining load.
            assert!(
                ideal_sensible.abs() > 0.75 * ref_cooling.abs(),
                "trailing Ideal HVAC must absorb the leading AC's capacity shortfall \
                 (ref_cooling={ref_cooling:.1} W, ac={ac_sensible:.1} W, \
                 ideal={ideal_sensible:.1} W)"
            );
            assert!(
                (total - ref_cooling).abs() <= 0.05 * ref_cooling.abs(),
                "standalone AC + trailing Ideal HVAC must cover the full cooling load \
                 (ref_cooling={ref_cooling:.1} W, total={total:.1} W, \
                 ac={ac_sensible:.1} W, ideal={ideal_sensible:.1} W)"
            );
            saw_capacity_limited_cascade = true;
        }
    }
    assert!(
        saw_capacity_limited_cascade,
        "the July afternoon window must exercise a cooling step where both AC and Ideal HVAC run"
    );
}
