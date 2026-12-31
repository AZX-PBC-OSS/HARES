//! Shared support for the assembled-Dwelling HVAC integration tests.
//!
//! Each case splices an `<HVAC>` fragment into one minimal single-zone
//! building envelope, writes a constant-temperature EPW and a one-day
//! schedule, and drives the real `Dwelling::from_config` entry point. The
//! tests read the built equipment's own resolved-parameter read-back and
//! published telemetry, never an internal config field.
//!
//! This module is `#[path]`-included by several integration-test binaries,
//! each of which uses a different subset of its helpers; the shared
//! helpers stay here rather than being copy-pasted per binary.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono::{Duration, NaiveDate};
use hares_core::{Dwelling, DwellingConfig, DwellingSettings, ResolvedModel};
use hares_input::{
    DefaultsSource, InputSource, SimulationConfig, SiteLocationOverride, WeatherInput,
};
use hares_types::{ResolvedParameter, Warning};

#[path = "day_schedule_csv.rs"]
mod day_schedule_csv;

#[path = "fixture_start.rs"]
pub mod fixture_start;

/// The shipped defaults directory, resolved from this test crate.
pub fn shipped_defaults_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../python/hares/defaults")
}

fn write_file(dir: &Path, name: &str, contents: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, contents).expect("the fixture writes");
    path
}

/// One minimal single-zone building envelope with `hvac` spliced into its
/// `<Systems>` element. The envelope is small and lightly insulated so the
/// synthetic weather drives a clear heating or cooling load.
pub fn hpxml_with_hvac(hvac: &str) -> String {
    format!(
        r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building><BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType><ShieldingofHome>normal</ShieldingofHome><Latitude>39.74</Latitude><Longitude>-104.99</Longitude></Site>
        <BuildingConstruction>
          <NumberofBedrooms>3</NumberofBedrooms>
          <ConditionedFloorArea units="ft2">2000</ConditionedFloorArea>
          <ConditionedBuildingVolume units="ft3">16000</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <AirInfiltrationMeasurement>
          <BuildingAirLeakage><UnitOfMeasure>ACH</UnitOfMeasure><AirLeakage>0</AirLeakage></BuildingAirLeakage>
        </AirInfiltrationMeasurement>
        <Walls><Wall>
          <SystemIdentifier id="Wall1"/>
          <InteriorAdjacentTo>living space</InteriorAdjacentTo>
          <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
          <Area units="ft2">1200.0</Area><Azimuth>180</Azimuth><WallType><WoodStud/></WallType>
          <Insulation><AssemblyEffectiveRValue>13.0</AssemblyEffectiveRValue></Insulation>
        </Wall></Walls>
        <Roofs><Roof>
          <SystemIdentifier id="Roof1"/>
          <InteriorAdjacentTo>living space</InteriorAdjacentTo>
          <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
          <Area units="ft2">2000.0</Area>
          <RoofType>asphalt or fiberglass shingles</RoofType><Pitch>4</Pitch>
          <Insulation><AssemblyEffectiveRValue>30.0</AssemblyEffectiveRValue></Insulation>
        </Roof></Roofs>
        <Windows><Window>
          <SystemIdentifier id="Win1"/>
          <Area units="ft2">40.0</Area><Azimuth>180</Azimuth>
          <UFactor units="Btu/(h-ft2-F)">0.30</UFactor><SHGC>0.40</SHGC>
          <InteriorShading>
            <SummerShadingCoefficient>0.70</SummerShadingCoefficient>
            <WinterShadingCoefficient>0.85</WinterShadingCoefficient>
          </InteriorShading>
          <AttachedToWall idref="Wall1"/>
        </Window></Windows>
      </Enclosure>
      <Systems>{hvac}</Systems>
  </BuildingDetails></Building>
</HPXML>"#
    )
}

/// A `<Systems><HVAC>` wrapper around an `<HVACPlant>` body plus the shared
/// thermostat control.
pub fn hvac(plant: &str, heating_setpoint_f: f64, cooling_setpoint_f: f64) -> String {
    format!(
        r#"<HVAC>
          <HVACPlant>{plant}</HVACPlant>
          <HVACControl>
            <SystemIdentifier id="HVACControl1"/>
            <SetpointTempHeatingSeason>{heating_setpoint_f}</SetpointTempHeatingSeason>
            <SetpointTempCoolingSeason>{cooling_setpoint_f}</SetpointTempCoolingSeason>
          </HVACControl>
        </HVAC>"#
    )
}

/// A minimal home with two identical electric-resistance baseboard heating
/// systems, each serving half the heating load. The two units share the
/// `HVAC_HEATING` end use, so a broadcast target reaches both.
pub fn two_electric_baseboards() -> String {
    let baseboard = |id: &str| {
        format!(
            r#"<HeatingSystem>
                 <SystemIdentifier id="{id}"/>
                 <HeatingSystemType><ElectricResistance/></HeatingSystemType>
                 <HeatingSystemFuel>electricity</HeatingSystemFuel>
                 <HeatingCapacity>12000</HeatingCapacity>
                 <AnnualHeatingEfficiency><Units>COP</Units><Value>1.0</Value></AnnualHeatingEfficiency>
                 <FractionHeatLoadServed>0.5</FractionHeatLoadServed>
               </HeatingSystem>"#
        )
    };
    hpxml_with_hvac(&hvac(
        &format!(
            r#"<PrimarySystems>
                 <PrimaryHeatingSystem idref="HeatingSystem1"/>
               </PrimarySystems>{}{}"#,
            baseboard("HeatingSystem1"),
            baseboard("HeatingSystem2")
        ),
        68.0,
        78.0,
    ))
}

/// A two-stage air-to-air heat pump with electric-resistance backup at the
/// given rated capacity, usable as either a heating or cooling fixture.
pub fn two_stage_air_source_heat_pump(capacity_btu_h: f64) -> String {
    hpxml_with_hvac(&hvac(
        &format!(
            r#"<PrimarySystems>
                 <PrimaryHeatingSystem idref="HeatPump1"/>
                 <PrimaryCoolingSystem idref="HeatPump1"/>
               </PrimarySystems>
               <HeatPump>
                 <SystemIdentifier id="HeatPump1"/>
                 <HeatPumpType>air-to-air</HeatPumpType>
                 <HeatPumpFuel>electricity</HeatPumpFuel>
                 <HeatingCapacity>{capacity_btu_h}</HeatingCapacity>
                 <CoolingCapacity>{capacity_btu_h}</CoolingCapacity>
                 <CompressorType>two stage</CompressorType>
                 <AnnualHeatingEfficiency><Units>HSPF</Units><Value>9.2</Value></AnnualHeatingEfficiency>
                 <AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>
                 <SensibleHeatFraction>0.73</SensibleHeatFraction>
                 <BackupType>integrated</BackupType>
                 <BackupSystemFuel>electricity</BackupSystemFuel>
                 <BackupAnnualHeatingEfficiency><Units>Percent</Units><Value>1.0</Value></BackupAnnualHeatingEfficiency>
                 <BackupHeatingCapacity>12000.0</BackupHeatingCapacity>
               </HeatPump>"#
        ),
        68.0,
        78.0,
    ))
}

/// A one-year synthetic EPW at a constant dry-bulb temperature, at the
/// fixture offset. A constant temperature keeps each case's load direction
/// unambiguous.
pub fn constant_weather(outdoor_c: f64) -> String {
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
    let start = NaiveDate::from_ymd_opt(2021, 1, 1)
        .expect("a valid date")
        .and_hms_opt(0, 0, 0)
        .expect("a valid time");
    for hour in 0..8760 {
        let timestamp = start + Duration::hours(hour);
        let row = [
            timestamp.format("%Y").to_string(),
            timestamp.format("%-m").to_string(),
            timestamp.format("%-d").to_string(),
            (timestamp
                .format("%-H")
                .to_string()
                .parse::<u32>()
                .expect("hour")
                + 1)
            .to_string(),
            "0".to_string(),
            "A0A0A0A0*0*0*0*0*0*0*0*0*0*0".to_string(),
            format!("{outdoor_c}"),
            // Keep cold-weather fixtures physically valid while retaining
            // the 10 C dew point used by the cooling cases.
            format!("{}", (outdoor_c - 5.0).min(10.0)),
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
        ];
        lines.push(row.join(","));
    }
    lines.join("\n")
}

/// One day of 15-minute schedule rows with a single zero-valued dummy
/// column, so the run reads a real schedule without introducing a load.
pub fn one_day_schedule() -> String {
    day_schedule_csv::day_schedule_csv("Time,Dummy", &["0.0"])
}

/// The per-file defaults replacements a case supplies, keyed by the file's
/// path relative to the defaults directory.
pub type DefaultsOverrides = BTreeMap<String, InputSource>;

/// Build a dwelling from `hpxml` under a constant `outdoor_c` temperature,
/// stepping 15 minutes at a time for one day. The returned `TempDir` owns
/// the written fixtures and must outlive the dwelling.
pub fn build(hpxml: &str, outdoor_c: f64) -> (tempfile::TempDir, Dwelling) {
    build_with_defaults(hpxml, outdoor_c, DefaultsOverrides::new())
}

/// [`build`] at an explicit timestep, for a case that spans several
/// integration resolutions.
pub fn build_at(hpxml: &str, outdoor_c: f64, time_res: Duration) -> (tempfile::TempDir, Dwelling) {
    let (dir, config) = dwelling_config(
        hpxml,
        outdoor_c,
        DefaultsOverrides::new(),
        None,
        time_res,
        None,
        None,
    )
    .expect("the config builds");
    let dwelling = Dwelling::from_config(config).expect("the dwelling builds");
    (dir, dwelling)
}

/// [`build`] with a declared site export limit, selecting the coordinated
/// site pipeline for a case that exercises coordinated load ordering.
pub fn build_with_export_limit(
    hpxml: &str,
    outdoor_c: f64,
    site_export_limit_w: f64,
) -> (tempfile::TempDir, Dwelling) {
    let (dir, config) = dwelling_config(
        hpxml,
        outdoor_c,
        DefaultsOverrides::new(),
        None,
        Duration::minutes(15),
        Some(site_export_limit_w),
        None,
    )
    .expect("the config builds");
    let dwelling = Dwelling::from_config(config).expect("the dwelling builds");
    (dir, dwelling)
}

/// [`build`] with dwelling-level equipment overrides, for a case that must
/// configure a control parameter the HPXML document cannot state.
pub fn build_with_overrides(
    hpxml: &str,
    outdoor_c: f64,
    overrides: serde_json::Value,
) -> (tempfile::TempDir, Dwelling) {
    build_with_overrides_at(hpxml, outdoor_c, overrides, Duration::minutes(15))
}

/// [`build_with_overrides`] at an explicit step, for a case whose control
/// mode depends on the timestep (a fine step keeps a staged unit out of the
/// coarse-timestep auto-ideal path).
pub fn build_with_overrides_at(
    hpxml: &str,
    outdoor_c: f64,
    overrides: serde_json::Value,
    time_res: Duration,
) -> (tempfile::TempDir, Dwelling) {
    let (dir, config) = dwelling_config(
        hpxml,
        outdoor_c,
        DefaultsOverrides::new(),
        Some(overrides),
        time_res,
        None,
        None,
    )
    .expect("the config builds");
    let dwelling = Dwelling::from_config(config).expect("the dwelling builds");
    (dir, dwelling)
}

/// [`build_with_overrides`] with an explicit initial setpoint deadband.
///
/// The cold-start zone temperature is randomized within half the configured
/// deadband of the heating setpoint; a wider deadband places the zone far
/// enough below setpoint that the first ideal step calls full heat-pump
/// capacity plus the backup element, while the heat pump alone can still
/// raise the zone during a lockout.
pub fn build_with_overrides_and_deadband(
    hpxml: &str,
    outdoor_c: f64,
    overrides: serde_json::Value,
    setpoint_deadband_c: f64,
) -> (tempfile::TempDir, Dwelling) {
    let (dir, config) = dwelling_config(
        hpxml,
        outdoor_c,
        DefaultsOverrides::new(),
        Some(overrides),
        Duration::minutes(15),
        None,
        Some(setpoint_deadband_c),
    )
    .expect("the config builds");
    let dwelling = Dwelling::from_config(config).expect("the dwelling builds");
    (dir, dwelling)
}

/// [`build`]'s fallible form, for the cases whose HPXML must fail the
/// build before any step runs.
pub fn build_error(hpxml: &str, outdoor_c: f64) -> hares_types::HaresError {
    let (_dir, config) = dwelling_config(
        hpxml,
        outdoor_c,
        DefaultsOverrides::new(),
        None,
        Duration::minutes(15),
        None,
        None,
    )
    .expect("the config builds");
    match Dwelling::from_config(config) {
        Ok(_) => panic!("the dwelling build must fail"),
        Err(error) => error,
    }
}

/// [`build`] with per-file defaults replacements (for a custom HVAC
/// multispeed CSV).
pub fn build_with_defaults(
    hpxml: &str,
    outdoor_c: f64,
    defaults_files: DefaultsOverrides,
) -> (tempfile::TempDir, Dwelling) {
    let (dir, config) = dwelling_config(
        hpxml,
        outdoor_c,
        defaults_files,
        None,
        Duration::minutes(15),
        None,
        None,
    )
    .expect("the config builds");
    let dwelling = Dwelling::from_config(config).expect("the dwelling builds");
    (dir, dwelling)
}

/// The `DwellingConfig` and its owning temp directory for one case, before
/// the dwelling itself is built.
fn dwelling_config(
    hpxml: &str,
    outdoor_c: f64,
    defaults_files: DefaultsOverrides,
    overrides: Option<serde_json::Value>,
    time_res: Duration,
    site_export_limit_w: Option<f64>,
    setpoint_deadband_c: Option<f64>,
) -> Result<(tempfile::TempDir, DwellingConfig), hares_types::HaresError> {
    let dir = tempfile::tempdir().map_err(|err| hares_types::HaresError::Io(err.to_string()))?;
    let hpxml_path = write_file(dir.path(), "home.xml", hpxml);
    let schedule_path = write_file(dir.path(), "schedule.csv", &one_day_schedule());
    let weather_path = write_file(dir.path(), "weather.epw", &constant_weather(outdoor_c));
    let start = fixture_start::fixture_start();
    let config = DwellingConfig {
        hpxml: InputSource::Path(hpxml_path),
        schedule: Some(InputSource::Path(schedule_path)),
        weather: WeatherInput::Path(weather_path),
        defaults: DefaultsSource {
            base: shipped_defaults_dir(),
            files: defaults_files,
        },
        settings: DwellingSettings::new(
            SimulationConfig {
                metrics_min_hvac_runtime_fraction:
                    hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
                metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
                daylight_saving: hares_input::DaylightSavingMode::default(),
                grid: hares_input::GridServiceConfig {
                    site_export_limit_w,
                    ..Default::default()
                },
                max_memory_rows: None,
                scenario_seed: None,
                schedule_diversity: Default::default(),
                start_time: start,
                duration: Duration::hours(24),
                time_res,
                reports: Vec::new(),
                diagnostics: false,
                metrics: false,
                output_chunk_size: 128,
                setpoint_deadband_c,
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
            42,
            None,
        ),
        zone_manifest: None,
    };
    Ok((dir, config))
}

/// The parameter named `name` on the named equipment, from the built
/// dwelling's resolved-parameter read-back.
pub fn parameter<'a>(
    model: &'a ResolvedModel,
    equipment: &str,
    name: &str,
) -> &'a ResolvedParameter {
    let equipment = model
        .equipment
        .iter()
        .find(|eq| eq.name == equipment)
        .unwrap_or_else(|| panic!("the read-back carries '{equipment}'"));
    equipment
        .parameters
        .iter()
        .find(|p| p.name == name)
        .unwrap_or_else(|| panic!("the read-back carries no '{name}' parameter"))
}

/// The selected HVAC equipment's telemetry value for `key` after a step, or
/// `None` when the dwelling carries no equipment for that end use.
pub fn hvac_telemetry(
    dwelling: &Dwelling,
    end_use: &hares_types::EndUse,
    key: &str,
) -> Option<f64> {
    dwelling
        .equipment()
        .iter()
        .find(|eq| &eq.descriptor().end_use == end_use)
        .and_then(|eq| eq.telemetry().get(key))
}

/// The cooling equipment's telemetry value for `key` after a step, or `None`
/// when the dwelling carries no cooling equipment.
pub fn cooling_telemetry(dwelling: &Dwelling, key: &str) -> Option<f64> {
    hvac_telemetry(dwelling, &hares_types::EndUse::HVAC_COOLING, key)
}

/// Every HPXML-sourced warning the dwelling logged, drained from the
/// warning log in one take. The minimal fixture's envelope also emits
/// HPXML warnings, so callers scope to their own equipment by name.
pub fn hpxml_warnings(dwelling: &mut Dwelling) -> Vec<Warning> {
    dwelling
        .take_warnings()
        .into_iter()
        .filter(|warning| warning.source.as_ref() == "hpxml")
        .collect()
}
