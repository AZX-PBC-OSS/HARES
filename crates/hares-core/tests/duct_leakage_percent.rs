//! End-to-end duct-leakage physics from a real ResStock HPXML fixture.
//!
//! The fixture's `<DuctLeakage>` measurements declare supply and return
//! leakage as HPXML `Percent` values that are already dimensionless
//! fractions (`0.067` and `0.033`). This suite drives the real `Dwelling`
//! entry point and pins the three links the fix must keep connected: the
//! parser stores the fractions verbatim, the ASHRAE 152 duct distribution
//! efficiency the HVAC equipment applies is materially lower than a
//! negligible-leakage control, and the thermal solver's section 9.3
//! duct-leakage infiltration uses the true fractions.

use std::path::{Path, PathBuf};

use chrono::{DateTime, FixedOffset};
use hares_core::Dwelling;
use hares_input::hpxml::{DuctType, ZoneType};
use hares_physics::constants::{CFM_TO_M3_S, W_PER_TON};

/// The fixture's declared supply and return leakage fractions (HPXML
/// `Percent` is a dimensionless fraction, not a percentage).
const SUPPLY_LEAKAGE: f64 = 0.067;
const RETURN_LEAKAGE: f64 = 0.033;
/// The control's leakage: 100 times smaller, the under-count the pre-fix
/// parser's `/ 100.0` produced.
const CONTROL_SUPPLY_LEAKAGE: f64 = 0.00067;
const CONTROL_RETURN_LEAKAGE: f64 = 0.00033;

/// The rated fan flow the solver's section 9.3 estimate uses: the standard
/// 350 CFM/ton midpoint (the same constant `solver_builder.rs` reads).
const AIRFLOW_CFM_PER_TON: f64 = 350.0;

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

/// Builds the fixture's dwelling through the production `Dwelling` entry
/// point on the fixture's own window.
fn build(hpxml: &Path) -> Dwelling {
    let dir = fixture_dir();
    Dwelling::from_hpxml(
        hpxml,
        &dir.join("schedule.csv"),
        &dir.join("weather.epw"),
        start_time(),
        TIME_RES,
        DURATION,
        None,
        &project_root().join("python/hares/defaults"),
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
        if matches!(zone.zone_type, ZoneType::Conditioned) {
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

/// The parser stores the fixture's HPXML `Percent` duct leakage verbatim and
/// the thermal solver's section 9.3 infiltration multiplies the true
/// fractions by the rated fan flow.
#[test]
fn resstock_duct_leakage_fractions_reach_the_solver_infiltration() {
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

    let building = dwelling.blueprint().inputs().hpxml.building();
    let capacity_w = building
        .hvac_capacity_w
        .expect("the fixture declares a space-conditioning capacity");
    let fan_flow_m3_s = (capacity_w / W_PER_TON) * AIRFLOW_CFM_PER_TON * CFM_TO_M3_S;

    let config = dwelling.thermal_solver().config();
    assert!(
        approx_eq(
            config.supply_duct_leakage_m3_s,
            SUPPLY_LEAKAGE * fan_flow_m3_s,
            1e-12
        ),
        "the solver's supply duct-leakage infiltration must be {} * fan flow, got {}",
        SUPPLY_LEAKAGE,
        config.supply_duct_leakage_m3_s
    );
    assert!(
        approx_eq(
            config.return_duct_leakage_m3_s,
            RETURN_LEAKAGE * fan_flow_m3_s,
            1e-12
        ),
        "the solver's return duct-leakage infiltration must be {} * fan flow, got {}",
        RETURN_LEAKAGE,
        config.return_duct_leakage_m3_s
    );
}

/// A control copy of the fixture with 100 times less leakage: the pre-fix
/// under-count. The true fixture must apply a materially lower ASHRAE 152
/// DSE than the control, because duct leakage is a distribution loss.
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
         <DuctLocation>crawlspace - vented</DuctLocation>\
         <DuctSurfaceArea>206.307</DuctSurfaceArea></Ducts>\
         <Ducts><SystemIdentifier id='Ducts1b'/><DuctType>supply</DuctType>\
         <DuctInsulationRValue>6.0</DuctInsulationRValue>\
         <DuctLocation>crawlspace - vented</DuctLocation>\
         <DuctSurfaceArea>137.538</DuctSurfaceArea></Ducts>";
    xml.replacen(block, split, 1)
}

/// A 60/40 split of the fixture's single crawlspace supply duct and the
/// unsplit control resolve to the same ASHRAE 152 DSE and the same section
/// 9.3 duct-leakage infiltration: the parsed shares conserve the measurement
/// instead of double-counting it on every same-side sibling.
#[test]
fn split_crawlspace_supply_conserves_dse_and_infiltration() {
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

    let unsplit_config = unsplit.thermal_solver().config();
    let split_config = split.thermal_solver().config();
    assert!(
        approx_eq(
            split_config.supply_duct_leakage_m3_s,
            unsplit_config.supply_duct_leakage_m3_s,
            1e-12
        ),
        "section 9.3 supply infiltration must be conserved: split {} vs unsplit {}",
        split_config.supply_duct_leakage_m3_s,
        unsplit_config.supply_duct_leakage_m3_s
    );
    assert!(
        approx_eq(
            split_config.return_duct_leakage_m3_s,
            unsplit_config.return_duct_leakage_m3_s,
            1e-12
        ),
        "section 9.3 return infiltration must be conserved"
    );

    let unsplit_dse = observed_duct_dse(&mut unsplit, 1440);
    let split_dse = observed_duct_dse(&mut split, 1440);
    assert!(
        approx_eq(split_dse, unsplit_dse, 1e-9),
        "the split and unsplit configurations must produce the same ASHRAE 152 \
         DSE: split {split_dse} vs unsplit {unsplit_dse}"
    );
}
