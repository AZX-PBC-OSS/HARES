//! Shared integration-test helpers for the hares-core suites.
//!
//! One home for the synthetic dwelling TOML, the constant-power scheduled
//! load, the baseline [`BatteryConfig`], and the EV charge-day metric, so the
//! suites that assemble synthetic dwellings cannot drift apart. Each
//! integration test target compiles this module independently and uses a
//! different subset of helpers, so the module allows `dead_code` rather
//! than duplicating each helper per target.
#![allow(dead_code)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, FixedOffset, TimeZone};
use hares_core::{Dwelling, DwellingConfig, DwellingSettings};
use hares_equipment::config::ConfigValue;
use hares_equipment::sample_config::sample_config_for_class;
use hares_equipment::scheduled_load::ScheduledLoad;
use hares_equipment::{BatteryConfig, ConfigPayload, Equipment, EquipmentConfig};
use hares_input::{
    DefaultsSource, Destination, EquipmentSpec, Frequency, InputSource, ReportSpec, Selection,
    SimulationConfig, SiteLocationOverride, WeatherInput,
};
use hares_types::{
    BusId, EndUse, FuelType, IslandTransfer, SurfaceIrradiance, WeatherState, ZoneState,
};
use serde_json::{Map, Value, json};

/// A synthetic single-bus dwelling TOML body with `building_id`,
/// `duration_secs`, and an optional verbosity-`report_verbosity` `Memory`
/// report whose recorded rows let a test assert output columns beside
/// telemetry.
pub fn synthetic_dwelling_toml(
    building_id: u32,
    duration_secs: u32,
    report_verbosity: Option<u8>,
) -> String {
    let report = report_verbosity.map_or_else(String::new, |verbosity| {
        format!(
            "\n[[simulation.reports]]\nname = \"frame\"\nselection = {{ verbosity = {verbosity} }}\n\
             destination = \"memory\"\n"
        )
    });
    format!(
        r#"building_id = {building_id}

[simulation]
start_time = "2024-06-15T12:00:00-07:00"
time_res = 60
duration = {duration_secs}
output_chunk_size = 1000
master_seed = 0
{report}
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.8

[hvac]
equipment_name = "none"

[weather]
outdoor_temp_c = 20.0
dew_point_c = 10.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.0

[schedule]
occupancy = 0.0
"#
    )
}

/// Write [`synthetic_dwelling_toml`] to `path`.
pub fn write_synthetic_dwelling_toml(
    path: &Path,
    building_id: u32,
    duration_secs: u32,
    report_verbosity: Option<u8>,
) {
    std::fs::write(
        path,
        synthetic_dwelling_toml(building_id, duration_secs, report_verbosity),
    )
    .expect("failed to write synthetic TOML");
}

/// A constant-power scheduled load of `watts` on `bus`. `equipment_type`
/// selects the class whose default ZIP model the load uses (for example
/// `"Lighting"`); pass `None` `zip` to keep that class default.
pub fn add_scheduled_load(
    dwelling: &mut Dwelling,
    name: &str,
    watts: f64,
    bus: BusId,
    equipment_type: &'static str,
) {
    add_scheduled_load_with_zip(dwelling, name, watts, bus, equipment_type, None);
}

/// A constant-power scheduled load with an optional reactive ZIP model
/// override.
pub fn add_scheduled_load_with_zip(
    dwelling: &mut Dwelling,
    name: &str,
    watts: f64,
    bus: BusId,
    equipment_type: &'static str,
    zip: Option<hares_physics::zip::ZipLoad>,
) {
    let env = dwelling.latest_env().clone();
    let mut raw: HashMap<String, ConfigValue> = HashMap::new();
    raw.insert("power_schedule_source".to_string(), "constant".into());
    raw.insert("power_constant_w".to_string(), watts.into());
    raw.insert("sensible_gain_fraction".to_string(), 0.5.into());
    raw.insert("zone_id".to_string(), 1.0.into());
    let mut config = EquipmentConfig::raw(name.to_string(), "ScheduledLoad".to_string(), raw);
    config.electrical_bus_id = bus;
    config.zip = zip;
    let mut eq = ScheduledLoad::new(config.clone(), EndUse::LIGHTING, equipment_type);
    eq.init(&config, &env).expect("init ScheduledLoad");
    dwelling
        .add_equipment(Box::new(eq))
        .expect("add_equipment must succeed");
}

/// A baseline [`BatteryConfig`] for tests that vary only a few fields: a
/// 10 kWh pack at 60% SOC with a 5 kW charge/discharge limit, no bypass,
/// and a `StepLag` transfer. Callers use struct-update syntax
/// (`BatteryConfig { max_discharge_w: ..., ..default_test_battery_config() }`).
pub fn default_test_battery_config() -> BatteryConfig {
    BatteryConfig {
        backed_buses: None,
        equipment_id: None,
        zone_id: None,
        capacity_j: 10.0 * 3.6e6,
        max_charge_w: 5000.0,
        max_discharge_w: 5000.0,
        n_series: None,
        n_parallel: None,
        ah_cell: None,
        v_cell: None,
        cell_resistance_ohm: None,
        pack_voltage_v: None,
        chemistry: None,
        standby_power_w: Some(0.0),
        self_discharge_pct_per_day: None,
        min_soc: Some(0.1),
        max_soc: None,
        initial_soc: Some(0.6),
        initial_cell_temp_c: None,
        import_limit_w: None,
        export_limit_w: None,
        dc_pv: None,
        inverter_ac_limit_w: None,
        dc_dc_efficiency: None,
        heater_power_w: None,
        heater_threshold_c: None,
        min_discharge_temp_c: None,
        full_power_temp_c: None,
        min_charge_temp_c: None,
        cell_thermal_mass_j_per_k: None,
        cell_ua_w_per_k: None,
        inverter_efficiency: None,
        charge_efficiency: None,
        discharge_efficiency: None,
        bms_mode: None,
        grid_export_rule: None,
        power_factor: None,
        inverter_capacity_va: None,
        grid_forming: None,
        min_dwell_steps: 0,
        der_1547: None,
        bypass_mode: false,
        pass_through_limit_w: None,
        bypass_efficiency: None,
        bypass_charge_limit_w: None,
        island_transfer: IslandTransfer::StepLag,
    }
}

/// Inject a published-HPXML Level-2 EV (75 kWh pack, 11.5 kW charger) into
/// `hpxml`'s `<Systems>` element, linking the vehicle to its charger by the
/// given `vehicle_id` and `charger_id`. The EV reaches the engine through
/// the same real assembly path as any other equipment.
pub fn inject_published_ev(hpxml: &str, vehicle_id: &str, charger_id: &str) -> String {
    let ev = format!(
        "<Vehicles>\
         <Vehicle>\
         <SystemIdentifier id=\"{vehicle_id}\"/>\
         <VehicleType>\
         <BatteryElectricVehicle>\
         <Battery><NominalCapacity><Units>kWh</Units><Value>75</Value></NominalCapacity></Battery>\
         <ConnectedCharger idref=\"{charger_id}\"/>\
         </BatteryElectricVehicle>\
         </VehicleType>\
         </Vehicle>\
         </Vehicles>\
         <ElectricVehicleChargers>\
         <ElectricVehicleCharger>\
         <SystemIdentifier id=\"{charger_id}\"/>\
         <ChargingLevel>2</ChargingLevel>\
         <ChargingPower>11500</ChargingPower>\
         </ElectricVehicleCharger>\
         </ElectricVehicleChargers>"
    );
    let marker = "</Systems>";
    assert!(hpxml.contains(marker), "fixture must contain </Systems>");
    hpxml.replacen(marker, &format!("{ev}{marker}"), 1)
}

/// Scans an EV scenario run's CSV output and returns
/// `(charge_days, cancelled_peak)`:
///
/// - **charge_days** — the number of days on which the pack's stored
///   energy actually rose: any row-to-row increase of the `EV SOC (-)`
///   column within the day. This isolates *charging*: a heater-only day
///   draws real port power while storing nothing (must not count), and
///   driving discharge never appears on the port at all (the vehicle is
///   `Disconnected` while driving). The pre-fix metric — days with > 1 kWh
///   of positive port power — counted both.
/// - **cancelled_peak** — the peak of the driver actor's cumulative
///   `drive_cancelled` counter.
///
/// Verbosity floor: the SOC column is emitted only at
/// `verbosity >= 3` (hares-output output columns); every current caller
/// runs verbosity 5. A below-3 caller fails on the `expect` below, which
/// names the requirement rather than panicking on a mystery missing
/// column.
pub fn ev_charge_days_and_peak_cancelled(
    csv_path: &std::path::Path,
    steps_per_day: usize,
) -> (usize, f64) {
    let contents = std::fs::read_to_string(csv_path).expect("read output CSV");
    let mut lines = contents.lines();
    let header: Vec<&str> = lines
        .next()
        .expect("output CSV has a header")
        .split(',')
        .collect();
    let idx_soc = header.iter().position(|c| *c == "EV SOC (-)").expect(
        "output contains 'EV SOC (-)' — the SOC column requires \
                 verbosity >= 3",
    );
    let idx_cancelled = header
        .iter()
        .position(|c| *c == "actor:EvDriver:EV:drive_cancelled")
        .expect("output contains 'actor:EvDriver:EV:drive_cancelled'");

    // A rise smaller than this is float noise in the CSV round-trip, not a
    // charge step: the slowest physical charge step (an L1 trickle in deep
    // cold) moves SOC by ~1e-3, three orders above it.
    const RISE_EPSILON: f64 = 1e-6;

    let mut charge_days = 0usize;
    let mut cancelled_peak = 0.0f64;
    let mut day = 0usize;
    let mut day_charged = false;
    let mut prev_soc: Option<f64> = None;
    for line in lines {
        if line.trim().is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split(',').collect();
        let soc: f64 = fields[idx_soc]
            .trim()
            .parse()
            .expect("EV SOC column parses as f64");
        assert!(soc.is_finite(), "EV SOC must be finite");
        if let Some(prev) = prev_soc
            && soc - prev > RISE_EPSILON
        {
            day_charged = true;
        }
        prev_soc = Some(soc);
        let cancelled: f64 = fields[idx_cancelled]
            .trim()
            .parse()
            .expect("drive-cancelled telemetry parses as f64");
        assert!(
            cancelled.is_finite(),
            "drive-cancelled telemetry must be finite"
        );
        cancelled_peak = cancelled_peak.max(cancelled);
        // Day boundaries: every `steps_per_day` rows. The header was
        // consumed, so row 0 is the first data row.
        day += 1;
        if day.is_multiple_of(steps_per_day) {
            if day_charged {
                charge_days += 1;
            }
            day_charged = false;
        }
    }
    (charge_days, cancelled_peak)
}

/// A simulation config for the multi-DER fixtures: a positive duration and
/// step in seconds, starting at `start_time`.
pub fn multi_der_simulation_config(
    start_time: &str,
    duration_s: u32,
    time_res_s: u32,
) -> SimulationConfig {
    SimulationConfig::from_toml(&format!(
        "start_time = \"{start_time}\"\nduration = {duration_s}\ntime_res = {time_res_s}\n"
    ))
    .expect("the multi-DER simulation config parses")
}

/// The `cz6b_pv_battery_ev` parity fixture's inputs: one PV array, one
/// battery, and one electric vehicle on the real HPXML assembly path.
pub fn cz6b_der_config(
    sim_config: SimulationConfig,
    overrides: Option<serde_json::Value>,
) -> DwellingConfig {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let home = root.join("tests/fixtures/parity/cz6b_pv_battery_ev");
    DwellingConfig {
        hpxml: InputSource::Path(home.join("building.xml")),
        schedule: Some(InputSource::Path(home.join("schedule.csv"))),
        weather: WeatherInput::Path(root.join("data/examples/USA_CO_Denver.epw")),
        defaults: DefaultsSource::directory(root.join("python/hares/defaults")),
        settings: DwellingSettings::new(sim_config, overrides, 1, None),
        zone_manifest: None,
    }
}

/// An IEEE 1547-2018 Category B voltage-response profile with the given
/// Volt-VAR open-loop response time and an instant Volt-Watt ceiling.
pub fn der_voltage_profile(open_loop_response_time_s: f64) -> serde_json::Value {
    serde_json::json!({
        "category": "II",
        "volt_var": {"open_loop_response_time_s": open_loop_response_time_s},
        "volt_watt": {"open_loop_response_time_s": 0.0},
    })
}

/// Overrides configuring the `cz6b_pv_battery_ev` fixture's PV, battery and
/// electric vehicle for live DER testing: manual battery/EV control, distinct
/// apparent-power ratings, and the given grid-code profile on all three.
pub fn multi_der_overrides(profile: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "PV": {
            "inverter_capacity_va": 5000.0,
            "der_1547": profile,
        },
        "Battery": {
            "bms_mode": "\"Manual\"",
            "inverter_capacity_va": 7000.0,
            "der_1547": profile,
        },
        "Electric Vehicle": {
            "driver_mode": "Manual",
            "v2g_enabled": true,
            "v2g_max_discharge_w": 5000.0,
            "charger_capacity_va": 6500.0,
            "der_1547": profile,
        },
    })
}

/// The DER equipment names in the multi-DER fixture, located by class.
pub fn multi_der_names(dwelling: &Dwelling) -> (String, String, String) {
    let find = |needle: &str| {
        dwelling
            .equipment()
            .iter()
            .map(|eq| eq.descriptor().name.clone())
            .find(|name| name.contains(needle))
            .unwrap_or_else(|| panic!("the fixture carries equipment named like '{needle}'"))
    };
    (find("PV"), find("Battery"), find("Vehicle"))
}

/// A built `cz6b_pv_battery_ev` dwelling configured by [`multi_der_overrides`].
pub fn build_multi_der_dwelling(
    start_time: &str,
    duration_s: u32,
    time_res_s: u32,
    profile: &serde_json::Value,
) -> Dwelling {
    let config = cz6b_der_config(
        multi_der_simulation_config(start_time, duration_s, time_res_s),
        Some(multi_der_overrides(profile)),
    );
    Dwelling::from_config(config).expect("the multi-DER dwelling assembles")
}

/// Compares every observable `StepResult` field on exact bits without
/// `PartialEq`'s signed-zero blindness or a dependency on `Debug` formatting.
pub fn assert_step_bitwise(
    actual: &hares_core::StepResult,
    expected: &hares_core::StepResult,
    context: &str,
) {
    let hares_core::StepResult {
        timestamp,
        net_electric_power_w,
        zone_temperatures_c,
        hvac_heating_w,
        hvac_cooling_w,
        gas_power_w,
    } = actual;
    assert_eq!(timestamp, &expected.timestamp, "{context}: timestamp");
    macro_rules! same_bits {
        ($field:ident) => {
            assert_eq!(
                $field.to_bits(),
                expected.$field.to_bits(),
                "{context}: {} differs on bits",
                stringify!($field)
            );
        };
    }
    same_bits!(net_electric_power_w);
    same_bits!(hvac_heating_w);
    same_bits!(hvac_cooling_w);
    same_bits!(gas_power_w);
    assert_eq!(
        zone_temperatures_c.len(),
        expected.zone_temperatures_c.len(),
        "{context}: zone count differs"
    );
    for ((actual_zone, actual_temp), (expected_zone, expected_temp)) in zone_temperatures_c
        .iter()
        .zip(&expected.zone_temperatures_c)
    {
        assert_eq!(actual_zone, expected_zone, "{context}: zone id differs");
        assert_eq!(
            actual_temp.to_bits(),
            expected_temp.to_bits(),
            "{context}: zone {actual_zone:?} temperature differs on bits"
        );
    }
}

/// Options for [`synthetic_natural_ventilation_toml`] and
/// [`synthetic_natural_ventilation_dwelling_with_options`].
#[derive(Clone, Copy, Default)]
pub struct SyntheticNaturalVentilationOptions {
    /// Disable warm-up so every build starts from the same initial zone
    /// temperature with empty solver caches.
    pub warmup_disabled: bool,
    /// Emit an explicit `[weather]` section with fixed outdoor conditions.
    pub explicit_weather: bool,
}

/// Builds the synthetic single-zone natural-ventilation TOML body with an
/// operable south window and the supplied `[natural_ventilation]` table body.
/// The default options preserve the warm-up and weather defaults of
/// [`synthetic_natural_ventilation_dwelling`].
pub fn synthetic_natural_ventilation_toml(
    heating_c: f64,
    cooling_c: f64,
    deadband_c: f64,
    nv_section: &str,
    options: SyntheticNaturalVentilationOptions,
) -> String {
    let warmup = if options.warmup_disabled {
        "warmup = \"disabled\"\n"
    } else {
        ""
    };
    let weather = if options.explicit_weather {
        "\n[weather]\noutdoor_temp_c = 10.0\ndew_point_c = 5.0\n\
         rel_humidity_pct = 50.0\npressure_kpa = 101.325\n"
    } else {
        ""
    };
    format!(
        r#"
building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00-07:00"
time_res = 3600
duration = 172800
{warmup}
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "IdealHVAC"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0
deadband_c = {deadband_c}

[setpoints]
heating_c = {heating_c}
cooling_c = {cooling_c}
{weather}
[infiltration]
ach = 0.5

[schedule]
occupancy = 0.0
occupants_present = false

[[windows]]
id = "win-1"
area_m2 = 6.0
azimuth_deg = 180.0
u_factor_w_m2_k = 3.0
shgc = 0.7
attached_to_wall_id = "wall-south"
fraction_operable = 0.67

[natural_ventilation]
{nv_section}
"#
    )
}

/// Builds a synthetic single-zone dwelling with an operable south window and
/// the supplied `[natural_ventilation]` table body. Shared by the suites that
/// exercise the operable-window HVAC interlock and the duct-context plumbing
/// through the real `Dwelling` entry point.
pub fn synthetic_natural_ventilation_dwelling(
    heating_c: f64,
    cooling_c: f64,
    deadband_c: f64,
    nv_section: &str,
) -> Dwelling {
    synthetic_natural_ventilation_dwelling_with_options(
        heating_c,
        cooling_c,
        deadband_c,
        nv_section,
        SyntheticNaturalVentilationOptions::default(),
    )
}

/// Builds [`synthetic_natural_ventilation_toml`] with explicit options and
/// loads it through the real `Dwelling` entry point.
pub fn synthetic_natural_ventilation_dwelling_with_options(
    heating_c: f64,
    cooling_c: f64,
    deadband_c: f64,
    nv_section: &str,
    options: SyntheticNaturalVentilationOptions,
) -> Dwelling {
    let toml =
        synthetic_natural_ventilation_toml(heating_c, cooling_c, deadband_c, nv_section, options);
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("interlock.toml");
    std::fs::write(&path, toml).expect("write the synthetic interlock TOML");
    Dwelling::from_toml_config(&path).expect("the synthetic interlock dwelling builds")
}

fn config_value_to_json(value: &ConfigValue) -> Value {
    match value {
        ConfigValue::Float(v) => json!(v),
        ConfigValue::Text(v) => json!(v),
        ConfigValue::Bool(v) => json!(v),
        ConfigValue::FloatArray(v) => json!(v),
    }
}

/// A live-`Dwelling` [`EquipmentSpec`] for `class`, built from the registry's
/// valid sample config with the caller's spec-level typed overrides landed.
/// Raw-sample classes carry their sample fields in the parameter bag; typed
/// classes carry the sample typed config. `instance` is the display name.
pub fn sample_equipment_spec(class: &str, instance: &str, typed_overrides: Value) -> EquipmentSpec {
    let mut config =
        sample_config_for_class(class).unwrap_or_else(|| panic!("sample config for '{class}'"));
    config.name = instance.to_string();
    let fuel_type = if class.contains("Gas") {
        FuelType::Gas
    } else {
        FuelType::Electric
    };
    let mut spec = EquipmentSpec {
        distribution_system_idref: None,
        name: class.to_string(),
        instance_name: Some(instance.to_string()),
        fuel_type,
        parameters: Map::new(),
        zip_params: None,
        typed_overrides: typed_overrides.as_object().cloned().unwrap_or_default(),
        typed_config: None,
        system_id: None,
        related_hvac_idref: None,
        primary_role: None,
        heating_setpoint_source: None,
        cooling_setpoint_source: None,
        electrical_bus_id: None,
        hvac_sequence_rank: None,
        hvac_cooling_sequence_rank: None,
        hvac_is_backup: false,
        zone_key: None,
        head_zone_keys: Vec::new(),
    };
    match config.payload {
        ConfigPayload::Raw { data } => {
            for (key, value) in data {
                spec.parameters.insert(key, config_value_to_json(&value));
            }
        }
        ConfigPayload::Typed { .. } => spec.typed_config = Some(config),
    }
    spec
}

/// The typed-override fields that keep an added space-conditioning unit from
/// exceeding the fixture's existing `(zone, axis)` declared fractions.
pub fn zero_hvac_fraction_overrides(class: &str) -> Map<String, Value> {
    let mut map = Map::new();
    match class {
        "ASHP Heater" | "MSHP Heater" | "GSHP Heater" | "ASHP Cooler" | "MSHP Cooler"
        | "GSHP Cooler" | "Ideal HVAC" => {
            map.insert("fraction_heating_load_served".into(), json!(0.0));
            map.insert("fraction_cooling_load_served".into(), json!(0.0));
        }
        "Gas Furnace" | "Electric Furnace" | "Air Conditioner" | "Room AC"
        | "Electric Baseboard" | "Gas Boiler" | "Electric Boiler" => {
            map.insert("fraction_load_served".into(), json!(0.0));
        }
        _ => {}
    }
    map
}

/// A spec suitable for adding any matrix class to an already-served live
/// dwelling: zero space-conditioning fraction, unassigned loop ids (so the
/// live allocator assigns above the live declarations), a positive water draw,
/// and the manual battery control assembly requires.
pub fn live_matrix_spec(class: &str, instance: &str) -> EquipmentSpec {
    let mut overrides = zero_hvac_fraction_overrides(class);
    if matches!(
        class,
        "Gas Boiler"
            | "Electric Boiler"
            | "Gas Water Heater"
            | "Electric Resistance Water Heater"
            | "Heat Pump Water Heater"
            | "Tankless Water Heater"
    ) {
        overrides.insert("loop_id".into(), Value::Null);
    }
    if matches!(
        class,
        "Gas Water Heater"
            | "Electric Resistance Water Heater"
            | "Heat Pump Water Heater"
            | "Tankless Water Heater"
            | "Indirect Tank"
    ) {
        overrides.insert("avg_water_draw_l_per_day".into(), json!(150.0));
    }
    if class == "Battery" {
        overrides.insert("bms_mode".into(), json!("Manual"));
    }
    sample_equipment_spec(class, instance, Value::Object(overrides))
}

/// A spec whose capacities defer to live-building autosizing: the sample
/// config plus the resolver's autosize flag(s) and the parameter-bag inputs
/// the autosize rebuild consumes for each class.
pub fn autosized_equipment_spec(class: &str, instance: &str, flags: &[&str]) -> EquipmentSpec {
    let mut spec = sample_equipment_spec(class, instance, json!({}));
    for flag in flags {
        spec.parameters.insert((*flag).to_string(), json!(true));
    }
    if matches!(
        class,
        "Gas Boiler"
            | "Electric Boiler"
            | "Gas Water Heater"
            | "Electric Resistance Water Heater"
            | "Heat Pump Water Heater"
            | "Tankless Water Heater"
    ) {
        spec.typed_overrides.insert("loop_id".into(), Value::Null);
    }
    if matches!(
        class,
        "Gas Water Heater"
            | "Electric Resistance Water Heater"
            | "Heat Pump Water Heater"
            | "Tankless Water Heater"
            | "Indirect Tank"
    ) {
        spec.parameters.insert("zone_id".into(), json!(1));
        spec.parameters
            .insert("avg_water_draw_l_per_day".into(), json!(150.0));
        spec.typed_overrides
            .insert("avg_water_draw_l_per_day".into(), json!(150.0));
    }
    match class {
        "Gas Furnace" => {
            spec.parameters.insert("fuel_type".into(), json!("Gas"));
            spec.parameters.insert("efficiency_afue".into(), json!(0.8));
            spec.parameters.insert("zone_id".into(), json!(1));
        }
        "Gas Boiler" => {
            spec.parameters.insert("fuel_type".into(), json!("Gas"));
            spec.parameters
                .insert("efficiency_afue".into(), json!(0.82));
            spec.parameters.insert("zone_id".into(), json!(1));
        }
        "Gas Water Heater" => {
            spec.parameters
                .insert("fuel_type".into(), json!("natural gas"));
            spec.parameters.insert("energy_factor".into(), json!(0.8));
        }
        "Tankless Water Heater" => {
            spec.parameters
                .insert("fuel_type".into(), json!("natural gas"));
            spec.parameters
                .insert("uniform_energy_factor".into(), json!(0.82));
        }
        "Heat Pump Water Heater" => {
            spec.parameters.insert("cop".into(), json!(2.5));
        }
        _ => {}
    }
    spec
}

/// Workspace root from the core crate's manifest directory.
pub fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn site_offset() -> FixedOffset {
    FixedOffset::east_opt(-7 * 3600).expect("offset")
}

fn start_at() -> DateTime<FixedOffset> {
    site_offset()
        .with_ymd_and_hms(2023, 1, 1, 0, 0, 0)
        .single()
        .expect("start")
}

pub fn sim_config(duration_s: i64, step_s: i64) -> SimulationConfig {
    SimulationConfig {
        metrics_min_hvac_runtime_fraction: hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
        metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        daylight_saving: hares_input::DaylightSavingMode::default(),
        grid: Default::default(),
        max_memory_rows: None,
        scenario_seed: None,
        schedule_diversity: Default::default(),
        start_time: start_at(),
        duration: Duration::seconds(duration_s),
        time_res: Duration::seconds(step_s),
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
    }
}

/// The full-year hourly inputs: the gas furnace fixture.
pub fn cz2a_config(
    duration_s: i64,
    step_s: i64,
    overrides: Option<serde_json::Value>,
) -> DwellingConfig {
    let fixture = project_root().join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh");
    DwellingConfig {
        hpxml: InputSource::Path(fixture.join("building.xml")),
        schedule: Some(InputSource::Path(fixture.join("schedule.csv"))),
        weather: WeatherInput::Path(project_root().join("data/examples/USA_CO_Denver.epw")),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings {
            sim_config: sim_config(duration_s, step_s),
            overrides,
            bldg_id: 1,
            patches: None,
        },
        zone_manifest: None,
    }
}

/// Asserts two zone-state slices are bit-identical, distinguishing `-0.0`
/// from `0.0` and NaN payloads.
pub fn assert_zones_bitwise_equal(actual: &[ZoneState], expected: &[ZoneState], context: &str) {
    assert_eq!(
        actual.len(),
        expected.len(),
        "{context}: zone counts differ"
    );
    for (actual, expected) in actual.iter().zip(expected) {
        let ZoneState {
            id,
            temperature_c,
            humidity_ratio,
            volume_m3,
        } = actual;
        assert_eq!(id, &expected.id, "{context}: zone ids differ");
        assert_eq!(
            temperature_c.to_bits(),
            expected.temperature_c.to_bits(),
            "{context}: zone {} temperature bits differ",
            id.0
        );
        assert_eq!(
            humidity_ratio.to_bits(),
            expected.humidity_ratio.to_bits(),
            "{context}: zone {} humidity bits differ",
            id.0
        );
        assert_eq!(
            volume_m3.to_bits(),
            expected.volume_m3.to_bits(),
            "{context}: zone {} volume bits differ",
            id.0
        );
    }
}

fn assert_solar_irradiance_bitwise_equal(
    actual: &[SurfaceIrradiance],
    expected: &[SurfaceIrradiance],
    context: &str,
) {
    assert_eq!(
        actual.len(),
        expected.len(),
        "{context}: surface count differs"
    );
    for (actual, expected) in actual.iter().zip(expected) {
        let SurfaceIrradiance {
            surface_id,
            direct_w_m2,
            diffuse_w_m2,
            reflected_w_m2,
            angle_of_incidence_rad,
        } = actual;
        assert_eq!(*surface_id, expected.surface_id, "{context}: surface id");
        assert_eq!(
            direct_w_m2.to_bits(),
            expected.direct_w_m2.to_bits(),
            "{context}: surface {surface_id} direct"
        );
        assert_eq!(
            diffuse_w_m2.to_bits(),
            expected.diffuse_w_m2.to_bits(),
            "{context}: surface {surface_id} diffuse"
        );
        assert_eq!(
            reflected_w_m2.to_bits(),
            expected.reflected_w_m2.to_bits(),
            "{context}: surface {surface_id} reflected"
        );
        assert_eq!(
            angle_of_incidence_rad.to_bits(),
            expected.angle_of_incidence_rad.to_bits(),
            "{context}: surface {surface_id} angle of incidence"
        );
    }
}

/// Asserts two full [`WeatherState`] values are bit-identical on every scalar
/// field and every surface irradiance. The exhaustive destructuring turns a
/// new `WeatherState` field into a compile error until it is compared here.
pub fn assert_weather_bitwise_equal(actual: &WeatherState, expected: &WeatherState, context: &str) {
    let WeatherState {
        outdoor_temp_c,
        outdoor_humidity_ratio,
        outdoor_wet_bulb_c,
        outdoor_enthalpy_j_kg,
        wind_speed_m_s,
        wind_dir_deg,
        ground_temp_c,
        sky_temp_c,
        pressure_kpa,
        solar_irradiance,
        ghi_w_m2,
        dni_w_m2,
        dhi_w_m2,
        solar_altitude_deg,
        solar_azimuth_deg,
        mains_temp_c,
        rainfall_m,
        ground_albedo,
        ground_t_mean_c,
        ground_t_amplitude_c,
        ground_phase_day,
        day_of_year,
    } = actual;
    macro_rules! same_bits {
        ($field:ident) => {
            assert_eq!(
                $field.to_bits(),
                expected.$field.to_bits(),
                "{context}: {}",
                stringify!($field)
            );
        };
    }
    same_bits!(outdoor_temp_c);
    same_bits!(outdoor_humidity_ratio);
    same_bits!(outdoor_wet_bulb_c);
    same_bits!(outdoor_enthalpy_j_kg);
    same_bits!(wind_speed_m_s);
    same_bits!(wind_dir_deg);
    same_bits!(ground_temp_c);
    same_bits!(sky_temp_c);
    same_bits!(pressure_kpa);
    same_bits!(ghi_w_m2);
    same_bits!(dni_w_m2);
    same_bits!(dhi_w_m2);
    same_bits!(solar_altitude_deg);
    same_bits!(solar_azimuth_deg);
    same_bits!(mains_temp_c);
    same_bits!(rainfall_m);
    same_bits!(ground_albedo);
    same_bits!(ground_t_mean_c);
    same_bits!(ground_t_amplitude_c);
    same_bits!(ground_phase_day);
    same_bits!(day_of_year);
    assert_solar_irradiance_bitwise_equal(solar_irradiance, &expected.solar_irradiance, context);
}

/// Asserts the tick-driven [`WeatherState`] fields a file-backed and an
/// external-weather step genuinely share: every tick-supplied field plus the
/// climate-summary ground constants and this step's solar projection. The
/// four non-tick fields external weather deliberately synthesizes from its
/// documented baseline (`wind_dir_deg`, `ground_temp_c`, `rainfall_m`,
/// `ground_albedo`) are bound but not compared.
pub fn assert_weather_tick_driven_bitwise_equal(
    actual: &WeatherState,
    expected: &WeatherState,
    context: &str,
) {
    let WeatherState {
        outdoor_temp_c,
        outdoor_humidity_ratio,
        outdoor_wet_bulb_c,
        outdoor_enthalpy_j_kg,
        wind_speed_m_s,
        wind_dir_deg: _,
        ground_temp_c: _,
        sky_temp_c,
        pressure_kpa,
        solar_irradiance,
        ghi_w_m2,
        dni_w_m2,
        dhi_w_m2,
        solar_altitude_deg,
        solar_azimuth_deg,
        mains_temp_c,
        rainfall_m: _,
        ground_albedo: _,
        ground_t_mean_c,
        ground_t_amplitude_c,
        ground_phase_day,
        day_of_year,
    } = actual;
    macro_rules! same_bits {
        ($field:ident) => {
            assert_eq!(
                $field.to_bits(),
                expected.$field.to_bits(),
                "{context}: {}",
                stringify!($field)
            );
        };
    }
    same_bits!(outdoor_temp_c);
    same_bits!(outdoor_humidity_ratio);
    same_bits!(outdoor_wet_bulb_c);
    same_bits!(outdoor_enthalpy_j_kg);
    same_bits!(wind_speed_m_s);
    same_bits!(sky_temp_c);
    same_bits!(pressure_kpa);
    same_bits!(ghi_w_m2);
    same_bits!(dni_w_m2);
    same_bits!(dhi_w_m2);
    same_bits!(solar_altitude_deg);
    same_bits!(solar_azimuth_deg);
    same_bits!(mains_temp_c);
    same_bits!(ground_t_mean_c);
    same_bits!(ground_t_amplitude_c);
    same_bits!(ground_phase_day);
    same_bits!(day_of_year);
    assert_solar_irradiance_bitwise_equal(solar_irradiance, &expected.solar_irradiance, context);
}

pub const RESUME_TOTAL_STEPS: usize = 96;

/// One resume scenario: a building, its weather and start day, and the step
/// at which the run is checkpointed.
pub struct ResumeCase {
    pub hpxml_path: PathBuf,
    pub weather_file: &'static str,
    pub utc_offset_west_h: i32,
    pub month: u32,
    pub day: u32,
    pub checkpoint_step: usize,
}

pub fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

pub fn resume_home_dir() -> PathBuf {
    repo_root().join("tests/fixtures/resstock/2025.1/bldg0176227")
}

pub fn resumable_dwelling_config(case: &ResumeCase) -> DwellingConfig {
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
pub fn resume_dwelling_config(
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
            physics_profile: hares_input::PhysicsProfile::default(),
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
