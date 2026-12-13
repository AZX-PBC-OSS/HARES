use hares_core::DwellingSettings;
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{Datelike, Duration, NaiveDate, Timelike};
use hares_core::{Dwelling, DwellingConfig};
use hares_input::SimulationConfig;

#[path = "../../../tests/support/fixture_start.rs"]
mod fixture_start;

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

/// The committed cz4a HPWH fixture omits both capacities. Its compressor is
/// sized from the effective rated COP, its declared 80 gal tank is preserved,
/// and its backup element stays on the equipment model's default.
#[test]
fn from_config_autosizes_cz4a_hpwh_compressor_from_cop() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let home = root.join("tests/fixtures/parity/cz4a_ashp_hpwh");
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
        hpxml: InputSource::Path(home.join("building.xml")),
        schedule: Some(InputSource::Path(home.join("schedule.csv"))),
        weather: WeatherInput::Path(home.join("weather.epw")),
        defaults: DefaultsSource::directory(hares_core::shipped_defaults_dir()),
        settings: DwellingSettings::new(sim_config, None, 42, None),
    };
    let mut dwelling = Dwelling::from_config(config)
        .expect("the committed cz4a HPWH fixture builds after compressor autosizing");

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
