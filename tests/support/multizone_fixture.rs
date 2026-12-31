//! Shared assembled multi-zone dwelling fixture for the end-to-end and
//! allocation tests.
//!
//! The fixture starts from the real `cz2a_gas_furnace_ac_res_wh` HPXML home
//! (slab floor, attic, weather, and schedule) and overlays the canonical
//! `ZoneManifest`: two conditioned indoor zones, one floating unconditioned
//! indoor room, a closed multi-layer partition, an open doorway, and two
//! per-zone `IdealHVAC` systems whose capacities are omitted so the
//! production assembly runs simultaneous multi-zone design-day autosizing.
#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::Arc;

use hares_core::{Dwelling, DwellingConfig, DwellingSettings};
use hares_input::{
    DefaultsSource, Destination, Frequency, InputSource, ReportSpec, Selection, SimulationConfig,
    WeatherInput,
};

#[path = "cz2a_geometry.rs"]
mod cz2a_geometry;
pub use cz2a_geometry::*;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

pub fn cz2a_fixture_dir() -> PathBuf {
    project_root().join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh")
}

/// The cz2a building envelope with the original furnace and air conditioner
/// replaced by two capacity-free `IdealHVAC` heating systems, one per
/// conditioned zone.
fn two_zone_ideal_xml() -> String {
    let base =
        std::fs::read_to_string(cz2a_fixture_dir().join("building.xml")).expect("fixture reads");
    let heating_start = base.find("<HeatingSystem>").expect("heating system opens");
    let heating_end = base
        .find("</HeatingSystem>")
        .expect("heating system closes")
        + "</HeatingSystem>".len();
    let cooling_start = base.find("<CoolingSystem>").expect("cooling system opens");
    let cooling_end = base
        .find("</CoolingSystem>")
        .expect("cooling system closes")
        + "</CoolingSystem>".len();
    let heating_block = base[heating_start..heating_end].to_string();
    let cooling_block = base[cooling_start..cooling_end].to_string();
    let ideal_system = |id: &str| {
        format!(
            r#"<HeatingSystem>
              <SystemIdentifier id='{id}'/>
              <HeatingSystemType>
                <IdealHVAC/>
              </HeatingSystemType>
              <HeatingSystemFuel>electricity</HeatingSystemFuel>
              <FractionHeatLoadServed>1.0</FractionHeatLoadServed>
            </HeatingSystem>"#
        )
    };
    let replacement = format!(
        "{}{}",
        ideal_system("IdealHeatLiving"),
        ideal_system("IdealHeatBedroom")
    );
    base.replacen(&heating_block, &replacement, 1)
        .replacen(&cooling_block, "", 1)
}

fn multizone_manifest() -> String {
    format!(
        r#"schema_version = 1
apportion_by_floor_area = true

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
display_name = "Living"
floor_area_m2 = {CZ2A_THREE_ZONE_LIVING_AREA_M2}
volume_m3 = {CZ2A_THREE_ZONE_LIVING_VOLUME_M3}
heating_setpoint_c = 18.0
cooling_setpoint_c = 22.0

[[zones]]
key = "bedroom"
kind = "indoor"
conditioning = "conditioned"
display_name = "Bedroom"
floor_area_m2 = {CZ2A_THREE_ZONE_BEDROOM_AREA_M2}
volume_m3 = {CZ2A_THREE_ZONE_BEDROOM_VOLUME_M3}
# A degenerate 20/20 C bang-bang band keeps this partition-only zone actively
# cooling in January while the exterior living zone heats, so the first
# post-restore solve is a mixed-direction K x K ideal-HVAC solve.
heating_setpoint_c = 20.0
cooling_setpoint_c = 20.0

[[zones]]
key = "sunroom"
kind = "indoor"
conditioning = "unconditioned"
display_name = "Sunroom"
floor_area_m2 = {CZ2A_THREE_ZONE_SUNROOM_AREA_M2}
volume_m3 = {CZ2A_THREE_ZONE_SUNROOM_VOLUME_M3}

[[partitions]]
id = "living-bedroom-partition"
zone_a = "living"
zone_b = "bedroom"
area_m2 = 10.0
solar_absorptance = 0.5
emittance = 0.9

[[partitions.material_layers]]
thickness_m = 0.0127
conductivity_w_m_k = 0.16
density_kg_m3 = 800.0
specific_heat_j_kg_k = 1090.0

[[partitions.material_layers]]
thickness_m = 0.089
conductivity_w_m_k = 0.04
density_kg_m3 = 30.0
specific_heat_j_kg_k = 840.0

[[partitions.material_layers]]
thickness_m = 0.0127
conductivity_w_m_k = 0.16
density_kg_m3 = 800.0
specific_heat_j_kg_k = 1090.0

[[partitions]]
id = "living-sunroom-partition"
zone_a = "living"
zone_b = "sunroom"
area_m2 = 6.0
r_value_m2_k_w = 0.65

[[doorways]]
connection_id = "living-sunroom-arch"
zone_a = "living"
zone_b = "sunroom"
width_m = 0.9
height_m = 2.1
open_fraction = 1.0
permanent_opening = true

[[hvac_bindings]]
equipment = "IdealHeatLiving"
zone_key = "living"

[[hvac_bindings]]
equipment = "IdealHeatBedroom"
zone_key = "bedroom"

[[hvac_bindings]]
equipment = "WholeVentilationFan"
zone_key = "living"

[[zone_loads]]
load = "Electric Resistance Water Heater"
zone_key = "bedroom"

[[occupancy]]
zone_key = "living"
share = 0.5

[[occupancy]]
zone_key = "bedroom"
share = 0.3

[[occupancy]]
zone_key = "sunroom"
share = 0.2
"#
    )
}

/// The assembled multi-zone fixture's configuration: real HPXML, schedule,
/// weather, and defaults with the canonical zone manifest sidecar.
pub fn multizone_config(steps: usize, metrics: bool, reports: Vec<ReportSpec>) -> DwellingConfig {
    let home = cz2a_fixture_dir();
    let sim_config = SimulationConfig::from_toml(
        r#"
start_time = "2024-01-15T00:00:00-07:00"
duration = 3600
time_res = 900
warmup = "disabled"
"#,
    )
    .expect("the multi-zone simulation config parses");
    let mut sim_config = sim_config;
    sim_config.duration = chrono::Duration::seconds(900 * steps as i64);
    sim_config.metrics = metrics;
    sim_config.reports = reports;
    sim_config.output_chunk_size = 64;
    sim_config.master_seed = 42;
    DwellingConfig {
        hpxml: InputSource::Text(Arc::from(two_zone_ideal_xml())),
        schedule: Some(InputSource::Path(home.join("schedule.csv"))),
        weather: WeatherInput::Path(project_root().join("data/examples/USA_CO_Denver.epw")),
        defaults: DefaultsSource::directory(hares_core::shipped_defaults_dir()),
        settings: DwellingSettings::new(sim_config, None, 42, None),
        zone_manifest: Some(InputSource::Text(Arc::from(multizone_manifest()))),
    }
}

/// The fixture's standard memory report carrying the per-zone output
/// columns.
pub fn frame_report(verbosity: u8) -> ReportSpec {
    ReportSpec {
        name: "frame".to_string(),
        selection: Selection::Verbosity(verbosity),
        frequency: Frequency::Timestep,
        destination: Destination::Memory,
    }
}

/// Build the assembled multi-zone dwelling through the production
/// `Dwelling::from_config` entry point.
pub fn multizone_dwelling(steps: usize, metrics: bool, reports: Vec<ReportSpec>) -> Dwelling {
    Dwelling::from_config(multizone_config(steps, metrics, reports))
        .expect("the assembled multi-zone dwelling builds")
}

/// The cz2a parity fixture's HPXML text, for tests that edit the document.
pub fn cz2a_xml_text() -> String {
    std::fs::read_to_string(cz2a_fixture_dir().join("building.xml"))
        .expect("the cz2a fixture reads")
}

/// The cz2a fixture with two gas furnaces (each serving `fraction` of the
/// heating load) sharing the heating axis, optionally naming the first as
/// primary.
pub fn cz2a_two_furnace_xml(fraction: &str, primary_first: bool) -> String {
    let base = cz2a_xml_text();
    let block_start = base.find("<HeatingSystem>").expect("heating system opens");
    let block_end = base
        .find("</HeatingSystem>")
        .expect("heating system closes")
        + "</HeatingSystem>".len();
    let block = &base[block_start..block_end];
    let first = block.replace(
        "<FractionHeatLoadServed>1.0</FractionHeatLoadServed>",
        &format!("<FractionHeatLoadServed>{fraction}</FractionHeatLoadServed>"),
    );
    assert_ne!(first, block, "the furnace carries its fraction");
    let second = first.replace("id='HeatingSystem1'", "id='HeatingSystem2'");
    let xml = base.replace(block, &format!("{first}{second}"));
    if primary_first {
        xml.replace(
            "<HVACPlant>",
            "<HVACPlant><PrimarySystems><PrimaryHeatingSystem idref=\"HeatingSystem1\"/></PrimarySystems>",
        )
    } else {
        xml
    }
}

/// Two conditioned zones with both setpoints (so the fixture's unbound
/// HVACControl is superseded by the manifest) and the HVAC/fan systems bound.
pub fn two_conditioned_manifest(extra_hvac_bindings: &str) -> String {
    format!(
        r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = {CZ2A_LIVING_AREA_M2}
volume_m3 = {CZ2A_LIVING_VOLUME_M3}
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[zones]]
key = "bedroom"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = {CZ2A_BEDROOM_AREA_M2}
volume_m3 = {CZ2A_BEDROOM_VOLUME_M3}
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[hvac_bindings]]
equipment = "HeatingSystem1"
zone_key = "living"

[[hvac_bindings]]
equipment = "CoolingSystem1"
zone_key = "living"

[[hvac_bindings]]
equipment = "WholeVentilationFan"
zone_key = "living"
{extra_hvac_bindings}
"#
    )
}

/// The canonical living + sunroom split manifest with the two conditioned
/// zones' partition, doorway, HVAC bindings, and occupancy shares.
pub fn living_sunroom_manifest(cooling_setpoint_c: f64) -> String {
    format!(
        r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
display_name = "Living"
floor_area_m2 = {CZ2A_LIVING_AREA_M2}
volume_m3 = {CZ2A_LIVING_VOLUME_M3}
heating_setpoint_c = 20.0
cooling_setpoint_c = {cooling_setpoint_c}

[[zones]]
key = "sunroom"
kind = "indoor"
conditioning = "unconditioned"
display_name = "Sunroom"
floor_area_m2 = {CZ2A_BEDROOM_AREA_M2}
volume_m3 = {CZ2A_BEDROOM_VOLUME_M3}

[[partitions]]
id = "living-sunroom-partition"
zone_a = "living"
zone_b = "sunroom"
area_m2 = {CZ2A_PARTITION_AREA_M2}
r_value_m2_k_w = {CZ2A_PARTITION_R_VALUE_M2_K_W}

[[doorways]]
connection_id = "living-sunroom-door"
zone_a = "living"
zone_b = "sunroom"
width_m = {CZ2A_DOORWAY_WIDTH_M}
height_m = {CZ2A_DOORWAY_HEIGHT_M}
open_fraction = 1.0

[[hvac_bindings]]
equipment = "HeatingSystem1"
zone_key = "living"

[[hvac_bindings]]
equipment = "CoolingSystem1"
zone_key = "living"

[[occupancy]]
zone_key = "living"
share = 0.7

[[occupancy]]
zone_key = "sunroom"
share = 0.3
"#
    )
}

/// One conditioned living zone beside an unconditioned storage attic that
/// shares an open doorway with a sizing open fraction.
pub fn living_with_storage_attic_doorway_manifest(
    sizing_open_fraction: f64,
    occupancy: &str,
) -> String {
    format!(
        r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 48.0
volume_m3 = 129.6
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[zones]]
key = "storage_attic"
kind = "attic"
conditioning = "unconditioned"
floor_area_m2 = 20.0
volume_m3 = 50.0

[[doorways]]
connection_id = "living-attic-hatch"
zone_a = "living"
zone_b = "storage_attic"
width_m = 0.9
height_m = 2.1
open_fraction = 0.0
sizing_open_fraction = {sizing_open_fraction}

[[hvac_bindings]]
equipment = "Ideal HVAC"
zone_key = "living"
{occupancy}
"#
    )
}

/// One conditioned indoor zone beside an unconditioned legacy garage.
pub fn single_indoor_auxiliary_manifest() -> &'static str {
    r#"
schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 111.483648
volume_m3 = 271.84176
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[zones]]
key = "parking"
kind = "garage"
conditioning = "unconditioned"
floor_area_m2 = 111.483648
volume_m3 = 100.0

[[hvac_bindings]]
equipment = "HeatingSystem1"
zone_key = "parking"
"#
}

/// A synthetic TOML configuration with the manifest prefix prepended.
pub fn synthetic_toml(manifest_prefix: &str) -> String {
    format!(
        r#"{manifest_prefix}
[simulation]
start_time = "2024-01-01T00:00:00-07:00"
duration = 14400
time_res = 3600
master_seed = 0
metrics = true

[[simulation.reports]]
name = "frame"
selection = {{ verbosity = 2 }}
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
cooling_c = 27.0

[infiltration]
ach = 0.5
"#
    )
}

/// A synthetic two-zone TOML configuration with the manifest zones prepended.
pub fn synthetic_two_zone_toml(
    manifest_before_tables: &str,
    ventilation_table: &str,
    boundaries: &str,
) -> String {
    format!(
        r#"{manifest_before_tables}
[simulation]
start_time = "2024-01-01T00:00:00-07:00"
duration = 7200
time_res = 3600
master_seed = 0

[schedule]
occupants_present = false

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
cooling_c = 27.0

[infiltration]
ach = 0.0
{ventilation_table}
{boundaries}
"#
    )
}

pub const TWO_ZONE_MANIFEST_ZONES: &str = r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 36.0
volume_m3 = 97.2

[[zones]]
key = "sunroom"
kind = "indoor"
conditioning = "unconditioned"
floor_area_m2 = 12.0
volume_m3 = 32.4

[[partitions]]
zone_a = "living"
zone_b = "sunroom"
area_m2 = 8.0
r_value_m2_k_w = 0.65
"#;

/// Run eight steps of a config and return the observable outputs compared by
/// the normalized one-zone equivalence checks.
pub fn run_observables(
    config: DwellingConfig,
) -> (
    Vec<hares_core::StepResult>,
    Option<hares_core::RunMetrics>,
    hares_core::ResolvedModel,
    Vec<arrow::record_batch::RecordBatch>,
) {
    let mut dwelling = Dwelling::from_config(config).expect("the dwelling builds");
    let mut steps = Vec::new();
    for _ in 0..8 {
        steps.push(dwelling.step().expect("the step runs"));
    }
    let resolved = dwelling.resolved_model().clone();
    let run = dwelling.finish().expect("the run finishes");
    let batches = run
        .reports
        .iter()
        .flat_map(|report| report.batches().iter().cloned())
        .collect();
    (steps, run.metrics.clone(), resolved, batches)
}

pub fn assert_same_observables(
    label: &str,
    legacy: &(
        Vec<hares_core::StepResult>,
        Option<hares_core::RunMetrics>,
        hares_core::ResolvedModel,
        Vec<arrow::record_batch::RecordBatch>,
    ),
    candidate: &(
        Vec<hares_core::StepResult>,
        Option<hares_core::RunMetrics>,
        hares_core::ResolvedModel,
        Vec<arrow::record_batch::RecordBatch>,
    ),
) {
    assert_eq!(
        legacy.2.zones, candidate.2.zones,
        "{label}: resolved zone labels/geometry differ"
    );
    assert_eq!(
        legacy.2.equipment, candidate.2.equipment,
        "{label}: resolved capacities/parameters differ"
    );
    assert_eq!(
        legacy.2.boundaries, candidate.2.boundaries,
        "{label}: resolved boundaries differ"
    );
    assert_eq!(legacy.0, candidate.0, "{label}: step results differ");
    assert_eq!(legacy.1, candidate.1, "{label}: metrics differ");
    assert_eq!(legacy.3, candidate.3, "{label}: report batches differ");
}

/// A live ventilation fan equipment instance bound to `zone`.
pub fn live_ventilation_fan(
    dwelling: &Dwelling,
    name: &str,
    zone: hares_types::ZoneId,
    ventilation_type: &str,
    sensible_effectiveness: Option<f64>,
) -> Box<dyn hares_equipment::Equipment> {
    live_ventilation_fan_with_hours(
        dwelling,
        name,
        zone,
        ventilation_type,
        sensible_effectiveness,
        None,
    )
}

/// A live ventilation fan with an explicit daily operating-hours budget.
pub fn live_ventilation_fan_with_hours(
    dwelling: &Dwelling,
    name: &str,
    zone: hares_types::ZoneId,
    ventilation_type: &str,
    sensible_effectiveness: Option<f64>,
    hours_in_operation: Option<f64>,
) -> Box<dyn hares_equipment::Equipment> {
    use hares_equipment::{EquipmentConfig, EquipmentRegistry, VentilationConfig};

    let config = EquipmentConfig::from_typed(
        name.to_string(),
        "Ventilation Fan".to_string(),
        VentilationConfig {
            equipment_id: None,
            zone_id: Some(zone.0),
            flow_rate_m3_s: 0.03,
            fan_power_w: Some(20.0),
            supply_fan_power_w: None,
            exhaust_fan_power_w: None,
            sensible_effectiveness,
            latent_effectiveness: None,
            bypass_temp_min_c: None,
            bypass_temp_max_c: None,
            bypass_indoor_min_temp_c: None,
            defrost_temp_c: None,
            defrost_initial_time_fraction: None,
            defrost_time_increase_rate_per_k: None,
            ventilation_type: Some(ventilation_type.to_string()),
            balanced: Some(ventilation_type != "exhaust only"),
            hours_in_operation,
        },
    )
    .expect("the fan config builds");
    let mut equipment = EquipmentRegistry::new()
        .create("Ventilation Fan", config.clone())
        .expect("the fan constructs");
    equipment
        .init(&config, dwelling.latest_env())
        .expect("the fan initializes against the dwelling environment");
    equipment
}

/// The fixture's canonical geometry constants and the manifests it consumes
/// obey the manifest floor-area x ceiling-height = volume rule.
#[test]
fn cz2a_canonical_geometry_is_consistent() {
    let tolerance = hares_input::zone_manifest::GEOMETRY_CONSISTENCY_TOLERANCE;
    for (label, area, volume) in [
        ("living", CZ2A_LIVING_AREA_M2, CZ2A_LIVING_VOLUME_M3),
        (
            "bedroom/sunroom",
            CZ2A_BEDROOM_AREA_M2,
            CZ2A_BEDROOM_VOLUME_M3,
        ),
    ] {
        let expected = area * CZ2A_CEILING_HEIGHT_M;
        assert!(
            (volume - expected).abs() <= tolerance * expected.max(volume),
            "{label}: volume {volume} must match area {area} * height {CZ2A_CEILING_HEIGHT_M} = {expected}"
        );
    }

    let manifest = hares_input::parse_zone_manifest_str(&multizone_manifest(), "cz2a manifest")
        .expect("the canonical multi-zone manifest parses");
    assert_eq!(manifest.zones.len(), 3);
    let total_area: f64 = manifest
        .zones
        .iter()
        .filter_map(|zone| zone.floor_area_m2)
        .sum();
    let total_volume: f64 = manifest
        .zones
        .iter()
        .filter_map(|zone| zone.volume_m3)
        .sum();
    assert!(
        (total_area - CZ2A_THREE_ZONE_TOTAL_AREA_M2).abs() < 1e-6,
        "consumed manifest indoor area {total_area} must equal {CZ2A_THREE_ZONE_TOTAL_AREA_M2}"
    );
    assert!(
        (total_volume - CZ2A_THREE_ZONE_TOTAL_VOLUME_M3).abs() < 1e-6,
        "consumed manifest indoor volume {total_volume} must equal {CZ2A_THREE_ZONE_TOTAL_VOLUME_M3}"
    );
    for zone in &manifest.zones {
        let area = zone.floor_area_m2.expect("manifest zone declares an area");
        let volume = zone.volume_m3.expect("manifest zone declares a volume");
        let expected = area * CZ2A_CEILING_HEIGHT_M;
        assert!(
            (volume - expected).abs() <= tolerance * expected.max(volume),
            "consumed zone '{}': volume {volume} must match area {area} * height {CZ2A_CEILING_HEIGHT_M} = {expected}",
            zone.key
        );
    }

    let split = hares_input::parse_zone_manifest_str(
        &living_sunroom_manifest(27.0),
        "living-sunroom manifest",
    )
    .expect("the living-sunroom manifest parses");
    let living = split
        .zones
        .iter()
        .find(|zone| zone.key == hares_types::ZoneKey::from("living"))
        .expect("living zone present");
    let area = living.floor_area_m2.expect("living area");
    let volume = living.volume_m3.expect("living volume");
    let expected = area * CZ2A_CEILING_HEIGHT_M;
    assert!(
        (volume - expected).abs() <= tolerance * expected.max(volume),
        "living-sunroom manifest: living volume {volume} must match area {area} * height {CZ2A_CEILING_HEIGHT_M} = {expected}"
    );
}
