//! Multi-head mini-split runtime wiring: the composite in the live dwelling
//! stepping pipeline, per-zone telemetry and metrics, dual end-use recording,
//! the natural-ventilation interlock, and the per-zone thermal consistency
//! checks.

mod common;

#[path = "../../../tests/support/multizone_fixture.rs"]
mod multizone_fixture;

use std::collections::HashMap;
use std::sync::Arc;

use arrow::array::{Array, Float64Array};
use arrow::record_batch::RecordBatch;
use common::{cz2a_config, project_root};
use hares_core::{Dwelling, DwellingConfig, RunResult};
use hares_input::{Destination, Frequency, InputSource, ReportSpec, Selection};
use hares_types::{ControlSignal, OperatingMode, ZoneId};
use serde_json::json;

const STEP_SECS: i64 = 900;

fn fixture_xml() -> String {
    std::fs::read_to_string(
        project_root().join("tests/fixtures/hpxml/multizone_multi_head_minisplit.xml"),
    )
    .expect("multi-head fixture reads")
}

/// The fixture with explicit per-zone HVACControl heating/cooling setpoints
/// in degrees Fahrenheit (the HPXML unit).
fn fixture_xml_with_setpoints(
    living_heating_f: f64,
    living_cooling_f: f64,
    bedroom_heating_f: f64,
    bedroom_cooling_f: f64,
) -> String {
    let xml = fixture_xml();
    let mut xml = xml;
    for (id, zone, heating_f, cooling_f) in [
        (
            "ControlLiving",
            "living",
            living_heating_f,
            living_cooling_f,
        ),
        (
            "ControlBedroom",
            "bedroom",
            bedroom_heating_f,
            bedroom_cooling_f,
        ),
    ] {
        let old = format!(
            "            <SystemIdentifier id=\"{id}\"/>\n            <AttachedToZone idref=\"{zone}\"/>\n            <SetpointTempHeatingSeason>68</SetpointTempHeatingSeason>\n            <SetpointTempCoolingSeason>78</SetpointTempCoolingSeason>"
        );
        let new = format!(
            "            <SystemIdentifier id=\"{id}\"/>\n            <AttachedToZone idref=\"{zone}\"/>\n            <SetpointTempHeatingSeason>{heating_f}</SetpointTempHeatingSeason>\n            <SetpointTempCoolingSeason>{cooling_f}</SetpointTempCoolingSeason>"
        );
        assert!(
            xml.contains(&old),
            "fixture carries the {id} HVACControl block"
        );
        xml = xml.replace(&old, &new);
    }
    xml
}

/// Inserts one operable window on the living-zone wall so the
/// natural-ventilation interlock has an aperture to open or close.
fn xml_with_operable_window(xml: &str) -> String {
    let anchor = "      </Enclosure>";
    assert!(xml.contains(anchor), "fixture carries the enclosure close");
    let windows = r#"        <Windows>
          <Window>
            <SystemIdentifier id="WindowLiving"/>
            <Area>6.0</Area>
            <Azimuth>0</Azimuth>
            <UFactor>0.33</UFactor>
            <SHGC>0.45</SHGC>
            <FractionOperable>0.67</FractionOperable>
            <AttachedToWall idref="WallLiving"/>
          </Window>
        </Windows>
"#;
    xml.replacen(anchor, &format!("{windows}{anchor}"), 1)
}

fn manifest_with_setpoints(
    living_heating: f64,
    living_cooling: f64,
    bedroom_heating: f64,
    bedroom_cooling: f64,
) -> String {
    format!(
        r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 40.0
volume_m3 = 100.0
heating_setpoint_c = {living_heating}
cooling_setpoint_c = {living_cooling}

[[zones]]
key = "bedroom"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 30.0
volume_m3 = 75.0
heating_setpoint_c = {bedroom_heating}
cooling_setpoint_c = {bedroom_cooling}

[[occupancy]]
zone_key = "living"
share = 0.6

[[occupancy]]
zone_key = "bedroom"
share = 0.4
"#
    )
}

fn frame_report(verbosity: u8) -> ReportSpec {
    ReportSpec {
        name: "frame".to_string(),
        selection: Selection::Verbosity(verbosity),
        frequency: Frequency::default(),
        destination: Destination::Memory,
    }
}

fn named_frame_report(names: &[&str]) -> ReportSpec {
    ReportSpec {
        name: "frame".to_string(),
        selection: Selection::Named(names.iter().map(|name| name.to_string()).collect()),
        frequency: Frequency::default(),
        destination: Destination::Memory,
    }
}

fn multi_head_config(
    xml: &str,
    manifest: &str,
    steps: usize,
    report_verbosity: u8,
) -> DwellingConfig {
    let mut config = cz2a_config(((steps as i64) * STEP_SECS).max(STEP_SECS), STEP_SECS, None);
    config.hpxml = InputSource::Text(Arc::from(xml));
    config.zone_manifest = Some(InputSource::Text(Arc::from(manifest)));
    config.settings.sim_config.metrics = true;
    config.settings.sim_config.reports = vec![frame_report(report_verbosity)];
    config
}

fn zone_id(dwelling: &Dwelling, key: &str) -> ZoneId {
    dwelling
        .zone_labels()
        .entries()
        .iter()
        .find(|entry| entry.key.as_str() == key)
        .unwrap_or_else(|| panic!("zone '{key}' must be present"))
        .id
}

fn zone_label(dwelling: &Dwelling, id: ZoneId) -> String {
    dwelling
        .zone_labels()
        .entry(id)
        .expect("zone label entry")
        .label
        .clone()
}

/// The composite's per-zone delivered thermal power [W].
fn composite_zone_thermal(dwelling: &Dwelling, zone: ZoneId) -> Option<f64> {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().equipment_type.as_ref() == "Multi Head Mini Split")
        .and_then(|eq| eq.per_zone_thermal_output_w(zone))
}

fn batch_f64_columns(batches: &[RecordBatch]) -> HashMap<String, Vec<Option<f64>>> {
    let mut columns: HashMap<String, Vec<Option<f64>>> = HashMap::new();
    for batch in batches {
        for (index, field) in batch.schema().fields().iter().enumerate() {
            let Some(array) = batch.column(index).as_any().downcast_ref::<Float64Array>() else {
                continue;
            };
            let values = columns
                .entry(field.name().clone())
                .or_insert_with(|| Vec::with_capacity(batch.num_rows()));
            for row in 0..batch.num_rows() {
                values.push((!array.is_null(row)).then(|| array.value(row)));
            }
        }
    }
    columns
}

fn report_columns(result: &RunResult) -> HashMap<String, Vec<Option<f64>>> {
    let report = result
        .reports
        .iter()
        .find(|report| report.name == "frame")
        .expect("the frame report is present");
    batch_f64_columns(report.batches())
}

fn assert_shared_zone_heat_delivery(dwelling: &Dwelling, label: &str) {
    let gains = dwelling.thermal_solver().component_gains();
    for key in ["living", "bedroom"] {
        let zone = zone_id(dwelling, key);
        let zone_gains = gains
            .by_zone
            .iter()
            .find(|(candidate, _)| *candidate == zone)
            .map(|(_, gains)| gains)
            .unwrap_or_else(|| panic!("{label}: zone gains for '{key}' present"));
        assert!(
            zone_gains.hvac_heating_w > 1.0,
            "{label}: head on '{key}' must deliver heat: {} W",
            zone_gains.hvac_heating_w
        );
    }
}

#[test]
fn multi_head_step_dispatches_ideal_capacity_for_each_calling_head() {
    let manifest = manifest_with_setpoints(30.0, 35.0, 30.0, 35.0);
    let xml = fixture_xml_with_setpoints(86.0, 95.0, 86.0, 95.0);
    let mut dwelling = Dwelling::from_config(multi_head_config(&xml, &manifest, 3, 8))
        .expect("the multi-head dwelling builds");
    // The first step establishes the thermostat transition state; the second
    // delivers through the simultaneous multi-head solve.
    dwelling.step().expect("the warm-up step succeeds");
    dwelling.step().expect("the delivering step succeeds");
    assert_shared_zone_heat_delivery(&dwelling, "delivering step");
    assert!(
        composite_zone_thermal(&dwelling, zone_id(&dwelling, "living")).unwrap() > 1.0
            && composite_zone_thermal(&dwelling, zone_id(&dwelling, "bedroom")).unwrap() > 1.0,
        "both heads report their own delivered thermal power"
    );
}

#[test]
fn multi_head_mode_suppressed_head_step_passes_per_zone_consistency() {
    // Both heads start in heating weather; the bedroom head is retargeted to
    // cooling so the master living head's heating mode arbitrates the outdoor
    // mode and suppresses the cooling head.
    let manifest = manifest_with_setpoints(30.0, 35.0, 30.0, 35.0);
    let xml = fixture_xml_with_setpoints(86.0, 95.0, 86.0, 95.0);
    let mut dwelling = Dwelling::from_config(multi_head_config(&xml, &manifest, 3, 8))
        .expect("the multi-head dwelling builds");
    let living = zone_id(&dwelling, "living");
    let bedroom = zone_id(&dwelling, "bedroom");
    dwelling.apply_control(
        "Multi Head Mini Split",
        ControlSignal::ZoneThermalSetpoint {
            zone: bedroom,
            heating_setpoint_c: Some(15.0),
            cooling_setpoint_c: Some(20.0),
            deadband_c: None,
        },
    );
    dwelling.step().expect("the warm-up step succeeds");
    dwelling
        .step()
        .expect("a mode-suppressed head step passes per-zone thermal consistency");
    assert!(
        composite_zone_thermal(&dwelling, living).unwrap() > 1.0,
        "the master heating head delivers"
    );
    assert_eq!(
        composite_zone_thermal(&dwelling, bedroom),
        Some(0.0),
        "the suppressed cooling head reports zero delivery"
    );
    let gains = dwelling.thermal_solver().component_gains();
    let bedroom_gains = gains
        .by_zone
        .iter()
        .find(|(candidate, _)| *candidate == bedroom)
        .map(|(_, gains)| gains)
        .expect("bedroom zone gains");
    assert!(
        bedroom_gains.hvac_cooling_w.abs() <= 1e-9 && bedroom_gains.hvac_heating_w.abs() <= 1e-9,
        "the suppressed head deposits no HVAC thermal power: {bedroom_gains:?}"
    );
}

#[test]
fn multi_head_interlock_closes_windows_for_a_delivering_head_and_leaves_them_open_when_suppressed()
{
    let manifest = manifest_with_setpoints(30.0, 35.0, 30.0, 35.0);
    let xml = xml_with_operable_window(&fixture_xml_with_setpoints(86.0, 95.0, 86.0, 95.0));
    let natural_ventilation = json!({
        "natural_ventilation": {"mode": "forced_open", "open_fraction": 1.0, "close_on_hvac": true}
    });

    let mut delivering_config = multi_head_config(&xml, &manifest, 4, 8);
    delivering_config.settings.overrides = Some(natural_ventilation.clone());
    let mut delivering =
        Dwelling::from_config(delivering_config).expect("the delivering dwelling builds");
    let mut delivered = false;
    for _ in 0..4 {
        let result = delivering.step().expect("the delivering step succeeds");
        if result.hvac_heating_w > 0.0 {
            delivered = true;
            assert_eq!(
                delivering
                    .thermal_solver()
                    .last_prepared_natural_vent_flow_m3_s(),
                0.0,
                "a delivering head closes the operable windows"
            );
            break;
        }
    }
    assert!(delivered, "a head calls for heating within the window");

    let mut suppressed_config = multi_head_config(&xml, &manifest, 4, 8);
    suppressed_config.settings.overrides = Some(natural_ventilation);
    let mut suppressed =
        Dwelling::from_config(suppressed_config).expect("the suppressed dwelling builds");
    suppressed.apply_control(
        "Multi Head Mini Split",
        ControlSignal::LoadFraction { fraction: 0.0 },
    );
    for _ in 0..4 {
        let result = suppressed.step().expect("the suppressed step succeeds");
        assert_eq!(result.hvac_heating_w, 0.0, "every head is suppressed");
        assert!(
            suppressed
                .thermal_solver()
                .last_prepared_natural_vent_flow_m3_s()
                > 0.0,
            "all-suppressed heads leave the operable windows open"
        );
    }
}

#[test]
fn multi_head_interlock_leaves_windows_open_when_master_zone_suppresses_other_heads() {
    // The fixture arbitrates by the living-zone master head. Only the bedroom
    // calls for heat, so the shared outdoor unit stays off and delivers nothing.
    let manifest = manifest_with_setpoints(5.0, 35.0, 30.0, 35.0);
    let xml = xml_with_operable_window(&fixture_xml_with_setpoints(41.0, 95.0, 86.0, 95.0));
    let mut config = multi_head_config(&xml, &manifest, 3, 8);
    config.settings.overrides = Some(json!({
        "natural_ventilation": {"mode": "forced_open", "open_fraction": 1.0, "close_on_hvac": true}
    }));
    let mut dwelling = Dwelling::from_config(config).expect("the multi-head dwelling builds");
    let bedroom = zone_id(&dwelling, "bedroom");
    dwelling.apply_control(
        "Multi Head Mini Split",
        ControlSignal::ZoneModeOverride {
            zone: zone_id(&dwelling, "living"),
            mode: Some(OperatingMode::Off),
        },
    );

    dwelling
        .step()
        .expect("the thermostat warm-up step succeeds");
    for step in 0..2 {
        let result = dwelling
            .step()
            .expect("the master-suppressed step succeeds");
        let bedroom_unmet_w = dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().equipment_type.as_ref() == "Multi Head Mini Split")
            .and_then(|eq| eq.per_zone_unmet_sensible_w(bedroom))
            .expect("the bedroom head reports its demand")
            .0;
        assert!(
            bedroom_unmet_w > 0.0,
            "step {step}: the non-master bedroom head is still calling"
        );
        assert_eq!(
            result.hvac_heating_w, 0.0,
            "step {step}: an idle master head suppresses the other head's call"
        );
        assert!(
            dwelling
                .thermal_solver()
                .last_prepared_natural_vent_flow_m3_s()
                > 0.0,
            "a suppressed composite leaves the operable windows open"
        );
    }
}

#[test]
fn multi_head_telemetry_and_zone_metric_specs_report_per_zone_setpoints_and_service() {
    let manifest = manifest_with_setpoints(20.0, 25.0, 30.0, 35.0);
    let xml = fixture_xml_with_setpoints(68.0, 77.0, 86.0, 95.0);
    let mut dwelling = Dwelling::from_config(multi_head_config(&xml, &manifest, 1, 8))
        .expect("the multi-head dwelling builds");
    let living = zone_id(&dwelling, "living");
    let bedroom = zone_id(&dwelling, "bedroom");
    dwelling.step().expect("the multi-head dwelling steps");

    let telemetry = dwelling.telemetry().expect("telemetry");
    for (zone, heating_c, cooling_c) in [(living, 20.0, 25.0), (bedroom, 30.0, 35.0)] {
        let index = telemetry
            .zone_ids
            .iter()
            .position(|candidate| *candidate == zone)
            .expect("zone present in telemetry");
        assert_eq!(telemetry.setpoint_heat_c[index], heating_c);
        assert_eq!(telemetry.setpoint_cool_c[index], cooling_c);
    }

    let catalogue = dwelling.catalogue();
    let specs = catalogue.zone_metric_specs();
    for (key, heating_c, cooling_c) in [("living", 20.0, 25.0), ("bedroom", 30.0, 35.0)] {
        let spec = specs
            .iter()
            .find(|spec| spec.zone_key == key)
            .unwrap_or_else(|| panic!("zone metric spec for '{key}'"));
        assert!(spec.served_by_hvac, "'{key}' is served by the composite");
        assert!(spec.multi_head, "'{key}' is served by a multi-head system");
        assert!(spec.has_heating_setpoint && spec.has_cooling_setpoint);
        let zone = zone_id(&dwelling, key);
        let composite = dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().equipment_type.as_ref() == "Multi Head Mini Split")
            .expect("composite present");
        assert_eq!(
            composite.per_zone_setpoints_c(zone),
            Some((heating_c, cooling_c)),
            "the composite reports per-zone setpoints for '{key}'"
        );
    }
}

/// Per-row dual end-use aggregate and per-zone multi-head columns, and the
/// seasonal COP wiring, for one heating or cooling season.
fn run_multi_head_season(
    start_rfc3339: &str,
    xml: &str,
    manifest: &str,
    steps: usize,
) -> (Arc<RunResult>, HashMap<String, Vec<Option<f64>>>) {
    let mut config = multi_head_config(xml, manifest, steps, 8);
    config.settings.sim_config.reports = vec![named_frame_report(&[
        "Multi Head Mini Split Electric Power (kW)",
        "HVAC Heating End Use Electric Power (kW)",
        "HVAC Cooling End Use Electric Power (kW)",
        "Multi-Head HVAC Electric Power - living (W)",
        "Multi-Head HVAC Electric Power - bedroom (W)",
    ])];
    config.settings.sim_config.start_time = chrono::DateTime::parse_from_rfc3339(start_rfc3339)
        .expect("start time parses")
        .fixed_offset();
    config.settings.sim_config.duration = chrono::Duration::seconds((steps as i64) * STEP_SECS);
    let mut dwelling = Dwelling::from_config(config).expect("the seasonal dwelling builds");
    for step in 0..steps {
        dwelling
            .step()
            .unwrap_or_else(|err| panic!("seasonal step {step} fails: {err}"));
    }
    let result = dwelling.finish().expect("the seasonal run finishes");
    let columns = report_columns(&result);
    (result, columns)
}

fn assert_dual_end_use_split_matches_meter(
    columns: &HashMap<String, Vec<Option<f64>>>,
    rows: usize,
    zone_labels: &[String],
) {
    let meter = columns
        .get("Multi Head Mini Split Electric Power (kW)")
        .expect("per-equipment meter column");
    let heating = columns
        .get("HVAC Heating End Use Electric Power (kW)")
        .expect("heating aggregate column");
    let cooling = columns
        .get("HVAC Cooling End Use Electric Power (kW)")
        .expect("cooling aggregate column");
    assert_eq!(meter.len(), rows);
    let mut active_rows = 0usize;
    for row in 0..rows {
        let meter_kw = meter[row].expect("meter is non-null");
        let heating_kw = heating[row].expect("heating aggregate is non-null");
        let cooling_kw = cooling[row].expect("cooling aggregate is non-null");
        assert!(
            ((heating_kw + cooling_kw) - meter_kw).abs() <= 1e-9,
            "row {row}: heating {heating_kw} + cooling {cooling_kw} must equal the meter {meter_kw}"
        );
        let mut per_zone_w = 0.0;
        for label in zone_labels {
            let column = columns
                .get(&format!("Multi-Head HVAC Electric Power - {label} (W)"))
                .unwrap_or_else(|| panic!("multi-head electric column for '{label}'"));
            if let Some(value) = column[row] {
                per_zone_w += value;
            }
        }
        assert!(
            (per_zone_w - meter_kw * 1000.0).abs() <= 1e-6,
            "row {row}: per-zone attributed electric {per_zone_w} W must equal the meter {} W",
            meter_kw * 1000.0
        );
        if meter_kw.abs() > 1e-9 {
            active_rows += 1;
        }
    }
    assert!(active_rows > 0, "the run has at least one active HVAC row");
}

#[test]
fn multi_head_dual_end_use_columns_and_cops_wire_for_heating_and_cooling() {
    // Heating season: high heating setpoints, no cooling call.
    let heating_manifest = manifest_with_setpoints(30.0, 35.0, 30.0, 35.0);
    let heating_xml = fixture_xml_with_setpoints(86.0, 95.0, 86.0, 95.0);
    let (heating_result, heating_columns) = run_multi_head_season(
        "2023-01-01T00:00:00-07:00",
        &heating_xml,
        &heating_manifest,
        48,
    );
    let heating_metrics = heating_result.metrics.as_ref().expect("metrics requested");
    let heating_cop = heating_metrics
        .efficiency
        .hvac_heating_cop
        .expect("heating COP is wired from the dual heating aggregate");
    assert!(heating_cop.is_finite() && heating_cop > 0.0);
    let heating_electric = heating_metrics.total_energy_kwh.per_end_use["hvac_heating"];
    let heating_delivered = heating_metrics
        .envelope_loads_kwh
        .as_ref()
        .expect("envelope loads present")
        .hvac_heating_kwh;
    assert!(
        ((heating_delivered / heating_electric) - heating_cop).abs() <= 1e-9,
        "the heating COP is the delivered heating over the dual heating electric channel"
    );
    let heating_dwelling =
        Dwelling::from_config(multi_head_config(&fixture_xml(), &heating_manifest, 1, 8))
            .expect("dwelling for labels");
    let labels: Vec<String> = ["living", "bedroom"]
        .into_iter()
        .map(|key| zone_label(&heating_dwelling, zone_id(&heating_dwelling, key)))
        .collect();
    assert_dual_end_use_split_matches_meter(&heating_columns, 48, &labels);
    for zone_key in ["living", "bedroom"] {
        let zone = heating_metrics
            .zone_metrics
            .get(zone_key)
            .unwrap_or_else(|| panic!("zone metrics for '{zone_key}'"));
        assert!(zone.hvac_electric_kwh.unwrap() > 0.0);
        assert!(zone.hvac_heating_delivered_kwh.unwrap() > 0.0);
        assert_eq!(zone.hvac_cooling_delivered_kwh, Some(0.0));
        assert!(zone.unmet_heating_kwh.unwrap() >= 0.0);
        assert!(zone.unmet_cooling_kwh.unwrap() >= 0.0);
    }

    // Cooling season: low cooling setpoints, July weather.
    let cooling_manifest = manifest_with_setpoints(5.0, 10.0, 5.0, 10.0);
    let cooling_xml = fixture_xml_with_setpoints(41.0, 50.0, 41.0, 50.0);
    let (cooling_result, cooling_columns) = run_multi_head_season(
        "2023-07-01T00:00:00-07:00",
        &cooling_xml,
        &cooling_manifest,
        48,
    );
    let cooling_metrics = cooling_result.metrics.as_ref().expect("metrics requested");
    let cooling_cop = cooling_metrics
        .efficiency
        .hvac_cooling_cop
        .expect("cooling COP is wired from the dual cooling aggregate");
    assert!(cooling_cop.is_finite() && cooling_cop > 0.0);
    let cooling_electric = cooling_metrics.total_energy_kwh.per_end_use["hvac_cooling"];
    let cooling_delivered = cooling_metrics
        .envelope_loads_kwh
        .as_ref()
        .expect("envelope loads present")
        .hvac_cooling_kwh
        .abs();
    assert!(
        ((cooling_delivered / cooling_electric) - cooling_cop).abs() <= 1e-9,
        "the cooling COP is the delivered cooling over the dual cooling electric channel"
    );
    assert_dual_end_use_split_matches_meter(&cooling_columns, 48, &labels);
    for zone_key in ["living", "bedroom"] {
        let zone = cooling_metrics
            .zone_metrics
            .get(zone_key)
            .unwrap_or_else(|| panic!("zone metrics for '{zone_key}'"));
        assert!(zone.hvac_electric_kwh.unwrap() > 0.0);
        assert!(zone.hvac_cooling_delivered_kwh.unwrap() > 0.0);
        assert_eq!(zone.hvac_heating_delivered_kwh, Some(0.0));
    }
}

#[test]
fn multi_head_zone_metrics_are_absent_for_a_single_head_legacy_run() {
    let mut dwelling =
        multizone_fixture::multizone_dwelling(2, true, vec![multizone_fixture::frame_report(8)]);
    for _ in 0..2 {
        dwelling
            .step()
            .expect("the legacy multi-zone step succeeds");
    }
    let result = dwelling.finish().expect("the legacy run finishes");
    let metrics = result.metrics.as_ref().expect("metrics requested");
    assert!(!metrics.zone_metrics.is_empty());
    for zone in metrics.zone_metrics.values() {
        assert_eq!(zone.hvac_electric_kwh, None);
        assert_eq!(zone.hvac_heating_delivered_kwh, None);
        assert_eq!(zone.hvac_cooling_delivered_kwh, None);
        assert_eq!(zone.unmet_heating_kwh, None);
        assert_eq!(zone.unmet_cooling_kwh, None);
        let json = serde_json::to_value(zone).expect("zone metrics serialize");
        for field in [
            "hvac_electric_kwh",
            "hvac_heating_delivered_kwh",
            "hvac_cooling_delivered_kwh",
            "unmet_heating_kwh",
            "unmet_cooling_kwh",
        ] {
            assert!(
                json.get(field).is_none(),
                "legacy zone metrics omit {field}"
            );
        }
    }
    let catalogue = dwelling.catalogue();
    let label = zone_label(&dwelling, zone_id(&dwelling, "living"));
    assert!(
        catalogue
            .resolve(&format!("Multi-Head HVAC Electric Power - {label} (W)"))
            .is_none(),
        "a roster without dual-mode equipment emits no multi-head columns"
    );
    assert!(
        catalogue
            .zone_metric_specs()
            .iter()
            .all(|spec| !spec.multi_head),
        "a single-head legacy roster marks no zone multi-head"
    );
    for spec in catalogue.zone_metric_specs() {
        assert!(
            spec.served_by_hvac || !spec.is_conditioned,
            "each conditioned legacy zone reports its HVAC service"
        );
    }
}

#[test]
fn multi_head_legacy_single_head_declared_end_uses_stay_single_aggregate() {
    let mut dwelling =
        multizone_fixture::multizone_dwelling(1, true, vec![multizone_fixture::frame_report(8)]);
    dwelling
        .step()
        .expect("the legacy multi-zone step succeeds");
    let result = dwelling.finish().expect("the legacy run finishes");
    let metrics = result.metrics.as_ref().expect("metrics requested");
    assert!(
        metrics
            .total_energy_kwh
            .per_end_use
            .get("hvac_cooling")
            .is_none_or(|value| *value == 0.0),
        "no dual-mode cooling channel appears for the single-head legacy roster"
    );
    assert!(
        dwelling.equipment().iter().all(|eq| !eq.is_dual_mode_hvac()
            && eq.declared_end_uses() == [eq.descriptor().end_use.clone()]),
        "legacy equipment declares its single descriptor end use"
    );
    let catalogue = dwelling.catalogue();
    assert_eq!(
        catalogue.equipment_declared_end_uses(),
        catalogue.equipment_end_uses(),
        "the legacy declared-end-use view matches the primary one-per-equipment view"
    );
}
