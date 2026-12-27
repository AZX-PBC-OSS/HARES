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

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn cz2a_fixture_dir() -> PathBuf {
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

const MULTIZONE_MANIFEST: &str = r#"
schema_version = 1
apportion_by_floor_area = true

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
display_name = "Living"
floor_area_m2 = 55.0
volume_m3 = 148.5
heating_setpoint_c = 18.0
cooling_setpoint_c = 22.0

[[zones]]
key = "bedroom"
kind = "indoor"
conditioning = "conditioned"
display_name = "Bedroom"
floor_area_m2 = 38.322432
volume_m3 = 103.470568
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
floor_area_m2 = 18.161216
volume_m3 = 49.035283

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
"#;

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
        weather: WeatherInput::Path(home.join("weather.epw")),
        defaults: DefaultsSource::directory(hares_core::shipped_defaults_dir()),
        settings: DwellingSettings::new(sim_config, None, 42, None),
        zone_manifest: Some(InputSource::Text(Arc::from(MULTIZONE_MANIFEST))),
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
