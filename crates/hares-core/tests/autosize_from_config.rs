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
        weather: WeatherInput::Path(home.join("weather.epw")),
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
        .with_ymd_and_hms(2023, 1, 15, 5, 0, 0)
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
fn named_nameplate_w(dwelling: &Dwelling, name: &str) -> f64 {
    dwelling
        .equipment()
        .iter()
        .find(|e| e.descriptor().name == name)
        .unwrap_or_else(|| panic!("the dwelling carries '{name}'"))
        .resolved_parameters()
        .iter()
        .find(|p| p.name == "rated_capacity_w")
        .unwrap_or_else(|| panic!("'{name}' publishes its rated capacity"))
        .value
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
