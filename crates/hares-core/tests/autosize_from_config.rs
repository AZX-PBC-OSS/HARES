use hares_core::DwellingSettings;
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{Datelike, Duration, NaiveDate, TimeZone, Timelike};
use hares_core::{Dwelling, DwellingBlueprintBuilder, DwellingConfig};
use hares_input::SimulationConfig;
use hares_types::{ControlSignal, OperatingMode, telemetry_keys as tk};

#[path = "../../../tests/support/fixture_start.rs"]
mod fixture_start;

#[path = "../../../tests/support/cz2a_geometry.rs"]
mod cz2a_geometry;
use cz2a_geometry::*;

mod common;

fn write_file(dir: &Path, name: &str, contents: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, contents).expect("failed to write input file");
    path
}

fn build_minimal_epw() -> String {
    let mut lines = vec![
        "LOCATION,Test Site,CO,USA,TMY3,999999,39.74,-104.99,-7.0,1609.3".to_string(),
        "DESIGN CONDITIONS,0".to_string(),
        "GROUND TEMPERATURES,0".to_string(),
        "TYPICAL/EXTREME PERIODS,0".to_string(),
        "HOLIDAYS/DAYLIGHT SAVINGS,No,0,0,0".to_string(),
        "COMMENTS 1,synthetic".to_string(),
        "COMMENTS 2,synthetic".to_string(),
        "DATA PERIODS,1,1,Data,Sunday, 1/ 1,12/31".to_string(),
    ];

    let start_date = NaiveDate::from_ymd_opt(2021, 1, 1).expect("valid date");
    let start_time = start_date.and_hms_opt(0, 0, 0).expect("valid time");
    for i in 0..8760 {
        let timestamp = start_time + Duration::hours(i as i64);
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
            "20.0".to_string(),
            "10.0".to_string(),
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
    lines.join("\n")
}

fn build_minimal_schedule() -> String {
    let start = fixture_start::fixture_start();
    let mut lines = vec!["Time,Dummy".to_string()];
    for i in 0..60 {
        let ts = start + Duration::minutes(i as i64);
        lines.push(format!("{},0.0", ts.format("%Y-%m-%dT%H:%M:%S-07:00")));
    }
    lines.join("\n")
}

fn furnace_without_heating_capacity_hpxml() -> &'static str {
    r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site>
          <SiteType>suburban</SiteType>
          <ShieldingofHome>normal</ShieldingofHome>
          <Latitude>39.74</Latitude>
          <Longitude>-104.99</Longitude>
        </Site>
        <BuildingConstruction>
          <NumberofBedrooms>3</NumberofBedrooms>
          <ConditionedFloorArea units="ft2">2000</ConditionedFloorArea>
          <ConditionedBuildingVolume units="ft3">16000</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <AirInfiltrationMeasurement>
          <BuildingAirLeakage>
            <UnitofMeasure>ACH</UnitofMeasure>
            <AirLeakage>0</AirLeakage>
          </BuildingAirLeakage>
        </AirInfiltrationMeasurement>
        <Walls>
          <Wall>
            <SystemIdentifier id="Wall1"/>
            <InteriorAdjacentTo>living space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">1200.0</Area>
            <Azimuth>180</Azimuth>
            <WallType><WoodStud/></WallType>
            <Insulation>
              <AssemblyEffectiveRValue>13.0</AssemblyEffectiveRValue>
            </Insulation>
          </Wall>
        </Walls>
        <Roofs>
          <Roof>
            <SystemIdentifier id="Roof1"/>
            <InteriorAdjacentTo>living space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">2000.0</Area>
            <RoofType>asphalt or fiberglass shingles</RoofType>
            <Pitch>4</Pitch>
            <Insulation>
              <AssemblyEffectiveRValue>30.0</AssemblyEffectiveRValue>
            </Insulation>
          </Roof>
        </Roofs>
        <Windows>
          <Window>
            <SystemIdentifier id="Win1"/>
            <Area units="ft2">40.0</Area>
            <Azimuth>180</Azimuth>
            <UFactor units="Btu/(h-ft2-F)">0.30</UFactor>
            <SHGC>0.40</SHGC>
            <InteriorShading>
              <SummerShadingCoefficient>0.70</SummerShadingCoefficient>
              <WinterShadingCoefficient>0.85</WinterShadingCoefficient>
            </InteriorShading>
            <AttachedToWall idref="Wall1"/>
          </Window>
        </Windows>
      </Enclosure>
      <Systems>
        <HVAC>
          <HeatingSystem>
            <HeatingSystemType><Furnace/></HeatingSystemType>
            <HeatingSystemFuel>natural gas</HeatingSystemFuel>
            <AnnualHeatingEfficiency>
              <Units>AFUE</Units>
              <Value>0.80</Value>
            </AnnualHeatingEfficiency>
          </HeatingSystem>
        </HVAC>
      </Systems>
    </BuildingDetails>
  </Building>
</HPXML>"#
}

fn build_minimal_dwelling(hpxml_xml: &str) -> Dwelling {
    let dir = tempfile::tempdir().expect("temp dir");
    let hpxml_path = write_file(dir.path(), "home.xml", hpxml_xml);
    let schedule_path = write_file(dir.path(), "schedule.csv", &build_minimal_schedule());
    let weather_path = write_file(dir.path(), "weather.epw", &build_minimal_epw());

    let start_time = fixture_start::fixture_start();

    let config = DwellingConfig {
        hpxml: InputSource::Path(hpxml_path),
        schedule: Some(InputSource::Path(schedule_path)),
        weather: WeatherInput::Path(weather_path),
        defaults: DefaultsSource::directory(hares_core::shipped_defaults_dir()),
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
                duration: Duration::hours(1),
                time_res: Duration::minutes(1),
                reports: Vec::new(),
                diagnostics: false,
                metrics: false,
                output_chunk_size: 128,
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
            42,
            None,
        ),
        zone_manifest: None,
    };

    Dwelling::from_config(config)
        .expect("Dwelling::from_config must succeed after HPXML equipment autosizing")
}

#[test]
fn from_config_autosizing_populates_heating_capacity() {
    let hpxml = furnace_without_heating_capacity_hpxml();
    let mut dwelling = build_minimal_dwelling(hpxml);

    let equipment_names: Vec<&str> = dwelling
        .equipment()
        .iter()
        .map(|e| e.descriptor().name.as_str())
        .collect();

    assert!(
        equipment_names.contains(&"Gas Furnace"),
        "Dwelling equipment should include Gas Furnace; got: {equipment_names:?}"
    );

    // Autosizing correctness is verified by construction: `from_config` succeeds
    // iff autosizing produced a non-zero heating capacity, because a zero-capacity
    // result leaves `heating_capacity_w` absent from the equipment spec, causing
    // `GasFurnace::init` → `require_typed()` to return `Err`. Since `EndUse::HVAC_HEATING`
    // is critical, `from_config` returns `Err` and the `expect()` in
    // `build_minimal_dwelling` panics. Autosizing failures emit `tracing::error!()`,
    // not `dwelling.warnings` — the construction path is the gate.

    let step_result = dwelling
        .step()
        .expect("first step must succeed after autosizing");

    assert!(
        step_result.net_electric_power_w.is_finite(),
        "Step result net electric power should be finite"
    );
}

fn cz4a_hpwh_fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/parity/cz4a_ashp_hpwh")
}

fn build_cz4a_hpwh_dwelling(
    hpxml_path: Option<PathBuf>,
    overrides: Option<serde_json::Value>,
) -> Dwelling {
    let home = cz4a_hpwh_fixture_dir();
    let sim_config = SimulationConfig::from_toml(
        r#"
start_time = "2024-02-27T00:00:00-07:00"
duration = 3600
time_res = 900
warmup = "disabled"
"#,
    )
    .expect("the cz4a simulation config parses");
    let config = DwellingConfig {
        hpxml: InputSource::Path(hpxml_path.unwrap_or_else(|| home.join("building.xml"))),
        schedule: Some(InputSource::Path(home.join("schedule.csv"))),
        weather: WeatherInput::Path(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data/examples/USA_CO_Denver.epw"),
        ),
        defaults: DefaultsSource::directory(hares_core::shipped_defaults_dir()),
        settings: DwellingSettings::new(sim_config, overrides, 42, None),
        zone_manifest: None,
    };
    Dwelling::from_config(config).expect("the cz4a HPWH fixture builds after compressor autosizing")
}

/// The committed cz4a HPWH fixture omits both capacities. Its compressor is
/// sized from the effective rated COP, its declared 80 gal tank is preserved,
/// and its backup element stays on the equipment model's default.
#[test]
fn from_config_autosizes_cz4a_hpwh_compressor_from_cop() {
    let mut dwelling = build_cz4a_hpwh_dwelling(None, None);

    let hpwh = dwelling
        .equipment()
        .iter()
        .find(|e| e.descriptor().equipment_type.as_ref() == "Heat Pump Water Heater")
        .expect("the dwelling has a heat pump water heater");
    let params = hpwh.resolved_parameters();
    let capacity_w = params
        .iter()
        .find(|p| p.name == "heating_capacity_w")
        .map(|p| p.value)
        .expect("the heat pump water heater resolves a capacity");
    // 500 W electrical input times the UEF-derived rated COP
    // (1.174536058 * 3.75 = 4.40451), the OCHRE / OpenStudio-HPXML compressor
    // sizing, never the electric-resistance first-hour rating.
    let expected_w = 500.0 * 1.174_536_058 * 3.75;
    assert!(
        (capacity_w - expected_w).abs() < 0.01,
        "expected {expected_w} W compressor capacity, got {capacity_w} W"
    );

    let volume_m3 = params
        .iter()
        .find(|p| p.name == "tank_volume_m3")
        .map(|p| p.value)
        .expect("the heat pump water heater resolves a tank volume");
    let expected_volume_m3 = 80.0 * 0.9 * 0.003_785_411_784;
    assert!(
        (volume_m3 - expected_volume_m3).abs() < 1e-6,
        "the declared 80 gal tank volume must be preserved, got {volume_m3} m3"
    );

    let step_result = dwelling
        .step()
        .expect("first step must succeed after autosizing");
    assert!(step_result.net_electric_power_w.is_finite());
}

/// A non-default `<WaterHeaterAutosizingFactor>` on an HPWH whose capacity is
/// omitted must scale the assembled compressor capacity end to end through
/// `Dwelling::from_config`. Because `HeatPumpWH::init` falls back to
/// `500 * cop` (factor 1.0) on its own, this test fails if the autosizing pass
/// is skipped or removed.
#[test]
fn from_config_applies_hpwh_autosizing_factor_end_to_end() {
    let xml = fs::read_to_string(cz4a_hpwh_fixture_dir().join("building.xml"))
        .expect("the committed cz4a HPWH fixture XML reads");
    let factor = 1.25_f64;
    let scaled_xml = xml.replacen(
        "</WaterHeatingSystem>",
        &format!(
            "  <extension><WaterHeaterAutosizingFactor>{factor}</WaterHeaterAutosizingFactor></extension>\n          </WaterHeatingSystem>"
        ),
        1,
    );
    assert_ne!(
        scaled_xml, xml,
        "test fixture must contain a WaterHeatingSystem closing tag"
    );

    let dir = tempfile::tempdir().expect("temp dir");
    let hpxml_path = write_file(dir.path(), "building.xml", &scaled_xml);
    let dwelling = build_cz4a_hpwh_dwelling(Some(hpxml_path), None);

    let hpwh = dwelling
        .equipment()
        .iter()
        .find(|e| e.descriptor().equipment_type.as_ref() == "Heat Pump Water Heater")
        .expect("the dwelling has a heat pump water heater");
    let capacity_w = hpwh
        .resolved_parameters()
        .iter()
        .find(|p| p.name == "heating_capacity_w")
        .map(|p| p.value)
        .expect("the heat pump water heater resolves a capacity");

    let unscaled_w = 500.0 * 1.174_536_058 * 3.75;
    let expected_w = unscaled_w * factor;
    assert!(
        (capacity_w - expected_w).abs() < 0.01,
        "expected factor-scaled compressor capacity {expected_w} W (not unscaled {unscaled_w} W), \
         got {capacity_w} W"
    );
}

/// Declared HPWH `tank_nodes`, `capacity_biquadratic_coeffs`, and
/// `cop_biquadratic_coeffs` overrides must survive the autosizing rebuild inside
/// `Dwelling::from_config` and govern the assembled equipment's stepped state.
#[test]
fn from_config_preserves_hpwh_tank_nodes_and_curves_through_autosizing() {
    let overrides = serde_json::json!({
        "Heat Pump Water Heater": {
            "tank_nodes": 12,
            "capacity_biquadratic_coeffs": [1.75, 0.0, 0.0, 0.0, 0.0, 0.0],
            "cop_biquadratic_coeffs": [1.5, 0.0, 0.0, 0.0, 0.0, 0.0],
        }
    });
    let mut dwelling = build_cz4a_hpwh_dwelling(None, Some(overrides));

    dwelling
        .step()
        .expect("first step must succeed with overridden HPWH tank layout and curves");

    let hpwh = dwelling
        .equipment()
        .iter()
        .find(|e| e.descriptor().equipment_type.as_ref() == "Heat Pump Water Heater")
        .expect("the dwelling has a heat pump water heater");

    let capacity_w = hpwh
        .resolved_parameters()
        .iter()
        .find(|p| p.name == "heating_capacity_w")
        .map(|p| p.value)
        .expect("the heat pump water heater resolves an autosized capacity");
    let expected_w = 500.0 * 1.174_536_058 * 3.75;
    assert!(
        (capacity_w - expected_w).abs() < 0.01,
        "expected autosized compressor capacity {expected_w} W, got {capacity_w} W"
    );

    let telemetry = hpwh.telemetry();
    assert!(
        telemetry.get("tank_node_11_c").is_some() && telemetry.get("tank_node_12_c").is_none(),
        "declared tank_nodes = 12 must survive autosizing into the assembled tank"
    );
    let cap_mult = telemetry
        .get("cap_mult")
        .expect("HPWH telemetry publishes cap_mult");
    assert!(
        (cap_mult - 1.75).abs() < 1e-9,
        "declared capacity_biquadratic_coeffs constant 1.75 must survive autosizing, got {cap_mult}"
    );
    let cop = telemetry.get("cop").expect("HPWH telemetry publishes cop");
    let expected_cop = 1.5 * 1.174_536_058 * 3.75;
    assert!(
        (cop - expected_cop).abs() < 1e-6,
        "declared cop_biquadratic_coeffs constant 1.5 must scale rated COP to {expected_cop}, \
         got {cop}"
    );
}

/// Every HPXML heating-system fuel label paired with the enum it must
/// resolve to.
const COMBUSTION_FUELS: &[(&str, hares_types::FuelType)] = &[
    ("natural gas", hares_types::FuelType::Gas),
    ("propane", hares_types::FuelType::Propane),
    ("fuel oil", hares_types::FuelType::Oil),
    ("wood", hares_types::FuelType::Wood),
    ("coal", hares_types::FuelType::Coal),
    ("wood pellets", hares_types::FuelType::WoodPellet),
];

/// The minimal single-furnace HPXML with an explicit heating capacity, so
/// the direct (non-autosized) resolution path builds the typed config.
fn furnace_with_heating_capacity_hpxml(fuel: &str) -> String {
    furnace_without_heating_capacity_hpxml().replace(
        "<HeatingSystemFuel>natural gas</HeatingSystemFuel>",
        &format!(
            "<HeatingSystemFuel>{fuel}</HeatingSystemFuel>\
             <HeatingCapacity units=\"Btu/h\">60000</HeatingCapacity>"
        ),
    )
}

/// The direct (non-autosized) HPXML path keeps the declared combustion fuel
/// on the assembled equipment's descriptor.
#[test]
fn from_config_direct_hpxml_preserves_combustion_fuel() {
    for (label, expected) in COMBUSTION_FUELS {
        let hpxml = furnace_with_heating_capacity_hpxml(label);
        let dwelling = build_minimal_dwelling(&hpxml);
        let furnace = dwelling
            .equipment()
            .iter()
            .find(|e| e.descriptor().name == "Gas Furnace")
            .expect("the direct dwelling assembles a combustion furnace");
        assert_eq!(
            furnace.descriptor().fuel,
            *expected,
            "a directly resolved {label} furnace must keep its fuel"
        );
    }
}

/// An autosized combustion furnace keeps the fuel its HPXML declared: the
/// capacity rebuild reads `fuel_type` from the spec's parameter bag rather
/// than falling back to the natural-gas default.
#[test]
fn from_config_autosizing_preserves_combustion_fuel() {
    for (label, expected) in COMBUSTION_FUELS {
        let hpxml = furnace_without_heating_capacity_hpxml().replace("natural gas", label);
        let dwelling = build_minimal_dwelling(&hpxml);
        let furnace = dwelling
            .equipment()
            .iter()
            .find(|e| e.descriptor().name == "Gas Furnace")
            .expect("the autosized dwelling assembles a combustion furnace");
        assert_eq!(
            furnace.descriptor().fuel,
            *expected,
            "an autosized {label} furnace must keep its fuel through the capacity rebuild"
        );
    }
}

/// HPXML's 90 percent electric-resistance efficiency reaches both the
/// assembled EIR and the equipment's metered input as its reciprocal.
#[test]
fn from_config_electric_resistance_efficiency_drives_reciprocal_runtime_eir() {
    let hpxml = furnace_with_heating_capacity_hpxml("natural gas")
        .replace(
            "<HeatingSystemType><Furnace/></HeatingSystemType>",
            "<HeatingSystemType><ElectricResistance/></HeatingSystemType>",
        )
        .replace(
            "<HeatingSystemFuel>natural gas</HeatingSystemFuel>",
            "<HeatingSystemFuel>electricity</HeatingSystemFuel>",
        )
        .replace("<Units>AFUE</Units>", "<Units>Percent</Units>")
        .replace("<Value>0.80</Value>", "<Value>90.0</Value>");
    let mut dwelling = build_minimal_dwelling(&hpxml);
    let expected_eir = 1.0 / 0.90;
    let baseboard = dwelling
        .equipment()
        .iter()
        .find(|e| e.descriptor().name == "Electric Baseboard")
        .expect("the dwelling assembles the electric-resistance heater");
    let rated_eir = baseboard
        .resolved_parameters()
        .iter()
        .find(|parameter| parameter.name == "rated_eir")
        .expect("the assembled heater publishes its EIR")
        .value;
    assert!(
        (rated_eir - expected_eir).abs() < 1e-12,
        "90 percent efficiency must assemble as EIR {expected_eir}, got {rated_eir}"
    );

    dwelling.apply_control(
        "Electric Baseboard",
        ControlSignal::ModeOverride {
            mode: OperatingMode::Heating,
        },
    );
    dwelling
        .step()
        .expect("the electric-resistance dwelling steps");
    let baseboard = dwelling
        .equipment()
        .iter()
        .find(|e| e.descriptor().name == "Electric Baseboard")
        .expect("the heater remains assembled");
    let flows = &baseboard.core_output().flows;
    let thermal_w = flows.thermal_output_w.unwrap_or(0.0);
    assert!(thermal_w > 0.0, "the mode override must fire the heater");
    let electric_w = flows
        .electric_w
        .expect("a firing resistance heater publishes electric input")
        .net_consumption_w();
    assert!(
        (electric_w - thermal_w * expected_eir).abs() < 1e-9,
        "electric input must be heat times the reciprocal efficiency: \
         {electric_w} W != {thermal_w} W * {expected_eir}"
    );
}

// ── Fraction-aware autosizing through the real assembly path ─────────────

/// The base.xml sample home with the gas furnace's declared capacity removed
/// (so its heating axis defers to autosizing), its heating served fraction
/// set to `value`, and `extra` injected ahead of the HeatingSystem's close,
/// written to a fresh temporary home. The capacity and fraction anchors are
/// each unique in the fixture.
fn autosize_home_with_heating_fraction(value: &str, extra: &str) -> (tempfile::TempDir, PathBuf) {
    let base = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/hpxml/ochre_samples/base.xml"),
    )
    .expect("base.xml reads");
    assert_eq!(
        base.matches("<HeatingCapacity>36000.0</HeatingCapacity>")
            .count(),
        1,
        "the furnace capacity anchor must be unique in the fixture"
    );
    assert_eq!(
        base.matches("<FractionHeatLoadServed>1.0</FractionHeatLoadServed>")
            .count(),
        1,
        "the furnace fraction anchor must be unique in the fixture"
    );
    let edited = base
        .replacen("<HeatingCapacity>36000.0</HeatingCapacity>", "", 1)
        .replacen(
            "<FractionHeatLoadServed>1.0</FractionHeatLoadServed>",
            &format!("<FractionHeatLoadServed>{value}</FractionHeatLoadServed>{extra}"),
            1,
        );
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("home.xml");
    std::fs::write(&path, edited).expect("the edited HPXML writes");
    (dir, path)
}

/// A one-step pre-dawn January window on the Denver fixtures' weather: cold
/// enough that the clamped twin's furnace still sits above the duct model's
/// leakage-fraction validity floor while its sequential request exceeds the
/// clamp, so the clamp leg exercises a capacity-limited furnace.
fn january_config(hpxml: &Path) -> DwellingConfig {
    // UTC-7, the offset the Denver fixtures' weather is written in.
    let start_time = chrono::FixedOffset::west_opt(7 * 3600)
        .expect("UTC-7 offset")
        .with_ymd_and_hms(2023, 1, 18, 5, 0, 0)
        .single()
        .expect("valid start time");
    DwellingConfig {
        hpxml: InputSource::Path(hpxml.to_path_buf()),
        schedule: None,
        weather: WeatherInput::Path(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(hares_core::shipped_defaults_dir()),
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
                duration: Duration::hours(1),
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
                physics_profile: hares_input::PhysicsProfile::default(),
            },
            None,
            1,
            None,
        ),
        zone_manifest: None,
    }
}

fn furnace(dwelling: &Dwelling) -> &dyn hares_equipment::Equipment {
    dwelling
        .equipment()
        .iter()
        .find(|e| e.descriptor().name == "Gas Furnace")
        .map(|e| &**e)
        .unwrap_or_else(|| panic!("the dwelling carries a Gas Furnace"))
}

/// The assembled furnace's rated capacity: the autosized nameplate the
/// dwelling built.
fn furnace_nameplate_w(dwelling: &Dwelling) -> f64 {
    named_nameplate_w(dwelling, "Gas Furnace")
}

fn furnace_delivered_w(dwelling: &Dwelling) -> f64 {
    furnace(dwelling)
        .core_output()
        .flows
        .thermal_output_w
        .unwrap_or_else(|| panic!("the Gas Furnace publishes thermal output"))
}

/// The assembled furnace's metered fuel input rate in watts.
fn furnace_fuel_w(dwelling: &Dwelling) -> f64 {
    furnace(dwelling)
        .core_output()
        .flows
        .fuel_w
        .expect("the Gas Furnace meters fuel input")
        .consumption_w
}

fn zone_temp_c(dwelling: &Dwelling) -> f64 {
    dwelling.latest_env().zones[0].temperature_c
}

fn residual_ideal_w(dwelling: &Dwelling) -> f64 {
    dwelling
        .thermal_solver()
        .component_gains()
        .residual_ideal_hvac_w
}

/// An autosized partial-fraction dwelling sizes once to its fraction of the
/// design load and the live sequential cascade serves the rest. The gas
/// furnace's capacity is omitted (autosizing deferred) and its heating
/// served fraction set to 0.4:
///
/// - the assembled furnace carries 0.4x the full-fraction twin's autosized
///   nameplate: the axis fraction scales the raw design load before the
///   Manual S oversizing factor, through the real HPXML resolution,
///   autosizing, and `Dwelling::from_config` assembly path;
/// - the twin dwellings reach the same zone temperature, with the partial
///   dwelling's unserved share reaching the residual ideal category;
/// - an `<AutosizingLimits>` maximum clamps the scaled raw load outright,
///   and the clamped furnace fills its whole clamped nameplate at the unit
///   (fuel input times AFUE equals the nameplate, where a runtime fraction
///   attenuation would meter only 0.4x of it) while its live delivery drops
///   below the unclamped twin's.
#[test]
fn from_config_autosizes_a_partial_fraction_dwelling_to_fraction_scaled_capacities() {
    let (_full_dir, full_path) = autosize_home_with_heating_fraction("1.0", "");
    let (_partial_dir, partial_path) = autosize_home_with_heating_fraction("0.4", "");

    let mut full = Dwelling::from_config(january_config(&full_path))
        .expect("the full-fraction dwelling builds from an autosized capacity");
    let mut partial = Dwelling::from_config(january_config(&partial_path))
        .expect("the partial-fraction dwelling builds from an autosized capacity");
    full.step().expect("the full-fraction dwelling steps");
    partial.step().expect("the partial-fraction dwelling steps");

    let full_nameplate = furnace_nameplate_w(&full);
    let partial_nameplate = furnace_nameplate_w(&partial);
    let nameplate_ratio = partial_nameplate / full_nameplate;
    assert!(
        (nameplate_ratio - 0.4).abs() < 1e-6,
        "the 0.4 heating fraction must scale the autosized nameplate through the \
         real assembly path: full={full_nameplate} W, partial={partial_nameplate} W, \
         ratio={nameplate_ratio}"
    );

    assert!(
        furnace_delivered_w(&full) > 0.0,
        "the full-fraction furnace must deliver heat in the January window"
    );
    assert!(
        residual_ideal_w(&partial) > 0.0,
        "the unserved share of the autosized partial-fraction dwelling must \
         reach the residual ideal category"
    );
    let (full_temp, partial_temp) = (zone_temp_c(&full), zone_temp_c(&partial));
    assert!(
        (full_temp - partial_temp).abs() < 0.2,
        "the residual must make up the unserved share of the autosized \
         partial-fraction dwelling: full={full_temp} C, partial={partial_temp} C"
    );

    // An <AutosizingLimits> maximum clamps the scaled raw load outright: the
    // clamped twin's nameplate is the limit itself, not the limit scaled by
    // the fraction. The clamp sits below the furnace's sequential request
    // (nine tenths of the share-limited unit's metered fuel-derived output),
    // so the unit fires at its whole autosized capacity while the residual
    // serves the rest.
    let afue = 0.92;
    let partial_request_w = furnace_fuel_w(&partial) * afue;
    let max_capacity_w = 0.9 * partial_request_w;
    let clamped_limits = format!(
        "<AutosizingLimits><MaxCapacity units=\"W\">{max_capacity_w}</MaxCapacity></AutosizingLimits>"
    );
    let (_clamped_dir, clamped_path) = autosize_home_with_heating_fraction("0.4", &clamped_limits);
    let mut clamped = Dwelling::from_config(january_config(&clamped_path))
        .expect("the clamped dwelling builds from an autosized capacity");
    clamped.step().expect("the clamped dwelling steps");

    let clamped_nameplate = furnace_nameplate_w(&clamped);
    assert!(
        (clamped_nameplate - max_capacity_w).abs() < 1e-6,
        "the <AutosizingLimits> maximum must win over the scaled raw load: \
         expected {max_capacity_w} W, got {clamped_nameplate} W"
    );
    // Unit-side proof of zero f-squared attenuation: the capacity-limited
    // furnace's fuel input times its AFUE reconstructs its whole rated
    // output. A runtime fraction multiplier would meter only 0.4x of it.
    let clamped_rated_output_w = furnace_fuel_w(&clamped) * afue;
    assert!(
        (clamped_rated_output_w - clamped_nameplate).abs() < clamped_nameplate * 1e-6,
        "the clamped furnace must fire at its whole autosized nameplate with no \
         runtime fraction attenuation: nameplate={clamped_nameplate} W, \
         fuel-derived output={clamped_rated_output_w} W"
    );
    assert!(
        furnace_delivered_w(&clamped) < furnace_delivered_w(&partial),
        "the nameplate clamp must limit the furnace's live delivery below the \
         unclamped twin's"
    );
    // The clamped twin's unserved share still reaches the residual ideal
    // category. The residual's recorded gain is the plan's residual share,
    // identical across the twins, so the clamp shows up in the furnace's
    // live delivery rather than in the residual's gain.
    assert!(
        residual_ideal_w(&clamped) > 0.0,
        "the load beyond the clamped furnace must reach the residual ideal \
         category"
    );
}

/// A dwelling-level load-fraction override is the effective equipment
/// configuration, so it must scale autosizing just as the equivalent HPXML
/// declaration does. Both twins declare the full fraction in HPXML; the
/// partial twin replaces it through either public override layer.
#[test]
fn from_config_autosizing_uses_the_effective_load_fraction_override() {
    let (_full_dir, full_path) = autosize_home_with_heating_fraction("1.0", "");
    let full = Dwelling::from_config(january_config(&full_path))
        .expect("the full-fraction dwelling builds");
    let full_nameplate = furnace_nameplate_w(&full);

    for overrides in [
        serde_json::json!({"Gas Furnace": {"fraction_load_served": 0.4}}),
        serde_json::json!({"all": {"fraction_load_served": 0.4}}),
    ] {
        let (_partial_dir, partial_path) = autosize_home_with_heating_fraction("1.0", "");
        let mut partial_config = january_config(&partial_path);
        partial_config.settings.overrides = Some(overrides.clone());
        let mut partial =
            Dwelling::from_config(partial_config).expect("the override-configured dwelling builds");
        partial
            .step()
            .expect("the override-configured dwelling steps");

        let partial_nameplate = furnace_nameplate_w(&partial);
        let ratio = partial_nameplate / full_nameplate;
        assert!(
            (ratio - 0.4).abs() < 1e-6,
            "the effective 0.4 load-fraction override must scale the autosized \
             nameplate: overrides={overrides}, full={full_nameplate} W, \
             partial={partial_nameplate} W, ratio={ratio}"
        );
        assert!(
            residual_ideal_w(&partial) > 0.0,
            "the override's unserved share must reach the residual ideal category: \
             overrides={overrides}"
        );
    }
}

/// The `base-hvac-multiple.xml` sample with every heating capacity omitted (so
/// the heating axis defers to autosizing) and every heating served fraction set
/// to `value`, written to a fresh temporary home. The cooling capacities stay
/// declared, so only the heating axis autosizes. The `<HeatingCapacity17F>`
/// ratings are dropped alongside their base capacities because a retained-
/// capacity ratio cannot be resolved against an autosized rating.
fn autosize_multi_system_home(value: &str) -> (tempfile::TempDir, PathBuf) {
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/hpxml/ochre_samples/base-hvac-multiple.xml");
    let xml = std::fs::read_to_string(&source).expect("base-hvac-multiple.xml reads");
    let edited = xml
        .replace("<HeatingCapacity>6400.0</HeatingCapacity>", "")
        .replace("<HeatingCapacity>4800.0</HeatingCapacity>", "")
        .replace("<HeatingCapacity17F>2880.0</HeatingCapacity17F>", "")
        .replace(
            "<FractionHeatLoadServed>0.1</FractionHeatLoadServed>",
            &format!("<FractionHeatLoadServed>{value}</FractionHeatLoadServed>"),
        );
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("home.xml");
    std::fs::write(&path, edited).expect("the edited HPXML writes");
    (dir, path)
}

/// The assembled equipment named `name`'s autosized rated capacity.
fn named_parameter_w(dwelling: &Dwelling, name: &str, parameter: &str) -> f64 {
    dwelling
        .equipment()
        .iter()
        .find(|equipment| equipment.descriptor().name == name)
        .unwrap_or_else(|| panic!("the dwelling carries '{name}'"))
        .resolved_parameters()
        .iter()
        .find(|candidate| candidate.name == parameter)
        .unwrap_or_else(|| panic!("'{name}' publishes '{parameter}'"))
        .value
}

fn named_nameplate_w(dwelling: &Dwelling, name: &str) -> f64 {
    named_parameter_w(dwelling, name, "rated_capacity_w")
}

/// The full pipeline on a real multi-system fixture: the heating capacities are
/// omitted so the ten heating systems autosize, and the heating served
/// fractions are halved. Each system's autosized nameplate halves with its
/// fraction, so the partial dwelling is sized once to `f * Q_design` with no
/// `f^2` runtime attenuation, and its unserved share reaches the sequential
/// residual.
#[test]
fn from_config_autosizes_a_partial_multi_system_dwelling_without_f_squared() {
    let (_full_dir, full_path) = autosize_multi_system_home("0.1");
    let (_partial_dir, partial_path) = autosize_multi_system_home("0.05");
    let mut full = Dwelling::from_config(january_config(&full_path))
        .expect("the full-aggregate multi-system dwelling builds");
    let mut partial = Dwelling::from_config(january_config(&partial_path))
        .expect("the partial-aggregate multi-system dwelling builds");
    full.step().expect("the full-aggregate dwelling steps");
    partial
        .step()
        .expect("the partial-aggregate dwelling steps");

    let full_nameplate = named_nameplate_w(&full, "Gas Furnace #1");
    let partial_nameplate = named_nameplate_w(&partial, "Gas Furnace #1");
    let ratio = partial_nameplate / full_nameplate;
    assert!(
        (ratio - 0.5).abs() < 1e-6,
        "halving the heating fraction must halve the autosized nameplate through \
         the real multi-system assembly path: full={full_nameplate} W, \
         partial={partial_nameplate} W, ratio={ratio}"
    );
    assert!(
        residual_ideal_w(&full).abs() < 1e-9,
        "the full-aggregate twin has no unserved share"
    );
    assert!(
        residual_ideal_w(&partial) > 0.0,
        "the partial multi-system dwelling's unserved share must reach the \
         residual ideal category"
    );
}

/// A copy of `base.xml` whose ducts live inside conditioned space, so
/// `AutosizeContext.duct_params` resolves to the default (no duct zone) while
/// the building envelope and design-day loads stay identical to the ducted
/// fixture.
fn ductless_base_home() -> (tempfile::TempDir, PathBuf) {
    let base = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/hpxml/ochre_samples/base.xml"),
    )
    .expect("base.xml reads");
    assert_eq!(
        base.matches("<DuctLocation>attic - unvented</DuctLocation>")
            .count(),
        2,
        "the fixture's two outside-conditioned duct declarations are the edit anchors"
    );
    let edited = base.replace(
        "<DuctLocation>attic - unvented</DuctLocation>",
        "<DuctLocation>conditioned space</DuctLocation>",
    );
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("ductless.xml");
    std::fs::write(&path, edited).expect("the edited HPXML writes");
    (dir, path)
}

fn live_autosize_config(hpxml: &Path) -> DwellingConfig {
    let mut config = january_config(hpxml);
    config.settings.overrides = Some(serde_json::json!({
        "Gas Furnace": {"fraction_load_served": 0.0},
        "Air Conditioner": {"fraction_load_served": 0.0},
    }));
    config
}

fn added_duct_loss_w(dwelling: &Dwelling, name: &str) -> f64 {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == name)
        .unwrap_or_else(|| panic!("the dwelling carries '{name}'"))
        .telemetry()
        .get(tk::DUCT_LOSS_W)
        .unwrap_or(0.0)
}

/// A live autosized ducted unit is rebuilt from the dwelling's
/// `AutosizeContext.duct_params`: its duct configuration reaches the running
/// equipment, its autosized nameplate and step output match the blueprint
/// assembly that runs the same autosizing context, and the ductless twin
/// built from the same envelope carries no duct loss.
#[test]
fn live_autosized_unit_carries_duct_params_and_matches_blueprint_assembly() {
    let name = "Live Autosized ASHP";
    let spec = common::autosized_equipment_spec("ASHP Heater", name, &["autosize_heating"]);

    let ducted_config = live_autosize_config(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/hpxml/ochre_samples/base.xml"),
    );
    let mut ducted = Dwelling::from_config(ducted_config.clone()).expect("ducted dwelling builds");
    ducted
        .add_equipment_spec(spec.clone())
        .expect("live autosized ducted add succeeds");
    let mut builder =
        DwellingBlueprintBuilder::from_config(ducted_config).expect("ducted blueprint builder");
    builder
        .add_equipment_spec(spec.clone())
        .expect("blueprint autosized add succeeds");
    let mut built = builder.build().expect("ducted blueprint dwelling builds");

    let ducted_capacity = named_nameplate_w(&ducted, name);
    assert_eq!(
        ducted_capacity,
        named_nameplate_w(&built, name),
        "the live autosized nameplate equals the blueprint assembly's"
    );
    ducted.step().expect("ducted live step");
    built.step().expect("ducted blueprint step");
    assert!(
        added_duct_loss_w(&ducted, name) > 0.0,
        "the ducted autosized unit routes duct loss from the autosize duct params"
    );
    assert_eq!(
        ducted.latest_env().zones[0].temperature_c.to_bits(),
        built.latest_env().zones[0].temperature_c.to_bits(),
        "live and blueprint autosized ducted units step bitwise identically"
    );

    let (_dir, ductless_path) = ductless_base_home();
    let mut ductless =
        Dwelling::from_config(live_autosize_config(&ductless_path)).expect("ductless builds");
    ductless
        .add_equipment_spec(spec)
        .expect("live autosized ductless add succeeds");
    ductless.step().expect("ductless live step");
    assert_eq!(
        added_duct_loss_w(&ductless, name),
        0.0,
        "the ductless twin carries no duct loss"
    );
}

// -- Multi-zone design-day autosizing -------------------------------------

fn cz2a_fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh")
}

/// The cz2a fixture with two gas furnaces and two air conditioners, all with
/// omitted capacities so every axis autosizes, and one system pair per
/// conditioned zone.
fn cz2a_two_system_autosize_xml() -> String {
    let base = std::fs::read_to_string(cz2a_fixture_dir().join("building.xml"))
        .expect("the cz2a fixture reads");
    let base = base
        .replace("<HeatingCapacity>36000.0</HeatingCapacity>", "")
        .replace("<CoolingCapacity>24000.0</CoolingCapacity>", "")
        .replace(
            "<DuctLocation>attic - vented</DuctLocation>",
            "<DuctLocation>conditioned space</DuctLocation>",
        );
    let heating_start = base.find("<HeatingSystem>").expect("heating system opens");
    let heating_end = base
        .find("</HeatingSystem>")
        .expect("heating system closes")
        + "</HeatingSystem>".len();
    let heating_block = &base[heating_start..heating_end];
    let heating_second = heating_block.replace("id='HeatingSystem1'", "id='HeatingSystem2'");
    let cooling_start = base.find("<CoolingSystem>").expect("cooling system opens");
    let cooling_end = base
        .find("</CoolingSystem>")
        .expect("cooling system closes")
        + "</CoolingSystem>".len();
    let cooling_block = &base[cooling_start..cooling_end];
    let cooling_second = cooling_block.replace("id='CoolingSystem1'", "id='CoolingSystem2'");
    base.replace(heating_block, &format!("{heating_block}{heating_second}"))
        .replace(cooling_block, &format!("{cooling_block}{cooling_second}"))
}

fn cz2a_multi_zone_autosize_config() -> DwellingConfig {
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
    let manifest = format!(
        r#"
schema_version = 1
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
heating_setpoint_c = 24.0
cooling_setpoint_c = 27.0

[[zones]]
key = "sunroom"
kind = "indoor"
conditioning = "unconditioned"
display_name = "Sunroom"
floor_area_m2 = {CZ2A_THREE_ZONE_SUNROOM_AREA_M2}
volume_m3 = {CZ2A_THREE_ZONE_SUNROOM_VOLUME_M3}

[[partitions]]
id = "living-bedroom"
zone_a = "living"
zone_b = "bedroom"
area_m2 = 10.0
r_value_m2_k_w = 0.65

[[partitions]]
id = "living-sunroom"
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
open_fraction = 0.5
permanent_opening = true

[[hvac_bindings]]
equipment = "HeatingSystem1"
zone_key = "living"

[[hvac_bindings]]
equipment = "CoolingSystem1"
zone_key = "living"

[[hvac_bindings]]
equipment = "HeatingSystem2"
zone_key = "bedroom"

[[hvac_bindings]]
equipment = "CoolingSystem2"
zone_key = "bedroom"

[[hvac_bindings]]
equipment = "WholeVentilationFan"
zone_key = "living"

[[zone_loads]]
load = "Electric Resistance Water Heater"
zone_key = "living"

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
    );
    DwellingConfig {
        hpxml: InputSource::Text(std::sync::Arc::from(cz2a_two_system_autosize_xml())),
        schedule: Some(InputSource::Path(home.join("schedule.csv"))),
        weather: WeatherInput::Path(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data/examples/USA_CO_Denver.epw"),
        ),
        defaults: DefaultsSource::directory(hares_core::shipped_defaults_dir()),
        settings: DwellingSettings::new(sim_config, None, 42, None),
        zone_manifest: Some(InputSource::Text(std::sync::Arc::from(manifest))),
    }
}

/// In a multi-zone dwelling, load-served fractions allocate delivery between
/// units; they do not resize any unit's raw simultaneous design-day load.
#[test]
fn multi_zone_autosizing_does_not_scale_nameplates_by_delivery_share() {
    let full = Dwelling::from_config(cz2a_multi_zone_autosize_config())
        .expect("the full-share multi-zone dwelling builds");
    let mut partial_config = cz2a_multi_zone_autosize_config();
    let InputSource::Text(xml) = &partial_config.hpxml else {
        panic!("the multi-zone fixture carries inline HPXML")
    };
    let partial_xml = xml
        .replace(
            "<FractionHeatLoadServed>1.0</FractionHeatLoadServed>",
            "<FractionHeatLoadServed>0.5</FractionHeatLoadServed>",
        )
        .replace(
            "<FractionCoolLoadServed>1.0</FractionCoolLoadServed>",
            "<FractionCoolLoadServed>0.5</FractionCoolLoadServed>",
        );
    assert_ne!(partial_xml, xml.to_string());
    partial_config.hpxml = InputSource::Text(std::sync::Arc::from(partial_xml));
    let partial = Dwelling::from_config(partial_config)
        .expect("the partial-share multi-zone dwelling builds");

    for zone_key in ["living", "bedroom"] {
        let zone = zone_id_for_key(&full, zone_key);
        for equipment_type in ["Gas Furnace", "Air Conditioner"] {
            let full_w = equipment_capacity_on_zone(&full, equipment_type, zone);
            let partial_w = equipment_capacity_on_zone(&partial, equipment_type, zone);
            assert_eq!(
                partial_w.to_bits(),
                full_w.to_bits(),
                "zone {zone} {equipment_type}: a 0.5 delivery share must not scale \
                 the autosized nameplate; full={full_w} W, partial={partial_w} W"
            );
        }
    }
}

fn zone_id_for_key(dwelling: &Dwelling, key: &str) -> u16 {
    let key = hares_types::ZoneKey::from(key);
    dwelling
        .blueprint()
        .inputs()
        .hpxml
        .building()
        .zone_index_by_key(&key)
        .map(|index| u16::try_from(index + 1).expect("zone id fits"))
        .unwrap_or_else(|| panic!("zone '{key}' resolves"))
}

fn equipment_capacity_on_zone(dwelling: &Dwelling, equipment_type: &str, zone: u16) -> f64 {
    let equipment = dwelling
        .equipment()
        .iter()
        .find(|eq| {
            eq.descriptor().equipment_type.as_ref() == equipment_type
                && eq.descriptor().zone == Some(hares_types::ZoneId(zone))
        })
        .unwrap_or_else(|| panic!("dwelling has {equipment_type} on zone {zone}"));
    equipment
        .resolved_parameters()
        .iter()
        .find(|parameter| parameter.name == "rated_capacity_w")
        .unwrap_or_else(|| panic!("{equipment_type} publishes rated_capacity_w"))
        .value
}

/// The real assembly path autosizes each conditioned zone's HVAC against its
/// own simultaneous design-day load while the floating unconditioned indoor
/// room receives no equipment capacity.
#[test]
fn from_config_autosizes_each_conditioned_zone_and_floats_unconditioned_room() {
    let mut dwelling = Dwelling::from_config(cz2a_multi_zone_autosize_config())
        .expect("the multi-zone dwelling builds after per-zone autosizing");

    let building = dwelling.blueprint().inputs().hpxml.building();
    let living_id = zone_id_for_key(&dwelling, "living");
    let bedroom_id = zone_id_for_key(&dwelling, "bedroom");
    let sunroom_id = zone_id_for_key(&dwelling, "sunroom");
    let living_heat = equipment_capacity_on_zone(&dwelling, "Gas Furnace", living_id);
    let bedroom_heat = equipment_capacity_on_zone(&dwelling, "Gas Furnace", bedroom_id);
    let living_cool = equipment_capacity_on_zone(&dwelling, "Air Conditioner", living_id);
    let bedroom_cool = equipment_capacity_on_zone(&dwelling, "Air Conditioner", bedroom_id);
    for (label, value) in [
        ("living heating", living_heat),
        ("bedroom heating", bedroom_heat),
        ("living cooling", living_cool),
        ("bedroom cooling", bedroom_cool),
    ] {
        assert!(
            value.is_finite() && value > 0.0,
            "{label} capacity must be autosized positive, got {value}"
        );
    }

    let design = dwelling
        .blueprint()
        .inputs()
        .weather
        .series()
        .expect("the EPW supplies a file weather series")
        .design_conditions
        .expect("the EPW supplies design conditions");
    let conditioned: Vec<(u16, &hares_input::hpxml::building::Zone)> = building
        .zones
        .iter()
        .enumerate()
        .filter(|(_, zone)| {
            zone.kind == hares_types::SpaceKind::Indoor
                && zone.conditioning == hares_types::Conditioning::Conditioned
        })
        .map(|(index, zone)| {
            (
                u16::try_from(index + 1).expect("conditioned zone id fits"),
                zone,
            )
        })
        .collect();
    let heating_targets: Vec<_> = conditioned
        .iter()
        .map(|(id, zone)| {
            (
                hares_types::ZoneId(*id),
                zone.heating_setpoint_c.expect("zone heating setpoint"),
            )
        })
        .collect();
    let heating_loads = dwelling
        .thermal_solver()
        .autosize_design_day_heating_multizone(&heating_targets, design.heating_design_db_c)
        .expect("the assembled solver repeats its simultaneous heating design day");
    let cooling_targets: Vec<_> = conditioned
        .iter()
        .map(|(id, zone)| {
            (
                hares_types::ZoneId(*id),
                zone.cooling_setpoint_c.expect("zone cooling setpoint"),
            )
        })
        .collect();
    let conditioned_area: f64 = conditioned
        .iter()
        .map(|(_, zone)| zone.floor_area_m2.expect("conditioned floor area"))
        .sum();
    let whole_sensible_w = 2.0 * hares_physics::constants::OCCUPANT_SENSIBLE_GAIN_W
        + 5.0 * building.conditioned_volume_m3 / building.ceiling_height_m;
    let gains: Vec<_> = conditioned
        .iter()
        .map(|(id, zone)| {
            let share = zone.floor_area_m2.expect("conditioned floor area") / conditioned_area;
            (hares_types::ZoneId(*id), whole_sensible_w * share)
        })
        .collect();
    let resolved_site = dwelling.resolved_model().site;
    let site = hares_envelope::thermal_solver::SiteLocation {
        latitude_deg: resolved_site.latitude_deg,
        longitude_deg: resolved_site.longitude_deg,
        elevation_m: resolved_site.elevation_m,
    };
    let cooling_loads = dwelling
        .thermal_solver()
        .autosize_design_day_cooling_multizone(
            &cooling_targets,
            design.cooling_design_db_c,
            site,
            &gains,
        )
        .expect("the assembled solver repeats its simultaneous cooling design day");
    for (id, zone) in &conditioned {
        let heating_load = heating_loads
            .iter()
            .find(|(candidate, _)| candidate.0 == *id)
            .map(|(_, load)| *load)
            .expect("the zone has a heating design load");
        let cooling_load = cooling_loads
            .iter()
            .find(|(candidate, _)| candidate.0 == *id)
            .map(|(_, load)| *load)
            .expect("the zone has a cooling design load");
        let actual_heat = equipment_capacity_on_zone(&dwelling, "Gas Furnace", *id);
        let actual_cool = equipment_capacity_on_zone(&dwelling, "Air Conditioner", *id);
        let expected_heat = heating_load * 1.4;
        let expected_cool = cooling_load * 1.15;
        assert!(
            (actual_heat - expected_heat).abs() <= expected_heat * 1e-9,
            "zone '{}' heating nameplate must match its own simultaneous load: \
             actual={actual_heat} W, expected={expected_heat} W",
            zone.key
        );
        assert!(
            (actual_cool - expected_cool).abs() <= expected_cool * 1e-9,
            "zone '{}' cooling nameplate must match its own simultaneous load and gain share: \
             actual={actual_cool} W, expected={expected_cool} W",
            zone.key
        );
    }
    assert_ne!(
        living_heat.to_bits(),
        bedroom_heat.to_bits(),
        "different per-zone design loads and setpoints must produce distinct heating capacities"
    );
    assert_ne!(
        living_cool.to_bits(),
        bedroom_cool.to_bits(),
        "different per-zone design gains and solar exposure must produce distinct cooling capacities"
    );
    assert!(
        dwelling
            .equipment()
            .iter()
            .filter(|eq| {
                let end_use = &eq.descriptor().end_use;
                *end_use == hares_types::EndUse::HVAC_HEATING
                    || *end_use == hares_types::EndUse::HVAC_COOLING
            })
            .all(|eq| eq.descriptor().zone != Some(hares_types::ZoneId(sunroom_id))),
        "the floating unconditioned indoor room must receive no HVAC equipment"
    );

    let doorway = dwelling
        .resolved_model()
        .doorways
        .iter()
        .find(|doorway| doorway.connection_id == "living-sunroom-arch")
        .expect("the resolved model reports the configured doorway");
    assert_eq!(doorway.zone_a, hares_types::ZoneId(living_id));
    assert_eq!(doorway.zone_b, hares_types::ZoneId(sunroom_id));
    assert_eq!(
        doorway.sizing_open_fraction, 0.5,
        "a permanent archway retains its declared constant fraction during sizing"
    );

    let step = dwelling
        .step()
        .expect("the autosized multi-zone dwelling steps");
    assert!(step.net_electric_power_w.is_finite());
}

/// An explicitly sized unit supplies its zone's design setpoint to another
/// zone's autosized equipment during initial assembly and live replacement.
#[test]
fn mixed_sized_and_autosized_zones_use_each_bound_control_profile() {
    let mut config = cz2a_multi_zone_autosize_config();
    let InputSource::Text(xml) = &config.hpxml else {
        panic!("the multi-zone fixture carries inline HPXML")
    };
    let mut mixed_xml = xml.replace(
        "<SystemIdentifier id='HeatingSystem2'/>",
        "<SystemIdentifier id='HeatingSystem2'/><HeatingCapacity>60000.0</HeatingCapacity>",
    );
    let control_start = mixed_xml.find("<HVACControl>").expect("control opens");
    let control_end =
        mixed_xml.find("</HVACControl>").expect("control closes") + "</HVACControl>".len();
    let control = &mixed_xml[control_start..control_end];
    let living_control = control
        .replace(
            "<SystemIdentifier id='HVACControl'/>",
            "<SystemIdentifier id='LivingControl'/><AttachedToZone idref=\"living\"/>",
        )
        .replace("65.0", "64.4")
        .replace("71.0", "71.6");
    let bedroom_control = control
        .replace(
            "<SystemIdentifier id='HVACControl'/>",
            "<SystemIdentifier id='BedroomControl'/><AttachedToZone idref=\"bedroom\"/>",
        )
        .replace("65.0", "50.0")
        .replace("71.0", "50.0");
    mixed_xml.replace_range(
        control_start..control_end,
        &format!("{living_control}{bedroom_control}"),
    );
    config.hpxml = InputSource::Text(std::sync::Arc::from(mixed_xml));
    let Some(InputSource::Text(manifest)) = &config.zone_manifest else {
        panic!("the multi-zone fixture carries an inline manifest")
    };
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        manifest
            .replace("heating_setpoint_c = 18.0\n", "")
            .replace("cooling_setpoint_c = 22.0\n", "")
            .replace("heating_setpoint_c = 24.0\n", "")
            .replace("cooling_setpoint_c = 27.0\n", ""),
    )));

    let mut dwelling = Dwelling::from_config(config).expect("the mixed-size dwelling builds");
    let living_id = zone_id_for_key(&dwelling, "living");
    let bedroom_id = zone_id_for_key(&dwelling, "bedroom");
    let design = dwelling
        .blueprint()
        .inputs()
        .weather
        .series()
        .expect("the EPW supplies a file weather series")
        .design_conditions
        .expect("the EPW supplies design conditions");
    let heating_loads = dwelling
        .thermal_solver()
        .autosize_design_day_heating_multizone(
            &[
                (hares_types::ZoneId(living_id), 18.0),
                (hares_types::ZoneId(bedroom_id), 10.0),
            ],
            design.heating_design_db_c,
        )
        .expect("the bound bedroom control supplies its 10 C design target");
    let living_load = heating_loads
        .iter()
        .find(|(zone, _)| zone.0 == living_id)
        .map(|(_, load)| *load)
        .expect("the living design load is present");
    let actual = equipment_capacity_on_zone(&dwelling, "Gas Furnace", living_id);
    let expected = living_load * 1.4;
    assert!(
        (actual - expected).abs() <= expected * 1e-9,
        "the autosized living unit must use the explicitly sized bedroom unit's bound control: \
         actual={actual} W, expected={expected} W"
    );

    let wrong_loads = dwelling
        .thermal_solver()
        .autosize_design_day_heating_multizone(
            &[
                (hares_types::ZoneId(living_id), 18.0),
                (hares_types::ZoneId(bedroom_id), 24.0),
            ],
            design.heating_design_db_c,
        )
        .expect("the fallback comparison solve runs");
    let wrong_living_load = wrong_loads
        .iter()
        .find(|(zone, _)| zone.0 == living_id)
        .map(|(_, load)| *load)
        .expect("the comparison living design load is present");
    assert!(
        (living_load - wrong_living_load).abs() > 1e-6,
        "the fixture must distinguish the bound control from the bedroom fallback"
    );

    let target = dwelling
        .equipment()
        .iter()
        .find(|equipment| {
            equipment.descriptor().equipment_type.as_ref() == "Gas Furnace"
                && equipment.descriptor().zone == Some(hares_types::ZoneId(living_id))
        })
        .map(|equipment| equipment.descriptor().name.clone())
        .expect("the autosized living furnace is present");
    let mut replacement =
        common::autosized_equipment_spec("Gas Furnace", &target, &["autosize_heating"]);
    replacement.zone_key = Some(hares_types::ZoneKey::from("living"));
    replacement
        .parameters
        .insert("zone_id".to_string(), serde_json::json!(living_id));
    replacement.parameters.insert(
        "fraction_heating_load_served".to_string(),
        serde_json::json!(1.0),
    );
    dwelling
        .replace_equipment_spec(&target, replacement)
        .expect("live replacement uses the same mixed-control design inputs");
    let live_capacity = equipment_capacity_on_zone(&dwelling, "Gas Furnace", living_id);
    assert!(
        (live_capacity - actual).abs() <= actual * 1e-9,
        "live autosizing must retain the explicitly sized bedroom unit's bound control: \
         live={live_capacity} W, initial={actual} W"
    );
}

/// Live insertion uses the new unit's explicit zone binding and the same
/// simultaneous multi-zone design-day load as the initial assembly.
#[test]
fn live_multi_zone_autosizing_uses_the_declared_zone() {
    let name = "Live Bedroom ASHP";
    let mut config = cz2a_multi_zone_autosize_config();
    let InputSource::Text(xml) = &config.hpxml else {
        panic!("the multi-zone fixture carries inline HPXML")
    };
    let xml = xml.replace(
        "<FractionHeatLoadServed>1.0</FractionHeatLoadServed>",
        "<FractionHeatLoadServed>0.5</FractionHeatLoadServed>",
    );
    config.hpxml = InputSource::Text(std::sync::Arc::from(xml));
    let mut dwelling = Dwelling::from_config(config).expect("the multi-zone dwelling builds");
    let bedroom = hares_types::ZoneKey::from("bedroom");
    let bedroom_id = zone_id_for_key(&dwelling, "bedroom");
    let furnace_w = equipment_capacity_on_zone(&dwelling, "Gas Furnace", bedroom_id);

    let mut spec = common::autosized_equipment_spec(
        "ASHP Heater",
        name,
        &["autosize_heating", "autosize_backup"],
    );
    spec.zone_key = Some(bedroom);
    spec.parameters
        .insert("zone_id".to_string(), serde_json::json!(bedroom_id));
    spec.parameters.insert(
        "fraction_heating_load_served".to_string(),
        serde_json::json!(0.5),
    );
    spec.typed_overrides.insert(
        "fraction_heating_load_served".to_string(),
        serde_json::json!(0.5),
    );
    let mut conflicting = spec.clone();
    conflicting.zone_key = Some(hares_types::ZoneKey::from("living"));
    let err = dwelling
        .add_equipment_spec(conflicting)
        .expect_err("a zone key that disagrees with the numeric payload must fail closed");
    assert!(
        err.to_string().contains("conflicting zone bindings"),
        "the conflict error names both binding channels: {err}"
    );

    dwelling
        .add_equipment_spec(spec)
        .expect("the explicitly bound live heat pump autosizes and joins the roster");

    let heat_pump_w = named_nameplate_w(&dwelling, name);
    let backup_w = named_parameter_w(&dwelling, name, "backup_capacity_w");
    let expected_w = furnace_w / 1.4 * 1.25;
    assert!(
        (heat_pump_w - expected_w).abs() <= expected_w * 1e-9,
        "the live heat pump must use the bedroom's simultaneous load and its own \
         oversize rule: actual={heat_pump_w} W, expected={expected_w} W"
    );
    assert_eq!(
        dwelling
            .equipment()
            .iter()
            .find(|equipment| equipment.descriptor().name == name)
            .and_then(|equipment| equipment.descriptor().zone),
        Some(hares_types::ZoneId(bedroom_id)),
        "the live unit remains bound to its declared zone after assembly"
    );
    let expected_backup_w = furnace_w / 1.4;
    assert!(
        (backup_w - expected_backup_w).abs() <= expected_backup_w * 1e-9,
        "backup heating must retain the raw zone load without delivery-share scaling \
         or compressor oversizing: actual={backup_w} W, expected={expected_backup_w} W"
    );
}

/// Declared equipment whose strong inter-zone coupling covers its whole design
/// load still completes construction at the positive capacity floor.
#[test]
fn multi_zone_zero_design_loads_use_positive_capacity_floors() {
    let mut config = cz2a_multi_zone_autosize_config();
    let Some(InputSource::Text(manifest)) = &config.zone_manifest else {
        panic!("the multi-zone fixture carries an inline manifest")
    };
    let manifest = manifest
        .replacen("heating_setpoint_c = 18.0", "heating_setpoint_c = 30.0", 1)
        .replacen("heating_setpoint_c = 24.0", "heating_setpoint_c = 10.0", 1)
        .replacen("cooling_setpoint_c = 22.0", "cooling_setpoint_c = 18.0", 1)
        .replacen("cooling_setpoint_c = 27.0", "cooling_setpoint_c = 30.0", 1)
        .replacen("area_m2 = 10.0", "area_m2 = 45.0", 1)
        .replacen("r_value_m2_k_w = 0.65", "r_value_m2_k_w = 0.25", 1);
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(manifest)));

    let dwelling =
        Dwelling::from_config(config).expect("a zone with no positive design load still assembles");
    let bedroom_id = zone_id_for_key(&dwelling, "bedroom");
    for equipment_type in ["Gas Furnace", "Air Conditioner"] {
        let bedroom_capacity = equipment_capacity_on_zone(&dwelling, equipment_type, bedroom_id);
        assert_eq!(
            bedroom_capacity, 0.293_071_07,
            "the declared {equipment_type} retains the constructor's positive floor"
        );
    }
}
