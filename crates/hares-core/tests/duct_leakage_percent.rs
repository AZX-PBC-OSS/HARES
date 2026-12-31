//! End-to-end duct-leakage physics from real HPXML fixtures.
//!
//! The fixtures declare their duct leakage through HPXML `Percent` and
//! `CFM25` measurements. This suite drives the real `Dwelling` entry point
//! and pins the single-owner contract: the parser keeps the declared leakage,
//! the effective duct distribution the HVAC equipment applies is materially
//! lower than a lower-leakage control, and the thermal solver's standalone
//! duct-leakage infiltration fields stay zero because HPXML duct leakage
//! travels through the equipment duct distribution model. A synthetic
//! `ThermalSolver` case pins the standalone non-DSE path's IP-consistent
//! superposition ratio.

use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, FixedOffset, TimeZone};
use hares_core::Dwelling;
use hares_envelope::{
    InfiltrationMethod, OutputMapping, StateSpaceModel, StateSpaceWiring, ThermalSolver,
    ThermalSolverConfig,
};
use hares_input::hpxml::DuctType;
use hares_physics::constants::CFM_TO_M3_S;
use hares_physics::units::volume_ft3_to_m3;
use hares_types::{
    DomainSolver, EnvironmentState, GridState, PortSlots, ThermalAccumulator, ThermalCategory,
    WeatherState, ZoneId, ZoneState,
};
use nalgebra::DMatrix;

/// The ResStock fixture's declared supply and return leakage fractions
/// (HPXML `Percent` is a dimensionless fraction, not a percentage).
const SUPPLY_LEAKAGE: f64 = 0.067;
const RETURN_LEAKAGE: f64 = 0.033;
/// The control's leakage: 100 times smaller, the under-count the pre-fix
/// parser's `/ 100.0` produced.
const CONTROL_SUPPLY_LEAKAGE: f64 = 0.00067;
const CONTROL_RETURN_LEAKAGE: f64 = 0.00033;

/// The unconditioned-sample fixture's declared CFM25 leakage (supply/return).
const SAMPLE_SUPPLY_CFM25: f64 = 75.0;
const SAMPLE_RETURN_CFM25: f64 = 25.0;

/// The fixture's simulation window and step, matching its committed
/// `config.toml`.
const TIME_RES: chrono::Duration = chrono::Duration::seconds(60);
const DURATION: chrono::Duration = chrono::Duration::seconds(86400);

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fixture_dir() -> PathBuf {
    project_root().join("tests/fixtures/parity/resstock_bldg0112631_24h")
}

fn start_time() -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339("2019-05-05T00:00:00-07:00")
        .expect("the fixture start time parses")
}

/// Builds the ResStock fixture's dwelling through the production `Dwelling`
/// entry point on the fixture's own window.
fn build(hpxml: &Path) -> Dwelling {
    let dir = fixture_dir();
    Dwelling::from_hpxml(
        hpxml,
        &dir.join("schedule.csv"),
        &project_root().join("data/examples/USA_CO_Denver.epw"),
        start_time(),
        TIME_RES,
        DURATION,
        None,
        &project_root().join("python/hares/defaults"),
    )
    .unwrap_or_else(|err| panic!("{}: dwelling builds: {err}", hpxml.display()))
}

/// Builds an OCHRE sample fixture through the production `Dwelling` entry
/// point on the shared BEopt schedule and parity weather.
fn build_ochre_sample(hpxml: &Path) -> Dwelling {
    let root = project_root();
    Dwelling::from_hpxml(
        hpxml,
        &root.join("data/examples/BEopt_example_schedule.csv"),
        &root.join("data/examples/USA_CO_Denver.epw"),
        DateTime::parse_from_rfc3339("2023-01-15T00:00:00-07:00")
            .expect("the sample start time parses"),
        TIME_RES,
        DURATION,
        Some(serde_json::json!({"Battery": {"bms_mode": "\"Manual\""}})),
        &root.join("python/hares/defaults"),
    )
    .unwrap_or_else(|err| panic!("{}: dwelling builds: {err}", hpxml.display()))
}

fn approx_eq(actual: f64, expected: f64, tolerance: f64) -> bool {
    (actual - expected).abs() <= tolerance
}

/// The unconditioned zones' supply and return leakage fractions, read from
/// the building the production `Dwelling` parsed. The fixture declares one
/// unconditioned supply duct and one unconditioned return duct, so the
/// counts are pinned to keep a silently dropped measurement from passing as
/// a single value.
fn resolved_leakage(dwelling: &Dwelling) -> (Vec<f64>, Vec<f64>) {
    let building = dwelling.blueprint().inputs().hpxml.building();
    let mut supply = Vec::new();
    let mut ret = Vec::new();
    for zone in &building.zones {
        if zone.kind == hares_types::SpaceKind::Indoor && zone.is_conditioned() {
            continue;
        }
        for duct in &zone.duct_systems {
            let Some(fraction) = duct.leakage_fraction else {
                continue;
            };
            match duct.duct_type {
                DuctType::Supply => supply.push(fraction),
                DuctType::Return => ret.push(fraction),
                DuctType::Unknown => {}
            }
        }
    }
    (supply, ret)
}

/// The unconditioned zones' supply and return `CFM25` measurements, read
/// from the building the production `Dwelling` parsed.
fn resolved_cfm25(dwelling: &Dwelling) -> (Vec<f64>, Vec<f64>) {
    let building = dwelling.blueprint().inputs().hpxml.building();
    let mut supply = Vec::new();
    let mut ret = Vec::new();
    for zone in &building.zones {
        if zone.kind == hares_types::SpaceKind::Indoor && zone.is_conditioned() {
            continue;
        }
        for duct in &zone.duct_systems {
            let Some(cfm25) = duct.leakage_cfm25 else {
                continue;
            };
            match duct.duct_type {
                DuctType::Supply => supply.push(cfm25),
                DuctType::Return => ret.push(cfm25),
                DuctType::Unknown => {}
            }
        }
    }
    (supply, ret)
}

/// The fraction of the HVAC equipment's gross output that the ASHRAE 152
/// DSE delivers to the conditioned zone, read from a stepped run as
/// `delivered / (delivered + duct_loss)`. Both terms come from the thermal
/// solver's component gains, so the ratio is the DSE the equipment applied.
fn observed_duct_dse(dwelling: &mut Dwelling, steps: usize) -> f64 {
    let step_hours = TIME_RES.num_seconds() as f64 / 3600.0;
    let mut delivered_wh = 0.0;
    let mut duct_loss_wh = 0.0;
    for _ in 0..steps {
        dwelling.step().expect("the fixture steps");
        let gains = dwelling.thermal_solver().component_gains();
        delivered_wh += (gains.hvac_heating_w.max(0.0) + gains.hvac_cooling_w.abs()) * step_hours;
        duct_loss_wh += gains.duct_loss_w.abs() * step_hours;
    }
    assert!(
        delivered_wh > 0.0,
        "the window must run HVAC for the DSE read-back to be meaningful"
    );
    assert!(duct_loss_wh > 0.0, "the ducted equipment must deposit loss");
    delivered_wh / (delivered_wh + duct_loss_wh)
}

/// The parser stores the fixture's HPXML `Percent` duct leakage verbatim
/// while the thermal solver's standalone duct-leakage infiltration fields
/// stay zero: the equipment duct distribution model is the sole HPXML owner.
#[test]
fn resstock_percent_duct_leakage_stays_out_of_dynamic_infiltration() {
    let dwelling = build(&fixture_dir().join("building.xml"));

    let (supply, ret) = resolved_leakage(&dwelling);
    assert_eq!(
        supply,
        vec![SUPPLY_LEAKAGE],
        "the HPXML Percent supply leakage must resolve to the dimensionless \
         fraction {SUPPLY_LEAKAGE}, not a percentage-scaled value"
    );
    assert_eq!(
        ret,
        vec![RETURN_LEAKAGE],
        "the HPXML Percent return leakage must resolve to the dimensionless \
         fraction {RETURN_LEAKAGE}, not a percentage-scaled value"
    );

    let config = dwelling.thermal_solver().config();
    assert_eq!(
        config.supply_duct_leakage_m3_s, 0.0,
        "HPXML supply leakage must not reach the standalone dynamic field"
    );
    assert_eq!(
        config.return_duct_leakage_m3_s, 0.0,
        "HPXML return leakage must not reach the standalone dynamic field"
    );
}

/// A control copy of the fixture with 100 times less leakage: the pre-fix
/// under-count. The true fixture must deliver a materially lower duct
/// distribution efficiency than the control, because duct leakage is a
/// distribution loss.
#[test]
fn resstock_duct_leakage_lowers_dse_against_negligible_leakage_control() {
    let xml = std::fs::read_to_string(fixture_dir().join("building.xml"))
        .expect("the fixture HPXML reads");
    let control_xml = xml
        .replacen(
            "<Value>0.067</Value>",
            &format!("<Value>{CONTROL_SUPPLY_LEAKAGE}</Value>"),
            1,
        )
        .replacen(
            "<Value>0.033</Value>",
            &format!("<Value>{CONTROL_RETURN_LEAKAGE}</Value>"),
            1,
        );
    let temp = tempfile::tempdir().expect("a temporary directory");
    let control_path = temp.path().join("building.xml");
    std::fs::write(&control_path, control_xml).expect("the control HPXML writes");

    let mut real = build(&fixture_dir().join("building.xml"));
    let mut control = build(&control_path);
    let (control_supply, control_return) = resolved_leakage(&control);
    assert_eq!(control_supply, vec![CONTROL_SUPPLY_LEAKAGE]);
    assert_eq!(control_return, vec![CONTROL_RETURN_LEAKAGE]);

    let real_dse = observed_duct_dse(&mut real, 1440);
    let control_dse = observed_duct_dse(&mut control, 1440);
    // The measured gap is about 0.073 DSE points; require a clear margin so a
    // silently lost leakage input fails rather than squeaking past.
    assert!(
        real_dse + 0.02 < control_dse,
        "the true 0.067/0.033 leakage must yield a materially lower DSE than \
         the 0.00067/0.00033 control: got {real_dse} vs {control_dse}"
    );
}

/// Replaces the fixture's single crawlspace supply `<Ducts>` with two
/// same-location ducts carrying 60% and 40% of its surface area, so the
/// per-`<AirDistribution>` leakage apportionment is exercised end to end.
fn split_crawlspace_supply(xml: &str) -> String {
    let marker = "<SystemIdentifier id='Ducts1'/>";
    let marker_start = xml.find(marker).expect("the fixture declares Ducts1");
    let open = xml[..marker_start]
        .rfind("<Ducts>")
        .expect("Ducts1 has an opening tag");
    let close = marker_start
        + xml[marker_start..].find("</Ducts>").expect("Ducts1 closes")
        + "</Ducts>".len();
    let block = &xml[open..close];
    let split = "<Ducts><SystemIdentifier id='Ducts1a'/><DuctType>supply</DuctType>\
         <DuctInsulationRValue>6.0</DuctInsulationRValue>\
         <DuctEffectiveRValue dataSource='software'>5.6152</DuctEffectiveRValue>\
         <DuctLocation>crawlspace - vented</DuctLocation>\
         <DuctSurfaceArea>206.307</DuctSurfaceArea></Ducts>\
         <Ducts><SystemIdentifier id='Ducts1b'/><DuctType>supply</DuctType>\
         <DuctInsulationRValue>6.0</DuctInsulationRValue>\
         <DuctEffectiveRValue dataSource='software'>5.6152</DuctEffectiveRValue>\
         <DuctLocation>crawlspace - vented</DuctLocation>\
         <DuctSurfaceArea>137.538</DuctSurfaceArea></Ducts>";
    xml.replacen(block, split, 1)
}

/// A 60/40 split of the fixture's single crawlspace supply duct and the
/// unsplit control resolve to the same duct distribution efficiency while both
/// leave the standalone dynamic duct-leakage fields at zero: the parsed shares
/// conserve the measurement instead of double-counting it on every same-side
/// sibling.
#[test]
fn split_crawlspace_supply_conserves_dse() {
    let xml = std::fs::read_to_string(fixture_dir().join("building.xml"))
        .expect("the fixture HPXML reads");
    let temp = tempfile::tempdir().expect("a temporary directory");
    let split_path = temp.path().join("building.xml");
    std::fs::write(&split_path, split_crawlspace_supply(&xml)).expect("the split HPXML writes");

    let mut unsplit = build(&fixture_dir().join("building.xml"));
    let mut split = build(&split_path);

    let (split_supply, split_return) = resolved_leakage(&split);
    assert_eq!(
        split_supply.len(),
        2,
        "the split must produce two crawlspace supply ducts"
    );
    assert_eq!(split_return, vec![RETURN_LEAKAGE]);
    let split_supply_sum: f64 = split_supply.iter().sum();
    assert!(
        approx_eq(split_supply_sum, SUPPLY_LEAKAGE, 1e-12),
        "the split supply shares must sum to {SUPPLY_LEAKAGE}, got {split_supply_sum}"
    );

    for (name, dwelling) in [("unsplit", &unsplit), ("split", &split)] {
        let config = dwelling.thermal_solver().config();
        assert_eq!(
            config.supply_duct_leakage_m3_s, 0.0,
            "{name}: HPXML supply leakage must not reach the standalone dynamic field"
        );
        assert_eq!(
            config.return_duct_leakage_m3_s, 0.0,
            "{name}: HPXML return leakage must not reach the standalone dynamic field"
        );
    }

    let unsplit_dse = observed_duct_dse(&mut unsplit, 1440);
    let split_dse = observed_duct_dse(&mut split, 1440);
    assert!(
        approx_eq(split_dse, unsplit_dse, 1e-9),
        "the split and unsplit configurations must produce the same duct \
         distribution efficiency: split {split_dse} vs unsplit {unsplit_dse}"
    );
}

/// The CFM25 sample's leakage reaches the parser and the ASHRAE 152 DSE path
/// while the standalone dynamic fields stay zero, and a zero-leakage control
/// (explicit `0.0/0.0 CFM25`, which must not fall back to the zone's default
/// leakage class) applies a materially higher DSE.
#[test]
fn ochre_cfm25_duct_leakage_reaches_dse_but_not_dynamic_infiltration() {
    let sample = project_root().join("tests/fixtures/hpxml/ochre_samples/base-pv-battery.xml");
    let xml = std::fs::read_to_string(&sample).expect("the sample HPXML reads");
    let control_xml = xml
        .replacen("<Value>75.0</Value>", "<Value>0.0</Value>", 1)
        .replacen("<Value>25.0</Value>", "<Value>0.0</Value>", 1);
    let temp = tempfile::tempdir().expect("a temporary directory");
    let control_path = temp.path().join("base-pv-battery.xml");
    std::fs::write(&control_path, control_xml).expect("the control HPXML writes");

    let mut real = build_ochre_sample(&sample);
    let mut control = build_ochre_sample(&control_path);

    let (supply_cfm25, return_cfm25) = resolved_cfm25(&real);
    assert_eq!(
        supply_cfm25,
        vec![SAMPLE_SUPPLY_CFM25],
        "the CFM25 sample's supply measurement must reach the parsed ducts"
    );
    assert_eq!(
        return_cfm25,
        vec![SAMPLE_RETURN_CFM25],
        "the CFM25 sample's return measurement must reach the parsed ducts"
    );
    let (control_supply, control_return) = resolved_cfm25(&control);
    assert_eq!(control_supply, vec![0.0]);
    assert_eq!(control_return, vec![0.0]);

    for (name, dwelling) in [("real", &real), ("control", &control)] {
        let config = dwelling.thermal_solver().config();
        assert_eq!(
            config.supply_duct_leakage_m3_s, 0.0,
            "{name}: CFM25 leakage must not reach the standalone supply field"
        );
        assert_eq!(
            config.return_duct_leakage_m3_s, 0.0,
            "{name}: CFM25 leakage must not reach the standalone return field"
        );
    }

    let real_dse = observed_duct_dse(&mut real, 1440);
    let control_dse = observed_duct_dse(&mut control, 1440);
    assert!(
        real_dse + 0.01 < control_dse,
        "the 75/25 CFM25 leakage must yield a materially lower DSE than the \
         0.0/0.0 control: got {real_dse} vs {control_dse}"
    );
}

// ---------------------------------------------------------------------------
// Standalone ThermalSolver: the non-DSE dynamic duct-leakage path
// ---------------------------------------------------------------------------

const ZONE: ZoneId = ZoneId(1);
const UA_W_K: f64 = 20.0;
const C_J_K: f64 = 200_000.0;
const DT_S: f64 = 60.0;

fn one_zone_env(zone_temp_c: f64, outdoor_temp_c: f64, volume_m3: f64) -> EnvironmentState {
    EnvironmentState {
        ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
        zones: vec![ZoneState {
            id: ZONE,
            temperature_c: zone_temp_c,
            humidity_ratio: 0.008,
            volume_m3,
        }],
        weather: WeatherState {
            outdoor_temp_c,
            outdoor_humidity_ratio: 0.004,
            outdoor_wet_bulb_c: outdoor_temp_c - 5.0,
            outdoor_enthalpy_j_kg: 22_800.0,
            wind_speed_m_s: 0.0,
            wind_dir_deg: 0.0,
            ground_temp_c: outdoor_temp_c,
            sky_temp_c: outdoor_temp_c - 5.0,
            pressure_kpa: 101.325,
            solar_irradiance: vec![],
            ghi_w_m2: 0.0,
            dni_w_m2: 0.0,
            dhi_w_m2: 0.0,
            solar_altitude_deg: 0.0,
            solar_azimuth_deg: 180.0,
            mains_temp_c: 15.0,
            rainfall_m: 0.0,
            ground_albedo: 0.2,
            ground_t_mean_c: 10.0,
            ground_t_amplitude_c: 0.0,
            ground_phase_day: 35.0,
            day_of_year: 1.0,
        },
        grid: GridState {
            voltage_pu: 1.0,
            frequency_hz: 60.0,
            nominal_frequency_hz: 60.0,
            island_bus_voltage_pu: None,
            main_energized_fraction: 1.0,
            sub_buses: Vec::new(),
        },
        schedule_row: None,
        unavailable_periods: hares_types::UnavailablePeriodState::default(),
        domains: hares_types::DomainSlots::default(),
        equipment_telemetry: std::collections::HashMap::new(),
        current_time: FixedOffset::east_opt(0)
            .unwrap()
            .with_ymd_and_hms(2026, 3, 20, 12, 0, 0)
            .single()
            .expect("valid timestamp"),
        dst_offset_secs: 0,
        time_res: chrono::Duration::seconds(DT_S as i64),
        price_signal: Default::default(),
        electrical: Default::default(),
        equipment_core: Default::default(),
    }
}

fn build_1r1c_solver(
    env: &EnvironmentState,
    indoor_temp_c: f64,
    config: ThermalSolverConfig,
) -> ThermalSolver {
    let a_c = DMatrix::from_row_slice(1, 1, &[-UA_W_K / C_J_K]);
    let b_c = DMatrix::from_row_slice(1, 2, &[UA_W_K / C_J_K, 1.0 / C_J_K]);
    let mapping = OutputMapping {
        output_count: 1,
        node_to_output: vec![(0, 0, 1.0)],
        input_to_output: vec![],
    };
    let model = StateSpaceModel::from_continuous(&a_c, &b_c, DT_S, &mapping)
        .expect("1R1C state-space model must be stable");
    let wiring = StateSpaceWiring {
        zone_state_indices: std::collections::HashMap::from([(ZONE, 0)]),
        zone_output_indices: std::collections::HashMap::from([(ZONE, 0)]),
        zone_sensible_input_indices: std::collections::HashMap::from([(ZONE, 1)]),
        outdoor_temp_input_indices: vec![0],
        ground_temp_input_indices: vec![],
        ground_drivers: vec![],
        indoor_temp_input_indices: vec![],
        solar_input_indices: std::collections::HashMap::new(),
        c_zone_j_k: std::collections::HashMap::new(),
        node_capacitances: std::collections::HashMap::new(),
        node_index: std::collections::HashMap::new(),
    };
    ThermalSolver::new(model, wiring, config, DT_S, env, indoor_temp_c)
        .expect("ThermalSolver construction must succeed")
}

/// A standalone `ThermalSolver` configured explicitly with non-HPXML dynamic
/// duct leakage applies the fixed IP-consistent ASHRAE 152 superposition
/// ratio when the HVAC fan is active. The real CFM25 sample's 75/25 CFM25 in
/// a 21,600 ft^3 house gives an adjusted/baseline ratio of ~1.1896689.
#[test]
fn standalone_thermal_solver_applies_the_ip_superposition_ratio() {
    let house_volume_ft3 = 21_600.0_f64;
    let volume_m3 = volume_ft3_to_m3(house_volume_ft3);
    let ach = 0.5_f64;
    let base_infil_m3_s = ach * volume_m3 / 3600.0;

    let env = one_zone_env(21.0, 5.0, volume_m3);
    let config = ThermalSolverConfig {
        indoor_zone_id: ZONE,
        infiltration: vec![(ZONE, InfiltrationMethod::Ach { ach })],
        supply_duct_leakage_m3_s: SAMPLE_SUPPLY_CFM25 * CFM_TO_M3_S,
        return_duct_leakage_m3_s: SAMPLE_RETURN_CFM25 * CFM_TO_M3_S,
        ..ThermalSolverConfig::new(ZONE)
    };
    let mut solver = build_1r1c_solver(&env, 21.0, config);

    let mut ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZONE)],
        ..Default::default()
    };
    // A non-zero HVAC heating contribution marks the fan active.
    ports.thermal[0].add(5_000.0, 0.0, 0.0, ThermalCategory::HvacHeating);
    solver
        .resolve_new(&ports, &env, Duration::from_secs(DT_S as u64))
        .expect("the standalone solver steps");

    let raw_infiltration_m3_s = solver.component_gains().raw_infiltration_m3_s;
    let ratio = raw_infiltration_m3_s / base_infil_m3_s;
    assert!(
        approx_eq(ratio, 1.189_668_9, 1e-6),
        "the standalone dynamic duct leakage must apply the IP superposition \
         ratio ~1.1896689, got {ratio}"
    );
}
